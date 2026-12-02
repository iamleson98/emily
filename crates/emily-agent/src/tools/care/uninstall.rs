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

    /// Whether the app is running now.
    async fn is_running(&self, app: &App) -> Result<bool, AgentError> {
        let running = self.care.running_apps().await?;
        Ok(running
            .iter()
            .any(|r| same(&r.id, &app.id) || same(&r.name, &app.name)))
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
        self.care
            .caskrooms
            .iter()
            .any(|room| room.join(token).is_dir())
            .then(|| token.to_owned())
    }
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
                          Trash (undoable); Homebrew casks use brew. action scan: what would go, \
                          with sizes. action remove: asks the user first. Refuses Apple apps, \
                          Emily and running apps (offer to quit it first)."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "action": {"type": "string", "enum": ["scan", "remove"]}
                },
                "required": ["name", "action"],
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, input: &Value) -> Option<String> {
        (input.get("action").and_then(Value::as_str) == Some("scan"))
            .then(|| "Looking for that app.".into())
    }

    fn cached_hints(&self) -> Vec<String> {
        vec!["Looking for that app.".into()]
    }

    /// Names of files in the user's `~/Library`.
    fn source(&self) -> Source {
        Source::UserFiles
    }

    fn untrusted_for(&self, input: &Value) -> bool {
        input.get("action").and_then(Value::as_str) == Some("scan")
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
            "scan" => false,
            "remove" => true,
            other => {
                return Err(AgentError::tool(format!(
                    "action must be scan or remove, not \"{other}\""
                )));
            }
        };
        if remove {
            // Nothing is even looked at where nobody can be asked.
            require_confirmation(ctx)?;
        }
        let app = or_cancelled(&ctx.cancel, self.find_app(str_field(&input, "name")?)).await??;
        let running = or_cancelled(&ctx.cancel, self.is_running(&app)).await?;
        let limit = Limit {
            deadline: Instant::now() + LIMIT,
            cancel: ctx.cancel.clone(),
        };
        let left = or_cancelled(&ctx.cancel, self.leftovers(&app, &limit)).await??;
        let size = app_size(&app, &limit);
        let cask = or_cancelled(&ctx.cancel, self.cask_of(&app)).await?;
        let left_bytes: u64 = left.iter().map(|l| l.bytes).sum();

        if running.as_ref().is_ok_and(|r| *r) {
            let text = format!(
                "{} is running, so I did not touch it. Tell the user it has to be quit first and \
                 offer to quit it (the apps tool can); then try again.",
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
        let app_part = match &cask {
            Some(token) => format!(
                "remove the app with Homebrew (brew uninstall --cask {token}), {}, which cannot be undone",
                human_size(size)
            ),
            None => format!("move the app, {}", human_size(size)),
        };
        let description = if left.is_empty() {
            format!(
                "Uninstall {}: {app_part}{}",
                app.name,
                if cask.is_some() { "" } else { ", to the Trash" }
            )
        } else {
            format!(
                "Uninstall {}: {app_part}, and {}, {}, to the Trash",
                app.name,
                if cask.is_some() {
                    format!("move {}", leftover_words(&left))
                } else {
                    leftover_words(&left)
                },
                human_size(left_bytes)
            )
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
            if this.is_running(&app).await? {
                return Err(AgentError::tool(format!(
                    "{} is running now, so I did not touch it. It has to be quit first",
                    app.name
                )));
            }
            let limit = Limit {
                deadline: Instant::now() + LIMIT,
                cancel: cancel.clone(),
            };
            let fresh = this.leftovers(&app, &limit).await?;

            // The app first: if it cannot go, nothing else is touched.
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
                    said.push(format!("removed {} with Homebrew", app.name));
                }
                None => {
                    let place = care.trash(&app.path).await?;
                    care.journal()
                        .record_care_trash(&app.path, place, &app.name);
                    said.push(format!("moved {} to the Trash", app.name));
                }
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
                match care.trash(&item.path).await {
                    Ok(place) => {
                        let label = format!("{} leftover {}", app.name, item.shown);
                        care.journal().record_care_trash(&item.path, place, &label);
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

#[cfg(test)]
#[path = "uninstall_tests.rs"]
mod tests;
