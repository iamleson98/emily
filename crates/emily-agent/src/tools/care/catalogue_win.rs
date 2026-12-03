//! Windows: the fixed clean-up list of `cleanup` (ids, where each one looks, the words of the
//! scan and of the question). The engine that measures, asks and cleans is in
//! [`super::cleanup`]; every item asks first with its measured size.
//!
//! Only the user's own folders under the home folder are ever touched (`~\AppData\Local`,
//! `~\AppData\Roaming`, `~\.gradle`, `~\Downloads`, ...). Never `C:\Windows` (so never
//! `WinSxS`, `SoftwareDistribution` or `Installer`), `Program Files`, `ProgramData` or the
//! registry; Emily never runs DISM and never asks for administrator rights. For Windows' own
//! files the tool can only open Storage Sense (`storage_sense`), after the user agreed.
//!
//! Left out on purpose (not proven safe): Spotify's cache (its folder also holds songs saved
//! for offline listening, and the place differs by version), the new Teams (a Store package
//! folder), browsers' other folders (profiles, cookies, history, shader caches).

use std::ffi::OsString;
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use tokio_util::sync::CancellationToken;

use super::cleanup::{
    Def, Done, Item, Kind, MAX_LOG_FILES, OLD_DOWNLOAD_DAYS, OLD_LOG_DAYS, Target, age_of,
    blocking, children, days, docker_item, item_from_paths, last_touched, old_downloads, pnpm_item,
    project_builds, safe_root,
};
use super::walk::{Limit, allocated, measure};
use super::{Care, RunningApp, count_of, projects};
use crate::error::AgentError;

/// The actions of the tool.
pub(super) const ACTIONS: [&str; 3] = ["scan", "clean", "storage_sense"];

/// What `disk_usage` says about the ids that only move things to the bin.
pub(super) const TRASH_ONLY_NOTE: &str =
    " (old_downloads only goes to the Recycle Bin and frees nothing until it is emptied)";

/// Temporary files untouched for this long are offered.
const TEMP_DAYS: u64 = 7;

pub(super) const CATALOGUE: [Def; 12] = [
    Def {
        id: "user_temp",
        label: "old temporary files",
        kind: Kind::Delete,
    },
    Def {
        id: "crash_dumps",
        label: "crash dumps and error reports",
        kind: Kind::Delete,
    },
    Def {
        id: "browser_caches",
        label: "browser caches",
        kind: Kind::Delete,
    },
    Def {
        id: "app_caches",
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
        id: "docker",
        label: "unused Docker data",
        kind: Kind::Command,
    },
    Def {
        id: "scoop",
        label: "Scoop leftovers",
        kind: Kind::Command,
    },
    Def {
        id: "old_downloads",
        label: "old downloads",
        kind: Kind::Trash,
    },
    Def {
        id: "recycle_bin",
        label: "the Recycle Bin",
        kind: Kind::EmptyBin,
    },
];

/// Crash dumps and Windows Error Reporting's reports.
const CRASH_FOLDERS: [&str; 3] = [
    "AppData/Local/CrashDumps",
    "AppData/Local/Microsoft/Windows/WER/ReportArchive",
    "AppData/Local/Microsoft/Windows/WER/ReportQueue",
];

/// Chromium browsers: the program, the `User Data` folder; each profile's caches go.
const CHROMIUM: [(&str, &str, &str); 3] = [
    (
        "Edge",
        "msedge.exe",
        "AppData/Local/Microsoft/Edge/User Data",
    ),
    (
        "Chrome",
        "chrome.exe",
        "AppData/Local/Google/Chrome/User Data",
    ),
    (
        "Brave",
        "brave.exe",
        "AppData/Local/BraveSoftware/Brave-Browser/User Data",
    ),
];
/// The cache folders of a Chromium profile (never the profile itself).
const CHROMIUM_CACHES: [&str; 3] = ["Cache", "Code Cache", "GPUCache"];

/// Apps whose caches are offered: name, program, folder, cache folders in it.
const APPS: [(&str, &str, &str, &[&str]); 4] = [
    (
        "VS Code",
        "Code.exe",
        "AppData/Roaming/Code",
        &["Cache", "CachedData", "Code Cache", "GPUCache"],
    ),
    (
        "Slack",
        "slack.exe",
        "AppData/Roaming/Slack",
        &["Cache", "Code Cache", "GPUCache"],
    ),
    (
        "Discord",
        "Discord.exe",
        "AppData/Roaming/discord",
        &["Cache", "Code Cache", "GPUCache"],
    ),
    (
        "Teams (classic)",
        "Teams.exe",
        "AppData/Roaming/Microsoft/Teams",
        &["Cache", "Code Cache", "GPUCache"],
    ),
];

/// Developer caches, each deleted whole: downloaded again when needed.
const DEV_CACHES: [&str; 10] = [
    "AppData/Local/npm-cache/_cacache",
    "AppData/Local/pip/Cache",
    "AppData/Local/Yarn/Cache",
    "AppData/Local/go-build",
    "AppData/Local/uv/cache",
    "AppData/Local/NuGet/v3-cache",
    ".nuget/packages",
    ".gradle/caches",
    ".cargo/registry/cache",
    ".cargo/registry/src",
];

/// Folders that hold only logs.
const LOG_FOLDERS: [&str; 2] = ["AppData/Roaming/Code/logs", "AppData/Local/npm-cache/_logs"];

/// Whether a program called `exe` (`msedge.exe`) runs. Letter case is ignored.
fn runs(running: &[RunningApp], exe: &str) -> bool {
    running.iter().any(|r| r.name.eq_ignore_ascii_case(exe))
}

/// Look at one id: what exists now. `None` when it does not apply on this computer.
pub(super) async fn discover(
    care: &Care,
    def: &'static Def,
    limit: &Limit,
) -> Result<Option<Item>, AgentError> {
    let home = care.home.clone();
    let lim = limit.clone();
    match def.id {
        "user_temp" => {
            let now = care.now();
            blocking(move || old_entries(&home, "AppData/Local/Temp", now, TEMP_DAYS, def, &lim))
                .await
        }
        "crash_dumps" => {
            blocking(move || {
                let roots: Vec<PathBuf> = CRASH_FOLDERS
                    .iter()
                    .filter_map(|rel| safe_root(&home, rel))
                    .collect();
                entries_item(def, roots, &|_, _| true, &lim)
            })
            .await
        }
        "browser_caches" => browser_caches(care, def, limit).await,
        "app_caches" => app_caches(care, def, limit).await,
        "dev_caches" => {
            // A running Gradle daemon (a Java program) is using its cache. When that cannot be
            // found out, the cache stays too.
            let gradle_busy = care
                .running_apps()
                .await
                .map_or(true, |r| runs(&r, "java.exe") || runs(&r, "javaw.exe"));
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
        "docker" => docker_item(care, def).await,
        "scoop" => scoop_item(care, def, limit).await,
        "old_downloads" => old_downloads(care, def, limit).await,
        _ => recycle_bin_item(care, def).await,
    }
}

/// The entries of the folders `roots` that `keep` accepts, as one item. A folder that cannot
/// be opened is named and nothing in it is offered. `None` when none of the folders exists.
fn entries_item(
    def: &'static Def,
    roots: Vec<PathBuf>,
    keep: &dyn Fn(&str, &Metadata) -> bool,
    limit: &Limit,
) -> Option<Item> {
    if roots.is_empty() {
        return None;
    }
    let mut paths = Vec::new();
    let mut unreadable = Vec::new();
    for root in &roots {
        match children(root, keep) {
            Ok(found) => paths.extend(found),
            Err(_) => unreadable.push(root.clone()),
        }
    }
    let mut item = item_from_paths(def, roots, paths, limit);
    item.unreadable.extend(unreadable);
    Some(item)
}

/// The entries of `~/<rel>` that nothing has touched for `idle_days` (a folder counts with
/// everything in it; one whose walk did not finish is not offered).
fn old_entries(
    home: &Path,
    rel: &str,
    now: SystemTime,
    idle_days: u64,
    def: &'static Def,
    limit: &Limit,
) -> Option<Item> {
    let root = safe_root(home, rel)?;
    let Ok(all) = children(&root, &|_, _| true) else {
        let mut item = Item::new(def);
        item.unreadable.push(root);
        return Some(item);
    };
    let old: Vec<PathBuf> = all
        .into_iter()
        .filter(|p| last_touched(p, limit).is_some_and(|t| age_of(now, t) > days(idle_days)))
        .collect();
    Some(item_from_paths(def, vec![root], old, limit))
}

/// The caches of each Chromium profile and Firefox's `cache2`, for the browsers that are not
/// open. Without knowing which programs run, no browser cache is touched.
async fn browser_caches(
    care: &Care,
    def: &'static Def,
    limit: &Limit,
) -> Result<Option<Item>, AgentError> {
    let running = care.running_apps().await?;
    let (home, lim) = (care.home.clone(), limit.clone());
    let found = blocking(move || {
        let mut roots = Vec::new();
        let mut paths = Vec::new();
        let mut open = Vec::new();
        let mut browsers: Vec<(&str, &str, &str, &[&str])> = CHROMIUM
            .iter()
            .map(|(name, exe, rel)| (*name, *exe, *rel, &CHROMIUM_CACHES[..]))
            .collect();
        browsers.push((
            "Firefox",
            "firefox.exe",
            "AppData/Local/Mozilla/Firefox/Profiles",
            &["cache2"],
        ));
        for (name, exe, rel, caches) in browsers {
            let Some(root) = safe_root(&home, rel) else {
                continue;
            };
            let found = profile_caches(&root, caches);
            if found.is_empty() {
                continue;
            }
            if runs(&running, exe) {
                open.push(name);
                continue;
            }
            roots.push(root);
            paths.extend(found);
        }
        (roots, paths, open)
    })
    .await?;
    let (roots, paths, open) = found;
    if paths.is_empty() {
        if open.is_empty() {
            return Ok(None);
        }
        return Err(AgentError::tool(format!(
            "{} open, so I left the browser caches alone; close it first",
            names_are(&open)
        )));
    }
    let mut item = blocking(move || item_from_paths(def, roots, paths, &lim)).await?;
    if !open.is_empty() {
        item.detail = format!("{} open, so its cache was left alone", names_are(&open));
    }
    Ok(Some(item))
}

/// "Edge is", "Edge and Chrome are".
fn names_are(names: &[&str]) -> String {
    match names {
        [one] => format!("{one} is"),
        _ => format!("{} are", names.join(" and ")),
    }
}

/// The cache folders `caches` of each profile folder in `root` (never a link).
fn profile_caches(root: &Path, caches: &[&str]) -> Vec<PathBuf> {
    let Ok(profiles) = children(root, &|_, m| m.is_dir()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for profile in profiles {
        for cache in caches {
            let dir = profile.join(cache);
            if dir
                .symlink_metadata()
                .is_ok_and(|m| m.is_dir() && !crate::tools::platform_paths::is_link_like(&m))
            {
                out.push(dir);
            }
        }
    }
    out
}

/// The cache folders of the apps on the list that are not running.
async fn app_caches(
    care: &Care,
    def: &'static Def,
    limit: &Limit,
) -> Result<Option<Item>, AgentError> {
    let running = care.running_apps().await?;
    let (home, lim) = (care.home.clone(), limit.clone());
    let (roots, paths, open) = blocking(move || {
        let (mut roots, mut paths, mut open) = (Vec::new(), Vec::new(), Vec::new());
        for (name, exe, rel, caches) in APPS {
            let Some(root) = safe_root(&home, rel) else {
                continue;
            };
            let found: Vec<PathBuf> = caches
                .iter()
                .map(|c| root.join(c))
                .filter(|p| {
                    p.symlink_metadata().is_ok_and(|m| {
                        m.is_dir() && !crate::tools::platform_paths::is_link_like(&m)
                    })
                })
                .collect();
            if found.is_empty() {
                continue;
            }
            if runs(&running, exe) {
                open.push(name);
                continue;
            }
            roots.push(root);
            paths.extend(found);
        }
        (roots, paths, open)
    })
    .await?;
    if paths.is_empty() {
        if open.is_empty() {
            return Ok(None);
        }
        return Err(AgentError::tool(format!(
            "{} running, so I left its cache alone; it has to be quit first",
            names_are(&open)
        )));
    }
    let mut item = blocking(move || item_from_paths(def, roots, paths, &lim)).await?;
    if !open.is_empty() {
        item.detail = format!("{} running, so its cache was left alone", names_are(&open));
    }
    Ok(Some(item))
}

fn dev_caches(home: &Path, def: &'static Def, gradle_busy: bool, limit: &Limit) -> Option<Item> {
    let mut roots = Vec::new();
    for rel in DEV_CACHES {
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
            "The Gradle cache is left alone: a Java program is running, or I could not check."
                .into();
    }
    Some(item)
}

/// Files in the log folders older than [`OLD_LOG_DAYS`].
fn old_logs(home: &Path, now: SystemTime, def: &'static Def, limit: &Limit) -> Option<Item> {
    let roots: Vec<PathBuf> = LOG_FOLDERS
        .iter()
        .filter_map(|rel| safe_root(home, rel))
        .collect();
    if roots.is_empty() {
        return None;
    }
    let mut item = Item::new(def);
    item.roots = roots.clone();
    let mut stack = roots;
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
            if crate::tools::platform_paths::is_link_like(&meta) {
                continue;
            }
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file()
                && meta
                    .modified()
                    .is_ok_and(|t| age_of(now, t) > days(OLD_LOG_DAYS))
            {
                item.targets.push(Target {
                    path: entry.path(),
                    bytes: allocated(&meta),
                });
            }
        }
    }
    item.targets.sort_by(|a, b| a.path.cmp(&b.path));
    item.count = item.targets.len();
    item.bytes = Some(item.targets.iter().map(|t| t.bytes).sum());
    Some(item)
}

/// Scoop's download cache and old app versions, when Scoop is installed: Scoop does the work
/// (`scoop cleanup *`, `scoop cache rm *`). The cache is measured for the question; what the
/// commands free is measured on Scoop's folders before and after.
async fn scoop_item(
    care: &Care,
    def: &'static Def,
    limit: &Limit,
) -> Result<Option<Item>, AgentError> {
    if !care.has("scoop") {
        return Ok(None);
    }
    let (home, lim) = (care.home.clone(), limit.clone());
    blocking(move || {
        let mut item = Item::new(def);
        item.count = 1;
        let cache = safe_root(&home, "scoop/cache");
        let apps = safe_root(&home, "scoop/apps");
        if let Some(cache) = &cache {
            let m = measure(cache, None, &lim);
            item.bytes = Some(m.bytes);
            item.partial = m.partial;
            item.unreadable = m.unreadable;
            item.targets.push(Target {
                path: cache.clone(),
                bytes: m.bytes,
            });
        }
        if let Some(apps) = &apps {
            item.targets.push(Target {
                path: apps.clone(),
                bytes: 0,
            });
        }
        item.roots = cache.into_iter().chain(apps).collect();
        Some(item)
    })
    .await
}

/// One item of the bin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BinItem {
    /// The bin's own id (its place inside `$Recycle.Bin`).
    pub id: OsString,
    /// Its size, when it can be told.
    pub bytes: Option<u64>,
}

/// The Recycle Bin, as `cleanup` needs it.
pub(crate) trait Bin: Send + Sync {
    /// Everything in it.
    fn list(&self) -> Result<Vec<BinItem>, String>;
    /// Remove for good the items with these ids that are still there; how many were removed.
    fn purge(&self, ids: &[OsString]) -> Result<usize, String>;
}

/// The real Recycle Bin.
pub(crate) struct SystemBin;

impl Bin for SystemBin {
    fn list(&self) -> Result<Vec<BinItem>, String> {
        let limit = Limit {
            deadline: Instant::now() + Duration::from_secs(20),
            cancel: CancellationToken::new(),
        };
        Ok(crate::tools::recycle_bin::list_all()?
            .into_iter()
            .map(|(id, size)| {
                // A folder's size is not given by the bin: its place in the bin is measured.
                let bytes = size.or_else(|| {
                    let place = Path::new(&id);
                    place
                        .symlink_metadata()
                        .is_ok_and(|m| m.is_dir())
                        .then(|| measure(place, None, &limit))
                        .filter(|m| !m.partial)
                        .map(|m| m.bytes)
                });
                BinItem { id, bytes }
            })
            .collect())
    }

    fn purge(&self, ids: &[OsString]) -> Result<usize, String> {
        crate::tools::recycle_bin::purge_ids(ids)
    }
}

/// Everything in the Recycle Bin. Its items are named by their ids; only those are removed.
async fn recycle_bin_item(care: &Care, def: &'static Def) -> Result<Option<Item>, AgentError> {
    let bin = std::sync::Arc::clone(&care.win.bin);
    let items = blocking(move || bin.list())
        .await?
        .map_err(|e| AgentError::tool(format!("I could not read the Recycle Bin ({e})")))?;
    let mut item = Item::new(def);
    item.count = items.len();
    item.partial = items.iter().any(|i| i.bytes.is_none());
    item.bytes = Some(items.iter().filter_map(|i| i.bytes).sum());
    item.targets = items
        .into_iter()
        .map(|i| Target {
            path: PathBuf::from(i.id),
            bytes: i.bytes.unwrap_or(0),
        })
        .collect();
    Ok(Some(item))
}

/// Empty the Recycle Bin of what the question named: the items still there that were in it.
/// Anything put in the bin since is left.
pub(super) async fn empty_bin(care: &Care, staged: &Item, now: &Item) -> Result<Done, AgentError> {
    let fresh: std::collections::HashSet<&Path> =
        now.targets.iter().map(|t| t.path.as_path()).collect();
    let chosen: Vec<&Target> = staged
        .targets
        .iter()
        .filter(|t| fresh.contains(t.path.as_path()))
        .collect();
    let ids: Vec<OsString> = chosen
        .iter()
        .map(|t| t.path.as_os_str().to_owned())
        .collect();
    let changed = staged.targets.len() - chosen.len();
    if ids.is_empty() {
        return Ok(Done {
            freed: Some(0),
            changed,
            ..Done::default()
        });
    }
    let bin = std::sync::Arc::clone(&care.win.bin);
    let wanted = ids.len();
    let removed = blocking(move || bin.purge(&ids))
        .await?
        .map_err(|e| AgentError::tool(format!("the Recycle Bin could not be emptied ({e})")))?;
    let bytes: u64 = chosen.iter().map(|t| t.bytes).sum();
    Ok(Done {
        // Only when everything named went is the size known.
        freed: (removed == wanted && !staged.partial).then_some(bytes),
        removed,
        failed: wanted.saturating_sub(removed),
        changed,
        ..Done::default()
    })
}

/// The `storage_sense` action: open Windows' own clean-up page. The model calls it only after
/// the user agreed; it changes nothing by itself.
pub(super) async fn open_storage_sense(care: &Care) -> Result<String, AgentError> {
    if care.open_settings("ms-settings:storagesense").await {
        Ok(
            "I opened Storage Sense in Settings. Windows cleans its own files there (updates, \
            old Windows versions, temporary files); I do not touch those myself."
                .into(),
        )
    } else {
        Err(AgentError::tool("I could not open Settings"))
    }
}

/// The programs an item runs, with the words that precede the size they print.
pub(super) fn commands_of(id: &str) -> Vec<(&'static str, &'static [&'static str], &'static str)> {
    match id {
        "docker" => vec![
            (
                "docker",
                &["image", "prune", "-f"],
                "Total reclaimed space: ",
            ),
            ("docker", &["builder", "prune", "-f"], "Total:"),
        ],
        "scoop" => vec![
            ("scoop", &["cleanup", "*"], ""),
            ("scoop", &["cache", "rm", "*"], ""),
        ],
        _ => vec![("pnpm", &["store", "prune"], "")],
    }
}

/// Whether what a command frees is measured on the folders it cleans.
pub(super) fn measured_by_folders(id: &str) -> bool {
    matches!(id, "pnpm_store" | "scoop")
}

/// Old downloads are ordinary files: their undo is the file tools' own.
pub(super) fn undo_label(_id: &str) -> Option<&'static str> {
    None
}

pub(super) fn label_one(_item: &Item) -> &'static str {
    "old download"
}

pub(super) fn label_many(_item: &Item) -> &'static str {
    "old downloads"
}

/// A last line for a scan.
pub(super) fn scan_footer() -> Option<&'static str> {
    Some(
        "Windows' own files (updates, old Windows versions) are cleaned by Windows itself: \
         action storage_sense opens Storage Sense, once the user agrees. I never touch them.",
    )
}

/// One line of a scan, after the id.
pub(super) fn scan_text(item: &Item) -> String {
    let size = item.size_text();
    match item.def.id {
        "user_temp" => format!(
            "{} in your Temp folder untouched for {TEMP_DAYS} days, {size}; files in use are skipped",
            count_of(item.count, "item", "items")
        ),
        "crash_dumps" => format!("crash dumps and error reports, {size}"),
        "browser_caches" => format!(
            "caches of closed browsers (never profiles, cookies or history), {size}; rebuilt as you browse"
        ),
        "app_caches" => format!("caches of closed apps, {size}; apps rebuild them"),
        "dev_caches" => format!(
            "npm, pip, Yarn, uv, Go, NuGet, Gradle and Cargo caches, {size}; downloaded again"
        ),
        "pnpm_store" => {
            format!("pnpm store, {size}; `pnpm store prune` removes unused packages")
        }
        "project_builds" => format!(
            "{} in {} not touched for {} days, {size}; rebuilt when you build the project again",
            count_of(item.count, "build folder", "build folders"),
            count_of(item.projects, "project", "projects"),
            projects::IDLE_DAYS
        ),
        "old_logs" => format!("log files over {OLD_LOG_DAYS} days old, {size}"),
        "docker" => format!(
            "dangling images and build cache (never volumes, containers or tagged images), {size}"
        ),
        "scoop" => format!("Scoop's download cache, {size}, and old app versions"),
        "old_downloads" => format!(
            "{} in Downloads not changed or opened for {OLD_DOWNLOAD_DAYS} days, {size}, to the Recycle Bin",
            count_of(item.count, "item", "items")
        ),
        _ => format!(
            "the Recycle Bin, {}, {size}; emptying it cannot be undone",
            count_of(item.count, "item", "items")
        ),
    }
}

/// The part of the confirmation question about this item.
pub(super) fn question_text(item: &Item) -> String {
    let size = item.size_text();
    match item.def.id {
        "user_temp" => format!(
            "Delete {} from your Temp folder that nothing touched for {TEMP_DAYS} days, {size}; files in use are skipped",
            count_of(item.count, "item", "items")
        ),
        "crash_dumps" => format!("Delete crash dumps and error reports, {size}"),
        "browser_caches" => format!(
            "Clear the caches of closed browsers, {size}; profiles, cookies and history stay"
        ),
        "app_caches" => format!("Clear the caches of closed apps, {size}; apps rebuild them"),
        "dev_caches" => format!(
            "Clear developer caches for npm, pip, Yarn, uv, Go, NuGet, Gradle and Cargo, {size}; they are downloaded again when needed"
        ),
        "pnpm_store" => {
            format!("Run pnpm store prune, {size}; it removes packages no project uses")
        }
        "project_builds" => format!(
            "Delete {} (node_modules, target, bin and obj and the like) in {} you have not touched for {} days, {size}; they are rebuilt when you build the project again",
            count_of(item.count, "build folder", "build folders"),
            count_of(item.projects, "project", "projects"),
            projects::IDLE_DAYS
        ),
        "old_logs" => format!("Delete log files older than {OLD_LOG_DAYS} days, {size}"),
        "docker" => format!(
            "Run Docker image prune and builder prune, {size}; they remove dangling images and build cache, never volumes, containers or tagged images"
        ),
        "scoop" => format!(
            "Run scoop cleanup and scoop cache rm for all apps: the download cache, {size}, and old app versions"
        ),
        "old_downloads" => format!(
            "Move {} from Downloads that were not changed or opened for {OLD_DOWNLOAD_DAYS} days, {size}, to the Recycle Bin",
            count_of(item.count, "item", "items")
        ),
        _ => format!(
            "Empty the Recycle Bin, {}, {size}, permanently; this cannot be undone",
            count_of(item.count, "item", "items")
        ),
    }
}

/// The tool's description.
pub(super) fn description() -> String {
    format!(
        "Free disk space from a fixed list. action scan: what can be cleaned, with sizes. action \
         clean with ids: asks the user first, then does it. Ids, rebuildable and deleted for \
         good: user_temp, crash_dumps, browser_caches, app_caches, dev_caches, pnpm_store, \
         project_builds (idle {} days), old_logs, docker, scoop. To the Recycle Bin: \
         old_downloads (unused {OLD_DOWNLOAD_DAYS} days). recycle_bin cannot be undone. \
         storage_sense opens Windows' Storage Sense, once the user agreed. Scan first; clean \
         only what the user agreed to.",
        projects::IDLE_DAYS
    )
}

#[cfg(test)]
#[path = "cleanup_win_tests.rs"]
mod tests;
