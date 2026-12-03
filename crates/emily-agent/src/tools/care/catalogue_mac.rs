//! macOS: the fixed clean-up list of `cleanup` (ids, where each one looks, the words of the
//! scan and of the question). The engine that measures, asks and cleans is in [`super::cleanup`].

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::Care;
use super::cleanup::{
    Def, Item, Kind, MAX_LOG_FILES, OLD_DOWNLOAD_DAYS, OLD_LOG_DAYS, Target, age_of, blocking,
    children_item, days, docker_item, item_from_paths, old_downloads, pnpm_item, project_builds,
    safe_root,
};
use super::count_of;
use super::parse_tool_size;
use super::projects;
use super::walk::Limit;
use crate::error::AgentError;

/// The actions of the tool.
pub(super) const ACTIONS: [&str; 2] = ["scan", "clean"];

/// What `disk_usage` says about the ids that only move things to the Trash.
pub(super) const TRASH_ONLY_NOTE: &str =
    " (old_downloads and xcode_archives only go to the Trash and free nothing until it is emptied)";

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

pub(super) const CATALOGUE: [Def; 13] = [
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

/// Look at one id: what exists now. `None` when it does not apply on this Mac.
pub(super) async fn discover(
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
pub(super) fn cache_is_offered(name: &str, running: &[super::RunningApp]) -> bool {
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
pub(super) fn brew_size(text: &str) -> Option<u64> {
    let rest = text.split("approximately ").nth(1)?;
    parse_tool_size(rest.split_whitespace().next()?)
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
pub(super) fn unavailable_simulators(text: &str) -> Vec<String> {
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

/// The programs an item runs, with the words that precede the size they print.
pub(super) fn commands_of(id: &str) -> Vec<(&'static str, &'static [&'static str], &'static str)> {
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

pub(super) fn label_one(item: &Item) -> &'static str {
    if item.def.id == "xcode_archives" {
        "Xcode archive folder"
    } else {
        "old download"
    }
}

pub(super) fn label_many(item: &Item) -> &'static str {
    if item.def.id == "xcode_archives" {
        "Xcode archive folders"
    } else {
        "old downloads"
    }
}

/// One line of a scan, after the id.
pub(super) fn scan_text(item: &Item) -> String {
    let size = item.size_text();
    match item.def.id {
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
            count_of(item.count, "build folder", "build folders"),
            count_of(item.projects, "project", "projects"),
            projects::IDLE_DAYS
        ),
        "old_logs" => format!("log files over {OLD_LOG_DAYS} days old, {size}"),
        "brew" => format!("Homebrew old versions and downloads, {size}"),
        "docker" => format!(
            "dangling images and build cache (never volumes, containers or tagged images), {size}"
        ),
        "simulators" => format!("{} unavailable simulators, {size}", item.count),
        "old_downloads" => format!(
            "{} in Downloads not opened for {OLD_DOWNLOAD_DAYS} days, {size}, to the Trash",
            count_of(item.count, "item", "items")
        ),
        "xcode_archives" => format!(
            "{} in Xcode Archives, {size}, to the Trash",
            count_of(item.count, "archive folder", "archive folders")
        ),
        _ => format!("the Trash, {size}; emptying it cannot be undone"),
    }
}

/// The part of the confirmation question about this item.
pub(super) fn question_text(item: &Item) -> String {
    let size = item.size_text();
    match item.def.id {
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
            count_of(item.count, "build folder", "build folders"),
            count_of(item.projects, "project", "projects"),
            projects::IDLE_DAYS
        ),
        "old_logs" => format!("Delete log files older than {OLD_LOG_DAYS} days, {size}"),
        "brew" => {
            format!("Run Homebrew cleanup, {size}; it removes old versions and downloads")
        }
        "docker" => format!(
            "Run Docker image prune and builder prune, {size}; they remove dangling images and build cache, never volumes, containers or tagged images"
        ),
        "simulators" => format!("Delete {} unavailable simulators, {size}", item.count),
        "old_downloads" => format!(
            "Move {} from Downloads that you have not opened for {OLD_DOWNLOAD_DAYS} days, {size}, to the Trash",
            count_of(item.count, "item", "items")
        ),
        "xcode_archives" => format!(
            "Move {} from Xcode Archives, {size}, to the Trash",
            count_of(item.count, "archive folder", "archive folders")
        ),
        _ => format!("Empty the Trash, {size}, permanently; this cannot be undone"),
    }
}

/// Whether what a command frees is measured on the folders it cleans (simulators, the pnpm
/// store), not read from what it prints.
pub(super) fn measured_by_folders(id: &str) -> bool {
    matches!(id, "simulators" | "pnpm_store")
}

/// What an undo calls the folders an id moves to the Trash, when they are not ordinary files
/// the file tools can reach (Xcode archives are in `~/Library`).
pub(super) fn undo_label(id: &str) -> Option<&'static str> {
    (id == "xcode_archives").then_some("Xcode archive")
}

/// A last line for a scan.
pub(super) fn scan_footer() -> Option<&'static str> {
    None
}

/// The tool's description.
pub(super) fn description() -> String {
    format!(
        "Free disk space from a fixed list. action scan: what can be cleaned, with sizes. \
         action clean with ids: asks the user first, then does it. Ids, rebuildable and \
         deleted for good: xcode_derived, ios_device_support, user_caches, dev_caches, \
         pnpm_store, project_builds (idle {} days), old_logs, brew, docker, simulators. \
         To the Trash: old_downloads (unused {OLD_DOWNLOAD_DAYS} days), xcode_archives. \
         empty_trash cannot be undone. Scan first; clean only what the user agreed to.",
        projects::IDLE_DAYS
    )
}
