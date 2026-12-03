//! Windows: `uninstall_app` runs a program's own uninstaller, then moves its leftover folders
//! to the Recycle Bin.
//!
//! Programs are listed from the registry's `Uninstall` keys (for this user in `HKCU`, for
//! everyone in `HKLM`, 64-bit and 32-bit), read with `windows-registry`. Entries that Windows
//! hides (`SystemComponent`), updates (`ParentKeyName`, `ReleaseType`), entries that cannot be
//! removed (`NoRemove`) and entries without an uninstall command are left out. A program is
//! found by its exact name only.
//!
//! Refused: Windows parts, runtimes other programs need, drivers, Emily herself, a program that
//! runs (a process whose program file is in its folder), and every program installed for
//! everyone: removing one needs administrator rights, which Emily never asks for (no UAC); for
//! those, and for Store apps, she offers to open Settings, Apps (`action settings`).
//!
//! How, after the user's yes: Windows Installer programs with `msiexec /x {GUID} /qb`; others
//! with their own `QuietUninstallString` (else `UninstallString`), split into the program and
//! its argument text by code (no shell), and only when the program is an existing `.exe` that
//! is not a command interpreter. The uninstaller is never stopped half-way. Emily says the
//! program is gone only when its `Uninstall` entry is gone afterwards; only then are the
//! leftovers moved: folders named exactly like the program (`<name>` or `<publisher>\<name>`)
//! in `%APPDATA%`, `%LOCALAPPDATA%`, `%LOCALAPPDATA%\Programs` and the Start menu, as one undo
//! group. Leftovers in `ProgramData` and the registry are named, never removed.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::runner::NEEDS_ADMIN;
use super::walk::{Limit, measure_many};
use super::{Care, RunningApp, count_of, require_confirmation};
use crate::confirm::PendingAction;
use crate::error::AgentError;
use crate::tools::platform_paths::{canonicalize, is_link_like};
use crate::tools::size::human_size;
use crate::tools::trust::Source;
use crate::tools::{Tool, ToolContext, or_cancelled, str_field, summary_excerpt};

/// Emily's own entry: her installer's `AppId` (`installer/windows/emily.iss`) plus `_is1`.
pub(crate) const EMILY_KEY: &str = "{6F0B5E0A-3C0D-4F0B-9B7B-4E6D7A1C2E51}_is1";
/// Time limit of looking for leftovers.
const LIMIT: Duration = Duration::from_secs(20);
/// How long Emily waits for an uninstaller to end.
const UNINSTALLER_WAIT: Duration = Duration::from_secs(3 * 60);
/// How long Emily waits, after the uninstaller ended, for its entry to go (some uninstallers
/// hand the work to a copy of themselves and end at once).
const GONE_WAIT: Duration = Duration::from_secs(60);
/// Programs named by `list`.
const LIST_ROWS: usize = 25;
/// Similar programs named when the name matched none.
const SIMILAR: usize = 8;
/// Leftovers named in a scan.
const NAMED: usize = 12;
/// Settings, Apps.
const APPS_PAGE: &str = "ms-settings:appsfeatures";
/// Exit codes that mean administrator rights are needed: `ERROR_ELEVATION_REQUIRED`, Windows
/// Installer's "forbidden by policy" and "you must be an administrator".
const ADMIN_CODES: [i32; 3] = [740, 1625, 1730];
/// Programs that run other code (a script, a library, a link): never started as an
/// uninstaller.
const INTERPRETERS: [&str; 11] = [
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "wscript.exe",
    "cscript.exe",
    "mshta.exe",
    "rundll32.exe",
    "regsvr32.exe",
    "msiexec.exe",
    "explorer.exe",
    "conhost.exe",
];
/// Folder names that many programs share: never a leftover, whatever a program is called.
const SHARED_NAMES: [&str; 16] = [
    "microsoft",
    "windows",
    "packages",
    "programs",
    "temp",
    "google",
    "mozilla",
    "apple",
    "intel",
    "nvidia",
    "amd",
    "adobe",
    "npm",
    "emily",
    "crashdumps",
    "start menu",
];

/// Which part of the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hive {
    /// `HKCU`: programs installed for this user.
    CurrentUser,
    /// `HKLM`: programs installed for everyone.
    LocalMachine,
}

/// A key that lists installed programs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RegRoot {
    pub hive: Hive,
    /// The key below the hive.
    pub path: String,
    /// The programs listed there are installed for everyone on this PC (`HKLM`).
    pub everyone: bool,
}

impl RegRoot {
    /// The real lists: this user's, then everyone's (64-bit and 32-bit programs).
    pub(crate) fn system() -> Vec<Self> {
        let list = |hive, path: &str| Self {
            hive,
            path: path.to_owned(),
            everyone: hive == Hive::LocalMachine,
        };
        vec![
            list(
                Hive::CurrentUser,
                r"Software\Microsoft\Windows\CurrentVersion\Uninstall",
            ),
            list(
                Hive::LocalMachine,
                r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
            ),
            list(
                Hive::LocalMachine,
                r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
            ),
        ]
    }

    /// A test's own list under `HKCU`.
    #[cfg(test)]
    pub(crate) fn test(path: &str) -> Self {
        Self {
            hive: Hive::CurrentUser,
            path: path.to_owned(),
            everyone: false,
        }
    }
}

fn hive_key(hive: Hive) -> &'static windows_registry::Key {
    match hive {
        Hive::CurrentUser => windows_registry::CURRENT_USER,
        Hive::LocalMachine => windows_registry::LOCAL_MACHINE,
    }
}

/// One installed program, as its `Uninstall` entry describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub hive: Hive,
    /// Installed for everyone on this PC (listed in `HKLM`).
    pub everyone: bool,
    /// The entry's key below the hive.
    pub key: String,
    /// The last part of the key (a product code `{...}` for Windows Installer programs).
    pub key_name: String,
    /// `DisplayName`.
    pub name: String,
    pub publisher: String,
    /// `InstallLocation`, when given.
    pub location: Option<PathBuf>,
    pub uninstall: Option<String>,
    pub quiet: Option<String>,
    /// `WindowsInstaller = 1`.
    pub msi: bool,
    /// `EstimatedSize`, in kilobytes, as the program reports it.
    pub size_kb: Option<u64>,
}

/// `%NAME%` replaced by the variable's value (as Windows does for `REG_EXPAND_SZ`); unknown
/// names stay as they are.
fn expand_vars(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) if end > 0 => {
                let name = &after[..end];
                match std::env::var(name) {
                    Ok(value) => out.push_str(&value),
                    Err(_) => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// An entry from its values, or `None` when it is not a program the user can remove.
pub(crate) fn entry_from(
    root: &RegRoot,
    key: &str,
    text: &dyn Fn(&str) -> Option<String>,
    number: &dyn Fn(&str) -> Option<u32>,
) -> Option<Entry> {
    let name = text("DisplayName")?;
    if number("SystemComponent") == Some(1)
        || number("NoRemove") == Some(1)
        || text("ParentKeyName").is_some()
        || text("ReleaseType").is_some_and(|t| {
            let t = t.to_ascii_lowercase();
            t.contains("update") || t.contains("hotfix")
        })
    {
        return None;
    }
    let msi = number("WindowsInstaller") == Some(1);
    let uninstall = text("UninstallString");
    let quiet = text("QuietUninstallString");
    if uninstall.is_none() && quiet.is_none() && !msi {
        return None;
    }
    let key_name = key.rsplit('\\').next().unwrap_or(key).to_owned();
    Some(Entry {
        hive: root.hive,
        everyone: root.everyone,
        key: key.to_owned(),
        key_name,
        name,
        publisher: text("Publisher").unwrap_or_default(),
        location: text("InstallLocation")
            .map(|l| PathBuf::from(l.trim_matches('"')))
            .filter(|p| p.is_absolute()),
        uninstall,
        quiet,
        msi,
        size_kb: number("EstimatedSize").map(u64::from),
    })
}

/// Every removable program in the lists `roots`.
pub(crate) fn list_entries(roots: &[RegRoot]) -> Vec<Entry> {
    let mut out = Vec::new();
    for root in roots {
        let Ok(base) = hive_key(root.hive).open(&root.path) else {
            continue;
        };
        let Ok(names) = base.keys() else {
            continue;
        };
        for name in names {
            let Ok(key) = base.open(&name) else {
                continue;
            };
            let text = |v: &str| {
                key.get_string(v)
                    .ok()
                    .map(|s| expand_vars(s.trim()))
                    .filter(|s| !s.is_empty())
            };
            let number = |v: &str| key.get_u32(v).ok();
            if let Some(entry) = entry_from(root, &format!("{}\\{name}", root.path), &text, &number)
            {
                out.push(entry);
            }
        }
    }
    out
}

/// Whether the entry's key is still there.
fn still_listed(entry: &Entry) -> bool {
    hive_key(entry.hive).open(&entry.key).is_ok()
}

/// Why a program is never removed here, when it is one of those: a part of Windows, a runtime
/// other programs need, a driver, or Emily.
pub(crate) fn never_removed(entry: &Entry) -> Option<String> {
    let name = entry.name.to_ascii_lowercase();
    let publisher = entry.publisher.to_ascii_lowercase();
    if entry.key_name.eq_ignore_ascii_case(EMILY_KEY) || name == "emily" {
        return Some("That is me. I cannot uninstall myself.".into());
    }
    let words: Vec<&str> = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if words.iter().any(|w| *w == "driver" || *w == "drivers") {
        return Some(format!(
            "{} is a driver; I never remove drivers",
            entry.name
        ));
    }
    const WINDOWS_PARTS: [&str; 10] = [
        "windows",
        "microsoft visual c++",
        "microsoft .net",
        "microsoft asp.net",
        "microsoft windows desktop runtime",
        "microsoft edge",
        "microsoft update health",
        "update for",
        "security update",
        "hotfix",
    ];
    if publisher.starts_with("microsoft") && WINDOWS_PARTS.iter().any(|p| name.starts_with(p)) {
        return Some(format!(
            "{} is part of Windows, or other programs need it, so I never remove it",
            entry.name
        ));
    }
    None
}

/// How the program would be removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum How {
    /// `msiexec /x {GUID} /qb`.
    Msi { product: String },
    /// The program's own uninstaller with its argument text.
    Exe { program: PathBuf, args: String },
}

/// Whether `text` is a product code: `{` 8-4-4-4-12 hex digits `}`.
fn is_product_code(text: &str) -> bool {
    let Some(inner) = text.strip_prefix('{').and_then(|t| t.strip_suffix('}')) else {
        return false;
    };
    let parts: Vec<&str> = inner.split('-').collect();
    parts.len() == 5
        && parts
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(p, n)| p.len() == n && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// The product code in an `msiexec` command line (`MsiExec.exe /X{GUID}` or `/I{GUID}`).
fn product_in(command: &str) -> Option<String> {
    let at = command.find('{')?;
    let end = command[at..].find('}')? + at + 1;
    let code = &command[at..end];
    is_product_code(code).then(|| code.to_owned())
}

/// Split an uninstall command into the program and its argument text, as Windows does: a
/// quoted program, or the shortest leading part that ends in `.exe` and exists. `None` when no
/// program can be told.
pub(crate) fn split_command(
    command: &str,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<(PathBuf, String)> {
    let command = command.trim();
    if let Some(rest) = command.strip_prefix('"') {
        let end = rest.find('"')?;
        return Some((
            PathBuf::from(&rest[..end]),
            rest[end + 1..].trim().to_owned(),
        ));
    }
    let lower = command.to_ascii_lowercase();
    let mut first = None;
    let mut from = 0;
    while let Some(at) = lower[from..].find(".exe") {
        let end = from + at + 4;
        let at_boundary = end == command.len() || command[end..].starts_with(' ');
        if at_boundary {
            let program = PathBuf::from(&command[..end]);
            if exists(&program) {
                return Some((program, command[end..].trim().to_owned()));
            }
            first.get_or_insert(end);
        }
        from = end;
    }
    let end = first?;
    Some((
        PathBuf::from(&command[..end]),
        command[end..].trim().to_owned(),
    ))
}

/// How `entry` would be removed, or why it cannot be removed from here.
pub(crate) fn how_to_remove(entry: &Entry, exists: &dyn Fn(&Path) -> bool) -> Result<How, String> {
    let settings = "Settings, Apps can remove it, and I can open that for the user";
    if entry.msi && is_product_code(&entry.key_name) {
        return Ok(How::Msi {
            product: entry.key_name.clone(),
        });
    }
    let command = entry
        .quiet
        .as_deref()
        .or(entry.uninstall.as_deref())
        .ok_or_else(|| format!("{} gives no uninstall command. {settings}", entry.name))?;
    if command.contains(['\n', '\r', '\0']) {
        return Err(format!(
            "{}'s uninstall command looks wrong, so I will not run it. {settings}",
            entry.name
        ));
    }
    let (program, args) = split_command(command, exists).ok_or_else(|| {
        format!(
            "I cannot tell which program {}'s uninstall command runs. {settings}",
            entry.name
        )
    })?;
    let file = program
        .file_name()
        .map(|f| f.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if file == "msiexec.exe"
        && let Some(product) = product_in(&args)
    {
        return Ok(How::Msi { product });
    }
    if !program.is_absolute()
        || !file.ends_with(".exe")
        || INTERPRETERS.contains(&file.as_str())
        || !exists(&program)
    {
        return Err(format!(
            "{}'s uninstall command does not start a program of its own that I can run safely. {settings}",
            entry.name
        ));
    }
    Ok(How::Exe { program, args })
}

/// Whether a path is an ordinary file (not a link) that exists.
fn plain_file(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.is_file() && !is_link_like(&m))
}

/// The folders a running copy of the program would be started from.
fn program_dirs(entry: &Entry, how: Option<&How>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = entry.location.iter().cloned().collect();
    if let Some(How::Exe { program, .. }) = how
        && let Some(dir) = program.parent()
    {
        dirs.push(dir.to_path_buf());
    }
    dirs.retain(|d| d.components().count() > 2);
    dirs
}

/// The names of the `.exe` files in `dir` and one level below (for processes Windows does not
/// give a path for).
fn exe_names(dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), 0)];
    while let Some((d, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten().take(2000) {
            let Ok(meta) = e.path().symlink_metadata() else {
                continue;
            };
            let name = e.file_name().to_string_lossy().to_ascii_lowercase();
            if meta.is_dir() && !is_link_like(&meta) && depth < 1 {
                stack.push((e.path(), depth + 1));
            } else if meta.is_file() && name.ends_with(".exe") {
                names.push(name);
            }
        }
    }
    names
}

/// The running process that belongs to the program, if one runs: a process whose program file
/// is in the program's folders (or, when Windows does not say where it is from, one named like
/// a program file there), or one named exactly like the program.
fn running_process(entry: &Entry, how: Option<&How>, running: &[RunningApp]) -> Option<String> {
    let dirs = program_dirs(entry, how);
    let exes: Vec<String> = dirs.iter().flat_map(|d| exe_names(d)).collect();
    let named = format!("{}.exe", entry.name.to_ascii_lowercase());
    running
        .iter()
        .find(|r| {
            let lower = r.name.to_ascii_lowercase();
            let in_dirs = !r.id.is_empty()
                && dirs
                    .iter()
                    .any(|d| crate::tools::platform_paths::path_starts_with(Path::new(&r.id), d));
            in_dirs || (r.id.is_empty() && exes.contains(&lower)) || lower == named
        })
        .map(|r| r.name.clone())
}

/// A leftover folder of the program's.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Leftover {
    path: PathBuf,
    /// `AppData/Roaming/Slack`.
    shown: String,
    bytes: u64,
}

/// What else of the program stays behind: folders to remove, places only to name.
#[derive(Debug, Clone, Default)]
struct Leftovers {
    folders: Vec<Leftover>,
    /// In `ProgramData` and the registry: named, never removed.
    named: Vec<String>,
}

/// The names a leftover folder may have: `<name>` and `<publisher>\<name>`. A name that many
/// programs share, or that could leave the folder, gives none.
fn leftover_names(entry: &Entry) -> Vec<PathBuf> {
    let ok = |n: &str| {
        let n = n.trim();
        n.chars().count() >= 3
            && n.chars().count() <= 100
            && !n.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|'])
            && !n.starts_with('.')
            && !n.ends_with(['.', ' '])
            && !SHARED_NAMES.contains(&n.to_ascii_lowercase().as_str())
    };
    let mut out = Vec::new();
    if !ok(&entry.name) {
        return out;
    }
    out.push(PathBuf::from(entry.name.trim()));
    if ok(&entry.publisher) && !entry.publisher.eq_ignore_ascii_case(&entry.name) {
        out.push(Path::new(entry.publisher.trim()).join(entry.name.trim()));
    }
    out
}

/// The exact-name leftover folders of `entry` below the user's folders, measured.
fn find_leftovers(care: &Care, entry: &Entry, limit: &Limit) -> Leftovers {
    let home = &care.home;
    let start_menu = care
        .win
        .roaming
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs");
    let bases = [
        care.win.roaming.clone(),
        care.win.local.clone(),
        care.win.local.join("Programs"),
        start_menu,
    ];
    let names = leftover_names(entry);
    let mut found = Leftovers::default();
    for base in bases {
        let Ok(base) = canonicalize(&base) else {
            continue;
        };
        if !base.starts_with(home) {
            continue;
        }
        for rel in &names {
            let wanted = base.join(rel);
            let Ok(meta) = wanted.symlink_metadata() else {
                continue;
            };
            // Exactly that folder (letter case aside, as Windows names go): no link on the way,
            // nothing that leads elsewhere.
            let Ok(path) = canonicalize(&wanted) else {
                continue;
            };
            let same = |a: &Path, b: &Path| {
                crate::tools::platform_paths::path_starts_with(a, b)
                    && crate::tools::platform_paths::path_starts_with(b, a)
            };
            if !meta.is_dir()
                || is_link_like(&meta)
                || !same(&path, &wanted)
                || !path.starts_with(&base)
                || found.folders.iter().any(|f| f.path == path)
            {
                continue;
            }
            let shown = path.strip_prefix(home).map_or_else(
                |_| path.to_string_lossy().into_owned(),
                crate::tools::platform_paths::display,
            );
            found.folders.push(Leftover {
                path,
                shown,
                bytes: 0,
            });
        }
    }
    let paths: Vec<PathBuf> = found.folders.iter().map(|f| f.path.clone()).collect();
    for (f, m) in found
        .folders
        .iter_mut()
        .zip(measure_many(&paths, None, limit))
    {
        f.bytes = m.bytes;
    }
    for rel in &names {
        let data = care.win.program_data.join(rel);
        if data.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            found.named.push(format!(
                "ProgramData/{}",
                crate::tools::platform_paths::display(rel)
            ));
        }
        let key = format!("{}\\{}", care.win.software, rel.to_string_lossy());
        if windows_registry::CURRENT_USER.open(&key).is_ok() {
            found
                .named
                .push(format!("its settings in the registry (HKCU\\{key})"));
        }
    }
    found
}

fn folder_words(n: usize) -> String {
    count_of(n, "leftover folder", "leftover folders")
}

/// `uninstall_app`.
pub struct UninstallApp {
    care: Arc<Care>,
    /// How long to wait for the entry to go after the uninstaller ended.
    gone_wait: Duration,
    /// Where installed programs are listed.
    roots: Vec<RegRoot>,
}

impl UninstallApp {
    /// The tool, over the shared environment.
    pub fn new(care: Arc<Care>) -> Self {
        Self {
            roots: care.win.uninstall_roots.clone(),
            care,
            gone_wait: GONE_WAIT,
        }
    }

    async fn entries(&self) -> Result<Vec<Entry>, AgentError> {
        let roots = self.roots.clone();
        tokio::task::spawn_blocking(move || list_entries(&roots))
            .await
            .map_err(|e| AgentError::tool(format!("the list of programs failed: {e}")))
    }

    /// The one program called exactly `wanted`.
    async fn find(&self, wanted: &str) -> Result<Entry, AgentError> {
        let wanted = wanted.trim();
        if wanted.is_empty() {
            return Err(AgentError::tool("give the name of the program, like Slack"));
        }
        let all = self.entries().await?;
        let mut exact: Vec<Entry> = all
            .iter()
            .filter(|e| e.name.trim().eq_ignore_ascii_case(wanted))
            .cloned()
            .collect();
        match exact.len() {
            0 => {
                let lower = wanted.to_lowercase();
                let mut similar: Vec<String> = all
                    .iter()
                    .filter(|e| e.name.to_lowercase().contains(&lower))
                    .map(|e| summary_excerpt(&e.name, 40))
                    .collect();
                similar.sort();
                similar.dedup();
                let store = "If it is a Microsoft Store app, Settings, Apps removes it: action settings opens it once the user agrees.";
                Err(AgentError::tool(if similar.is_empty() {
                    format!(
                        "I found no program called {} among the installed programs. {store}",
                        summary_excerpt(wanted, 40)
                    )
                } else {
                    similar.truncate(SIMILAR);
                    format!(
                        "I found no program called exactly {}. Similar: {}. Ask the user which one.",
                        summary_excerpt(wanted, 40),
                        similar.join(", ")
                    )
                }))
            }
            1 => Ok(exact.remove(0)),
            _ => Err(AgentError::tool(format!(
                "more than one program is called {} ({}). Ask the user to remove it in Settings, Apps; action settings opens it.",
                summary_excerpt(wanted, 40),
                exact
                    .iter()
                    .map(|e| if e.everyone {
                        "one for everyone"
                    } else {
                        "one for this user"
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    async fn leftovers(
        &self,
        entry: &Entry,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Leftovers {
        let (care, entry) = (Arc::clone(&self.care), entry.clone());
        let limit = Limit {
            deadline: Instant::now() + LIMIT,
            cancel: cancel.clone(),
        };
        tokio::task::spawn_blocking(move || find_leftovers(&care, &entry, &limit))
            .await
            .unwrap_or_default()
    }

    /// The running program's process name, `Ok(None)` when it does not run, an error when that
    /// cannot be found out.
    async fn running(
        &self,
        entry: &Entry,
        how: Option<&How>,
    ) -> Result<Option<String>, AgentError> {
        let running = self.care.running_apps().await?;
        let (entry, how) = (entry.clone(), how.cloned());
        tokio::task::spawn_blocking(move || running_process(&entry, how.as_ref(), &running))
            .await
            .map_err(|e| AgentError::tool(format!("the check failed: {e}")))
    }

    async fn open_apps_settings(&self) -> Result<String, AgentError> {
        if self.care.open_settings(APPS_PAGE).await {
            Ok("I opened Settings, Apps; the user can remove the program there.".into())
        } else {
            Err(AgentError::tool("I could not open Settings"))
        }
    }

    async fn list(&self) -> Result<String, AgentError> {
        let mut all = self.entries().await?;
        if all.is_empty() {
            return Ok("I found no programs that can be uninstalled.".into());
        }
        all.sort_by(|a, b| {
            b.size_kb
                .cmp(&a.size_kb)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        let mut out = format!(
            "{} installed; the biggest, with the size each program reports:",
            count_of(all.len(), "program", "programs")
        );
        for e in all.iter().take(LIST_ROWS) {
            let size = e
                .size_kb
                .map_or_else(|| "size not given".to_owned(), |kb| human_size(kb * 1024));
            let mut notes = Vec::new();
            if e.everyone {
                notes.push("for everyone");
            }
            if never_removed(e).is_some() {
                notes.push("part of Windows");
            }
            let notes = if notes.is_empty() {
                String::new()
            } else {
                format!(" ({})", notes.join(", "))
            };
            out.push_str(&format!(
                "\n- {}{notes}: {size}",
                summary_excerpt(&e.name, 50)
            ));
        }
        Ok(out)
    }
}

#[async_trait]
impl Tool for UninstallApp {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "uninstall_app".into(),
            description: "Uninstall a Windows program: after the user's yes it runs the \
                          program's own uninstaller (cannot be undone), then moves its leftover \
                          folders in AppData to the Recycle Bin (undoable as one). action list: \
                          programs by size. scan: what would go. remove: asks the user first. \
                          settings: opens Settings, Apps (for programs installed for everyone \
                          and Store apps), once the user agrees. Refuses Windows parts, drivers, \
                          Emily and running programs (offer to quit it first)."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "action": {"type": "string", "enum": ["list", "scan", "remove", "settings"]}
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, input: &Value) -> Option<String> {
        match input.get("action").and_then(Value::as_str) {
            Some("scan") => Some("Looking for that app.".into()),
            Some("list") => Some("Looking at your apps.".into()),
            _ => None,
        }
    }

    fn cached_hints(&self) -> Vec<String> {
        vec![
            "Looking for that app.".into(),
            "Looking at your apps.".into(),
        ]
    }

    /// Names of programs and folders from the user's computer.
    fn source(&self) -> Source {
        Source::UserFiles
    }

    fn untrusted_for(&self, input: &Value) -> bool {
        matches!(
            input.get("action").and_then(Value::as_str),
            Some("scan" | "list")
        )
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
        let remove = match str_field(&input, "action")? {
            "list" => return or_cancelled(&ctx.cancel, self.list()).await?,
            "settings" => return self.open_apps_settings().await,
            "scan" => false,
            "remove" => true,
            other => {
                return Err(AgentError::tool(format!(
                    "action must be list, scan, remove or settings, not \"{other}\""
                )));
            }
        };
        if remove {
            // Nothing is even looked at where nobody can be asked.
            require_confirmation(ctx)?;
        }
        let refuse = |text: String| {
            if remove {
                Err(AgentError::tool(text))
            } else {
                Ok(text)
            }
        };
        let name = str_field(&input, "name")?.to_owned();
        let entry = or_cancelled(&ctx.cancel, self.find(&name)).await??;
        if let Some(why) = never_removed(&entry) {
            return refuse(why);
        }
        let how = how_to_remove(&entry, &plain_file);
        let running = or_cancelled(&ctx.cancel, self.running(&entry, how.as_ref().ok())).await?;
        let left = or_cancelled(&ctx.cancel, self.leftovers(&entry, &ctx.cancel)).await?;
        let left_bytes: u64 = left.folders.iter().map(|l| l.bytes).sum();
        let for_everyone = entry.everyone;

        if !remove {
            let mut out = format!(
                "{}{} is installed {}",
                entry.name,
                if entry.publisher.is_empty() {
                    String::new()
                } else {
                    format!(" (from {})", entry.publisher)
                },
                if for_everyone {
                    "for everyone on this PC"
                } else {
                    "for this user"
                }
            );
            if let Some(kb) = entry.size_kb {
                out.push_str(&format!("; it reports about {}", human_size(kb * 1024)));
            }
            out.push('.');
            if let Some(loc) = &entry.location {
                out.push_str(&format!("\nIt is in {}.", loc.display()));
            }
            match (&how, for_everyone) {
                (_, true) => out.push_str(
                    "\nIt was installed for everyone, so removing it needs administrator rights, which I never ask for: Settings, Apps can remove it (action settings opens it).",
                ),
                (Ok(How::Msi { .. }), false) => out.push_str(
                    "\nRemoving it runs Windows Installer (msiexec), which cannot be undone.",
                ),
                (Ok(How::Exe { .. }), false) => out.push_str(
                    "\nRemoving it runs its own uninstaller, which cannot be undone and may show its own windows.",
                ),
                (Err(e), false) => out.push_str(&format!("\n{e}")),
            }
            match &running {
                Ok(Some(p)) => out.push_str(&format!(
                    "\nIt is running (\"{p}\"): it has to be quit first."
                )),
                Ok(None) => {}
                Err(e) => out.push_str(&format!("\n{e}, so I could not check whether it runs.")),
            }
            if left.folders.is_empty() {
                out.push_str("\nI found no leftover folders that match its name exactly.");
            } else {
                out.push_str(&format!(
                    "\nAfterwards {} ({}) would go to the Recycle Bin:",
                    folder_words(left.folders.len()),
                    human_size(left_bytes)
                ));
                for l in left.folders.iter().take(NAMED) {
                    out.push_str(&format!(
                        "\n- {}: {}",
                        summary_excerpt(&l.shown, 70),
                        human_size(l.bytes)
                    ));
                }
            }
            if !left.named.is_empty() {
                out.push_str(&format!(
                    "\nLeft in place (named only): {}.",
                    left.named.join(", ")
                ));
            }
            return Ok(out);
        }

        if for_everyone {
            return Err(AgentError::tool(format!(
                "{} was installed for everyone on this PC, so removing it needs administrator rights, which I never ask for. Tell the user and offer to open Settings, Apps (action settings), where they can remove it.",
                entry.name
            )));
        }
        let how = how.map_err(AgentError::tool)?;
        match running {
            Ok(Some(process)) => {
                return Err(AgentError::tool(format!(
                    "{} is running (\"{process}\"), so I did not touch it. Tell the user it has to be quit first and offer to quit it; then try again.",
                    entry.name
                )));
            }
            Ok(None) => {}
            Err(e) => return Err(AgentError::tool(format!("{e}, so I will not go on"))),
        }

        let mut description = format!(
            "Uninstall {}: this runs its own uninstaller, which cannot be undone and may show its own windows",
            entry.name
        );
        if !left.folders.is_empty() {
            description.push_str(&format!(
                ". Afterwards {} of its data ({}) go to the Recycle Bin",
                folder_words(left.folders.len()),
                human_size(left_bytes)
            ));
        }
        let care = Arc::clone(&self.care);
        let this = UninstallApp {
            care: Arc::clone(&self.care),
            gone_wait: self.gone_wait,
            roots: self.roots.clone(),
        };
        let staged = (entry, how, left);
        let action = PendingAction::new("uninstall_app", description, move |cancel| async move {
            let (entry, how, left) = staged;
            // The same program, removed the same way, and not running now.
            let again = this.find(&name).await?;
            if again != entry || how_to_remove(&again, &plain_file).ok().as_ref() != Some(&how) {
                return Err(AgentError::tool(format!(
                    "{} changed since I asked, so I did not touch it",
                    entry.name
                )));
            }
            if let Some(process) = this.running(&entry, Some(&how)).await? {
                return Err(AgentError::tool(format!(
                    "{} is running now (\"{process}\"), so I did not touch it. It has to be quit first",
                    entry.name
                )));
            }
            let (program, args) = match &how {
                How::Msi { product } => (
                    care.runner.find("msiexec").ok_or_else(|| {
                        AgentError::tool("Windows Installer (msiexec) was not found")
                    })?,
                    format!("/x {product} /qb"),
                ),
                How::Exe { program, args } => (program.clone(), args.clone()),
            };
            let admin = || {
                AgentError::tool(format!(
                    "Windows says removing {} needs administrator rights, which I never ask for. Nothing was removed. Offer to open Settings, Apps (action settings), where the user can remove it.",
                    entry.name
                ))
            };
            let ran = or_cancelled(
                &cancel,
                care.runner
                    .run_uninstaller(&program, &args, UNINSTALLER_WAIT),
            )
            .await;
            let code = match ran {
                Err(_) => {
                    return Err(AgentError::tool(format!(
                        "I stopped waiting for {}'s uninstaller as asked; it may still be running. Nothing else was touched",
                        entry.name
                    )));
                }
                Ok(Err(e)) if e.to_string().contains(NEEDS_ADMIN) => return Err(admin()),
                Ok(Err(e)) => return Err(e),
                Ok(Ok(code)) => code,
            };
            if code.is_some_and(|c| ADMIN_CODES.contains(&c)) {
                return Err(admin());
            }
            // Gone means its entry is gone: only then is anything else touched.
            let deadline = Instant::now() + this.gone_wait;
            while still_listed(&entry) {
                if Instant::now() >= deadline || cancel.is_cancelled() {
                    return Err(AgentError::tool(format!(
                        "{}'s uninstaller ended{}, but {} is still installed, so I touched nothing else. Its uninstaller may still be open, or it was cancelled.",
                        entry.name,
                        code.map_or_else(String::new, |c| format!(" (code {c})")),
                        entry.name
                    )));
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            let fresh = this.leftovers(&entry, &cancel).await;
            let group = care.journal().new_group();
            let (mut moved, mut failed, mut bytes) = (0usize, 0usize, 0u64);
            for item in &left.folders {
                if cancel.is_cancelled() {
                    break;
                }
                // The uninstaller may have removed it already: then there is nothing to do.
                if item.path.symlink_metadata().is_err() {
                    continue;
                }
                if !fresh.folders.iter().any(|f| f.path == item.path) {
                    failed += 1;
                    continue;
                }
                match care.trash(&item.path).await {
                    Ok(place) => {
                        care.journal().record_care_trash(
                            &item.path,
                            place,
                            &format!("{} leftover {}", entry.name, item.shown),
                            group,
                            "uninstall",
                        );
                        moved += 1;
                        bytes += item.bytes;
                    }
                    Err(_) => failed += 1,
                }
            }
            care.forget();
            let mut text = format!("uninstalled {} with its own uninstaller", entry.name);
            if moved > 0 {
                text.push_str(&format!(
                    " and moved {moved} of its {} ({}) to the Recycle Bin",
                    folder_words(left.folders.len()),
                    human_size(bytes)
                ));
            }
            if failed > 0 {
                text.push_str(&format!(
                    "; {} could not be moved",
                    count_of(failed, "leftover", "leftovers")
                ));
            }
            Ok(text)
        });
        ctx.stage_always(action)
    }
}

#[cfg(test)]
#[path = "uninstall_win_tests.rs"]
mod tests;
