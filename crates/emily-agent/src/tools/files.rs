//! Workspace file tools: `read_file`, `write_file`, `append_file`, `list_files`, `open_file`,
//! `read_doc` and `make_pdf` (living in [`super::office`] and [`super::pdf`]).
//!
//! All paths are relative to the workspace folder. Absolute paths, `..` components and symlinks
//! (on Windows also junctions) that lead outside the workspace are rejected. On Windows the
//! path tricks listed in [`super::platform_paths`] (alternate data streams, device names, UNC
//! paths, ...) are rejected too.
//!
//! `read_file` shows numbered lines (like `cat -n`) so the model can point at places and edit
//! them with `edit_file`; `offset` (characters) still works for old callers.

use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::file_ops::{FileOps, Mode};
use super::file_write;
use super::platform_paths::{
    self, WINDOWS, canonicalize, check_user_path_text, is_workspace_relative, path_starts_with,
};
use super::trust::Source;
use super::{Tool, ToolContext, opt_str_field, str_field, summary_excerpt};
use crate::error::AgentError;

/// Largest file `read_file` will open.
pub const MAX_READ_BYTES: u64 = 1024 * 1024;
/// Largest content `write_file` accepts.
pub const MAX_WRITE_BYTES: usize = 2 * 1024 * 1024;
/// Characters of a file returned per `read_file` call (kept below the tool-result cap).
const READ_WINDOW_CHARS: usize = 7000;
const LIST_LIMIT: usize = 200;
/// Characters of one line `read_file` shows (minified files have huge lines).
const READ_LINE_CHARS: usize = 500;

/// The workspace file tools. `append_file` is only meant for the `deep_work` sub-agent (the fast
/// registry leaves it out).
pub fn file_tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(ReadFile(None)),
        Arc::new(WriteFile(None)),
        Arc::new(AppendFile),
        Arc::new(ListFiles(None)),
        Arc::new(OpenFile),
        Arc::new(super::office::read::ReadDoc(None)),
        Arc::new(super::pdf::MakePdf(None)),
    ]
}

fn path_error(msg: &str) -> AgentError {
    AgentError::tool(msg.to_owned())
}

/// Validate a user-supplied relative path lexically and return it without `.` components.
fn lexical_relative(rel: &str) -> Result<PathBuf, AgentError> {
    let rel = rel.trim();
    check_user_path_text(rel, WINDOWS).map_err(path_error)?;
    if rel.starts_with('~') {
        return Err(path_error("paths must be relative to the workspace (no ~)"));
    }
    let mut out = PathBuf::new();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(path_error("`..` is not allowed in workspace paths"));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(path_error(
                    "absolute paths are not allowed; use a path inside the workspace",
                ));
            }
        }
    }
    Ok(out)
}

fn workspace_root(workspace: &Path) -> Result<PathBuf, AgentError> {
    std::fs::create_dir_all(workspace)?;
    Ok(canonicalize(workspace)?)
}

fn outside() -> AgentError {
    path_error("that path leaves the workspace")
}

/// Run `op`, and on Windows try again a few times when the file is briefly locked: while another
/// write replaces the same file, Windows refuses to open it for a moment ("access denied" /
/// sharing violation). Elsewhere `op` runs once.
fn retry_when_locked<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut tries = 0;
    loop {
        match op() {
            Err(e) if cfg!(windows) && tries < 20 && is_transient_lock(&e) => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

/// Windows errors that mean "in use right now", not "not allowed".
fn is_transient_lock(e: &std::io::Error) -> bool {
    // ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33).
    e.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

/// [`canonicalize`] for a path that exists: a real escape is reported as leaving the workspace,
/// anything else (after the Windows retry) as the input/output error it is.
fn canonical_existing(p: &Path) -> Result<PathBuf, AgentError> {
    retry_when_locked(|| canonicalize(p)).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            outside()
        } else {
            AgentError::Io(e)
        }
    })
}

/// Resolve an existing path inside the workspace (following symlinks, then re-checking).
pub(crate) fn resolve_existing(workspace: &Path, rel: &str) -> Result<PathBuf, AgentError> {
    let rel = lexical_relative(rel)?;
    let root = workspace_root(workspace)?;
    let full = canonicalize(&root.join(rel)).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            path_error("no such file or folder")
        } else {
            AgentError::Io(e)
        }
    })?;
    if path_starts_with(&full, &root) {
        Ok(full)
    } else {
        Err(outside())
    }
}

/// Resolve a path for writing: the file may not exist yet and neither may its parent folders.
/// Returns the (non-canonical) target path; parents are verified to stay inside the workspace.
pub(crate) fn resolve_for_write(workspace: &Path, rel: &str) -> Result<PathBuf, AgentError> {
    let full = resolve_for_write_inner(workspace, rel)?;
    // A link inside the workspace may lead into git's data: look at where it really goes.
    let root = workspace_root(workspace)?;
    if platform_paths::has_git_component(full.strip_prefix(&root).unwrap_or(&full)) {
        return Err(path_error(platform_paths::GIT_DATA_REFUSED));
    }
    Ok(full)
}

fn resolve_for_write_inner(workspace: &Path, rel: &str) -> Result<PathBuf, AgentError> {
    let rel = lexical_relative(rel)?;
    if rel.as_os_str().is_empty() {
        return Err(path_error("path is empty"));
    }
    if platform_paths::has_git_component(&rel) {
        return Err(path_error(platform_paths::GIT_DATA_REFUSED));
    }
    let root = workspace_root(workspace)?;
    let target = root.join(rel);
    // A symlink at the target (even a dangling one) must not be followed out of the workspace.
    if target.symlink_metadata().is_ok() {
        let real = canonical_existing(&target)?;
        if !path_starts_with(&real, &root) {
            return Err(outside());
        }
        if real.is_dir() {
            return Err(path_error("that path is a folder, not a file"));
        }
        return Ok(real);
    }
    // Deepest ancestor that exists on disk must resolve inside the workspace.
    let mut ancestor = target.parent();
    while let Some(a) = ancestor {
        if a.symlink_metadata().is_ok() {
            let real = canonical_existing(a)?;
            if !path_starts_with(&real, &root) {
                return Err(outside());
            }
            return Ok(real.join(target.strip_prefix(a).unwrap_or(&target)));
        }
        ancestor = a.parent();
    }
    Err(outside())
}

pub(crate) fn display_rel(workspace: &Path, full: &Path) -> String {
    let root = canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let rel = platform_paths::strip_base(full, &root).unwrap_or_else(|| full.to_path_buf());
    platform_paths::display(&rel)
}

/// Reads a text file from the workspace (or, with [`FileOps`], from under the home folder).
pub struct ReadFile(pub(crate) Option<FileOps>);

/// Whether `path` in `input` names something outside the workspace (`~/...` or absolute): a
/// download, a mail attachment, a file somebody else wrote. A relative path cannot leave the
/// workspace.
fn path_outside_workspace(input: &Value) -> bool {
    input
        .get("path")
        .and_then(Value::as_str)
        .is_some_and(|p| !is_workspace_relative(p))
}

#[async_trait]
impl Tool for ReadFile {
    /// A file from outside the workspace may carry text that addresses the model: its content
    /// counts as untrusted (wrapped, and it taints the turn). Workspace files are the user's own.
    fn untrusted_for(&self, input: &Value) -> bool {
        self.0.is_some() && path_outside_workspace(input)
    }

    /// The user's own files (read from outside the workspace).
    fn source(&self) -> Source {
        Source::UserFiles
    }

    fn spec(&self) -> ToolSpec {
        let (description, path_help) = if self.0.is_some() {
            (
                "Read a text file (max 1 MB) from the workspace or under ~. Lines come with \
                 line numbers and a tab (the numbers are not part of the file). Long files are \
                 returned in parts: the end of the answer says how many lines there are and \
                 which `start_line` to use for the next part.",
                "Workspace-relative or ~/ path, e.g. \"notes/todo.md\", \"~/Desktop/a.txt\".",
            )
        } else {
            (
                "Read a text file from the workspace folder (max 1 MB). Lines come with line \
                 numbers and a tab (the numbers are not part of the file). Long files are \
                 returned in parts: the end of the answer says how many lines there are and \
                 which `start_line` to use for the next part.",
                "Path relative to the workspace, e.g. \"notes/todo.md\".",
            )
        };
        ToolSpec {
            name: "read_file".into(),
            description: description.into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": path_help},
                    "start_line": {"type": "integer", "minimum": 1, "description": "First line to show (default 1)."},
                    "line_count": {"type": "integer", "minimum": 1, "description": "How many lines to show at most (default: as many as fit)."},
                    "offset": {"type": "integer", "minimum": 0, "description": "Old style: character offset to start from, without line numbers. Prefer start_line."}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let rel = str_field(&input, "path")?;
        let number = |key: &str| input.get(key).and_then(Value::as_u64).map(|n| n as usize);
        let (start_line, line_count, offset) =
            (number("start_line"), number("line_count"), number("offset"));
        let full = match &self.0 {
            None => resolve_existing(&ctx.workspace, rel)?,
            Some(ops) => ops.resolve(ctx, rel, Mode::Existing)?.full,
        };
        let text = tokio::task::spawn_blocking(move || read_text(&full))
            .await
            .map_err(|e| AgentError::tool(format!("read failed: {e}")))??;
        Ok(match offset {
            Some(offset) if start_line.is_none() && line_count.is_none() => window(&text, offset),
            _ => numbered(&text, start_line.unwrap_or(1).max(1), line_count),
        })
    }
}

/// How [`line_window`] speaks about what it shows.
pub(crate) struct LineView {
    /// The tool to call again for the next part.
    pub tool: &'static str,
    /// What the text is, for the "past the end" note (`the file`).
    pub what: &'static str,
    /// Put line numbers (and a tab) before each line.
    pub numbers: bool,
}

const FILE_VIEW: LineView = LineView {
    tool: "read_file",
    what: "file",
    numbers: true,
};

/// `text` as numbered lines, like `cat -n`, from line `start` (1-based), at most `count` lines
/// and about [`READ_WINDOW_CHARS`] characters. The last line says how many lines the file has and
/// where to continue. CRLF endings are not shown (the footer says so).
pub(crate) fn numbered(text: &str, start: usize, count: Option<usize>) -> String {
    if text.is_empty() {
        return "(empty file)".into();
    }
    line_window(text, start, count, &FILE_VIEW)
}

/// A window of lines of `text` (see [`numbered`]); `view` says how to show and name them.
pub(crate) fn line_window(
    text: &str,
    start: usize,
    count: Option<usize>,
    view: &LineView,
) -> String {
    let crlf = text.contains("\r\n");
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let total = lines.len();
    if start > total {
        return format!(
            "(start_line {start} is past the end; the {} has {total} lines)",
            view.what
        );
    }
    let width = total.to_string().len();
    let mut out = String::new();
    let mut chars = 0;
    let mut shown = 0;
    for (i, line) in lines
        .iter()
        .enumerate()
        .skip(start - 1)
        .take(count.unwrap_or(usize::MAX))
    {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let line = if line.chars().count() > READ_LINE_CHARS {
            let head: String = line.chars().take(READ_LINE_CHARS).collect();
            format!("{head} …[line cut after {READ_LINE_CHARS} characters]")
        } else {
            line.to_owned()
        };
        let row = if view.numbers {
            format!("{:>width$}\t{line}\n", i + 1)
        } else {
            format!("{line}\n")
        };
        let row_chars = row.chars().count();
        if shown > 0 && chars + row_chars > READ_WINDOW_CHARS {
            break;
        }
        out.push_str(&row);
        chars += row_chars;
        shown += 1;
    }
    let end = start - 1 + shown;
    out.push_str(&format!("[lines {start}-{end} of {total}"));
    if end < total {
        out.push_str(&format!(
            "; call {} again with start_line={} for the next part",
            view.tool,
            end + 1
        ));
    }
    out.push(']');
    if crlf {
        out.push_str(" (the file uses Windows line endings, CRLF; they are not shown)");
    }
    out
}

/// The metadata of `full` when it is a regular file (not a folder, not a device); errors say
/// which.
pub(crate) fn regular_file_meta(full: &Path) -> Result<std::fs::Metadata, AgentError> {
    let meta = std::fs::metadata(full)?;
    if meta.is_dir() {
        return Err(path_error("that is a folder; use list_files"));
    }
    if !meta.is_file() {
        return Err(path_error("that is not a regular file"));
    }
    Ok(meta)
}

pub(crate) fn read_text(full: &Path) -> Result<String, AgentError> {
    let meta = regular_file_meta(full)?;
    if meta.len() > MAX_READ_BYTES {
        return Err(AgentError::tool(format!(
            "file is too large to read ({} bytes, limit {MAX_READ_BYTES})",
            meta.len()
        )));
    }
    let bytes = std::fs::read(full)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Slice `text` from char `offset`, adding a continuation note when more remains.
pub(crate) fn window(text: &str, offset: usize) -> String {
    let total = text.chars().count();
    if offset >= total {
        return if total == 0 {
            "(empty file)".into()
        } else {
            format!("(offset {offset} is past the end; the file has {total} characters)")
        };
    }
    let chunk: String = text.chars().skip(offset).take(READ_WINDOW_CHARS).collect();
    let end = offset + chunk.chars().count();
    if end < total {
        format!(
            "{chunk}\n[showing characters {offset}-{end} of {total}; call again with offset={end} for more]"
        )
    } else {
        chunk
    }
}

/// "512 bytes", "2 KB" for a confirmation summary.
pub(crate) fn size_text(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} bytes")
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
}

/// Whether the call was cut off inside `content` and only what arrived was kept
/// ([`emily_llm::PARTIAL_KEY`]).
pub(crate) fn is_partial(input: &Value) -> bool {
    input
        .get(emily_llm::PARTIAL_KEY)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// The whole lines of a cut-off `content`: everything up to and including the last line break
/// (the last line is probably cut in the middle, so it is dropped). `None` when no line arrived
/// whole.
fn whole_lines(content: &str) -> Option<&str> {
    let end = content.rfind('\n')? + 1;
    Some(&content[..end])
}

/// The line `kept` ends with, cut to a short length, so the model can see where to go on.
fn last_line_of(kept: &str) -> String {
    let line = kept.trim_end().rsplit('\n').next().unwrap_or("").trim();
    let mut shown: String = line.chars().take(80).collect();
    if line.chars().count() > 80 {
        shown.push_str("...");
    }
    shown
}

/// The result of a cut-off write that saved `kept`: what is in the file, that it is NOT finished,
/// and where it stops. The agent adds how to go on (it depends on the tools the model has).
/// `lead` and `place` frame the count: "Wrote x.py with only" ... "" or "Appended only" ... " to x.py".
fn incomplete_note(lead: &str, place: &str, kept: &str) -> String {
    format!(
        "INCOMPLETE: your call was cut off by the output limit. {lead} the first {} lines \
         ({} bytes){place}; the rest was lost, so the file is NOT finished. Its last saved line \
         is: {}",
        kept.lines().count(),
        kept.len(),
        last_line_of(kept)
    )
}

/// Where the kept part of a cut-off write goes when the file it was meant for already exists:
/// `dir/name.ext` becomes `dir/name.partial.ext` (`name` becomes `name.partial`). The good file
/// is never replaced by half of its successor.
pub(crate) fn partial_sibling(rel: &str) -> String {
    let rel = rel.trim();
    let (dir, name) = rel.rsplit_once('/').map_or(("", rel), |(d, n)| (d, n));
    let name = match name.rfind('.') {
        Some(i) if i > 0 => format!("{}.partial{}", &name[..i], &name[i..]),
        _ => format!("{name}.partial"),
    };
    if dir.is_empty() {
        name
    } else {
        format!("{dir}/{name}")
    }
}

/// What a cut-off call that cannot be kept says.
fn nothing_kept(tool: &str, why: &str) -> AgentError {
    AgentError::tool(format!(
        "Your {tool} call was cut off by the output limit and {why}, so nothing was written. Do \
         not retry the same large call; write smaller pieces."
    ))
}

/// Writes (creates or overwrites) a text file in the workspace; with [`FileOps`] also under the
/// home folder, after the user confirmed.
pub struct WriteFile(pub(crate) Option<FileOps>);

#[async_trait]
impl Tool for WriteFile {
    fn sensitive(&self) -> bool {
        true
    }

    /// With home-folder reach, a write outside the workspace is only staged (the user hears it
    /// and must say yes), so only workspace-relative writes, which happen at once, are blocked
    /// after untrusted content was read.
    fn sensitive_for(&self, input: &Value) -> bool {
        self.stays_in_workspace(input)
    }

    fn stays_in_workspace(&self, input: &Value) -> bool {
        self.0.is_none() || !path_outside_workspace(input)
    }

    fn confirm_summary(&self, input: &Value) -> Option<String> {
        let path = summary_excerpt(opt_str_field(input, "path")?, 60);
        let bytes = input.get("content").and_then(Value::as_str)?.len();
        Some(format!("write {} to {path}", size_text(bytes)))
    }

    fn spec(&self) -> ToolSpec {
        let description = if self.0.is_some() {
            "Create or overwrite a text file in the workspace folder, creating folders as \
             needed. Overwriting replaces the whole file, so confirm with the user first if a \
             file may already exist. Put code and documents here instead of speaking them. Under \
             ~ (outside the workspace) it asks the user first."
        } else {
            "Create or overwrite a text file in the workspace folder, creating \
             folders as needed. Overwriting replaces the whole file, so confirm with \
             the user first if a file may already exist. Put code and documents here \
             instead of speaking them."
        };
        ToolSpec {
            name: "write_file".into(),
            description: description.into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path relative to the workspace, e.g. \"scripts/parse.py\"."},
                    "content": {"type": "string", "description": "Complete file contents."}
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        }
    }

    fn fixed_hint(&self) -> Option<String> {
        Some("Writing the file.".into())
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let rel = str_field(&input, "path")?;
        let content = input
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| AgentError::tool("missing required string argument `content`"))?
            .to_owned();
        let partial = is_partial(&input);
        // A cut-off call keeps whole lines only.
        let content = if partial {
            whole_lines(&content)
                .ok_or_else(|| nothing_kept("write_file", "not one whole line had arrived"))?
                .to_owned()
        } else {
            content
        };
        if content.len() > MAX_WRITE_BYTES {
            return Err(AgentError::tool(format!(
                "content is too large ({} bytes, limit {MAX_WRITE_BYTES})",
                content.len()
            )));
        }
        let ops = self.0.as_ref();
        let target = file_write::write_target(ops, ctx, rel)?;
        if !target.direct
            && let Some(ops) = ops
        {
            if partial {
                // The user is asked about the whole file; half of it must not be offered.
                return Err(nothing_kept(
                    "write_file",
                    "the path is outside the workspace",
                ));
            }
            return ops.write_outside(ctx, target.full, content).await;
        }
        // Half a file never replaces a whole one: the kept lines go next to it.
        let mut target = target;
        let mut original = None;
        if partial && target.full.symlink_metadata().is_ok() {
            original = Some(display_rel(&ctx.workspace, &target.full));
            target = file_write::write_target(ops, ctx, &partial_sibling(rel))?;
        }
        let shown = display_rel(&ctx.workspace, &target.full);
        let len = content.len();
        let kept = partial.then(|| content.clone());
        let written = file_write::write_bytes(
            ops,
            &target.full,
            content.into_bytes(),
            &shown,
            file_write::Replace::Allow,
            true,
        )
        .await?;
        let verb = if written.existed {
            "Overwrote"
        } else {
            "Wrote"
        };
        if let (Some(kept), Some(original)) = (&kept, &original) {
            return Ok(format!(
                "{}\n{original} already existed and was left untouched. To finish: append the \
                 rest to {shown} (append the lines after the last saved one), then replace \
                 {original} with it.",
                incomplete_note(&format!("Saved {shown} with only"), "", kept)
            ));
        }
        if let Some(kept) = kept {
            return Ok(incomplete_note(
                &format!("{verb} {shown} with only"),
                "",
                &kept,
            ));
        }
        Ok(format!("{verb} {shown} ({len} bytes)"))
    }
}

/// Serializes `append_file` calls: they read, extend and replace a file, so two at once on the
/// same file (a model may issue several calls in one round) would lose one of the pieces.
static APPEND_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Appends text to a file in the workspace (creating it if needed).
pub struct AppendFile;

#[async_trait]
impl Tool for AppendFile {
    fn sensitive(&self) -> bool {
        true
    }

    fn stays_in_workspace(&self, _input: &Value) -> bool {
        true
    }

    fn confirm_summary(&self, input: &Value) -> Option<String> {
        let path = summary_excerpt(opt_str_field(input, "path")?, 60);
        let bytes = input.get("content").and_then(Value::as_str)?.len();
        Some(format!("add {} to the end of {path}", size_text(bytes)))
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "append_file".into(),
            description: "Append text to the end of a file in the workspace folder, creating the \
                          file (and folders) if it does not exist. Use it to build a long file in \
                          pieces: write the first part with write_file, then add the following \
                          parts here, in order, one call at a time. Keep each piece under about \
                          250 lines. The content is added exactly as given, so start it with a \
                          newline if the file does not already end with one."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path relative to the workspace, e.g. \"scripts/parse.py\"."},
                    "content": {"type": "string", "description": "The text to add at the end of the file."}
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let rel = str_field(&input, "path")?;
        let content = input
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| AgentError::tool("missing required string argument `content`"))?
            .to_owned();
        let partial = is_partial(&input);
        let content = if partial {
            whole_lines(&content)
                .ok_or_else(|| nothing_kept("append_file", "not one whole line had arrived"))?
                .to_owned()
        } else {
            content
        };
        let target = resolve_for_write(&ctx.workspace, rel)?;
        let workspace = ctx.workspace.clone();
        let _guard = APPEND_LOCK.lock().await;
        tokio::task::spawn_blocking(move || {
            let mut bytes = match std::fs::read(&target) {
                Ok(existing) => existing,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(e) => return Err(AgentError::Io(e)),
            };
            if bytes.len() + content.len() > MAX_WRITE_BYTES {
                return Err(AgentError::tool(format!(
                    "the file would be too large ({} bytes, limit {MAX_WRITE_BYTES}); split the work into more files",
                    bytes.len() + content.len()
                )));
            }
            bytes.extend_from_slice(content.as_bytes());
            write_atomic(&target, &bytes)?;
            let shown = display_rel(&workspace, &target);
            if partial {
                return Ok(format!(
                    "{} The file is now {} bytes.",
                    incomplete_note("Appended only", &format!(" to {shown}"), &content),
                    bytes.len()
                ));
            }
            Ok::<_, AgentError>(format!(
                "Appended {} bytes to {shown} (now {} bytes)",
                content.len(),
                bytes.len()
            ))
        })
        .await
        .map_err(|e| AgentError::tool(format!("append failed: {e}")))?
    }
}

pub(crate) fn write_atomic(target: &Path, bytes: &[u8]) -> Result<(), AgentError> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = temp_path(target);
    // A file that is replaced keeps its permissions (a script stays executable).
    #[cfg(unix)]
    let perms = std::fs::metadata(target).ok().map(|m| m.permissions());
    // `create_new` never reuses or follows anything already at the temp path.
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(bytes)?;
            #[cfg(unix)]
            if let Some(p) = perms {
                f.set_permissions(p)?;
            }
            f.sync_all()
        });
    written
        .and_then(|()| retry_when_locked(|| std::fs::rename(&tmp, target)))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })?;
    Ok(())
}

/// A temp path next to `target`, unique per process and per call.
fn temp_path(target: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut tmp = target.as_os_str().to_owned();
    tmp.push(format!(
        ".emily-tmp.{}.{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    PathBuf::from(tmp)
}

/// Lists a workspace folder (or, with [`FileOps`], a folder under the home folder).
pub struct ListFiles(pub(crate) Option<FileOps>);

#[async_trait]
impl Tool for ListFiles {
    /// File names from outside the workspace are data too (see `read_file`).
    fn untrusted_for(&self, input: &Value) -> bool {
        self.0.is_some() && path_outside_workspace(input)
    }

    /// The user's own files (read from outside the workspace).
    fn source(&self) -> Source {
        Source::UserFiles
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_files".into(),
            description: if self.0.is_some() {
                "List files and folders in the workspace or a folder under ~. Folders end with \
                 a slash."
            } else {
                "List files and folders in the workspace folder or one of its \
                 subfolders. Folders end with a slash."
            }
            .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": if self.0.is_some() {
                        "Workspace-relative or ~/ folder (default: the workspace itself)."
                    } else {
                        "Subfolder relative to the workspace (default: the workspace itself)."
                    }}
                },
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let rel = opt_str_field(&input, "path").unwrap_or(".").to_owned();
        let full = match &self.0 {
            None => resolve_existing(&ctx.workspace, &rel)?,
            Some(ops) => ops.resolve(ctx, &rel, Mode::Existing)?.full,
        };
        tokio::task::spawn_blocking(move || list_dir(&full))
            .await
            .map_err(|e| AgentError::tool(format!("list failed: {e}")))?
    }
}

fn list_dir(dir: &Path) -> Result<String, AgentError> {
    if !dir.is_dir() {
        return Err(path_error("that is a file, not a folder"));
    }
    let mut entries: Vec<(String, bool, u64)> = std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                return None;
            }
            let meta = e.metadata().ok()?;
            Some((name, meta.is_dir(), meta.len()))
        })
        .collect();
    entries.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
    });
    if entries.is_empty() {
        return Ok("(empty folder)".into());
    }
    let total = entries.len();
    let mut out: Vec<String> = entries
        .into_iter()
        .take(LIST_LIMIT)
        .map(|(name, is_dir, size)| {
            if is_dir {
                format!("{name}/")
            } else {
                format!("{name} ({size} bytes)")
            }
        })
        .collect();
    if total > LIST_LIMIT {
        out.push(format!("… and {} more", total - LIST_LIMIT));
    }
    Ok(out.join("\n"))
}

/// Extensions of documents that are safe to open with their default application.
const DOCUMENT_EXTENSIONS: &[&str] = &[
    "txt", "md", "pdf", "png", "jpg", "jpeg", "gif", "heic", "webp", "csv", "rtf", "docx", "xlsx",
    "pptx", "pages", "numbers", "key",
];

/// Extensions of text-like files (source, config, markup, scripts). They are opened as text in the
/// default editor (`open -t`) so that they are shown, never run or rendered by a browser.
const TEXT_EXTENSIONS: &[&str] = &[
    "rs", "py", "js", "mjs", "cjs", "ts", "tsx", "jsx", "json", "jsonl", "toml", "yaml", "yml",
    "html", "htm", "xhtml", "svg", "xml", "css", "scss", "sh", "bash", "zsh", "fish", "rb", "go",
    "java", "kt", "swift", "c", "h", "cc", "cpp", "hpp", "m", "mm", "cs", "php", "pl", "lua", "r",
    "sql", "ini", "cfg", "conf", "env", "log", "tex", "tsv", "lock", "gradle", "mdx", "rst",
];

/// How `open_file` presents a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenMode {
    /// `open <path>`: a document, in its default app.
    Open,
    /// `open -t <path>`: as text in the default editor.
    Text,
    /// `open -R <path>`: reveal in Finder only. Anything that could run code lands here
    /// (`.app`, `.command`, `.terminal`, `.webloc`, `.scpt`, `.pkg`, `.dmg`, unknown types, …).
    Reveal,
}

impl OpenMode {
    // Only the macOS `open` command takes these flags.
    #[cfg_attr(windows, allow(dead_code))]
    fn flag(self) -> Option<&'static str> {
        match self {
            Self::Open => None,
            Self::Text => Some("-t"),
            Self::Reveal => Some("-R"),
        }
    }
}

/// Decide how to present `path`. Allow-list based: only known document and text types are opened.
pub(crate) fn open_mode(path: &Path, is_dir: bool) -> OpenMode {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        // A plain folder opens in Finder; bundles are folders with an extension.
        None if is_dir => OpenMode::Open,
        Some(e) if DOCUMENT_EXTENSIONS.contains(&e) => OpenMode::Open,
        // Folders with a text-like extension are not documents.
        Some(e) if !is_dir && TEXT_EXTENSIONS.contains(&e) => OpenMode::Text,
        _ => OpenMode::Reveal,
    }
}

/// Opens a workspace file with the default application of the user's computer.
pub struct OpenFile;

#[async_trait]
impl Tool for OpenFile {
    fn sensitive(&self) -> bool {
        true
    }

    fn confirm_summary(&self, input: &Value) -> Option<String> {
        Some(format!(
            "open {} with its default app",
            summary_excerpt(opt_str_field(input, "path")?, 60)
        ))
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "open_file".into(),
            description:
                "Open a workspace file or folder with its default app on the user's computer \
                          (e.g. show a document or reveal a folder)."
                    .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path relative to the workspace."}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let rel = str_field(&input, "path")?;
        let full = resolve_existing(&ctx.workspace, rel)?;
        let mode = open_mode(&full, full.is_dir());
        let (mut command, program) = open_command(mode, &full);
        let status =
            tokio::time::timeout(Duration::from_secs(10), command.kill_on_drop(true).status())
                .await
                .map_err(|_| AgentError::tool("opening the file timed out"))?
                .map_err(|e| AgentError::tool(format!("could not run `{program}`: {e}")))?;
        // `explorer.exe` often exits with 1 although it did its job, so on Windows only a
        // failure to start counts.
        if status.success() || WINDOWS {
            let name = display_rel(&ctx.workspace, &full);
            Ok(match mode {
                OpenMode::Open => format!("Opened {name}"),
                OpenMode::Text => format!("Opened {name} as text in the default editor"),
                OpenMode::Reveal => format!(
                    "Showed {name} in {} without opening it (this file type could run code)",
                    platform_paths::file_manager_name()
                ),
            })
        } else {
            Err(AgentError::tool(format!(
                "`{program}` failed with {status}"
            )))
        }
    }
}

/// The command that opens `path` as `mode` says. macOS: `open` (with `-t` / `-R`). Windows: no
/// shell and no `cmd /c start` string; see [`platform_paths::windows_open_command`]. The path
/// has passed the workspace checks. Also returns the program's name for messages.
#[cfg(not(windows))]
fn open_command(mode: OpenMode, path: &Path) -> (tokio::process::Command, &'static str) {
    let mut command = tokio::process::Command::new("open");
    if let Some(flag) = mode.flag() {
        command.arg(flag);
    }
    command.arg(path);
    (command, "open")
}

#[cfg(windows)]
fn open_command(mode: OpenMode, path: &Path) -> (tokio::process::Command, &'static str) {
    use platform_paths::WinArg;
    use std::os::windows::process::CommandExt;
    let (program, arg) = platform_paths::windows_open_command(mode, path);
    let mut command = tokio::process::Command::new(program);
    match arg {
        WinArg::Plain(a) => {
            command.arg(a);
        }
        WinArg::Raw(a) => {
            command.as_std_mut().raw_arg(a);
        }
    }
    (command, program)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, test_ctx};

    fn ctx(ws: &Path) -> ToolContext {
        test_ctx(ws)
    }

    #[test]
    fn rejects_traversal_and_absolute_paths() {
        let tmp = TempDir::new("guard");
        let ws = tmp.path().join("ws");
        for bad in ["../x", "a/../../x", "/etc/passwd", "~/x", "a/..", ".."] {
            assert!(resolve_for_write(&ws, bad).is_err(), "write {bad}");
            assert!(resolve_existing(&ws, bad).is_err(), "read {bad}");
        }
        assert!(resolve_for_write(&ws, "").is_err());
        assert!(resolve_for_write(&ws, ".").is_err());
    }

    #[tokio::test]
    async fn git_data_is_never_written_by_the_workspace_tools() {
        let tmp = TempDir::new("gitdata");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join(".git/hooks")).unwrap();
        std::fs::create_dir_all(ws.join("nested/.git")).unwrap();
        std::fs::write(ws.join(".git/config"), "[core]\n").unwrap();
        let c = ctx(&ws);
        for bad in [
            ".git/config",
            ".git/hooks/pre-commit",
            "./.git/hooks/post-checkout",
            "nested/.git/config",
            "nested/.GIT/config",
            ".Git/x",
            ".git",
        ] {
            assert!(resolve_for_write(&ws, bad).is_err(), "{bad}");
            for tool in [
                WriteFile(None)
                    .call(json!({"path": bad, "content": "x"}), &c)
                    .await,
                AppendFile
                    .call(json!({"path": bad, "content": "x"}), &c)
                    .await,
            ] {
                let err = tool.unwrap_err().to_string();
                assert!(err.contains(".git"), "{bad}: {err}");
            }
        }
        assert_eq!(
            std::fs::read_to_string(ws.join(".git/config")).unwrap(),
            "[core]\n"
        );
        assert!(!ws.join(".git/hooks/pre-commit").exists());
        // Files that merely look alike are ordinary.
        for ok in [
            ".gitignore",
            ".gitattributes",
            "git/config",
            "x.git/a",
            "my.git",
        ] {
            assert!(resolve_for_write(&ws, ok).is_ok(), "{ok}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_into_git_data_is_refused_too() {
        let tmp = TempDir::new("gitlink");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join(".git/hooks")).unwrap();
        std::os::unix::fs::symlink(ws.join(".git/hooks"), ws.join("h")).unwrap();
        assert!(resolve_for_write(&ws, "h/pre-commit").is_err());
        assert!(resolve_for_write(&ws, "h").is_err());
    }

    #[test]
    fn creates_workspace_and_resolves_nested_new_paths() {
        let tmp = TempDir::new("nested");
        let ws = tmp.path().join("ws");
        let p = resolve_for_write(&ws, "./a/b/c.txt").unwrap();
        assert!(ws.exists());
        assert!(p.ends_with("a/b/c.txt"));
        assert!(p.starts_with(canonicalize(&ws).unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escapes() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new("symlink");
        let ws = tmp.path().join("ws");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "s").unwrap();
        symlink(&outside, ws.join("dir_link")).unwrap();
        symlink(outside.join("secret.txt"), ws.join("file_link")).unwrap();
        symlink(outside.join("new.txt"), ws.join("dangling")).unwrap();

        assert!(resolve_existing(&ws, "dir_link/secret.txt").is_err());
        assert!(resolve_existing(&ws, "file_link").is_err());
        assert!(resolve_for_write(&ws, "dir_link/new.txt").is_err());
        assert!(resolve_for_write(&ws, "dir_link/deep/new.txt").is_err());
        assert!(resolve_for_write(&ws, "file_link").is_err());
        assert!(resolve_for_write(&ws, "dangling").is_err());
    }

    #[tokio::test]
    async fn a_cut_off_write_keeps_whole_lines_and_says_it_is_incomplete() {
        let tmp = TempDir::new("cutwrite");
        let ws = tmp.path().join("ws");
        let c = ctx(&ws);
        let out = WriteFile(None)
            .call(
                json!({"path": "src/big.py", "content": "a = 1\nb = 2\nc = [3, 4", "__partial": true}),
                &c,
            )
            .await
            .unwrap();
        // Only the whole lines are on disk; the cut line is not.
        assert_eq!(
            std::fs::read_to_string(ws.join("src/big.py")).unwrap(),
            "a = 1\nb = 2\n"
        );
        assert!(out.starts_with("INCOMPLETE:"), "{out}");
        assert!(out.contains("first 2 lines (12 bytes)"), "{out}");
        assert!(out.contains("NOT finished"), "{out}");
        assert!(out.ends_with("Its last saved line is: b = 2"), "{out}");
        // A whole call is unchanged.
        let ok = WriteFile(None)
            .call(json!({"path": "src/big.py", "content": "a = 1\n"}), &c)
            .await
            .unwrap();
        assert!(
            !ok.contains("INCOMPLETE") && ok.starts_with("Overwrote"),
            "{ok}"
        );
        // Not even one whole line: nothing is written, and it says so.
        let e = WriteFile(None)
            .call(
                json!({"path": "none.py", "content": "import o", "__partial": true}),
                &c,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("nothing was written"), "{e}");
        assert!(!ws.join("none.py").exists());
    }

    #[test]
    fn the_partial_sibling_keeps_the_directory_and_extension() {
        assert_eq!(partial_sibling("big.py"), "big.partial.py");
        assert_eq!(partial_sibling("src/a.b.rs"), "src/a.b.partial.rs");
        assert_eq!(partial_sibling("Makefile"), "Makefile.partial");
        assert_eq!(partial_sibling("d/.env"), "d/.env.partial");
    }

    #[tokio::test]
    async fn a_cut_off_write_over_an_existing_file_leaves_it_alone() {
        let tmp = TempDir::new("cutexisting");
        let ws = tmp.path().join("ws");
        let c = ctx(&ws);
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/big.py"), "good = 1\n").unwrap();
        let out = WriteFile(None)
            .call(
                json!({"path": "src/big.py", "content": "a = 1\nb = 2\nc = [", "__partial": true}),
                &c,
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.join("src/big.py")).unwrap(),
            "good = 1\n"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("src/big.partial.py")).unwrap(),
            "a = 1\nb = 2\n"
        );
        assert!(out.starts_with("INCOMPLETE:"), "{out}");
        assert!(
            out.contains("Saved src/big.partial.py with only the first 2 lines"),
            "{out}"
        );
        assert!(
            out.contains("src/big.py already existed and was left untouched"),
            "{out}"
        );
        assert!(
            out.contains("append the rest to src/big.partial.py"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn a_cut_off_append_adds_whole_lines_only() {
        let tmp = TempDir::new("cutappend");
        let ws = tmp.path().join("ws");
        let c = ctx(&ws);
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("log.txt"), "one\n").unwrap();
        let out = AppendFile
            .call(
                json!({"path": "log.txt", "content": "two\nthree\nfo", "__partial": true}),
                &c,
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.join("log.txt")).unwrap(),
            "one\ntwo\nthree\n"
        );
        assert!(out.starts_with("INCOMPLETE:"), "{out}");
        assert!(
            out.contains("Appended only the first 2 lines (10 bytes) to log.txt"),
            "{out}"
        );
        assert!(out.contains("The file is now 14 bytes."), "{out}");
        assert!(out.contains("Its last saved line is: three"), "{out}");
    }

    #[test]
    fn the_last_saved_line_is_shown_short() {
        let long = format!("{}\n", "x".repeat(200));
        let note = incomplete_note("Wrote f with only", "", &long);
        assert!(note.ends_with(&format!("{}...", "x".repeat(80))), "{note}");
    }

    #[tokio::test]
    async fn write_read_list_roundtrip() {
        let tmp = TempDir::new("roundtrip");
        let ws = tmp.path().join("ws");
        let c = ctx(&ws);
        let out = WriteFile(None)
            .call(
                json!({"path": "docs/hello.md", "content": "héllo\nworld"}),
                &c,
            )
            .await
            .unwrap();
        assert_eq!(out, "Wrote docs/hello.md (12 bytes)");
        let out = WriteFile(None)
            .call(json!({"path": "docs/hello.md", "content": "v2"}), &c)
            .await
            .unwrap();
        assert!(out.starts_with("Overwrote docs/hello.md"));
        assert_eq!(
            ReadFile(None)
                .call(json!({"path": "docs/hello.md"}), &c)
                .await
                .unwrap(),
            "1\tv2\n[lines 1-1 of 1]"
        );
        let listing = ListFiles(None).call(json!({}), &c).await.unwrap();
        assert_eq!(listing, "docs/");
        let listing = ListFiles(None)
            .call(json!({"path": "docs"}), &c)
            .await
            .unwrap();
        assert_eq!(listing, "hello.md (2 bytes)");
        assert!(!ws.join("docs/hello.md.emily-tmp").exists());
    }

    #[tokio::test]
    async fn tools_reject_escapes_and_large_reads() {
        let tmp = TempDir::new("reject");
        let ws = tmp.path().join("ws");
        let c = ctx(&ws);
        assert!(
            ReadFile(None)
                .call(json!({"path": "/etc/hosts"}), &c)
                .await
                .is_err()
        );
        assert!(
            ReadFile(None)
                .call(json!({"path": "../x"}), &c)
                .await
                .is_err()
        );
        assert!(
            WriteFile(None)
                .call(json!({"path": "../x", "content": "a"}), &c)
                .await
                .is_err()
        );
        assert!(
            ListFiles(None)
                .call(json!({"path": ".."}), &c)
                .await
                .is_err()
        );
        assert!(OpenFile.call(json!({"path": "/"}), &c).await.is_err());
        assert!(
            ReadFile(None)
                .call(json!({"path": "missing.txt"}), &c)
                .await
                .is_err()
        );

        let big = ws.join("big.bin");
        std::fs::write(&big, vec![b'a'; (MAX_READ_BYTES + 1) as usize]).unwrap();
        let err = ReadFile(None)
            .call(json!({"path": "big.bin"}), &c)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("too large"));
    }

    #[test]
    fn numbered_lines_continue_where_they_stopped() {
        let text: String = (1..=1000).map(|i| format!("line {i}\n")).collect();
        let first = numbered(&text, 1, None);
        assert!(first.starts_with("   1\tline 1\n   2\tline 2\n"), "{first}");
        assert!(first.chars().count() <= READ_WINDOW_CHARS + 200);
        // Following the hint reads the next line, until the last part, which has no hint.
        let mut next = 1;
        let mut parts = 0;
        loop {
            let part = numbered(&text, next, None);
            assert!(
                part.starts_with(&format!("{next:>4}\tline {next}\n")),
                "{part}"
            );
            let footer = part.lines().last().unwrap();
            let last: usize = footer
                .trim_start_matches("[lines ")
                .split('-')
                .nth(1)
                .and_then(|r| r.split(' ').next())
                .and_then(|n| n.parse().ok())
                .unwrap();
            parts += 1;
            if footer.contains("start_line=") {
                assert!(
                    footer.contains(&format!("start_line={}", last + 1)),
                    "{footer}"
                );
                next = last + 1;
            } else {
                assert!(footer.ends_with("of 1000]"), "{footer}");
                assert_eq!(last, 1000);
                break;
            }
        }
        assert!(parts > 1);
        // A window by lines.
        assert_eq!(
            numbered(&text, 10, Some(3)),
            "  10\tline 10\n  11\tline 11\n  12\tline 12\n[lines 10-12 of 1000; call read_file again with start_line=13 for the next part]"
        );
        assert!(numbered(&text, 1001, None).contains("the file has 1000 lines"));
        assert_eq!(numbered("", 1, None), "(empty file)");
        // No final line break, a single line, only a line break.
        assert_eq!(numbered("a\nb", 1, None), "1\ta\n2\tb\n[lines 1-2 of 2]");
        assert_eq!(numbered("\n", 1, None), "1\t\n[lines 1-1 of 1]");
    }

    #[test]
    fn numbered_hides_crlf_and_cuts_huge_lines() {
        let out = numbered("a\r\nb\r\n", 1, None);
        assert_eq!(
            out,
            "1\ta\n2\tb\n[lines 1-2 of 2] (the file uses Windows line endings, CRLF; they are not shown)"
        );
        let long = format!("{}\nshort\n", "x".repeat(2000));
        let out = numbered(&long, 1, None);
        assert!(out.contains("line cut after 500 characters"), "{out}");
        assert!(out.len() < 800);
    }

    #[tokio::test]
    async fn read_file_takes_start_line_line_count_and_the_old_offset() {
        let tmp = TempDir::new("readlines");
        let ws = tmp.path().join("ws");
        let c = ctx(&ws);
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("f.txt"), "alpha\nbeta\ngamma\ndelta\n").unwrap();
        let read = ReadFile(None);
        let out = read
            .call(
                json!({"path": "f.txt", "start_line": 2, "line_count": 2}),
                &c,
            )
            .await
            .unwrap();
        assert_eq!(
            out,
            "2\tbeta\n3\tgamma\n[lines 2-3 of 4; call read_file again with start_line=4 for the next part]"
        );
        // Old callers: characters, without numbers.
        let out = read
            .call(json!({"path": "f.txt", "offset": 6}), &c)
            .await
            .unwrap();
        assert_eq!(out, "beta\ngamma\ndelta\n");
        assert!(
            read.call(json!({"path": "f.txt", "start_line": 99}), &c)
                .await
                .unwrap()
                .contains("past the end")
        );
    }

    #[cfg(unix)]
    #[test]
    fn replacing_a_file_keeps_its_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new("perms");
        let f = tmp.path().join("run.sh");
        std::fs::write(&f, "a").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o750)).unwrap();
        write_atomic(&f, b"b").unwrap();
        assert_eq!(
            std::fs::metadata(&f).unwrap().permissions().mode() & 0o777,
            0o750
        );
        assert_eq!(std::fs::read(&f).unwrap(), b"b");
    }

    #[test]
    fn read_windows_continue_with_offset() {
        let text = "x".repeat(READ_WINDOW_CHARS + 100);
        let first = window(&text, 0);
        assert!(first.contains(&format!("offset={READ_WINDOW_CHARS}")));
        let rest = window(&text, READ_WINDOW_CHARS);
        assert_eq!(rest, "x".repeat(100));
        assert_eq!(window("", 0), "(empty file)");
        assert!(window("abc", 10).contains("past the end"));
    }

    #[test]
    fn open_modes_follow_the_allow_lists() {
        let m = |name: &str| open_mode(Path::new(name), false);
        for doc in [
            "a.txt", "a.MD", "a.pdf", "a.png", "a.jpeg", "a.heic", "a.docx", "a.key",
        ] {
            assert_eq!(m(doc), OpenMode::Open, "{doc}");
        }
        for text in [
            "a.py", "a.json", "a.toml", "a.html", "a.sh", "a.RS", "a.svg",
        ] {
            assert_eq!(m(text), OpenMode::Text, "{text}");
        }
        for risky in [
            "a.app",
            "a.command",
            "a.terminal",
            "a.tool",
            "a.workflow",
            "a.webloc",
            "a.inetloc",
            "a.fileloc",
            "a.scpt",
            "a.pkg",
            "a.dmg",
            "a.txt.command",
            "noext",
            "a.unknownext",
            ".hidden",
        ] {
            assert_eq!(m(risky), OpenMode::Reveal, "{risky}");
        }
        assert_eq!(open_mode(Path::new("notes"), true), OpenMode::Open);
        assert_eq!(open_mode(Path::new("Tool.app"), true), OpenMode::Reveal);
        assert_eq!(open_mode(Path::new("x.py"), true), OpenMode::Reveal);
        assert_eq!(open_mode(Path::new("Doc.pages"), true), OpenMode::Open);
        assert_eq!(OpenMode::Open.flag(), None);
        assert_eq!(OpenMode::Text.flag(), Some("-t"));
        assert_eq!(OpenMode::Reveal.flag(), Some("-R"));
    }

    #[cfg(unix)]
    #[test]
    fn temp_paths_are_unique_and_never_reused() {
        let target = Path::new("/ws/a.txt");
        let (a, b) = (temp_path(target), temp_path(target));
        assert_ne!(a, b);
        assert!(a.to_string_lossy().starts_with("/ws/a.txt.emily-tmp."));

        let tmp = TempDir::new("atomic");
        let t = tmp.path().join("f.txt");
        write_atomic(&t, b"one").unwrap();
        write_atomic(&t, b"two").unwrap();
        assert_eq!(std::fs::read(&t).unwrap(), b"two");
        let leftovers = std::fs::read_dir(tmp.path()).unwrap().count();
        assert_eq!(leftovers, 1, "no temp files left behind");
    }

    #[tokio::test]
    async fn concurrent_writes_to_one_file_do_not_collide() {
        let tmp = TempDir::new("concurrent");
        let ws = tmp.path().join("ws");
        let c = ctx(&ws);
        let writes = (0..16).map(|i| {
            let c = c.clone();
            async move {
                WriteFile(None)
                    .call(json!({"path": "same.txt", "content": format!("v{i}")}), &c)
                    .await
            }
        });
        for r in futures::future::join_all(writes).await {
            r.unwrap();
        }
        let names: Vec<_> = std::fs::read_dir(&ws)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["same.txt"]);
    }

    #[tokio::test]
    async fn append_creates_then_extends_a_file() {
        let tmp = TempDir::new("append");
        let ws = tmp.path().join("ws");
        let c = ctx(&ws);
        let out = AppendFile
            .call(json!({"path": "pkg/a.py", "content": "one\n"}), &c)
            .await
            .unwrap();
        assert_eq!(out, "Appended 4 bytes to pkg/a.py (now 4 bytes)");
        WriteFile(None)
            .call(json!({"path": "b.py", "content": "head\n"}), &c)
            .await
            .unwrap();
        AppendFile
            .call(json!({"path": "b.py", "content": "tail\n"}), &c)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.join("b.py")).unwrap(),
            "head\ntail\n"
        );
        // Nothing but the file and the folder is left behind (no temp files).
        assert_eq!(std::fs::read_dir(&ws).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn append_is_sandboxed_like_write() {
        let tmp = TempDir::new("append-guard");
        let ws = tmp.path().join("ws");
        let c = ctx(&ws);
        for bad in ["../x", "a/../../x", "/etc/passwd", "~/x", "", "."] {
            assert!(
                AppendFile
                    .call(json!({"path": bad, "content": "a"}), &c)
                    .await
                    .is_err(),
                "{bad}"
            );
        }
        assert!(!tmp.path().join("x").exists());
        assert!(
            AppendFile.call(json!({"path": "a.txt"}), &c).await.is_err(),
            "content is required"
        );
        let huge = "x".repeat(MAX_WRITE_BYTES + 1);
        let err = AppendFile
            .call(json!({"path": "big.txt", "content": huge}), &c)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("too large"));
        assert!(!ws.join("big.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn append_does_not_follow_symlinks_out_of_the_workspace() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new("append-symlink");
        let ws = tmp.path().join("ws");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "s").unwrap();
        symlink(&outside, ws.join("dir_link")).unwrap();
        symlink(outside.join("secret.txt"), ws.join("file_link")).unwrap();
        let c = ctx(&ws);
        for path in ["dir_link/new.txt", "file_link"] {
            assert!(
                AppendFile
                    .call(json!({"path": path, "content": "x"}), &c)
                    .await
                    .is_err(),
                "{path}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(outside.join("secret.txt")).unwrap(),
            "s"
        );
        assert!(!outside.join("new.txt").exists());
    }

    #[tokio::test]
    async fn concurrent_appends_keep_every_piece() {
        let tmp = TempDir::new("append-concurrent");
        let ws = tmp.path().join("ws");
        let c = ctx(&ws);
        let calls = (0..12).map(|i| {
            let c = c.clone();
            async move {
                AppendFile
                    .call(json!({"path": "log.txt", "content": format!("{i};")}), &c)
                    .await
            }
        });
        for r in futures::future::join_all(calls).await {
            r.unwrap();
        }
        let text = std::fs::read_to_string(ws.join("log.txt")).unwrap();
        assert_eq!(text.matches(';').count(), 12, "{text}");
    }

    #[test]
    fn open_and_write_are_sensitive() {
        assert!(WriteFile(None).sensitive() && OpenFile.sensitive() && AppendFile.sensitive());
        assert!(!ReadFile(None).sensitive() && !ListFiles(None).sensitive());
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use crate::testutil::TempDir;

    #[test]
    fn workspace_paths_refuse_windows_tricks() {
        let tmp = TempDir::new("files-win");
        let ws = tmp.path().join("ws");
        for bad in [
            "a.txt:stream",
            "CON",
            "sub\\nul.txt",
            "x.",
            "dir \\a.txt",
            "\\\\server\\share\\x",
            "C:foo",
            "C:\\Windows\\win.ini",
            "\\Windows\\win.ini",
            "..\\x",
        ] {
            assert!(resolve_for_write(&ws, bad).is_err(), "write {bad}");
            assert!(resolve_existing(&ws, bad).is_err(), "read {bad}");
        }
        let ok = resolve_for_write(&ws, "sub\\a.txt").unwrap();
        assert!(ok.ends_with("sub\\a.txt"));
    }
}
