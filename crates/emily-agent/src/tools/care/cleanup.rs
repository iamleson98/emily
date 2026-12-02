//! `cleanup`: free disk space from a fixed list in code.
//!
//! The model picks ids from the list; it never names a path. Rebuildable data (build data,
//! caches, old logs, Homebrew, Docker, unavailable simulators) is deleted for good. Old
//! downloads go to the Trash, with undo. Emptying the Trash is its own item and says it cannot
//! be undone. Every clean-up is staged ([`ToolContext::stage_always`]) with a question built by
//! code that names each item and its size; after the yes the places are found and checked again
//! and only what was in the question is touched.

use std::collections::HashSet;
use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::projects;
use super::walk::{Limit, Measured, measure_many};
use super::{Care, count_of, fit_lines, parse_tool_size, require_confirmation};
use crate::confirm::PendingAction;
use crate::error::AgentError;
use crate::tools::size::human_size;
use crate::tools::trust::Source;
use crate::tools::{Tool, ToolContext, str_field, summary_excerpt};

/// Logs older than this are cleaned.
const OLD_LOG_DAYS: u64 = 30;
/// Downloads not opened for this long are offered.
const OLD_DOWNLOAD_DAYS: u64 = 90;
/// Most files one `old_downloads` clean-up moves (the largest first).
const MAX_TRASH_ITEMS: usize = 200;
/// Most log files one scan keeps.
const MAX_LOG_FILES: usize = 20_000;
/// Time limit of a scan.
pub(super) const SCAN_LIMIT: Duration = Duration::from_secs(20);
/// Time limit of a clean-up.
const CLEAN_LIMIT: Duration = Duration::from_secs(10 * 60);
/// Largest downloads named in a scan.
const NAMED_DOWNLOADS: usize = 5;
/// Time limit of a command run for the clean-up.
const COMMAND_LIMIT: Duration = Duration::from_secs(5 * 60);
/// Cache folders (not named like `com.vendor.App`) that are known to be plain caches.
const CACHE_ALLOW: [&str; 9] = [
    "google",
    "firefox",
    "homebrew",
    "yarn",
    "go-build",
    "cocoapods",
    "typescript",
    "node-gyp",
    "electron",
];
/// Cache folders another item looks after.
const CACHE_COVERED: [&str; 3] = ["pip", "yarn", "go-build"];

/// How an item is cleaned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Rebuildable files, deleted for good.
    Delete,
    /// The user's own files, moved to the Trash.
    Trash,
    /// Everything in the Trash, deleted for good.
    EmptyTrash,
    /// A program does it (`brew`, `docker`, `xcrun`).
    Command,
}

/// One entry of the fixed list.
#[derive(Debug)]
struct Def {
    id: &'static str,
    /// What it is called in a sentence.
    label: &'static str,
    kind: Kind,
}

const CATALOGUE: [Def; 13] = [
    Def {
        id: "xcode_derived",
        label: "Xcode build data",
        kind: Kind::Delete,
    },
    Def {
        id: "ios_device_support",
        label: "iOS device support files",
        kind: Kind::Delete,
    },
    Def {
        id: "user_caches",
        label: "app caches",
        kind: Kind::Delete,
    },
    Def {
        id: "dev_caches",
        label: "developer caches",
        kind: Kind::Delete,
    },
    Def {
        id: "pnpm_store",
        label: "the pnpm store",
        kind: Kind::Command,
    },
    Def {
        id: "project_builds",
        label: "old project build folders",
        kind: Kind::Delete,
    },
    Def {
        id: "old_logs",
        label: "old log files",
        kind: Kind::Delete,
    },
    Def {
        id: "brew",
        label: "Homebrew leftovers",
        kind: Kind::Command,
    },
    Def {
        id: "docker",
        label: "unused Docker data",
        kind: Kind::Command,
    },
    Def {
        id: "simulators",
        label: "unavailable simulators",
        kind: Kind::Command,
    },
    Def {
        id: "old_downloads",
        label: "old downloads",
        kind: Kind::Trash,
    },
    Def {
        id: "xcode_archives",
        label: "Xcode archives",
        kind: Kind::Trash,
    },
    Def {
        id: "empty_trash",
        label: "the Trash",
        kind: Kind::EmptyTrash,
    },
];

fn def_of(id: &str) -> Option<&'static Def> {
    CATALOGUE.iter().find(|d| d.id == id)
}

fn ids_text() -> String {
    CATALOGUE.map(|d| d.id).join(", ")
}

/// One thing a clean-up would remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Target {
    pub path: PathBuf,
    pub bytes: u64,
}

/// What exists now for one id of the list.
#[derive(Debug, Clone)]
pub(super) struct Item {
    def: &'static Def,
    /// Size on the disk; `None` when it cannot be known beforehand.
    pub bytes: Option<u64>,
    /// How many things there are (files, folders, simulators); 0 means nothing to clean.
    pub count: usize,
    targets: Vec<Target>,
    /// The canonical folders the targets must stay below.
    roots: Vec<PathBuf>,
    /// Extra words for a scan ("largest: a.iso, ...").
    detail: String,
    /// Folders macOS would not let me read.
    unreadable: Vec<PathBuf>,
    /// The measuring stopped early.
    partial: bool,
    /// `bytes` is the most it could be (the real amount may be less).
    upper_bound: bool,
    /// For `project_builds`: how many projects the folders belong to.
    projects: usize,
}

impl Item {
    fn new(def: &'static Def) -> Self {
        Self {
            def,
            bytes: None,
            count: 0,
            targets: Vec::new(),
            roots: Vec::new(),
            detail: String::new(),
            unreadable: Vec::new(),
            partial: false,
            upper_bound: false,
            projects: 0,
        }
    }

    pub(super) fn id(&self) -> &'static str {
        self.def.id
    }

    pub(super) fn size_text(&self) -> String {
        match self.bytes {
            Some(b) if self.partial => format!("at least {}", human_size(b)),
            Some(b) if self.upper_bound => format!("up to {}", human_size(b)),
            Some(b) => human_size(b),
            None => "size not known".into(),
        }
    }

    /// Whether the clean-up only moves things to the Trash (the space is free once the Trash is
    /// emptied).
    pub(super) fn goes_to_trash(&self) -> bool {
        self.def.kind == Kind::Trash
    }

    /// One line of a scan.
    pub(super) fn scan_line(&self) -> String {
        let size = self.size_text();
        let what = match self.def.id {
            "xcode_derived" => format!("Xcode build data, {size}; rebuilt on the next build"),
            "ios_device_support" => {
                format!("iOS device support files, {size}; downloaded again when needed")
            }
            "user_caches" => format!("app caches, {size}; apps rebuild them"),
            "dev_caches" => format!(
                "npm, pip, Yarn, uv, Go, Gradle and Cargo caches and simulator caches, {size}; downloaded again"
            ),
            "pnpm_store" => {
                format!("pnpm store, {size}; `pnpm store prune` removes unused packages")
            }
            "project_builds" => format!(
                "{} in {} not touched for {} days, {size}; rebuilt when you build the project again",
                count_of(self.count, "build folder", "build folders"),
                count_of(self.projects, "project", "projects"),
                projects::IDLE_DAYS
            ),
            "old_logs" => format!("log files over {OLD_LOG_DAYS} days old, {size}"),
            "brew" => format!("Homebrew old versions and downloads, {size}"),
            "docker" => format!(
                "dangling images and build cache (never volumes, containers or tagged images), {size}"
            ),
            "simulators" => format!("{} unavailable simulators, {size}", self.count),
            "old_downloads" => format!(
                "{} in Downloads not opened for {OLD_DOWNLOAD_DAYS} days, {size}, to the Trash",
                count_of(self.count, "item", "items")
            ),
            "xcode_archives" => format!(
                "{} in Xcode Archives, {size}, to the Trash",
                count_of(self.count, "archive folder", "archive folders")
            ),
            _ => format!("the Trash, {size}; emptying it cannot be undone"),
        };
        let mut line = format!("{}: {what}", self.def.id);
        if !self.detail.is_empty() {
            line.push_str(". ");
            line.push_str(&self.detail);
        }
        line
    }

    /// The part of the confirmation question about this item.
    fn question_part(&self) -> String {
        let size = self.size_text();
        match self.def.id {
            "xcode_derived" => {
                format!("Clear Xcode build data, {size}; it is rebuilt on the next build")
            }
            "ios_device_support" => format!(
                "Clear iOS device support files, {size}; they are downloaded again when you connect that device"
            ),
            "user_caches" => format!("Clear app caches, {size}; apps rebuild them as needed"),
            "dev_caches" => format!(
                "Clear developer caches for npm, pip, Yarn, uv, Go, Gradle, Cargo and the simulators, {size}; they are downloaded again when needed"
            ),
            "pnpm_store" => {
                format!("Run pnpm store prune, {size}; it removes packages no project uses")
            }
            "project_builds" => format!(
                "Delete {} (node_modules, target and the like) in {} you have not touched for {} days, {size}; they are rebuilt when you build the project again",
                count_of(self.count, "build folder", "build folders"),
                count_of(self.projects, "project", "projects"),
                projects::IDLE_DAYS
            ),
            "old_logs" => format!("Delete log files older than {OLD_LOG_DAYS} days, {size}"),
            "brew" => {
                format!("Run Homebrew cleanup, {size}; it removes old versions and downloads")
            }
            "docker" => format!(
                "Run Docker image prune and builder prune, {size}; they remove dangling images and build cache, never volumes, containers or tagged images"
            ),
            "simulators" => format!("Delete {} unavailable simulators, {size}", self.count),
            "old_downloads" => format!(
                "Move {} from Downloads that you have not opened for {OLD_DOWNLOAD_DAYS} days, {size}, to the Trash",
                count_of(self.count, "item", "items")
            ),
            "xcode_archives" => format!(
                "Move {} from Xcode Archives, {size}, to the Trash",
                count_of(self.count, "archive folder", "archive folders")
            ),
            _ => format!("Empty the Trash, {size}, permanently; this cannot be undone"),
        }
    }
}

/// What a scan of the whole list found.
pub(super) struct Scan {
    pub items: Vec<Item>,
    /// Things that could not be looked at, in words.
    pub notes: Vec<String>,
    /// Folders macOS would not let me read, over every id.
    pub unreadable: Vec<PathBuf>,
}

impl Scan {
    /// Total of the known sizes that are freed for good. What only goes to the Trash is not in
    /// it: that space is free once the Trash is emptied.
    pub(super) fn total(&self) -> u64 {
        self.items
            .iter()
            .filter(|i| !i.goes_to_trash())
            .filter_map(|i| i.bytes)
            .sum()
    }
}

/// Look at every id of the list.
pub(super) async fn scan_all(care: &Care, limit: &Limit) -> Scan {
    let found = futures::future::join_all(CATALOGUE.iter().map(|d| discover(care, d, limit))).await;
    let mut items = Vec::new();
    let mut notes = Vec::new();
    let mut unreadable = Vec::new();
    for (def, found) in CATALOGUE.iter().zip(found) {
        match found {
            Ok(Some(item)) => {
                unreadable.extend(item.unreadable.iter().cloned());
                if item.count > 0 {
                    items.push(item);
                }
            }
            Ok(None) => {}
            Err(e) => notes.push(format!("{}: {e}", def.id)),
        }
    }
    unreadable.sort();
    unreadable.dedup();
    Scan {
        items,
        notes,
        unreadable,
    }
}

// ---------------------------------------------------------------------------------------------
// Finding what there is
// ---------------------------------------------------------------------------------------------

/// The canonical folder `~/<rel>`: it exists, is a folder, and (after following any link) is
/// still below the home folder.
fn safe_root(home: &Path, rel: &str) -> Option<PathBuf> {
    let canonical = home.join(rel).canonicalize().ok()?;
    (canonical.starts_with(home) && canonical != home && canonical.is_dir()).then_some(canonical)
}

/// The entries of a folder that `keep` accepts. Links are left out. `Err` when the folder
/// cannot be opened.
fn children(
    root: &Path,
    keep: &dyn Fn(&str, &Metadata) -> bool,
) -> Result<Vec<PathBuf>, std::io::Error> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(root)?.flatten() {
        let Ok(meta) = entry.path().symlink_metadata() else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if keep(&entry.file_name().to_string_lossy(), &meta) {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}

/// Measure `paths` into an item.
fn item_from_paths(
    def: &'static Def,
    roots: Vec<PathBuf>,
    paths: Vec<PathBuf>,
    limit: &Limit,
) -> Item {
    let measured = measure_many(&paths, None, limit);
    let mut item = Item::new(def);
    item.roots = roots;
    let mut total = Measured::default();
    for (path, m) in paths.into_iter().zip(measured) {
        item.targets.push(Target {
            path,
            bytes: m.bytes,
        });
        total.add(m);
    }
    item.count = item.targets.len();
    item.bytes = Some(total.bytes);
    item.partial = total.partial;
    item.unreadable = total.unreadable;
    item
}

/// An item made of the entries of one folder under home that `keep` accepts.
fn children_item(
    home: &Path,
    def: &'static Def,
    rel: &str,
    limit: &Limit,
    keep: &dyn Fn(&str, &Metadata) -> bool,
) -> Option<Item> {
    let root = safe_root(home, rel)?;
    match children(&root, keep) {
        Ok(paths) => Some(item_from_paths(def, vec![root], paths, limit)),
        Err(_) => {
            // macOS will not let me look inside: say so, and clean nothing.
            let mut item = Item::new(def);
            item.unreadable.push(root);
            Some(item)
        }
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, AgentError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| AgentError::tool(format!("the scan failed: {e}")))
}

/// Look at one id: what exists now. `None` when it does not apply on this Mac.
async fn discover(
    care: &Care,
    def: &'static Def,
    limit: &Limit,
) -> Result<Option<Item>, AgentError> {
    let home = care.home.clone();
    let lim = limit.clone();
    match def.id {
        "xcode_derived" => {
            // Nothing to look at when the folder is not there.
            if safe_root(&home, "Library/Developer/Xcode/DerivedData").is_none() {
                return Ok(None);
            }
            // Xcode writes there while it runs.
            if care
                .running_apps()
                .await?
                .iter()
                .any(|a| a.id.eq_ignore_ascii_case("com.apple.dt.Xcode"))
            {
                return Err(AgentError::tool(
                    "Xcode is running, so I left its build data alone; it has to be quit first",
                ));
            }
            blocking(move || {
                children_item(
                    &home,
                    def,
                    "Library/Developer/Xcode/DerivedData",
                    &lim,
                    &|_, _| true,
                )
            })
            .await
        }
        "ios_device_support" => {
            blocking(move || {
                children_item(
                    &home,
                    def,
                    "Library/Developer/Xcode/iOS DeviceSupport",
                    &lim,
                    &|_, _| true,
                )
            })
            .await
        }
        "xcode_archives" => {
            blocking(move || {
                children_item(
                    &home,
                    def,
                    "Library/Developer/Xcode/Archives",
                    &lim,
                    &|_, _| true,
                )
            })
            .await
        }
        "empty_trash" => {
            blocking(move || children_item(&home, def, ".Trash", &lim, &|_, _| true)).await
        }
        "user_caches" => user_caches(care, def, limit).await,
        "dev_caches" => {
            // A running Gradle daemon is using its cache. When that cannot be found out, the
            // cache stays too.
            let gradle_busy = match care
                .exec("pgrep", &["-f", "GradleDaemon"], Duration::from_secs(5))
                .await
            {
                Ok(out) => out.ok && !out.stdout.trim().is_empty(),
                Err(_) => true,
            };
            blocking(move || dev_caches(&home, def, gradle_busy, &lim)).await
        }
        "project_builds" => {
            let project = care.project.get();
            let now = care.now();
            blocking(move || project_builds(&home, project.as_deref(), now, def, &lim)).await
        }
        "pnpm_store" => pnpm_item(care, def, limit).await,
        "old_logs" => {
            let now = care.now();
            blocking(move || old_logs(&home, now, def, &lim)).await
        }
        "old_downloads" => old_downloads(care, def, limit).await,
        "brew" => brew_item(care, def).await,
        "docker" => docker_item(care, def).await,
        _ => simulators_item(care, def, limit).await,
    }
}

async fn user_caches(
    care: &Care,
    def: &'static Def,
    limit: &Limit,
) -> Result<Option<Item>, AgentError> {
    // Without knowing which apps run, no cache is touched.
    let running = care.running_apps().await?;
    let home = care.home.clone();
    let lim = limit.clone();
    blocking(move || {
        children_item(&home, def, "Library/Caches", &lim, &|name, _| {
            cache_is_offered(name, &running)
        })
    })
    .await
}

/// Whether a name looks like `com.vendor.App`: at least three labels, the first a short
/// lower-case top-level name.
fn is_reverse_dns(name: &str) -> bool {
    let labels: Vec<&str> = name.split('.').collect();
    labels.len() >= 3
        && labels.iter().all(|l| {
            !l.is_empty()
                && l.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
        && (2..=4).contains(&labels[0].len())
        && labels[0].chars().all(|c| c.is_ascii_lowercase())
}

/// Whether a child of `~/Library/Caches` is offered. Only caches that are surely caches: the
/// folders of apps named like `com.vendor.App` (never Apple's or Emily's), and a short list of
/// well-known ones. Everything else (macOS services such as CloudKit, tools that keep browsers
/// or models there) is left alone, and so is the cache of an app that is running: a name counts
/// as running when it is the app's name, its whole bundle identifier or any one label of it.
fn cache_is_offered(name: &str, running: &[super::RunningApp]) -> bool {
    let lower = name.to_lowercase();
    if lower.starts_with("com.apple.")
        || lower == super::EMILY_BUNDLE_ID
        || lower.starts_with("dev.emily")
        || lower == "emily"
        || CACHE_COVERED.contains(&lower.as_str())
    {
        return false;
    }
    if !(is_reverse_dns(name) || CACHE_ALLOW.contains(&lower.as_str())) {
        return false;
    }
    !running.iter().any(|app| {
        let id = app.id.to_lowercase();
        (!id.is_empty()
            && (lower == id
                || lower.starts_with(&format!("{id}."))
                // The folder is named by the front of the identifier (`com.google`), or by one
                // label of it.
                || id.starts_with(&format!("{lower}."))
                || id.split('.').any(|label| label == lower)))
            || lower == app.name.to_lowercase()
    })
}

fn dev_caches(home: &Path, def: &'static Def, gradle_busy: bool, limit: &Limit) -> Option<Item> {
    let mut roots = Vec::new();
    for rel in [
        ".npm/_cacache",
        "Library/Caches/pip",
        "Library/Caches/Yarn",
        "Library/Caches/go-build",
        ".cache/uv",
        ".gradle/caches",
        ".cargo/registry/cache",
        ".cargo/registry/src",
        "Library/Developer/CoreSimulator/Caches",
    ] {
        if rel == ".gradle/caches" && gradle_busy {
            continue;
        }
        if let Some(root) = safe_root(home, rel) {
            roots.push(root);
        }
    }
    if roots.is_empty() {
        return None;
    }
    let mut item = item_from_paths(def, roots.clone(), roots.clone(), limit);
    item.roots = roots;
    if gradle_busy && safe_root(home, ".gradle/caches").is_some() {
        item.detail =
            "The Gradle cache is left alone: a Gradle daemon is running, or I could not check."
                .into();
    }
    Some(item)
}

/// Build folders of projects that have not been touched for a while.
fn project_builds(
    home: &Path,
    project: Option<&Path>,
    now: SystemTime,
    def: &'static Def,
    limit: &Limit,
) -> Option<Item> {
    let roots = projects::search_roots(home, project);
    if roots.is_empty() {
        return None;
    }
    let found = projects::find(
        roots,
        Duration::from_secs(projects::IDLE_DAYS * 24 * 3600),
        now,
        limit,
    );
    let mut item = Item::new(def);
    item.roots = found.roots.clone();
    item.targets = found
        .builds
        .iter()
        .map(|b| Target {
            path: b.path.clone(),
            bytes: b.bytes,
        })
        .collect();
    item.count = item.targets.len();
    item.bytes = Some(item.targets.iter().map(|t| t.bytes).sum());
    item.unreadable = found.unreadable;
    item.partial = found.partial;
    let mut per_project: std::collections::BTreeMap<&Path, u64> = std::collections::BTreeMap::new();
    for b in &found.builds {
        *per_project.entry(b.project.as_path()).or_default() += b.bytes;
    }
    item.projects = per_project.len();
    let mut ranked: Vec<(&Path, u64)> = per_project.into_iter().collect();
    ranked.sort_by_key(|(path, bytes)| (std::cmp::Reverse(*bytes), *path));
    let named: Vec<String> = ranked
        .iter()
        .take(5)
        .map(|(path, bytes)| {
            let shown = path.strip_prefix(home).map_or_else(
                |_| path.to_string_lossy().into_owned(),
                |r| format!("~/{}", r.to_string_lossy()),
            );
            format!("{} {}", summary_excerpt(&shown, 50), human_size(*bytes))
        })
        .collect();
    if !named.is_empty() {
        item.detail = format!("Biggest: {}", named.join(", "));
    }
    if found.venvs_left > 0 {
        let note = format!(
            "{} left alone: nothing to rebuild them from",
            count_of(
                found.venvs_left,
                "Python environment",
                "Python environments"
            )
        );
        item.detail = if item.detail.is_empty() {
            note
        } else {
            format!("{}; {note}", item.detail)
        };
    }
    Some(item)
}

fn age_of(now: SystemTime, time: SystemTime) -> Duration {
    now.duration_since(time).unwrap_or(Duration::ZERO)
}

fn days(n: u64) -> Duration {
    Duration::from_secs(n * 24 * 3600)
}

fn old_logs(home: &Path, now: SystemTime, def: &'static Def, limit: &Limit) -> Option<Item> {
    let root = safe_root(home, "Library/Logs")?;
    let mut item = Item::new(def);
    item.roots = vec![root.clone()];
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            item.unreadable.push(dir);
            continue;
        };
        for entry in entries.flatten() {
            if limit.hit() || item.targets.len() >= MAX_LOG_FILES {
                item.partial = true;
                break;
            }
            let Ok(meta) = entry.path().symlink_metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file()
                && meta
                    .modified()
                    .is_ok_and(|t| age_of(now, t) > days(OLD_LOG_DAYS))
            {
                item.targets.push(Target {
                    path: entry.path(),
                    bytes: super::walk::allocated(&meta),
                });
            }
        }
    }
    item.targets.sort_by(|a, b| a.path.cmp(&b.path));
    item.count = item.targets.len();
    item.bytes = Some(item.targets.iter().map(|t| t.bytes).sum());
    Some(item)
}

/// Names that are not finished or hidden downloads.
fn is_download_in_progress(name: &str) -> bool {
    let lower = name.to_lowercase();
    name.starts_with('.')
        || [".part", ".download", ".crdownload", ".partial", ".tmp"]
            .iter()
            .any(|s| lower.ends_with(s))
}

/// The newest time anything in `path` was changed or opened (for a folder: anything inside).
/// `None` when the walk stopped early.
fn last_touched(path: &Path, limit: &Limit) -> Option<SystemTime> {
    let mut newest = SystemTime::UNIX_EPOCH;
    let mut stack = vec![path.to_path_buf()];
    while let Some(p) = stack.pop() {
        let meta = p.symlink_metadata().ok()?;
        let changed =
            SystemTime::UNIX_EPOCH + Duration::from_secs(u64::try_from(meta.ctime()).unwrap_or(0));
        for t in [
            meta.modified().ok(),
            meta.accessed().ok(),
            meta.created().ok(),
            Some(changed),
        ]
        .into_iter()
        .flatten()
        {
            newest = newest.max(t);
        }
        if meta.is_dir() {
            for entry in std::fs::read_dir(&p).ok()?.flatten() {
                if limit.hit() {
                    return None;
                }
                stack.push(entry.path());
            }
        }
    }
    Some(newest)
}

async fn old_downloads(
    care: &Care,
    def: &'static Def,
    limit: &Limit,
) -> Result<Option<Item>, AgentError> {
    let Some(root) = safe_root(&care.home, "Downloads") else {
        return Ok(None);
    };
    let (r, lim, now) = (root.clone(), limit.clone(), care.now());
    // Step 1: nothing touched for 90 days, by the file system's own times.
    let candidates = blocking(move || {
        children(&r, &|name, _| !is_download_in_progress(name)).map(|list| {
            list.into_iter()
                .filter(|p| {
                    last_touched(p, &lim).is_some_and(|t| age_of(now, t) > days(OLD_DOWNLOAD_DAYS))
                })
                .collect::<Vec<_>>()
        })
    })
    .await?;
    let Ok(candidates) = candidates else {
        let mut item = Item::new(def);
        item.unreadable.push(root);
        return Ok(Some(item));
    };
    // Step 2: Spotlight knows when a file was last opened, which the file system does not.
    let candidates = drop_recently_opened(care, candidates, now).await;
    let lim = limit.clone();
    let mut item = blocking(move || item_from_paths(def, vec![root], candidates, &lim)).await?;
    item.targets.sort_by_key(|t| std::cmp::Reverse(t.bytes));
    item.targets.truncate(MAX_TRASH_ITEMS);
    item.count = item.targets.len();
    item.bytes = Some(item.targets.iter().map(|t| t.bytes).sum());
    let named: Vec<String> = item
        .targets
        .iter()
        .take(NAMED_DOWNLOADS)
        .map(|t| {
            let name = t
                .path
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
            format!("{} {}", summary_excerpt(&name, 40), human_size(t.bytes))
        })
        .collect();
    if !named.is_empty() {
        item.detail = format!("Largest: {}", named.join(", "));
    }
    Ok(Some(item))
}

/// Remove the files Spotlight says were opened or added within the last 90 days. When Spotlight
/// cannot answer, the file system's times stand.
async fn drop_recently_opened(care: &Care, paths: Vec<PathBuf>, now: SystemTime) -> Vec<PathBuf> {
    let dates = care
        .spotlight_dates(&paths, &["kMDItemLastUsedDate", "kMDItemDateAdded"])
        .await;
    paths
        .into_iter()
        .zip(dates)
        .filter(|(_, dates)| {
            let now = chrono::DateTime::<chrono::Utc>::from(now);
            let recent = dates
                .iter()
                .flatten()
                .any(|d| now.signed_duration_since(*d).num_days() < OLD_DOWNLOAD_DAYS as i64);
            !recent
        })
        .map(|(path, _)| path)
        .collect()
}

/// The pnpm store, when pnpm is installed: its size is measured, so what a prune frees can be
/// told afterwards. Only measured, never deleted from here: pnpm does the pruning.
async fn pnpm_item(
    care: &Care,
    def: &'static Def,
    limit: &Limit,
) -> Result<Option<Item>, AgentError> {
    if !care.has("pnpm") {
        return Ok(None);
    }
    let mut item = Item::new(def);
    item.count = 1;
    let path = care
        .exec("pnpm", &["store", "path"], Duration::from_secs(20))
        .await
        .ok()
        .filter(|o| o.ok)
        .map(|o| PathBuf::from(o.stdout.trim()));
    // Only a place under home is measured.
    let store = path
        .filter(|p| p.is_absolute())
        .and_then(|p| p.canonicalize().ok())
        .filter(|p| p.starts_with(&care.home) && p.is_dir());
    if let Some(store) = store {
        let lim = limit.clone();
        let target = store.clone();
        let m = blocking(move || super::walk::measure(&target, None, &lim)).await?;
        item.roots = vec![store.clone()];
        item.targets = vec![Target {
            path: store,
            bytes: m.bytes,
        }];
        item.bytes = Some(m.bytes);
        item.partial = m.partial;
        item.upper_bound = !m.partial;
        item.unreadable = m.unreadable;
    }
    Ok(Some(item))
}

async fn brew_item(care: &Care, def: &'static Def) -> Result<Option<Item>, AgentError> {
    if !care.has("brew") {
        return Ok(None);
    }
    let out = care
        .exec("brew", &["cleanup", "-n", "-s"], Duration::from_secs(60))
        .await?;
    if !out.ok {
        return Ok(None);
    }
    let mut item = Item::new(def);
    if out.stdout.trim().is_empty() {
        item.bytes = Some(0);
        return Ok(Some(item));
    }
    item.count = 1;
    item.bytes = brew_size(&out.stdout);
    Ok(Some(item))
}

/// "==> This operation would free approximately 1.2GB of disk space."
fn brew_size(text: &str) -> Option<u64> {
    let rest = text.split("approximately ").nth(1)?;
    parse_tool_size(rest.split_whitespace().next()?)
}

async fn docker_item(care: &Care, def: &'static Def) -> Result<Option<Item>, AgentError> {
    if !care.has("docker") {
        return Ok(None);
    }
    // The daemon must be running: `docker info` fails when it is not.
    match care.exec("docker", &["info"], Duration::from_secs(8)).await {
        Ok(out) if out.ok => {}
        _ => return Ok(None),
    }
    let mut item = Item::new(def);
    item.count = 1;
    // What Docker says could be reclaimed from images and build cache. Its "images" figure
    // counts every unused image, and only dangling ones are pruned: so it is an upper bound.
    if let Ok(out) = care
        .exec(
            "docker",
            &["system", "df", "--format", "{{.Type}}\t{{.Reclaimable}}"],
            Duration::from_secs(20),
        )
        .await
        && out.ok
    {
        item.bytes = docker_reclaimable(&out.stdout);
        item.upper_bound = item.bytes.is_some();
    }
    Ok(Some(item))
}

/// The reclaimable size of images plus build cache in `docker system df` output
/// (`Images<TAB>1.2GB (45%)`).
fn docker_reclaimable(text: &str) -> Option<u64> {
    let mut total = 0u64;
    let mut seen = 0;
    for line in text.lines() {
        let (kind, rest) = line.split_once('\t')?;
        if kind.trim() == "Images" || kind.trim() == "Build Cache" {
            total += parse_tool_size(rest.split_whitespace().next()?)?;
            seen += 1;
        }
    }
    (seen == 2).then_some(total)
}

async fn simulators_item(
    care: &Care,
    def: &'static Def,
    limit: &Limit,
) -> Result<Option<Item>, AgentError> {
    if !care.has("xcrun") || !care.has("xcode-select") {
        return Ok(None);
    }
    // Without the command line tools `xcrun` would open an installer window: ask first.
    match care
        .exec("xcode-select", &["-p"], Duration::from_secs(5))
        .await
    {
        Ok(out) if out.ok => {}
        _ => return Ok(None),
    }
    let out = care
        .exec(
            "xcrun",
            &["simctl", "list", "devices", "unavailable"],
            Duration::from_secs(30),
        )
        .await?;
    if !out.ok {
        return Ok(None);
    }
    let ids = unavailable_simulators(&out.stdout);
    if ids.is_empty() {
        return Ok(None);
    }
    let devices = safe_root(&care.home, "Library/Developer/CoreSimulator/Devices");
    let paths: Vec<PathBuf> = devices
        .iter()
        .flat_map(|d| ids.iter().map(|id| d.join(id)))
        .filter(|p| p.symlink_metadata().is_ok_and(|m| m.is_dir()))
        .collect();
    let lim = limit.clone();
    let roots: Vec<PathBuf> = devices.into_iter().collect();
    let mut item = blocking(move || item_from_paths(def, roots, paths, &lim)).await?;
    item.count = ids.len();
    Ok(Some(item))
}

/// The ids of the simulators `simctl list devices unavailable` names.
fn unavailable_simulators(text: &str) -> Vec<String> {
    #[allow(clippy::expect_used)] // a literal pattern, exercised by the tests
    static UUID: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    #[allow(clippy::expect_used)]
    let re = UUID.get_or_init(|| {
        regex::Regex::new(
            r"\(([0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12})\)",
        )
        .expect("static regex")
    });
    let mut ids: Vec<String> = text
        .lines()
        .filter(|l| l.to_lowercase().contains("unavailable"))
        .filter_map(|l| re.captures(l).map(|c| c[1].to_owned()))
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

// ---------------------------------------------------------------------------------------------
// Doing it
// ---------------------------------------------------------------------------------------------

/// What one item's clean-up did.
#[derive(Default)]
struct Done {
    freed: Option<u64>,
    /// Things that could not be removed.
    failed: usize,
    /// Things left alone because they were not what the user was asked about any more.
    changed: usize,
    /// For the Trash: how many things were moved.
    moved: usize,
    /// Things removed (or moved); commands count as one.
    removed: usize,
    /// The user cancelled before it was finished.
    stopped: bool,
}

/// Whether `target` may still be removed: it is there, is not a link, and sits where it did.
fn target_ok(target: &Path, roots: &[PathBuf], home: &Path) -> bool {
    let Ok(meta) = target.symlink_metadata() else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return false;
    }
    if roots.iter().any(|r| r == target) {
        // A folder cleaned as a whole: it must still be itself and below home.
        return target
            .canonicalize()
            .is_ok_and(|c| c == target && c.starts_with(home));
    }
    target
        .parent()
        .and_then(|p| p.canonicalize().ok())
        .is_some_and(|parent| roots.iter().any(|r| parent.starts_with(r)))
}

fn remove_path(path: &Path) -> std::io::Result<()> {
    if path.symlink_metadata()?.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

/// Clean one item after the yes. `staged` is what the user was told about.
async fn run_item(
    care: &Care,
    staged: &Item,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Done, AgentError> {
    let def = staged.def;
    let limit = Limit {
        deadline: Instant::now() + CLEAN_LIMIT,
        cancel: cancel.clone(),
    };
    // Find it again: the places must be the ones the user was asked about.
    let Some(now) = discover(care, def, &limit).await? else {
        return Err(AgentError::tool(format!(
            "there is nothing to clean in {} now",
            def.label
        )));
    };
    if now.roots != staged.roots {
        return Err(AgentError::tool(format!(
            "the place for {} changed since I asked, so I did not touch it",
            def.label
        )));
    }
    match def.kind {
        Kind::Command => run_command_item(care, staged, &now, cancel).await,
        Kind::Trash => {
            let fresh: HashSet<&Path> = now.targets.iter().map(|t| t.path.as_path()).collect();
            let mut done = Done {
                freed: Some(0),
                ..Done::default()
            };
            // Archives are in `~/Library`, which the file tools cannot reach: their undo is
            // checked in its own way. Downloads are ordinary files.
            let group = care.journal().new_group();
            for target in &staged.targets {
                if cancel.is_cancelled() {
                    done.stopped = true;
                    break;
                }
                if !fresh.contains(target.path.as_path())
                    || !target_ok(&target.path, &staged.roots, &care.home)
                {
                    done.changed += 1;
                    continue;
                }
                match care.trash(&target.path).await {
                    Ok(place) => {
                        let label = target
                            .path
                            .file_name()
                            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                        if def.id == "xcode_archives" {
                            care.journal().record_care_trash(
                                &target.path,
                                place,
                                &format!("Xcode archive {label}"),
                                group,
                                "clean-up",
                            );
                        } else {
                            care.journal().record_trash(&target.path, place, &label);
                        }
                        done.freed = done.freed.map(|f| f + target.bytes);
                        done.moved += 1;
                        done.removed += 1;
                    }
                    Err(_) => done.failed += 1,
                }
            }
            Ok(done)
        }
        Kind::Delete | Kind::EmptyTrash => {
            if staged.targets.is_empty() && !staged.unreadable.is_empty() {
                return Err(AgentError::tool(format!(
                    "macOS would not let me open {}; nothing was removed",
                    care.show(&staged.unreadable[0])
                )));
            }
            let (targets, roots, home, cancel) = (
                staged.targets.clone(),
                staged.roots.clone(),
                care.home.clone(),
                cancel.clone(),
            );
            let fresh: HashSet<PathBuf> = now.targets.into_iter().map(|t| t.path).collect();
            blocking(move || {
                let mut done = Done {
                    freed: Some(0),
                    ..Done::default()
                };
                let limit = Limit {
                    deadline: Instant::now() + CLEAN_LIMIT,
                    cancel: cancel.clone(),
                };
                for target in targets {
                    if cancel.is_cancelled() {
                        done.stopped = true;
                        break;
                    }
                    if !fresh.contains(&target.path) || !target_ok(&target.path, &roots, &home) {
                        done.changed += 1;
                        continue;
                    }
                    let before = super::walk::measure(&target.path, None, &limit).bytes;
                    let removed = remove_path(&target.path);
                    let after = if target.path.symlink_metadata().is_ok() {
                        super::walk::measure(&target.path, None, &limit).bytes
                    } else {
                        0
                    };
                    if removed.is_err() {
                        done.failed += 1;
                    } else {
                        done.removed += 1;
                    }
                    done.freed = done.freed.map(|f| f + before.saturating_sub(after));
                }
                done
            })
            .await
        }
    }
}

/// The programs an item runs, with the words that precede the size they print.
fn commands_of(id: &str) -> Vec<(&'static str, &'static [&'static str], &'static str)> {
    match id {
        "brew" => vec![("brew", &["cleanup", "-s"], "freed approximately ")],
        "docker" => vec![
            (
                "docker",
                &["image", "prune", "-f"],
                "Total reclaimed space: ",
            ),
            ("docker", &["builder", "prune", "-f"], "Total:"),
        ],
        "pnpm_store" => vec![("pnpm", &["store", "prune"], "")],
        _ => vec![("xcrun", &["simctl", "delete", "unavailable"], "")],
    }
}

async fn run_command_item(
    care: &Care,
    staged: &Item,
    now: &Item,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Done, AgentError> {
    let limit = Limit {
        deadline: Instant::now() + COMMAND_LIMIT,
        cancel: cancel.clone(),
    };
    let measure_targets = |paths: Vec<PathBuf>| {
        let lim = limit.clone();
        blocking(move || {
            measure_many(&paths, None, &lim)
                .iter()
                .map(|m| m.bytes)
                .sum::<u64>()
        })
    };
    // Simulators and the pnpm store: the size freed is what their folders took before.
    let simulators =
        matches!(staged.def.id, "simulators" | "pnpm_store") && !now.targets.is_empty();
    let paths: Vec<PathBuf> = now.targets.iter().map(|t| t.path.clone()).collect();
    let before = if simulators {
        measure_targets(paths.clone()).await?
    } else {
        0
    };
    let mut freed: Option<u64> = Some(0);
    let mut measurable = false;
    for (program, args, marker) in commands_of(staged.def.id) {
        let out = match crate::tools::or_cancelled(cancel, care.exec(program, args, COMMAND_LIMIT))
            .await
        {
            Ok(out) => out?,
            Err(_) => {
                return Ok(Done {
                    freed: None,
                    stopped: true,
                    ..Done::default()
                });
            }
        };
        if !out.ok {
            let why = out
                .stderr
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("it failed");
            return Err(AgentError::tool(format!(
                "{program} failed: {}",
                summary_excerpt(why, 120)
            )));
        }
        if !marker.is_empty() {
            measurable = true;
            let size = out
                .stdout
                .split(marker)
                .nth(1)
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(parse_tool_size);
            freed = freed.zip(size).map(|(a, b)| a + b);
        }
    }
    let freed = if simulators {
        let after = measure_targets(paths).await?;
        Some(before.saturating_sub(after))
    } else if measurable {
        freed
    } else {
        None
    };
    Ok(Done {
        freed,
        removed: 1,
        ..Done::default()
    })
}

/// The deed in the past tense for one item.
fn describe_done(item: &Item, done: &Done) -> String {
    let label = item.def.label;
    let mut notes = Vec::new();
    if done.changed > 0 {
        notes.push(format!(
            "{} left alone because they changed since I asked",
            count_of(done.changed, "item", "items")
        ));
    }
    if done.failed > 0 {
        notes.push(format!(
            "{} could not be removed",
            count_of(done.failed, "item", "items")
        ));
    }
    // Nothing was removed: say so, never "cleared".
    if done.removed == 0 && !done.stopped && !notes.is_empty() {
        return format!("removed nothing from {label} ({})", notes.join("; "));
    }
    let partly = if done.stopped {
        "partly cleared "
    } else {
        "cleared "
    };
    let mut text = match (item.def.kind, done.freed) {
        (Kind::Trash, Some(b)) => format!(
            "{} {} ({}) to the Trash{}",
            if done.stopped { "moved only" } else { "moved" },
            count_of(done.moved, label_one(item), label_many(item)),
            human_size(b),
            if done.stopped {
                ", then stopped as asked"
            } else {
                ""
            }
        ),
        (_, Some(b)) => format!(
            "{partly}{label}, freed {}{}",
            human_size(b),
            if done.stopped {
                ", then stopped as asked"
            } else {
                ""
            }
        ),
        (_, None) if done.stopped => format!("stopped while clearing {label}"),
        (_, None) => format!("cleared {label}, freed an amount I could not measure"),
    };
    if !notes.is_empty() {
        text.push_str(&format!(" ({})", notes.join("; ")));
    }
    text
}

fn label_one(item: &Item) -> &'static str {
    if item.def.id == "xcode_archives" {
        "Xcode archive folder"
    } else {
        "old download"
    }
}

fn label_many(item: &Item) -> &'static str {
    if item.def.id == "xcode_archives" {
        "Xcode archive folders"
    } else {
        "old downloads"
    }
}

// ---------------------------------------------------------------------------------------------
// The tool
// ---------------------------------------------------------------------------------------------

/// `cleanup`.
pub struct Cleanup {
    care: Arc<Care>,
}

impl Cleanup {
    /// The tool, over the shared environment.
    pub fn new(care: Arc<Care>) -> Self {
        Self { care }
    }

    fn limit(ctx: &ToolContext) -> Limit {
        Limit {
            deadline: Instant::now() + SCAN_LIMIT,
            cancel: ctx.cancel.clone(),
        }
    }

    async fn scan(&self, ctx: &ToolContext) -> Result<String, AgentError> {
        let limit = Self::limit(ctx);
        let scan = crate::tools::or_cancelled(&ctx.cancel, scan_all(&self.care, &limit)).await?;
        if ctx.cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        let for_good = scan.items.iter().filter(|i| !i.goes_to_trash()).count();
        let to_trash = scan.items.iter().any(Item::goes_to_trash);
        let mut out = if scan.items.is_empty() {
            "There is nothing worth cleaning.".to_owned()
        } else if for_good == 0 {
            "Nothing rebuildable to clear.".to_owned()
        } else {
            format!(
                "I can free about {} in {}.",
                human_size(scan.total()),
                count_of(for_good, "place", "places")
            )
        };
        if to_trash {
            out.push_str(
                " Items that go to the Trash free their space only after the Trash is emptied.",
            );
        }
        for item in &scan.items {
            out.push('\n');
            out.push_str(&item.scan_line());
        }
        let unreadable = &scan.unreadable;
        if !unreadable.is_empty() {
            let names: Vec<String> = unreadable
                .iter()
                .take(3)
                .map(|p| self.care.show(p))
                .collect();
            out.push_str(&format!(
                "\n{} macOS would not let me read: {}",
                count_of(unreadable.len(), "folder", "folders"),
                names.join(", ")
            ));
        }
        for note in &scan.notes {
            out.push_str(&format!("\nNot checked: {note}"));
        }
        Ok(fit_lines(&out, 1800))
    }

    async fn clean(&self, input: &Value, ctx: &ToolContext) -> Result<String, AgentError> {
        // Nothing is even measured where nobody can be asked.
        require_confirmation(ctx)?;
        let mut defs: Vec<&'static Def> = Vec::new();
        for id in input
            .get("ids")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let id = id.as_str().unwrap_or("").trim();
            let def = def_of(id).ok_or_else(|| {
                AgentError::tool(format!(
                    "\"{id}\" is not on the list. The ids are: {}",
                    ids_text()
                ))
            })?;
            if !defs.contains(&def) {
                defs.push(def);
            }
        }
        if defs.is_empty() {
            return Err(AgentError::tool(format!(
                "say which ids to clean. The ids are: {}",
                ids_text()
            )));
        }
        let limit = Self::limit(ctx);
        let mut items = Vec::new();
        let mut skipped = Vec::new();
        for def in defs {
            match crate::tools::or_cancelled(&ctx.cancel, discover(&self.care, def, &limit)).await?
            {
                Ok(Some(item)) if item.count > 0 => items.push(item),
                Ok(Some(item)) if !item.unreadable.is_empty() => skipped.push(format!(
                    "{} (macOS would not let me open {})",
                    def.id,
                    self.care.show(&item.unreadable[0])
                )),
                Ok(_) => skipped.push(format!("{} (nothing to clean)", def.id)),
                // Cancelled, or something that makes this id wait (Xcode is running).
                Err(AgentError::Cancelled) => return Err(AgentError::Cancelled),
                Err(e) => skipped.push(format!("{} ({e})", def.id)),
            }
        }
        if items.is_empty() {
            return Err(AgentError::tool(format!(
                "nothing to clean: {}",
                skipped.join(", ")
            )));
        }
        let mut parts: Vec<String> = items.iter().map(Item::question_part).collect();
        if items.iter().any(|i| i.def.kind != Kind::Trash) {
            parts.push("This is deleted permanently, not moved to the Trash".into());
        }
        let description = parts.join(". ");
        let care = Arc::clone(&self.care);
        let action = PendingAction::new("cleanup", description, move |cancel| async move {
            let mut said = Vec::new();
            let mut failures = Vec::new();
            let mut not_done = Vec::new();
            for item in &items {
                if cancel.is_cancelled() {
                    not_done.push(item.def.label);
                    continue;
                }
                match run_item(&care, item, &cancel).await {
                    Ok(done) => {
                        if done.stopped {
                            not_done.push("the rest");
                        }
                        said.push(describe_done(item, &done));
                    }
                    Err(AgentError::Cancelled) => not_done.push(item.def.label),
                    Err(e) => failures.push(format!("{}: {e}", item.def.label)),
                }
            }
            care.forget();
            if said.is_empty() && not_done.is_empty() {
                return Err(AgentError::tool(failures.join("; ")));
            }
            let mut text = said.join("; ");
            if !not_done.is_empty() {
                let stopped = format!("stopped as asked; not done: {}", not_done.join(", "));
                text = if text.is_empty() {
                    stopped
                } else {
                    format!("{text}; {stopped}")
                };
            }
            if !failures.is_empty() {
                text.push_str(&format!("; could not do: {}", failures.join("; ")));
            }
            Ok(text)
        });
        let mut out = ctx.stage_always(action)?;
        if !skipped.is_empty() {
            out.push_str(&format!(" Left out: {}.", skipped.join(", ")));
        }
        Ok(out)
    }
}

#[async_trait]
impl Tool for Cleanup {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "cleanup".into(),
            description: format!(
                "Free disk space from a fixed list. action scan: what can be cleaned, with sizes. \
                 action clean with ids: asks the user first, then does it. Ids, rebuildable and \
                 deleted for good: xcode_derived, ios_device_support, user_caches, dev_caches, \
                 pnpm_store, project_builds (idle {} days), old_logs, brew, docker, simulators. \
                 To the Trash: old_downloads (unused {OLD_DOWNLOAD_DAYS} days), xcode_archives. \
                 empty_trash cannot be undone. Scan first; clean only what the user agreed to.",
                projects::IDLE_DAYS
            ),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["scan", "clean"]},
                    "ids": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, input: &Value) -> Option<String> {
        (input.get("action").and_then(Value::as_str) == Some("scan"))
            .then(|| "Looking for things to clean up.".into())
    }

    fn cached_hints(&self) -> Vec<String> {
        vec!["Looking for things to clean up.".into()]
    }

    /// File names from the user's folders.
    fn source(&self) -> Source {
        Source::UserFiles
    }

    fn untrusted_for(&self, input: &Value) -> bool {
        input.get("action").and_then(Value::as_str) == Some("scan")
    }

    fn sensitive(&self) -> bool {
        true
    }

    /// A clean-up is only staged: it happens after the user's own yes, which web content cannot
    /// give (like `delete_file`).
    fn sensitive_for(&self, _input: &Value) -> bool {
        false
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        match str_field(&input, "action")? {
            "scan" => self.scan(ctx).await,
            "clean" => self.clean(&input, ctx).await,
            other => Err(AgentError::tool(format!(
                "action must be scan or clean, not \"{other}\""
            ))),
        }
    }
}

impl PartialEq for Def {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

#[cfg(test)]
#[path = "cleanup_tests.rs"]
mod tests;
