//! `uninstall_app`: move an app and its leftovers to the Trash.
//!
//! The app is found by name in `/Applications` or `~/Applications` and its bundle identifier is
//! read from its `Info.plist`. Leftovers are found by *exact* name only (the bundle identifier,
//! or the app's own name in two places) in a fixed list of `~/Library` folders; a name that only
//! looks similar never matches. The paths are built here, because the generic file tools may not
//! touch `~/Library`. Everything goes to the Trash, so `undo_change` can put it back; an app
//! installed with a Homebrew cask is removed with `brew uninstall --cask` instead (Homebrew
//! deletes it, so that part cannot be undone) and its leftovers still go to the Trash.
//! Apple's apps, anything under `/System`, Emily herself and running apps are refused.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::walk::{Limit, measure_many};
use super::{Care, EMILY_BUNDLE_ID, count_of, require_confirmation};
use crate::confirm::PendingAction;
use crate::error::AgentError;
use crate::tools::size::human_size;
use crate::tools::trust::Source;
use crate::tools::{Tool, ToolContext, or_cancelled, str_field, summary_excerpt};

/// Time limit of looking for leftovers.
const LIMIT: Duration = Duration::from_secs(20);
/// Leftovers named in a scan.
const NAMED: usize = 12;
/// Apps named by `list`.
const LIST_ROWS: usize = 25;
/// Similar apps named when the name matched none.
const SIMILAR: usize = 8;
/// Words that may follow a bundle identifier in a launch agent's file name.
const AGENT_WORDS: [&str; 8] = [
    "helper",
    "agent",
    "launcher",
    "updater",
    "login",
    "loginitem",
    "service",
    "daemon",
];

/// How a `~/Library` folder's entries are matched against an app.
#[derive(Clone, Copy)]
enum Match {
    /// The bundle identifier.
    Id,
    /// The bundle identifier or the app's own name.
    IdOrName,
    /// `<id>.plist`.
    Plist,
    /// `<id>.savedState`.
    SavedState,
    /// The identifier, or a name that ends in `.<id>` (a team prefix).
    Group,
    /// The identifier, or `<id>.binarycookies`.
    HttpStorage,
    /// `<id>.plist`, or `<id>.<helper word>.plist`.
    LaunchAgent,
}

/// The fixed list of `~/Library` folders that are looked at.
const LIBRARY_FOLDERS: [(&str, Match); 10] = [
    ("Application Support", Match::IdOrName),
    ("Caches", Match::Id),
    ("Preferences", Match::Plist),
    ("Saved Application State", Match::SavedState),
    ("Containers", Match::Id),
    ("Group Containers", Match::Group),
    ("HTTPStorages", Match::HttpStorage),
    ("WebKit", Match::Id),
    ("Logs", Match::IdOrName),
    ("LaunchAgents", Match::LaunchAgent),
];

fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// Whether the entry `entry` of a library folder belongs to the app: an exact match, never a
/// partial one.
fn belongs(kind: Match, entry: &str, id: &str, name: &str) -> bool {
    match kind {
        Match::Id => same(entry, id),
        Match::IdOrName => same(entry, id) || same(entry, name),
        Match::Plist => same(entry, &format!("{id}.plist")),
        Match::SavedState => same(entry, &format!("{id}.savedState")),
        Match::Group => {
            same(entry, id)
                || entry
                    .to_ascii_lowercase()
                    .ends_with(&format!(".{}", id.to_ascii_lowercase()))
        }
        Match::HttpStorage => same(entry, id) || same(entry, &format!("{id}.binarycookies")),
        Match::LaunchAgent => {
            if same(entry, &format!("{id}.plist")) {
                return true;
            }
            let lower = entry.to_ascii_lowercase();
            let prefix = format!("{}.", id.to_ascii_lowercase());
            lower
                .strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix(".plist"))
                .is_some_and(|word| AGENT_WORDS.contains(&word))
        }
    }
}

/// A bundle identifier that is safe to match on: letters, digits, dots, dashes, underscores.
fn valid_bundle_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && id.contains('.')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// An app found on this Mac.
#[derive(Debug, Clone, PartialEq, Eq)]
struct App {
    /// The `.app` folder.
    path: PathBuf,
    /// Its name without `.app`.
    name: String,
    id: String,
}

/// A file or folder of the app's in `~/Library`.
#[derive(Debug, Clone)]
struct Leftover {
    path: PathBuf,
    /// The canonical `~/Library/<folder>` it was found in.
    parent: PathBuf,
    /// `Application Support/Slack`.
    shown: String,
    bytes: u64,
    is_dir: bool,
}

/// The slug Homebrew uses for a cask: `Visual Studio Code` becomes `visual-studio-code`.
fn cask_slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if (c == ' ' || c == '-' || c == '_') && !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_owned()
}

/// `uninstall_app`.
pub struct UninstallApp {
    care: Arc<Care>,
}

impl UninstallApp {
    /// The tool, over the shared environment.
    pub fn new(care: Arc<Care>) -> Self {
        Self { care }
    }

    /// Find the one app called `wanted`.
    async fn find_app(&self, wanted: &str) -> Result<App, AgentError> {
        let wanted = wanted.trim();
        let stem =
            match wanted.len().checked_sub(4).filter(|&at| {
                wanted.is_char_boundary(at) && wanted[at..].eq_ignore_ascii_case(".app")
            }) {
                Some(at) => &wanted[..at],
                None => wanted,
            };
        if stem.is_empty() || stem.contains('/') || stem.contains('\\') {
            return Err(AgentError::tool("give the name of the app, like Slack"));
        }
        let (mut exact, mut similar) = (Vec::new(), Vec::new());
        for dir in &self.care.app_dirs {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let file = entry.file_name().to_string_lossy().into_owned();
                let Some(name) = file
                    .len()
                    .checked_sub(4)
                    .filter(|&at| {
                        file.is_char_boundary(at) && file[at..].eq_ignore_ascii_case(".app")
                    })
                    .map(|at| file[..at].to_owned())
                else {
                    continue;
                };
                if same(&name, stem) {
                    exact.push((name, entry.path()));
                } else if name.to_lowercase().contains(&stem.to_lowercase()) {
                    similar.push(name);
                }
            }
        }
        match exact.len() {
            0 => {
                similar.sort();
                similar.dedup();
                Err(AgentError::tool(if similar.is_empty() {
                    format!("I found no app called {}", summary_excerpt(stem, 40))
                } else {
                    let list: Vec<String> = similar
                        .iter()
                        .take(SIMILAR)
                        .map(|n| summary_excerpt(n, 40))
                        .collect();
                    format!(
                        "I found no app called exactly {}. Similar apps: {}. Ask the user which one.",
                        summary_excerpt(stem, 40),
                        list.join(", ")
                    )
                }))
            }
            1 => {
                let (name, path) = exact.remove(0);
                self.describe_app(name, path).await
            }
            _ => {
                let list: Vec<String> = exact.iter().map(|(_, p)| self.care.show(p)).collect();
                Err(AgentError::tool(format!(
                    "more than one app is called {}: {}. Ask the user which one.",
                    summary_excerpt(stem, 40),
                    list.join(", ")
                )))
            }
        }
    }

    /// Read the bundle identifier and apply the refusals that do not depend on running.
    async fn describe_app(&self, name: String, path: PathBuf) -> Result<App, AgentError> {
        let meta = path.symlink_metadata()?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(AgentError::tool(format!(
                "{name} is a link, not an app folder, and I do not follow links"
            )));
        }
        let canonical = path.canonicalize()?;
        if canonical.starts_with("/System") {
            return Err(AgentError::tool(format!(
                "{name} is part of macOS and is never removed"
            )));
        }
        let plist = canonical.join("Contents/Info.plist");
        let out = self
            .care
            .exec(
                "plutil",
                &[
                    "-extract",
                    "CFBundleIdentifier",
                    "raw",
                    "-o",
                    "-",
                    &plist.to_string_lossy(),
                ],
                Duration::from_secs(10),
            )
            .await
            .map_err(|_| AgentError::tool(format!("I could not read the identity of {name}")))?;
        let id = out.stdout.trim().to_owned();
        if !out.ok || !valid_bundle_id(&id) {
            return Err(AgentError::tool(format!(
                "I could not read the identity of {name}, so I will not touch it"
            )));
        }
        if id.to_ascii_lowercase().starts_with("com.apple.") {
            return Err(AgentError::tool(format!(
                "{name} is an Apple app, part of macOS, and is never removed"
            )));
        }
        if same(&id, EMILY_BUNDLE_ID) || same(&name, "Emily") {
            return Err(AgentError::tool("That is me. I cannot uninstall myself."));
        }
        Ok(App {
            path: canonical,
            name,
            id,
        })
    }

    /// The running process that belongs to the app, if one runs: the app itself or one of its
    /// helpers (a bundle identifier that starts with the app's). Gives that process's name, so
    /// that it can be quit.
    async fn running_as(&self, app: &App) -> Result<Option<String>, AgentError> {
        let running = self.care.running_apps().await?;
        let helper_prefix = format!("{}.", app.id.to_ascii_lowercase());
        Ok(running
            .iter()
            .find(|r| {
                same(&r.id, &app.id)
                    || r.id.to_ascii_lowercase().starts_with(&helper_prefix)
                    || same(&r.name, &app.name)
            })
            .map(|r| r.name.clone()))
    }

    /// The exact-match leftovers, measured.
    async fn leftovers(&self, app: &App, limit: &Limit) -> Result<Vec<Leftover>, AgentError> {
        let (home, app, limit) = (self.care.home.clone(), app.clone(), limit.clone());
        tokio::task::spawn_blocking(move || find_leftovers(&home, &app, &limit))
            .await
            .map_err(|e| AgentError::tool(format!("the search failed: {e}")))
    }

    /// The Homebrew cask that installed the app, when there is one.
    async fn cask_of(&self, app: &App) -> Option<String> {
        if !self.care.has("brew") {
            return None;
        }
        let out = self
            .care
            .exec("brew", &["list", "--cask"], Duration::from_secs(30))
            .await
            .ok()
            .filter(|o| o.ok)?;
        let slug = cask_slug(&app.name);
        let token = out.stdout.lines().map(str::trim).find(|t| *t == slug)?;
        if !self
            .care
            .caskrooms
            .iter()
            .any(|room| room.join(token).is_dir())
        {
            return None;
        }
        // Homebrew itself says the cask installs this app.
        let info = self
            .care
            .exec(
                "brew",
                &["info", "--cask", "--json=v2", token],
                Duration::from_secs(30),
            )
            .await
            .ok()
            .filter(|o| o.ok)?;
        cask_installs(&info.stdout, &format!("{}.app", app.name)).then(|| token.to_owned())
    }
}

/// Whether the `brew info --cask --json=v2` output lists `app_file` among the cask's apps.
fn cask_installs(json: &str, app_file: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(json) else {
        return false;
    };
    value["casks"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|c| c["artifacts"].as_array().into_iter().flatten())
        .flat_map(|a| a["app"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .any(|name| name.eq_ignore_ascii_case(app_file))
}

/// The leftovers of `app` below `<home>/Library`.
fn find_leftovers(home: &Path, app: &App, limit: &Limit) -> Vec<Leftover> {
    let Ok(library) = home.join("Library").canonicalize() else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for (folder, kind) in LIBRARY_FOLDERS {
        // A folder that is a link leading out of ~/Library is not entered.
        let Ok(parent) = library.join(folder).canonicalize() else {
            continue;
        };
        if !parent.starts_with(&library) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&parent) else {
            continue;
        };
        for entry in entries.flatten() {
            let file = entry.file_name().to_string_lossy().into_owned();
            if !belongs(kind, &file, &app.id, &app.name) {
                continue;
            }
            let Ok(meta) = entry.path().symlink_metadata() else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            found.push(Leftover {
                path: entry.path(),
                parent: parent.clone(),
                shown: format!("{folder}/{file}"),
                bytes: 0,
                is_dir: meta.is_dir(),
            });
        }
    }
    let paths: Vec<PathBuf> = found.iter().map(|l| l.path.clone()).collect();
    for (item, measured) in found.iter_mut().zip(measure_many(&paths, None, limit)) {
        item.bytes = measured.bytes;
    }
    found
}

/// `Slack takes 480 megabytes`: the size of the whole app folder.
fn app_size(app: &App, limit: &Limit) -> u64 {
    super::walk::measure(&app.path, None, limit).bytes
}

fn leftover_words(left: &[Leftover]) -> String {
    let all_dirs = left.iter().all(|l| l.is_dir);
    count_of(
        left.len(),
        if all_dirs {
            "leftover folder"
        } else {
            "leftover item"
        },
        if all_dirs {
            "leftover folders"
        } else {
            "leftover items"
        },
    )
}

#[async_trait]
impl Tool for UninstallApp {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "uninstall_app".into(),
            description: "Uninstall a Mac app: the app and its leftovers in ~/Library go to the \
                          Trash (undoable as one); Homebrew casks use brew. action list: apps by \
                          size and last use. scan: what would go, with sizes. remove: asks the \
                          user first. Refuses Apple apps, Emily and running apps (offer to quit \
                          it first)."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "action": {"type": "string", "enum": ["list", "scan", "remove"]}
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

    /// Names of files in the user's `~/Library`.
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
            "list" => return self.list(ctx).await,
            "scan" => false,
            "remove" => true,
            other => {
                return Err(AgentError::tool(format!(
                    "action must be list, scan or remove, not \"{other}\""
                )));
            }
        };
        if remove {
            // Nothing is even looked at where nobody can be asked.
            require_confirmation(ctx)?;
        }
        let app = or_cancelled(&ctx.cancel, self.find_app(str_field(&input, "name")?)).await??;
        let running = or_cancelled(&ctx.cancel, self.running_as(&app)).await?;
        let limit = Limit {
            deadline: Instant::now() + LIMIT,
            cancel: ctx.cancel.clone(),
        };
        let left = or_cancelled(&ctx.cancel, self.leftovers(&app, &limit)).await??;
        let size = app_size(&app, &limit);
        let cask = or_cancelled(&ctx.cancel, self.cask_of(&app)).await?;
        let left_bytes: u64 = left.iter().map(|l| l.bytes).sum();

        if let Ok(Some(process)) = &running {
            let who = if same(process, &app.name) {
                String::new()
            } else {
                format!(" (\"{process}\" is running)")
            };
            let text = format!(
                "{} is running{who}, so I did not touch it. Tell the user it has to be quit first \
                 and offer to quit it: the apps tool can quit \"{process}\"; then try again.",
                app.name
            );
            return if remove {
                Err(AgentError::tool(text))
            } else {
                Ok(text)
            };
        }
        if let Err(e) = &running {
            let text = format!("{e}, so I will not go on");
            return if remove {
                Err(AgentError::tool(text))
            } else {
                Ok(text)
            };
        }

        if !remove {
            let mut out = format!(
                "{} takes {}{}.",
                app.name,
                human_size(size),
                if left.is_empty() {
                    ", with no leftovers I can match exactly".to_owned()
                } else {
                    format!(
                        ", plus {} in {}",
                        human_size(left_bytes),
                        leftover_words(&left)
                    )
                }
            );
            out.push_str(&format!("\nThe app is {}.", self.care.show(&app.path)));
            if let Some(token) = &cask {
                out.push_str(&format!(
                    "\nIt was installed with Homebrew (cask {token}): removing it runs brew uninstall --cask, which cannot be undone."
                ));
            }
            for l in left.iter().take(NAMED) {
                out.push_str(&format!(
                    "\n- {}: {}",
                    summary_excerpt(&l.shown, 70),
                    human_size(l.bytes)
                ));
            }
            if left.len() > NAMED {
                out.push_str(&format!("\n- and {} more", left.len() - NAMED));
            }
            return Ok(out);
        }

        // Staged: one question that names the app, its size and the leftovers.
        let data = if left.is_empty() {
            String::new()
        } else {
            format!(
                "its settings and data in your Library ({}, {})",
                count_of(left.len(), "item", "items"),
                human_size(left_bytes)
            )
        };
        let description = match (&cask, data.is_empty()) {
            (Some(token), true) => format!(
                "Uninstall {}: remove the app with Homebrew (brew uninstall --cask {token}), {}, which cannot be undone",
                app.name,
                human_size(size)
            ),
            (Some(token), false) => format!(
                "Uninstall {}: remove the app with Homebrew (brew uninstall --cask {token}), {}, which cannot be undone, and move {data} to the Trash",
                app.name,
                human_size(size)
            ),
            (None, true) => format!(
                "Uninstall {}: move the app, {}, to the Trash",
                app.name,
                human_size(size)
            ),
            (None, false) => format!(
                "Uninstall {}: move the app, {}, and {data}, to the Trash",
                app.name,
                human_size(size)
            ),
        };
        let care = Arc::clone(&self.care);
        let this = UninstallApp::new(Arc::clone(&self.care));
        let name = str_field(&input, "name")?.to_owned();
        let staged = (app, left, cask);
        let action = PendingAction::new("uninstall_app", description, move |cancel| async move {
            let (app, left, cask) = staged;
            // The same app, in the same place, and not running now.
            let again = this.find_app(&name).await?;
            if again != app {
                return Err(AgentError::tool(format!(
                    "{} changed since I asked, so I did not touch it",
                    app.name
                )));
            }
            if let Some(process) = this.running_as(&app).await? {
                return Err(AgentError::tool(format!(
                    "{} is running now (\"{process}\"), so I did not touch it. It has to be quit first",
                    app.name
                )));
            }
            let limit = Limit {
                deadline: Instant::now() + LIMIT,
                cancel: cancel.clone(),
            };
            let fresh = this.leftovers(&app, &limit).await?;

            // The app first: if it cannot go, nothing else is touched.
            let group = care.journal().new_group();
            let mut said = Vec::new();
            match &cask {
                Some(token) => {
                    let out = or_cancelled(
                        &cancel,
                        care.exec(
                            "brew",
                            &["uninstall", "--cask", token],
                            Duration::from_secs(180),
                        ),
                    )
                    .await??;
                    if !out.ok {
                        let why = out
                            .stderr
                            .lines()
                            .find(|l| !l.trim().is_empty())
                            .unwrap_or("it failed");
                        return Err(AgentError::tool(format!(
                            "brew could not remove {}: {}",
                            app.name,
                            summary_excerpt(why, 120)
                        )));
                    }
                    // Homebrew can finish without removing the app (a cask that leaves it
                    // where it is): say "removed" only when it is gone.
                    if app.path.symlink_metadata().is_ok() {
                        return Err(AgentError::tool(format!(
                            "Homebrew finished, but {} is still at {}, so I touched nothing else",
                            app.name,
                            care.show(&app.path)
                        )));
                    }
                    said.push(format!("removed {} with Homebrew", app.name));
                }
                None => match care.trash(&app.path).await {
                    Ok(place) => {
                        care.journal().record_care_trash(
                            &app.path,
                            place,
                            &app.name,
                            group,
                            "uninstall",
                        );
                        said.push(format!("moved {} to the Trash", app.name));
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "could not move the app to the Trash");
                        return Err(AgentError::tool(format!(
                            "macOS did not let me move {}; it may need your password. Drag it to the Trash in Finder, or allow Emily under Privacy & Security, App Management. Nothing else was touched.",
                            summary_excerpt(&app.name, 24)
                        )));
                    }
                },
            }
            let (mut moved, mut failed, mut bytes) = (0usize, 0usize, 0u64);
            for item in &left {
                if cancel.is_cancelled() {
                    break;
                }
                let still = fresh
                    .iter()
                    .any(|f| f.path == item.path && f.parent == item.parent);
                let in_place = item
                    .path
                    .parent()
                    .and_then(|p| p.canonicalize().ok())
                    .is_some_and(|p| p == item.parent);
                let not_link = item
                    .path
                    .symlink_metadata()
                    .is_ok_and(|m| !m.file_type().is_symlink());
                if !(still && in_place && not_link) {
                    failed += 1;
                    continue;
                }
                // A launch agent that is loaded keeps running from its file: stop it first
                // (it is fine when it is not loaded).
                if let Some(label) = item
                    .shown
                    .strip_prefix("LaunchAgents/")
                    .and_then(|f| f.strip_suffix(".plist"))
                {
                    unload_launch_agent(&care, label).await;
                }
                match care.trash(&item.path).await {
                    Ok(place) => {
                        let label = format!("{} leftover {}", app.name, item.shown);
                        care.journal().record_care_trash(
                            &item.path,
                            place,
                            &label,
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
            if moved > 0 {
                said.push(format!(
                    "moved {moved} of its {} ({}) to the Trash",
                    leftover_words(&left),
                    human_size(bytes)
                ));
            }
            let mut text = said.join(" and ");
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

/// Stop a launch agent of the user's session; not being loaded is fine.
async fn unload_launch_agent(care: &Care, label: &str) {
    let Ok(uid) = care.exec("id", &["-u"], Duration::from_secs(5)).await else {
        return;
    };
    let uid = uid.stdout.trim();
    if uid.is_empty() || !uid.chars().all(|c| c.is_ascii_digit()) {
        return;
    }
    let target = format!("gui/{uid}/{label}");
    // The answer does not matter: "not loaded" is an error too.
    let _ = care
        .exec("launchctl", &["bootout", &target], Duration::from_secs(10))
        .await;
}

impl UninstallApp {
    /// The apps in `/Applications` and `~/Applications` (and one level of folders in them),
    /// largest first, with when each was last used.
    async fn list(&self, ctx: &ToolContext) -> Result<String, AgentError> {
        let mut apps: Vec<PathBuf> = Vec::new();
        for dir in &self.care.app_dirs {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = path.symlink_metadata() else {
                    continue;
                };
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    continue;
                }
                if is_app(&path) {
                    apps.push(path);
                } else if let Ok(inner) = std::fs::read_dir(&path) {
                    // One level of folders (Utilities, a vendor's folder).
                    apps.extend(inner.flatten().map(|e| e.path()).filter(|p| {
                        is_app(p)
                            && p.symlink_metadata()
                                .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
                    }));
                }
            }
        }
        if apps.is_empty() {
            return Ok("I found no apps in the Applications folders.".into());
        }
        let limit = Limit {
            deadline: Instant::now() + LIMIT,
            cancel: ctx.cancel.clone(),
        };
        let paths = apps.clone();
        let lim = limit.clone();
        let sizes = or_cancelled(
            &ctx.cancel,
            tokio::task::spawn_blocking(move || measure_many(&paths, None, &lim)),
        )
        .await?
        .map_err(|e| AgentError::tool(format!("the measuring failed: {e}")))?;
        let mut rows: Vec<(PathBuf, u64)> = apps
            .into_iter()
            .zip(sizes.iter().map(|m| m.bytes))
            .collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        rows.truncate(LIST_ROWS);
        let top: Vec<PathBuf> = rows.iter().map(|(p, _)| p.clone()).collect();
        let dates = self
            .care
            .spotlight_dates(&top, &["kMDItemLastUsedDate"])
            .await;
        // Which of them are Apple's: their bundle identifier says so.
        let mut apple = Vec::new();
        for path in &top {
            let plist = path.join("Contents/Info.plist");
            let id = self
                .care
                .exec(
                    "plutil",
                    &[
                        "-extract",
                        "CFBundleIdentifier",
                        "raw",
                        "-o",
                        "-",
                        &plist.to_string_lossy(),
                    ],
                    Duration::from_secs(5),
                )
                .await
                .ok()
                .filter(|o| o.ok)
                .map(|o| o.stdout.trim().to_ascii_lowercase());
            apple.push(id.is_some_and(|id| id.starts_with("com.apple.")));
        }
        let mut out = format!(
            "The {} biggest apps, with when each was last used (Spotlight):",
            rows.len()
        );
        for (((path, bytes), when), is_apple) in rows.iter().zip(dates).zip(apple) {
            let name = path
                .file_stem()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
            let used = when.first().copied().flatten().map_or_else(
                || "no date".to_owned(),
                |d| d.format("%Y-%m-%d").to_string(),
            );
            out.push_str(&format!(
                "\n- {}{}: {}, last used {used}",
                summary_excerpt(&name, 40),
                if is_apple { " (part of macOS)" } else { "" },
                human_size(*bytes)
            ));
        }
        if sizes.iter().any(|m| m.partial) || limit.hit() {
            out.push_str("\nI stopped measuring after 20 seconds, so some sizes are too small.");
        }
        Ok(out)
    }
}

fn is_app(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("app"))
}

#[cfg(test)]
#[path = "uninstall_tests.rs"]
mod tests;
