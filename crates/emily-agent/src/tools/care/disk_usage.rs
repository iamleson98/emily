//! `disk_usage`: free space, the largest folders under home, what `cleanup` could free, and
//! (as other actions) the largest files and duplicate files. Read-only. The slow part runs on a
//! blocking thread with a 20 second limit that the user's cancel also stops; an answer that was
//! measured completely is reused for ten minutes.
//!
//! Windows: sizes are file sizes (see [`super::meta`]); `~\AppData` is shown as one line and
//! never looked into; the other drives are named with their free space; the report-only lines
//! come from `report_win` (Windows' own files, which only Storage Sense should clean).

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::cleanup::scan_all;
use super::files::{self, BIG_FILE, Big, DUPLICATE_MIN};
#[cfg(target_os = "macos")]
use super::report::report;
#[cfg(windows)]
use super::report_win::report;
use super::walk::{Limit, Measured, allocated, measure_many, volume_of};
use super::{Care, count_of, fit_lines};
use crate::error::AgentError;
use crate::tools::size::human_size;
use crate::tools::trust::Source;
use crate::tools::{Tool, ToolContext, opt_str_field, or_cancelled, summary_excerpt};

/// Time the measuring may take.
const LIMIT: Duration = Duration::from_secs(20);
/// Folders listed.
const TOP: usize = 12;
/// Longest answer.
const MAX_CHARS: usize = 1500;
/// Folders named in the speakable first line.
const SPOKEN: usize = 3;
/// Unreadable folders named.
const NAMED_UNREADABLE: usize = 3;
/// Groups of duplicates listed.
const DUPLICATE_GROUPS: usize = 6;

/// The words that differ between the systems.
#[cfg(target_os = "macos")]
mod words {
    pub const SIZES: &str = "space on the disk";
    pub const APP_DATA: &str = "Library";
    pub const LAST_LINE: &str = "Free space is what is free right now; macOS may free more by itself. Copies that share space (clones) may be counted twice.";
    pub const DUPLICATE_NOTE: &str = "Copies made with Finder's Duplicate can share space and free less. I only report: use delete_file to remove one.";
    pub const NOT_LOCAL_ONE: &str = "1 iCloud file not on this Mac was not compared.";
    pub const NOT_LOCAL_MANY: &str =
        "files whose content is not stored on this Mac (such as iCloud files) were not compared.";
    /// macOS asks before Emily may look in some folders.
    pub const PROMPTS: bool = true;
}

/// The words that differ between the systems.
#[cfg(windows)]
mod words {
    pub const SIZES: &str = "file sizes";
    pub const APP_DATA: &str = "AppData";
    pub const LAST_LINE: &str = "Free space is what is free right now. Files kept only in OneDrive's cloud count as nothing here and were not downloaded.";
    pub const DUPLICATE_NOTE: &str =
        "I only report: use delete_file to remove one (it goes to the Recycle Bin).";
    pub const NOT_LOCAL_ONE: &str = "1 OneDrive file that is only online was not compared.";
    pub const NOT_LOCAL_MANY: &str =
        "files that are only online (OneDrive) were not compared, so nothing was downloaded.";
    /// Windows does not ask before Emily looks in the user's own folders.
    pub const PROMPTS: bool = false;
}

/// `disk_usage`.
pub struct DiskUsage {
    care: Arc<Care>,
    /// How long the measuring may take.
    limit: Duration,
    /// Files this big are listed by `largest_files`.
    big_file: u64,
    /// Files this big are compared by `duplicates`.
    duplicate_min: u64,
    /// Whether the user was told that macOS may ask for permission to look in folders.
    told_prompts: AtomicBool,
}

impl DiskUsage {
    /// The tool, over the shared environment.
    pub fn new(care: Arc<Care>) -> Self {
        Self {
            care,
            limit: LIMIT,
            big_file: BIG_FILE,
            duplicate_min: DUPLICATE_MIN,
            told_prompts: AtomicBool::new(false),
        }
    }

    /// The tool with other limits, to test with small files and a short time.
    #[cfg(test)]
    pub(super) fn with_limits(
        care: Arc<Care>,
        limit: Duration,
        big_file: u64,
        duplicate_min: u64,
    ) -> Self {
        Self {
            limit,
            big_file,
            duplicate_min,
            ..Self::new(care)
        }
    }

    /// The folder to look at: `~` (default), `~/x`, an absolute path or a path relative to home,
    /// below the home folder.
    fn resolve(&self, input: Option<&str>) -> Result<PathBuf, AgentError> {
        let home = &self.care.home;
        let Some(text) = input else {
            return Ok(home.clone());
        };
        let rest = text.strip_prefix('~').unwrap_or(text);
        let wanted = if Path::new(text).is_absolute() {
            PathBuf::from(text)
        } else if cfg!(windows) {
            home.join(rest.trim_start_matches(['/', '\\']))
        } else {
            home.join(rest.trim_start_matches('/'))
        };
        if wanted.components().any(|c| c == Component::ParentDir) {
            return Err(AgentError::tool("that folder is outside your home folder"));
        }
        let full = crate::tools::platform_paths::canonicalize(&wanted)
            .map_err(|_| AgentError::tool("no such folder"))?;
        if !full.starts_with(home) {
            return Err(AgentError::tool("that folder is outside your home folder"));
        }
        // Windows: AppData is apps' own data, shown as one line and never listed inside.
        #[cfg(windows)]
        if full
            .strip_prefix(home)
            .ok()
            .and_then(|rel| rel.components().next())
            .is_some_and(|c| c.as_os_str().eq_ignore_ascii_case("AppData"))
        {
            return Err(AgentError::tool(
                "AppData holds apps' own data; I show it only as one line of your home folder",
            ));
        }
        if !full.is_dir() {
            return Err(AgentError::tool("that is a file, not a folder"));
        }
        Ok(full)
    }

    fn limit(&self, ctx: &ToolContext) -> Limit {
        Limit {
            deadline: Instant::now() + self.limit,
            cancel: ctx.cancel.clone(),
        }
    }
}

/// "22 gigabytes free of 460": the unit of the total is dropped when it is the same.
fn free_of_total(free: u64, total: u64) -> String {
    let (f, t) = (human_size(free), human_size(total));
    match (f.split_once(' '), t.split_once(' ')) {
        (Some((_, fu)), Some((tn, tu))) if fu == tu => format!("{f} free of {tn}"),
        _ => format!("{f} free of {t}"),
    }
}

/// A measured size as words: `at least` when the walk stopped, `not measured` when it did not
/// get to count anything.
fn size_words(m: &Measured) -> String {
    match (m.partial, m.bytes) {
        (true, 0) => "not measured".into(),
        (true, b) => format!("at least {}", human_size(b)),
        (false, b) => human_size(b),
    }
}

/// What a look at the folders directly below a folder found.
struct Folders {
    rows: Vec<(String, Measured)>,
    /// What the files lying directly in the folder take.
    loose: u64,
    loose_count: usize,
    unreadable: Vec<PathBuf>,
    partial: bool,
}

/// The folders directly below `dir`, measured, largest first, and the loose files.
fn largest_folders(dir: &Path, limit: &Limit) -> Folders {
    let volume = volume_of(dir);
    let mut paths = Vec::new();
    let (mut loose, mut loose_count) = (0u64, 0usize);
    let mut unreadable = Vec::new();
    match std::fs::read_dir(dir) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let Ok(meta) = entry.path().symlink_metadata() else {
                    continue;
                };
                if meta.is_dir() && !meta.file_type().is_symlink() {
                    paths.push(entry.path());
                } else if meta.is_file() {
                    loose += allocated(&meta);
                    loose_count += 1;
                }
            }
        }
        Err(_) => unreadable.push(dir.to_path_buf()),
    }
    let measured = measure_many(&paths, volume, limit);
    let mut partial = false;
    let mut rows = Vec::new();
    for (path, m) in paths.iter().zip(measured) {
        unreadable.extend(m.unreadable.iter().cloned());
        partial |= m.partial;
        let name = path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        rows.push((name, m));
    }
    rows.sort_by_key(|(_, m)| std::cmp::Reverse(m.bytes));
    Folders {
        rows,
        loose,
        loose_count,
        unreadable,
        partial,
    }
}

/// A line of the answer, and whether it can be left out when the answer is too long.
struct Line {
    text: String,
    optional: bool,
}

/// Join lines, leaving out optional ones from the end until the answer fits.
fn assemble(mut lines: Vec<Line>, max: usize) -> String {
    let len = |lines: &[Line]| {
        lines
            .iter()
            .map(|l| l.text.chars().count() + 1)
            .sum::<usize>()
            .saturating_sub(1)
    };
    while len(&lines) > max {
        let Some(at) = lines.iter().rposition(|l| l.optional) else {
            break;
        };
        lines.remove(at);
    }
    let text = lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    fit_lines(&text, max)
}

fn essential(text: impl Into<String>) -> Line {
    Line {
        text: text.into(),
        optional: false,
    }
}

fn optional(text: impl Into<String>) -> Line {
    Line {
        text: text.into(),
        optional: true,
    }
}

/// "2025-03-04" for a file time.
fn day(time: SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(time)
        .format("%Y-%m-%d")
        .to_string()
}

impl DiskUsage {
    /// The overview: free space, the largest folders, the cleanup catalogue, report-only items.
    async fn usage(&self, dir: PathBuf, ctx: &ToolContext) -> Result<(String, bool), AgentError> {
        let limit = self.limit(ctx);
        let scan_dir = dir.clone();
        let scan_limit = limit.clone();
        let folders = tokio::task::spawn_blocking(move || largest_folders(&scan_dir, &scan_limit));
        let care = Arc::clone(&self.care);
        let at_home = dir == self.care.home;
        let (cat_limit, rep_limit) = (limit.clone(), limit.clone());
        let both = async move {
            let (catalogue, reported) = futures::join!(scan_all(&care, &cat_limit), async {
                if at_home {
                    Some(report(&care, &rep_limit).await)
                } else {
                    None
                }
            });
            let folders = folders
                .await
                .map_err(|e| AgentError::tool(format!("the measuring failed: {e}")))?;
            Ok::<_, AgentError>((folders, catalogue, reported))
        };
        let (folders, catalogue, reported) = tokio::time::timeout(
            self.limit + Duration::from_secs(5),
            or_cancelled(&ctx.cancel, both),
        )
        .await
        .map_err(|_| AgentError::tool("measuring took too long"))???;
        if ctx.cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        let rows = &folders.rows;
        let mut partial = folders.partial || limit.hit();
        let mut lines = Vec::new();

        // The speakable first line.
        let mut first = match self.care.space(&dir) {
            Some((free, total)) => format!("You have {}.", free_of_total(free, total)),
            None => "I could not read how much space is free.".to_owned(),
        };
        let biggest: Vec<String> = rows
            .iter()
            .take(SPOKEN)
            .map(|(name, m)| format!("{} {}", summary_excerpt(name, 30), size_words(m)))
            .collect();
        if !biggest.is_empty() {
            first.push_str(&format!(" Biggest: {}.", biggest.join(", ")));
        }
        lines.push(essential(first));

        let mut unreadable = folders.unreadable.clone();
        unreadable.extend(catalogue.unreadable.iter().cloned());
        if let Some(r) = &reported {
            unreadable.extend(r.unreadable.iter().cloned());
            partial |= r.partial;
        }
        unreadable.sort();
        unreadable.dedup();
        if !unreadable.is_empty() {
            let mut names: Vec<String> = unreadable
                .iter()
                .take(NAMED_UNREADABLE)
                .map(|p| self.care.show(p))
                .collect();
            if unreadable.len() > NAMED_UNREADABLE {
                names.push(format!("and {} more", unreadable.len() - NAMED_UNREADABLE));
            }
            lines.push(essential(format!(
                "{} {} would not let me read, not counted: {}",
                count_of(unreadable.len(), "folder", "folders"),
                super::SYSTEM,
                names.join(", ")
            )));
        }
        if partial {
            lines.push(essential(format!(
                "I stopped measuring after {} seconds, so the sizes marked are at least that much.",
                self.limit.as_secs()
            )));
        }
        if words::PROMPTS && !self.told_prompts.swap(true, Ordering::Relaxed) {
            lines.push(essential(
                "macOS may ask permission to look in some folders; allow it for complete numbers.",
            ));
        }

        if !rows.is_empty() {
            lines.push(optional(format!(
                "Largest folders in {} ({}):",
                self.care.show(&dir),
                words::SIZES
            )));
            for (i, (name, m)) in rows.iter().take(TOP).enumerate() {
                lines.push(optional(format!(
                    "{}. {}: {}",
                    i + 1,
                    summary_excerpt(name, 40),
                    size_words(m)
                )));
            }
        }
        if folders.loose_count > 0 {
            lines.push(optional(format!(
                "Loose files in {}: {} ({})",
                self.care.show(&dir),
                human_size(folders.loose),
                count_of(folders.loose_count, "file", "files")
            )));
        }
        if !catalogue.items.is_empty() {
            let list: Vec<String> = catalogue
                .items
                .iter()
                .map(|i| format!("{} {}", i.id(), i.size_text()))
                .collect();
            let trash_only = catalogue.items.iter().any(|i| i.goes_to_trash());
            lines.push(optional(format!(
                "cleanup could free about {} for good{}: {}",
                human_size(catalogue.total()),
                if trash_only {
                    super::cleanup::TRASH_ONLY_NOTE
                } else {
                    ""
                },
                list.join(", ")
            )));
        }
        #[cfg(windows)]
        if dir == self.care.home {
            lines.extend(self.other_drives().map(optional));
        }
        if let Some(r) = &reported {
            lines.extend(r.lines.iter().map(|l| optional(l.clone())));
        }
        lines.push(optional(words::LAST_LINE));
        Ok((assemble(lines, MAX_CHARS), partial))
    }

    /// The biggest files below `dir`.
    async fn largest_files(
        &self,
        dir: PathBuf,
        ctx: &ToolContext,
    ) -> Result<(String, bool), AgentError> {
        let limit = self.limit(ctx);
        let (home, lim, big) = (self.care.home.clone(), limit.clone(), self.big_file);
        let walk_dir = dir.clone();
        let (rows, notes) = tokio::time::timeout(
            self.limit + Duration::from_secs(5),
            or_cancelled(
                &ctx.cancel,
                tokio::task::spawn_blocking(move || {
                    files::largest_files(&walk_dir, &home, big, &lim)
                }),
            ),
        )
        .await
        .map_err(|_| AgentError::tool("measuring took too long"))??
        .map_err(|e| AgentError::tool(format!("the measuring failed: {e}")))?;
        let partial = notes.partial || limit.hit();
        let shown = self.care.show(&dir);
        let mut lines = Vec::new();
        if rows.is_empty() {
            lines.push(essential(format!(
                "I found no files of {} or more under {shown}; {} and hidden folders are left out.",
                human_size(self.big_file),
                words::APP_DATA
            )));
        } else {
            let paths: Vec<PathBuf> = rows.iter().map(|r| r.path.clone()).collect();
            let dates = self
                .care
                .spotlight_dates(&paths, &["kMDItemLastUsedDate"])
                .await;
            lines.push(essential(format!(
                "The biggest file is {}, {}.",
                summary_excerpt(&self.care.show(&rows[0].path), 60),
                human_size(rows[0].bytes)
            )));
            lines.push(optional(format!(
                "Largest files under {shown}, {} or more on the disk ({} and hidden folders left out):",
                human_size(self.big_file),
                words::APP_DATA
            )));
            for (i, (row, when)) in rows.iter().zip(dates).enumerate() {
                lines.push(optional(format!(
                    "{}. {}: {}, {}",
                    i + 1,
                    summary_excerpt(&self.care.show(&row.path), 60),
                    human_size(row.bytes),
                    last_used(row, when.first().copied().flatten())
                )));
            }
            lines.push(optional(format!(
                "To remove one, use delete_file: it goes to the {}.",
                crate::tools::platform_paths::trash_name()
            )));
        }
        self.finish_notes(&mut lines, &notes, partial);
        Ok((assemble(lines, MAX_CHARS), partial))
    }

    /// Identical big files in Downloads, Documents and Desktop (or in `dir` when a path was
    /// given).
    async fn duplicates(
        &self,
        dir: Option<PathBuf>,
        ctx: &ToolContext,
    ) -> Result<(String, bool), AgentError> {
        let limit = self.limit(ctx);
        let home = self.care.home.clone();
        let roots: Vec<PathBuf> = match dir {
            Some(d) => vec![d],
            None => ["Downloads", "Documents", "Desktop"]
                .iter()
                .filter_map(|f| crate::tools::platform_paths::canonicalize(&home.join(f)).ok())
                .filter(|p| p.starts_with(&home) && p.is_dir())
                .collect(),
        };
        let (lim, min) = (limit.clone(), self.duplicate_min);
        let walk_roots = roots.clone();
        let (groups, notes) = tokio::time::timeout(
            self.limit + Duration::from_secs(5),
            or_cancelled(
                &ctx.cancel,
                tokio::task::spawn_blocking(move || {
                    files::duplicates(&walk_roots, &home, min, &lim)
                }),
            ),
        )
        .await
        .map_err(|_| AgentError::tool("measuring took too long"))??
        .map_err(|e| AgentError::tool(format!("the measuring failed: {e}")))?;
        let partial = notes.partial || limit.hit();
        let places: Vec<String> = roots.iter().map(|r| self.care.show(r)).collect();
        let mut lines = Vec::new();
        if groups.is_empty() {
            lines.push(essential(format!(
                "I found no identical files of {} or more in {}.",
                human_size(self.duplicate_min),
                places.join(", ")
            )));
        } else {
            let wasted: u64 = groups.iter().map(|g| g.wasted()).sum();
            lines.push(essential(format!(
                "I found {} of identical files; removing the extra copies would free up to {}.",
                count_of(groups.len(), "group", "groups"),
                human_size(wasted)
            )));
            for (i, g) in groups.iter().take(DUPLICATE_GROUPS).enumerate() {
                let shown: Vec<String> = g
                    .paths
                    .iter()
                    .map(|p| summary_excerpt(&self.care.show(p), 60))
                    .collect();
                lines.push(optional(format!(
                    "{}. {} copies of {} each: {}",
                    i + 1,
                    g.paths.len(),
                    human_size(g.bytes),
                    shown.join("; ")
                )));
            }
            lines.push(optional(words::DUPLICATE_NOTE));
        }
        if notes.not_local > 0 {
            lines.push(essential(if notes.not_local == 1 {
                words::NOT_LOCAL_ONE.to_owned()
            } else {
                format!("{} {}", notes.not_local, words::NOT_LOCAL_MANY)
            }));
        }
        self.finish_notes(&mut lines, &notes, partial);
        Ok((assemble(lines, MAX_CHARS), partial))
    }

    /// The lines every walk adds: folders that could not be read, a stopped walk.
    fn finish_notes(&self, lines: &mut Vec<Line>, notes: &files::Notes, partial: bool) {
        if !notes.unreadable.is_empty() {
            let mut names: Vec<String> = notes
                .unreadable
                .iter()
                .take(NAMED_UNREADABLE)
                .map(|p| self.care.show(p))
                .collect();
            if notes.unreadable.len() > NAMED_UNREADABLE {
                names.push(format!(
                    "and {} more",
                    notes.unreadable.len() - NAMED_UNREADABLE
                ));
            }
            lines.push(essential(format!(
                "{} {} would not let me read, not counted: {}",
                count_of(notes.unreadable.len(), "folder", "folders"),
                super::SYSTEM,
                names.join(", ")
            )));
        }
        if partial {
            lines.push(essential(format!(
                "I stopped looking after {} seconds, so this list may be incomplete.",
                self.limit.as_secs()
            )));
        }
        if words::PROMPTS && !self.told_prompts.swap(true, Ordering::Relaxed) {
            lines.push(essential(
                "macOS may ask permission to look in some folders; allow it for complete results.",
            ));
        }
    }
}

#[cfg(windows)]
impl DiskUsage {
    /// "Other drives: D:\ 120 gigabytes free of 500, ..." (the drive of the home folder left
    /// out).
    fn other_drives(&self) -> Option<String> {
        let home_drive = self.care.home.components().next();
        let drives: Vec<String> = (self.care.win.drives)()
            .into_iter()
            .filter(|d| {
                let root = Path::new(&d.name);
                d.total > 0
                    && !home_drive.is_some_and(|h| {
                        root.components()
                            .next()
                            .is_some_and(|r| r.as_os_str().eq_ignore_ascii_case(h.as_os_str()))
                    })
            })
            .map(|d| format!("{} {}", d.name, free_of_total(d.free, d.total)))
            .collect();
        (!drives.is_empty()).then(|| format!("Other drives: {}.", drives.join(", ")))
    }
}

/// When a big file was last used: Spotlight's date, else the file system's.
fn last_used(row: &Big, spotlight: Option<chrono::DateTime<chrono::Utc>>) -> String {
    match (spotlight, row.accessed) {
        (Some(d), _) => format!("last used {}", d.format("%Y-%m-%d")),
        (None, Some(t)) => format!("last opened {} by the file times", day(t)),
        (None, None) => "no last-use date".to_owned(),
    }
}

#[async_trait]
impl Tool for DiskUsage {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "disk_usage".into(),
            description: "Free disk space, the 12 largest folders under home (or under path, a \
                          folder in ~) and what cleanup could free. Read-only; cached 10 \
                          minutes. Say the first sentence. action largest_files: the 20 biggest \
                          files; duplicates: identical big files (remove with delete_file)."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "action": {"type": "string", "enum": ["usage", "largest_files", "duplicates"]}
                },
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, input: &Value) -> Option<String> {
        Some(
            match input.get("action").and_then(Value::as_str) {
                Some("largest_files") => "Looking for big files.",
                Some("duplicates") => "Looking for duplicate files.",
                _ => "Checking your disk space.",
            }
            .into(),
        )
    }

    fn cached_hints(&self) -> Vec<String> {
        vec![
            "Checking your disk space.".into(),
            "Looking for big files.".into(),
            "Looking for duplicate files.".into(),
        ]
    }

    /// Folder and file names from the user's disk.
    fn source(&self) -> Source {
        Source::UserFiles
    }

    fn untrusted(&self) -> bool {
        true
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(40)
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let action = opt_str_field(&input, "action").unwrap_or("usage");
        let path = opt_str_field(&input, "path");
        let dir = self.resolve(path)?;
        let key = format!("{action}:{}", dir.display());
        if let Some(text) = self.care.cached_usage(&key) {
            return Ok(text);
        }
        let (text, partial) = match action {
            "usage" => self.usage(dir, ctx).await?,
            "largest_files" => self.largest_files(dir, ctx).await?,
            "duplicates" => {
                let given = path.map(|_| dir);
                self.duplicates(given, ctx).await?
            }
            other => {
                return Err(AgentError::tool(format!(
                    "action must be usage, largest_files or duplicates, not \"{other}\""
                )));
            }
        };
        // A walk that stopped early is not worth remembering: asking again may do better.
        if !partial {
            self.care.cache_usage(key, text.clone());
        }
        Ok(text)
    }
}

#[cfg(all(test, target_os = "macos"))]
#[path = "disk_usage_tests.rs"]
mod tests;

#[cfg(all(test, windows))]
#[path = "disk_usage_win_tests.rs"]
mod win_tests;
