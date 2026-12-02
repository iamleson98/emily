//! `download`: fetch a file from an https link into Downloads (or a folder under home).
//!
//! The same checked client as `fetch_url` (public hosts only, the address pinned to what was
//! checked, redirects followed by hand, at most five). A call only looks at the link (name, size,
//! final host) and stages the question; after the yes the transfer runs as a background job:
//! written to `<name>.part`, never over an existing file, renamed when complete, marked as
//! downloaded from the internet (quarantine) so macOS checks it before it runs, and never opened
//! or run. A cancelled or failed transfer leaves no part file behind.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use reqwest::Method;
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

use super::{Care, require_confirmation};
use crate::confirm::PendingAction;
use crate::error::AgentError;
use crate::jobs::{JobHandle, JobKind, JobOutcome};
use crate::tools::fetch_url::{hop_client, resolve_public, validate_url};
use crate::tools::platform_paths::protected_by_name;
use crate::tools::size::human_size;
use crate::tools::{Tool, ToolContext, http_error, opt_str_field, or_cancelled, str_field};

/// The most one download may be.
pub const MAX_DOWNLOAD_BYTES: u64 = 20_000_000_000;
/// Free space that must remain after the download.
const SPACE_MARGIN: u64 = 1_000_000_000;
const MAX_REDIRECTS: usize = 5;
/// Longest wait for the server to answer a request or send the next piece.
const STALL: Duration = Duration::from_secs(60);
/// Longest file name kept, in bytes.
const MAX_NAME_BYTES: usize = 120;
/// How often progress is reported, in bytes.
const PROGRESS_EVERY: u64 = 64 * 1024 * 1024;

/// Which links are acceptable. Production is [`Policy::STRICT`]; only tests loosen it, to reach
/// a server on this computer.
#[derive(Debug, Clone, Copy)]
pub(super) struct Policy {
    https_only: bool,
    allow_private: bool,
}

impl Policy {
    pub(super) const STRICT: Policy = Policy {
        https_only: true,
        allow_private: false,
    };
}

/// Look at one address: scheme, no password in it, and a public host.
fn check_url(url: &reqwest::Url, policy: Policy) -> Result<(), AgentError> {
    if policy.https_only && url.scheme() != "https" {
        return Err(AgentError::tool(
            "only https links can be downloaded, not http or anything else",
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AgentError::tool(
            "links with a name and password in them are not allowed",
        ));
    }
    if !policy.allow_private {
        validate_url(url.as_str())?;
    }
    Ok(())
}

/// One request, with redirects followed by hand: every hop is checked again (scheme, public
/// host, pinned address). Returns the final response and its address.
async fn request(
    start: reqwest::Url,
    policy: Policy,
    method: Method,
    first_byte_only: bool,
) -> Result<(reqwest::Response, reqwest::Url), AgentError> {
    let mut url = start;
    for _ in 0..=MAX_REDIRECTS {
        check_url(&url, policy)?;
        let pinned = if policy.allow_private {
            None
        } else {
            resolve_public(&url).await?
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            reqwest::header::USER_AGENT,
            HeaderValue::from_static("Mozilla/5.0 (Macintosh) Emily/0.1"),
        );
        // The size must be the file's own, not a compressed copy.
        headers.insert(
            reqwest::header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        if first_byte_only {
            headers.insert(
                reqwest::header::RANGE,
                HeaderValue::from_static("bytes=0-0"),
            );
        }
        let resp = hop_client(pinned)?
            .request(method.clone(), url.clone())
            .headers(headers)
            .timeout(if method == Method::HEAD || first_byte_only {
                Duration::from_secs(20)
            } else {
                // The body is read piece by piece with its own limit.
                Duration::from_secs(60 * 60 * 24)
            })
            .send()
            .await
            .map_err(|e| http_error("download", e))?;
        if !resp.status().is_redirection() {
            return Ok((resp, url));
        }
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| AgentError::tool("the link redirected without saying where"))?;
        url = url
            .join(location)
            .map_err(|_| AgentError::tool("the link redirected to an invalid address"))?;
    }
    Err(AgentError::tool("too many redirects"))
}

/// What a look at the link found.
#[derive(Debug, Clone)]
struct Probe {
    host: String,
    name: String,
    size: Option<u64>,
}

fn header_text(headers: &HeaderMap, name: reqwest::header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// The size a response promises: `Content-Length`, or the total of `Content-Range`.
fn promised_size(resp: &reqwest::Response) -> Option<u64> {
    let headers = resp.headers();
    if let Some(range) = header_text(headers, reqwest::header::CONTENT_RANGE)
        && let Some(total) = range.rsplit('/').next()
    {
        return total.trim().parse().ok();
    }
    header_text(headers, reqwest::header::CONTENT_LENGTH)?
        .trim()
        .parse()
        .ok()
}

/// Look at the link: final host, a clean file name and the size when the server says it.
async fn probe(url: &reqwest::Url, policy: Policy) -> Result<Probe, AgentError> {
    let (head, final_url) = request(url.clone(), policy, Method::HEAD, false).await?;
    let mut size = head
        .status()
        .is_success()
        .then(|| promised_size(&head))
        .flatten();
    let mut disposition =
        header_text(head.headers(), reqwest::header::CONTENT_DISPOSITION).map(str::to_owned);
    let mut final_url = final_url;
    if !head.status().is_success() || size.is_none() {
        // Some servers refuse HEAD or leave the size out of it: ask for the first byte.
        match request(url.clone(), policy, Method::GET, true).await {
            Ok((resp, fin)) if resp.status().is_success() => {
                size = promised_size(&resp);
                if disposition.is_none() {
                    disposition = header_text(resp.headers(), reqwest::header::CONTENT_DISPOSITION)
                        .map(str::to_owned);
                }
                final_url = fin;
            }
            Ok((resp, _)) if !head.status().is_success() => {
                return Err(AgentError::tool(format!(
                    "the server answered HTTP {}",
                    resp.status().as_u16()
                )));
            }
            Err(e) if !head.status().is_success() => return Err(e),
            _ => {}
        }
    }
    let raw_name = disposition
        .as_deref()
        .and_then(disposition_name)
        .or_else(|| name_from_path(&final_url))
        .unwrap_or_default();
    Ok(Probe {
        host: final_url.host_str().unwrap_or("").to_owned(),
        name: clean_file_name(&raw_name),
        size,
    })
}

/// The file name in a `Content-Disposition` header (`filename*=UTF-8''a%20b.zip` first).
fn disposition_name(value: &str) -> Option<String> {
    let mut plain = None;
    for part in value.split(';').skip(1) {
        let Some((key, val)) = part.split_once('=') else {
            continue;
        };
        let (key, val) = (key.trim().to_ascii_lowercase(), val.trim());
        if key == "filename*" {
            let encoded = val.rsplit('\'').next().unwrap_or(val);
            if let Ok(text) = urlencoding::decode(encoded) {
                return Some(text.into_owned());
            }
        } else if key == "filename" {
            plain = Some(val.trim_matches('"').to_owned());
        }
    }
    plain
}

/// The last part of the link's path, decoded.
fn name_from_path(url: &reqwest::Url) -> Option<String> {
    let last = url.path_segments()?.rfind(|s| !s.is_empty())?;
    Some(urlencoding::decode(last).ok()?.into_owned())
}

/// A name that is safe to create: no path separators, no control or direction-changing
/// characters, no leading dots (never a hidden file), not too long.
pub(super) fn clean_file_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let kept: String = base
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
        })
        .map(|c| if matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|') { '_' } else { c })
        .collect();
    let kept = kept.trim().trim_start_matches('.').trim().to_owned();
    if kept.is_empty() {
        return "download".into();
    }
    if kept.len() <= MAX_NAME_BYTES {
        return kept;
    }
    // Too long: keep the extension, cut the middle.
    let (stem, ext) = match kept.rfind('.') {
        Some(at) if kept.len() - at <= 12 => (&kept[..at], &kept[at..]),
        _ => (kept.as_str(), ""),
    };
    let mut cut = MAX_NAME_BYTES.saturating_sub(ext.len());
    while !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{ext}", stem[..cut].trim_end())
}

/// `name`, or `name (2)`, `name (3)`... with the extension kept at the end.
fn numbered(name: &str, n: u32) -> String {
    if n <= 1 {
        return name.to_owned();
    }
    match name
        .rfind('.')
        .filter(|&at| at > 0 && name.len() - at <= 12)
    {
        Some(at) => format!("{} ({n}){}", &name[..at], &name[at..]),
        None => format!("{name} ({n})"),
    }
}

/// Removes the part file unless the download completed.
struct PartFile {
    path: PathBuf,
    armed: bool,
}

impl Drop for PartFile {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Everything the background transfer needs, fixed when the user said yes.
struct Transfer {
    care: Arc<Care>,
    policy: Policy,
    max_bytes: u64,
    margin: u64,
    url: reqwest::Url,
    host: String,
    name: String,
    dir: PathBuf,
    place: String,
}

impl Transfer {
    async fn run(self, handle: JobHandle) {
        let cancel = handle.cancel_token();
        let reporter = handle.reporter();
        match self.transfer(&cancel, &reporter).await {
            Ok((path, bytes, marked)) => {
                let name = path
                    .file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                reporter.progress(Some(vec![name.clone()]), None);
                let mut summary = format!(
                    "Downloaded {name}, {}, into {}.",
                    human_size(bytes),
                    self.place
                );
                if !marked {
                    summary.push_str(" I could not mark it as downloaded from the internet, so be careful before you open it.");
                }
                handle.finish(JobOutcome::Done, summary);
            }
            Err(AgentError::Cancelled) => {
                handle.finish(
                    JobOutcome::Cancelled,
                    format!("The download of {} was cancelled.", self.name),
                );
            }
            Err(e) => handle.finish(
                JobOutcome::Failed,
                format!("The download of {} failed: {e}", self.name),
            ),
        }
    }

    /// Returns the final path, the bytes written and whether the quarantine mark was set.
    async fn transfer(
        &self,
        cancel: &CancellationToken,
        reporter: &crate::jobs::JobReporter,
    ) -> Result<(PathBuf, u64, bool), AgentError> {
        // The part file: a name nobody uses yet.
        let mut guard = None;
        let mut file = None;
        for n in 1..1000 {
            let path = self.dir.join(format!("{}.part", numbered(&self.name, n)));
            match tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .await
            {
                Ok(f) => {
                    guard = Some(PartFile { path, armed: true });
                    file = Some(f);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(AgentError::tool(format!("could not create the file: {e}"))),
            }
        }
        let (Some(mut guard), Some(mut file)) = (guard.take(), file.take()) else {
            return Err(AgentError::tool("could not find a free file name"));
        };

        let (mut resp, final_url) = or_cancelled(
            cancel,
            request(self.url.clone(), self.policy, Method::GET, false),
        )
        .await??;
        if final_url.host_str().unwrap_or("") != self.host {
            return Err(AgentError::tool(
                "the link now leads to a different server than the one I asked about",
            ));
        }
        if !resp.status().is_success() {
            return Err(AgentError::tool(format!(
                "the server answered HTTP {}",
                resp.status().as_u16()
            )));
        }
        let expected = resp.content_length();
        if expected.is_some_and(|e| e > self.max_bytes) {
            return Err(AgentError::tool(format!(
                "the file is bigger than the {} limit",
                human_size(self.max_bytes)
            )));
        }
        self.check_space(expected.unwrap_or(0))?;

        let mut total: u64 = 0;
        let mut next_report = PROGRESS_EVERY;
        loop {
            let chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AgentError::Cancelled),
                got = tokio::time::timeout(STALL, resp.chunk()) => match got {
                    Err(_) => return Err(AgentError::tool("the server stopped sending data")),
                    Ok(r) => r.map_err(|e| http_error("download", e))?,
                },
            };
            let Some(chunk) = chunk else { break };
            total += chunk.len() as u64;
            if total > self.max_bytes {
                return Err(AgentError::tool(format!(
                    "stopped at the {} limit",
                    human_size(self.max_bytes)
                )));
            }
            file.write_all(&chunk)
                .await
                .map_err(|e| AgentError::tool(format!("could not write the file: {e}")))?;
            if total >= next_report {
                next_report += PROGRESS_EVERY;
                reporter.progress(None, Some(format!("{} downloaded", human_size(total))));
                if expected.is_none() {
                    self.check_space(0)?;
                }
            }
        }
        file.flush()
            .await
            .map_err(|e| AgentError::tool(format!("could not write the file: {e}")))?;
        file.sync_all().await.ok();
        drop(file);
        if let Some(e) = expected
            && e != total
        {
            return Err(AgentError::tool(format!(
                "the file is incomplete: {} of {}",
                human_size(total),
                human_size(e)
            )));
        }

        // Never over an existing file: a hard link fails when the name is taken.
        let mut final_path = None;
        for n in 1..1000 {
            let target = self.dir.join(numbered(&self.name, n));
            match std::fs::hard_link(&guard.path, &target) {
                Ok(()) => {
                    final_path = Some(target);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(AgentError::tool(format!("could not finish the file: {e}"))),
            }
        }
        let Some(final_path) = final_path else {
            return Err(AgentError::tool("could not find a free file name"));
        };
        // The part file has done its job: the link is the file now.
        std::fs::remove_file(&guard.path).ok();
        guard.armed = false;
        let marked = self.quarantine(&final_path).await;
        Ok((final_path, total, marked))
    }

    fn check_space(&self, needed: u64) -> Result<(), AgentError> {
        if let Some((free, _)) = self.care.space(&self.dir)
            && free < needed.saturating_add(self.margin)
        {
            return Err(AgentError::tool(format!(
                "there is not enough free space: {} are needed and {} are free",
                human_size(needed.saturating_add(self.margin)),
                human_size(free)
            )));
        }
        Ok(())
    }

    /// Set `com.apple.quarantine`, so Gatekeeper checks the file before it first runs.
    async fn quarantine(&self, path: &Path) -> bool {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let value = format!("0083;{secs:x};Emily;");
        let path = path.to_string_lossy();
        matches!(
            self.care
                .exec(
                    "xattr",
                    &["-w", "com.apple.quarantine", &value, &path],
                    Duration::from_secs(10),
                )
                .await,
            Ok(out) if out.ok
        )
    }
}

/// `download`.
pub struct Download {
    care: Arc<Care>,
    policy: Policy,
    max_bytes: u64,
    margin: u64,
}

impl Download {
    /// The tool, over the shared environment.
    pub fn new(care: Arc<Care>) -> Self {
        Self {
            care,
            policy: Policy::STRICT,
            max_bytes: MAX_DOWNLOAD_BYTES,
            margin: SPACE_MARGIN,
        }
    }

    /// The tool with other limits and a looser policy, to test against a local server.
    #[cfg(test)]
    pub(super) fn with_limits(
        care: Arc<Care>,
        policy: Policy,
        max_bytes: u64,
        margin: u64,
    ) -> Self {
        Self {
            care,
            policy,
            max_bytes,
            margin,
        }
    }

    /// The folder to download into: `~/Downloads` by default, otherwise an existing folder
    /// under home that is not `~/Library`, `~/Applications` or a dot-folder.
    fn destination(&self, folder: Option<&str>) -> Result<PathBuf, AgentError> {
        let home = &self.care.home;
        let wanted = match folder {
            None => home.join("Downloads"),
            Some(text) => {
                let rest = text.strip_prefix('~').unwrap_or(text);
                if text.starts_with('/') {
                    PathBuf::from(text)
                } else {
                    home.join(rest.trim_start_matches('/'))
                }
            }
        };
        if wanted
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(AgentError::tool("that folder is not allowed"));
        }
        let full = match wanted.canonicalize() {
            Ok(full) => full,
            // The default folder is made when the download starts.
            Err(_) if folder.is_none() => return Ok(wanted),
            Err(_) => return Err(AgentError::tool("that folder does not exist")),
        };
        let Ok(rel) = full.strip_prefix(home) else {
            return Err(AgentError::tool(
                "downloads can only go to a folder under your home folder",
            ));
        };
        if protected_by_name(rel, false) || !full.is_dir() {
            return Err(AgentError::tool(
                "that folder is not allowed: not ~/Library, ~/Applications or a folder starting with a dot",
            ));
        }
        Ok(full)
    }

    fn place(&self, dir: &Path) -> String {
        if dir == self.care.home.join("Downloads") {
            "Downloads".into()
        } else {
            self.care.show(dir)
        }
    }
}

#[async_trait]
impl Tool for Download {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "download".into(),
            description: "Download a file from an https link into ~/Downloads (or folder, under \
                          ~). Always asks the user first with the name, size and source, then \
                          runs in the background; never opens or runs the file. Installing an \
                          app: use brew install --cask with run_command instead."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {"url": {"type": "string"}, "folder": {"type": "string"}},
                "required": ["url"],
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, _input: &Value) -> Option<String> {
        Some("Checking that link.".into())
    }

    fn cached_hints(&self) -> Vec<String> {
        vec!["Checking that link.".into()]
    }

    /// The call reaches the network: after private text was read it asks first.
    fn egress(&self) -> bool {
        true
    }

    fn sensitive(&self) -> bool {
        true
    }

    /// Only staged: it happens after the user's own yes.
    fn sensitive_for(&self, _input: &Value) -> bool {
        false
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        require_confirmation(ctx)?;
        let raw = str_field(&input, "url")?;
        let url = reqwest::Url::parse(raw)
            .map_err(|_| AgentError::tool(format!("\"{raw}\" is not a valid link")))?;
        check_url(&url, self.policy)?;
        let dir = self.destination(opt_str_field(&input, "folder"))?;
        let found = or_cancelled(&ctx.cancel, probe(&url, self.policy)).await??;
        if let Some(size) = found.size {
            if size > self.max_bytes {
                return Err(AgentError::tool(format!(
                    "the file is {}, which is over the {} limit",
                    human_size(size),
                    human_size(self.max_bytes)
                )));
            }
            if let Some((free, _)) = self.care.space(&self.care.home)
                && free < size.saturating_add(self.margin)
            {
                return Err(AgentError::tool(format!(
                    "there is not enough free space: the file is {} and {} are free",
                    human_size(size),
                    human_size(free)
                )));
            }
        }
        let size_text = found
            .size
            .map_or_else(|| "size not given by the server".to_owned(), human_size);
        let place = self.place(&dir);
        let description = format!(
            "Download {}, {size_text}, from {}, into {place}",
            found.name, found.host
        );
        let existed = dir.is_dir();
        let transfer = Transfer {
            care: Arc::clone(&self.care),
            policy: self.policy,
            max_bytes: self.max_bytes,
            margin: self.margin,
            url,
            host: found.host.clone(),
            name: found.name.clone(),
            dir: dir.clone(),
            place,
        };
        let home = self.care.home.clone();
        let jobs = self.care.jobs.clone();
        let action = PendingAction::new("download", description, move |_| async move {
            // The folder must be the one the user was told about.
            if !existed {
                std::fs::create_dir_all(&transfer.dir)?;
            }
            let now = transfer
                .dir
                .canonicalize()
                .map_err(|_| AgentError::tool("the download folder changed since I asked"))?;
            if now != transfer.dir || !now.starts_with(&home) {
                return Err(AgentError::tool(
                    "the download folder changed since I asked",
                ));
            }
            let handle = jobs
                .start_kind(&transfer.name, JobKind::Download)
                .map_err(AgentError::tool)?;
            let said = format!(
                "started downloading {} into {}; I will tell the user when it is done",
                transfer.name, transfer.place
            );
            tokio::spawn(transfer.run(handle));
            Ok(said)
        });
        ctx.stage_always(action)
    }
}

#[cfg(test)]
#[path = "download_tests.rs"]
mod tests;
