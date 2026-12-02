//! `set_project`: choose the folder Emily works in, by voice, for the rest of the session.
//!
//! Without it the workspace is the one folder named in the settings. With it the user says "work
//! on my emily project in Documents"; Emily finds the folder, asks for a yes, and from then on
//! every file tool and `run_command` use that folder as the workspace. The choice lives in a
//! [`ProjectState`] shared by the tool registry and the agent, and ends with the conversation.
//!
//! Rules:
//! - Only a folder under the home folder, and only one the file tools could use as a workspace
//!   already ([`validate_workspace`]): not the home folder itself, nothing that holds or lies in
//!   a protected place (`~/Library`, dot folders, Emily's data), no links out of home.
//! - Not the broad standard folders (`~/Documents`, `~/Desktop`, ...): a project is a folder
//!   inside one of them.
//! - The user's yes is needed (staged like any other change of what Emily may touch).
//! - In the project, edits and writes happen without asking each time. Deletes always ask, and
//!   so do moves (see `file_ops`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::file_ops::{FileEnv, FileOps, Mode, resolve_user_path, validate_workspace};
use super::platform_paths::{self, strip_base};
use super::{Tool, ToolContext, opt_str_field};
use crate::confirm::PendingAction;
use crate::error::AgentError;

/// Standard folders of the home folder that are too broad to be a project.
const BROAD_FOLDERS: &[&str] = &[
    "documents",
    "desktop",
    "downloads",
    "pictures",
    "music",
    "movies",
    "videos",
    "public",
];
/// Folders (below home) searched when the user names a project without saying where it is.
const SEARCH_PLACES: &[&str] = &[
    "",
    "Documents",
    "Desktop",
    "Developer",
    "Projects",
    "Code",
    "src",
    "repos",
    "dev",
    "work",
];
/// How many candidates are listed when a name is not clear.
const MAX_CANDIDATES: usize = 5;

fn err(msg: impl Into<String>) -> AgentError {
    AgentError::tool(msg.into())
}

/// The project folder of the session, shared by clones. `None`: the configured workspace.
#[derive(Clone, Default)]
pub struct ProjectState(Arc<Mutex<Option<PathBuf>>>);

impl ProjectState {
    /// The chosen folder (canonical), if any.
    pub fn get(&self) -> Option<PathBuf> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn set(&self, dir: PathBuf) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir);
    }

    /// Back to the configured workspace.
    pub fn clear(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Folders below `home` named like `name` (ignoring case) in the usual places, one level deep.
fn find_named(home: &Path, name: &str) -> Vec<PathBuf> {
    let wanted = name.to_lowercase();
    let mut found = Vec::new();
    for place in SEARCH_PLACES {
        let dir = if place.is_empty() {
            home.to_path_buf()
        } else {
            home.join(place)
        };
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let fname = e.file_name().to_string_lossy().into_owned();
            if fname.starts_with('.') || fname.to_lowercase() != wanted {
                continue;
            }
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                found.push(e.path());
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

/// Folders below `home` whose name contains `name` (for a hint when nothing matched exactly).
fn find_similar(home: &Path, name: &str) -> Vec<PathBuf> {
    let wanted = name.to_lowercase();
    let mut found = Vec::new();
    for place in SEARCH_PLACES {
        let dir = if place.is_empty() {
            home.to_path_buf()
        } else {
            home.join(place)
        };
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let fname = e.file_name().to_string_lossy().to_lowercase();
            if !fname.starts_with('.')
                && (fname.contains(&wanted) || (wanted.contains(&fname) && fname.len() > 2))
                && e.file_type().is_ok_and(|t| t.is_dir())
            {
                found.push(e.path());
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

/// Check that `dir` (canonical) may be the project: the workspace rules plus the project rules.
pub(crate) fn validate_project(dir: &Path, env: &FileEnv) -> Result<(), AgentError> {
    if !dir.is_dir() {
        return Err(err("that is not a folder"));
    }
    validate_workspace(dir, env)?;
    let Some(rel) = strip_base(dir, env.home()) else {
        return Err(err("a project folder must be inside your home folder"));
    };
    let mut parts = rel.components();
    let first = parts
        .next()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase());
    if parts.next().is_none() && first.is_some_and(|f| BROAD_FOLDERS.contains(&f.as_str())) {
        return Err(err(
            "that folder is too broad to be a project; choose a folder inside it",
        ));
    }
    Ok(())
}

/// "~/Documents/emily" for a canonical path below home.
fn shown(env: &FileEnv, dir: &Path) -> String {
    match strip_base(dir, env.home()).ok_or(()) {
        Ok(rel) if rel.as_os_str().is_empty() => "~".into(),
        Ok(rel) => format!("~/{}", platform_paths::display(&rel)),
        Err(_) => dir.to_string_lossy().into_owned(),
    }
}

/// Chooses the project folder of the session.
pub struct SetProject(FileOps);

impl SetProject {
    pub(crate) fn new(ops: FileOps) -> Self {
        Self(ops)
    }

    /// The folder the user means: a `~/…` or absolute path, or a name searched in the usual places.
    fn locate(&self, ctx: &ToolContext, input: &str) -> Result<PathBuf, AgentError> {
        let env = self.0.env();
        let is_path = input.starts_with('~') || input.starts_with('/');
        if is_path {
            let r = resolve_user_path(input, &ctx.workspace, env, Mode::Existing)?;
            return Ok(r.full);
        }
        // `Documents/emily` or `emily`: below home, never relative to the current workspace.
        let direct = format!("~/{}", input.trim_start_matches("./"));
        if let Ok(r) = resolve_user_path(&direct, &ctx.workspace, env, Mode::Existing)
            && r.full.is_dir()
        {
            return Ok(r.full);
        }
        let name = input
            .rsplit(['/', '\\'])
            .find(|p| !p.is_empty())
            .unwrap_or(input);
        let mut found = find_named(env.home(), name);
        // Only folders the file tools may use at all.
        found.retain(|f| validate_project(f, env).is_ok());
        match found.as_slice() {
            [one] => Ok(one.clone()),
            [] => {
                let mut similar = find_similar(env.home(), name);
                similar.retain(|f| validate_project(f, env).is_ok());
                if similar.is_empty() {
                    Err(err(format!(
                        "I found no folder called {name} in your home folder, Documents, Desktop \
                         or the usual project places. Ask the user where it is."
                    )))
                } else {
                    Err(err(format!(
                        "I found no folder called {name}. Similar folders: {}. Ask the user which \
                         one they mean.",
                        self.list(&similar)
                    )))
                }
            }
            many => Err(err(format!(
                "Several folders are called {name}: {}. Ask the user which one they mean.",
                self.list(many)
            ))),
        }
    }

    fn list(&self, dirs: &[PathBuf]) -> String {
        let env = self.0.env();
        let mut names: Vec<String> = dirs
            .iter()
            .take(MAX_CANDIDATES)
            .map(|d| shown(env, d))
            .collect();
        if dirs.len() > MAX_CANDIDATES {
            names.push(format!("and {} more", dirs.len() - MAX_CANDIDATES));
        }
        names.join(", ")
    }
}

#[async_trait]
impl Tool for SetProject {
    fn sensitive(&self) -> bool {
        true
    }

    /// A call only stages the change (done after the user's own clear yes), so untrusted content
    /// read earlier cannot make it happen.
    fn sensitive_for(&self, _input: &Value) -> bool {
        false
    }

    fn reset_session(&self) {
        self.0.project().clear();
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "set_project".into(),
            description: "Choose the project folder to work in, for the rest of the conversation: \
                          afterwards the file tools and run_command use it as the workspace, and \
                          relative paths mean paths inside it. Pass a folder under ~ (e.g. \
                          \"~/Documents/emily\") or just its name (it is searched for in \
                          Documents, Desktop and the usual project places). The user is asked \
                          first. In the project, edits and writes need no confirmation; deletes \
                          and moves still ask. Pass reset=true to go back to the normal \
                          workspace."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "A folder under ~, or a project folder name."},
                    "reset": {"type": "boolean", "description": "Go back to the normal workspace."}
                },
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let state = self.0.project();
        if input.get("reset").and_then(Value::as_bool) == Some(true) {
            state.clear();
            return Ok("Back in the normal workspace folder.".into());
        }
        let wanted = opt_str_field(&input, "path")
            .ok_or_else(|| err("missing required string argument `path`"))?;
        let env = Arc::clone(self.0.env());
        let this = Self(self.0.clone());
        let wanted = wanted.to_owned();
        let ctx2 = ctx.clone();
        let dir = tokio::task::spawn_blocking(move || -> Result<PathBuf, AgentError> {
            let dir = this.locate(&ctx2, &wanted)?;
            validate_project(&dir, this.0.env())?;
            Ok(dir)
        })
        .await
        .map_err(|e| err(format!("lookup failed: {e}")))??;
        let name = shown(&env, &dir);
        if state.get().as_deref() == Some(dir.as_path()) {
            return Ok(format!("Already working in {name}."));
        }
        let description = format!(
            "Work on the project folder {name}: I will read and edit files there without asking \
             each time; deletes and moves will still ask"
        );
        let state = state.clone();
        let workspace = ctx.workspace.clone();
        let action = PendingAction::new("set_project", description, move |_| async move {
            // The folder must still be what it was and still pass every rule.
            let again =
                resolve_user_path(&dir.to_string_lossy(), &workspace, &env, Mode::Existing)?;
            if again.full != dir {
                return Err(err("the folder changed since I asked"));
            }
            validate_project(&dir, &env)?;
            state.set(dir);
            Ok(format!(
                "now working in {name}; file paths and commands start there"
            ))
        });
        ctx.stage_or_run(action).await
    }
}

// Every system: the protected folder is `~/Library` on macOS and `~\AppData` on Windows.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::confirm::{ConfirmRegistry, Resolution};
    use crate::testutil::{TempDir, make_link, skipped, test_ctx};
    use crate::tools::platform_paths::{WINDOWS, canonicalize};
    use tokio_util::sync::CancellationToken;

    /// The protected folder in the home folder.
    const LIB: &str = if WINDOWS { "AppData" } else { "Library" };
    /// Emily's data folder, relative to the home folder.
    const DATA_REL: &str = if WINDOWS {
        "AppData/Roaming/emily"
    } else {
        "Library/Application Support/emily"
    };

    struct Fx {
        _tmp: TempDir,
        home: PathBuf,
        ws: PathBuf,
        state: ProjectState,
        tool: SetProject,
        reg: Arc<ConfirmRegistry>,
        ops: FileOps,
    }

    fn fx() -> Fx {
        let tmp = TempDir::new("project");
        let root = canonicalize(tmp.path()).unwrap();
        let home = root.join("home");
        let ws = home.join("Documents").join("Scratch");
        let data = DATA_REL.split('/').fold(home.clone(), |p, c| p.join(c));
        for d in [
            &ws,
            &data,
            &home.join("Desktop"),
            &home.join(".ssh"),
            &home.join("Documents/javis"),
            &home.join("Documents/other/javis"),
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
        let env = Arc::new(FileEnv::new(
            &home,
            std::slice::from_ref(&data),
            root.join("backups"),
        ));
        let state = ProjectState::default();
        let ops = FileOps::with_project(env, state.clone());
        Fx {
            _tmp: tmp,
            home,
            ws,
            tool: SetProject::new(ops.clone()),
            state,
            reg: Arc::new(ConfirmRegistry::new()),
            ops,
        }
    }

    fn ctx(f: &Fx, turn: u64) -> ToolContext {
        let mut c = test_ctx(&f.ws);
        c.user_turn = turn;
        c.confirm = Some(Arc::clone(&f.reg));
        c
    }

    async fn yes(f: &Fx, turn: u64) -> Resolution {
        f.reg.hear_question();
        f.reg
            .resolve(turn, "yes", None, 0.6, &CancellationToken::new())
            .await
    }

    #[tokio::test]
    async fn a_project_is_set_only_after_a_yes() {
        let f = fx();
        std::fs::create_dir_all(f.home.join("Documents/emily")).unwrap();
        let out = f
            .tool
            .call(json!({"path": "~/Documents/emily"}), &ctx(&f, 1))
            .await
            .unwrap();
        assert!(
            out.starts_with("Staged for the user's confirmation:"),
            "{out}"
        );
        assert!(f.state.get().is_none());
        assert!(f.reg.question().unwrap().contains("~/Documents/emily"));
        match yes(&f, 2).await {
            Resolution::Ran(t) => assert!(t.contains("now working in ~/Documents/emily"), "{t}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(f.state.get().unwrap(), f.home.join("Documents/emily"));
        // The same again is not staged.
        let out = f
            .tool
            .call(json!({"path": "~/Documents/emily"}), &ctx(&f, 3))
            .await
            .unwrap();
        assert!(out.starts_with("Already working"), "{out}");
        // Back to normal, and a new conversation forgets it too.
        let out = f
            .tool
            .call(json!({"reset": true}), &ctx(&f, 4))
            .await
            .unwrap();
        assert!(out.contains("Back in the normal"));
        assert!(f.state.get().is_none());
        f.state.set(f.home.join("Documents/emily"));
        let t: &dyn Tool = &f.tool;
        t.reset_session();
        assert!(f.state.get().is_none());
    }

    #[tokio::test]
    async fn names_are_searched_and_ambiguity_is_reported() {
        let f = fx();
        // A bare name that exists once below Documents.
        std::fs::create_dir_all(f.home.join("Documents/emily-app")).unwrap();
        let out = f
            .tool
            .call(json!({"path": "emily-app"}), &ctx(&f, 1))
            .await
            .unwrap();
        assert!(out.starts_with("Staged"), "{out}");
        assert!(f.reg.question().unwrap().contains("~/Documents/emily-app"));
        // Two folders of that name: ask which.
        std::fs::create_dir_all(f.home.join("Desktop/javis")).unwrap();
        let e = f
            .tool
            .call(json!({"path": "javis"}), &ctx(&f, 2))
            .await
            .unwrap_err();
        let msg = e.to_string();
        assert!(
            msg.contains("Several folders") && msg.contains("~/Desktop/javis"),
            "{msg}"
        );
        // Not found, with similar names.
        let e = f
            .tool
            .call(json!({"path": "emily-ap"}), &ctx(&f, 3))
            .await
            .unwrap_err();
        assert!(
            e.to_string()
                .contains("Similar folders: ~/Documents/emily-app"),
            "{e}"
        );
        let e = f
            .tool
            .call(json!({"path": "nothing-here"}), &ctx(&f, 4))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("no folder called"), "{e}");
    }

    #[tokio::test]
    async fn unsafe_folders_are_refused() {
        let f = fx();
        std::fs::create_dir_all(f.home.join("Documents/proj/.git")).unwrap();
        let outside = f.home.parent().unwrap().join("elsewhere");
        std::fs::create_dir_all(&outside).unwrap();
        if let Err(why) = make_link(&outside, &f.home.join("Documents/link")) {
            skipped("unsafe_folders_are_refused (the link)", &why);
        }
        std::fs::write(f.home.join("Documents/file.txt"), "x").unwrap();
        let (lib, data) = (format!("~/{LIB}"), format!("~/{DATA_REL}"));
        for bad in [
            "~",
            "~/",
            "~/.ssh",
            lib.as_str(),
            data.as_str(),
            "~/Documents",
            "~/Desktop",
            "~/Documents/proj/.git",
            "~/Documents/link",
            "~/Documents/file.txt",
            "~/Documents/missing",
            "/etc",
            "/",
            "~/../x",
        ] {
            let r = f.tool.call(json!({"path": bad}), &ctx(&f, 1)).await;
            assert!(r.is_err(), "{bad}: {r:?}");
        }
        assert!(f.state.get().is_none());
        // A folder that holds Emily's data is not allowed either.
        let tmp = TempDir::new("project-data");
        let root = canonicalize(tmp.path()).unwrap();
        let home = root.join("h");
        let data = home.join("Documents/proj/emily-data");
        std::fs::create_dir_all(&data).unwrap();
        let env = FileEnv::new(&home, &[data], root.join("b"));
        assert!(validate_project(&home.join("Documents/proj"), &env).is_err());
        assert!(validate_project(&home.join("Documents"), &env).is_err());
        assert!(validate_project(&root, &env).is_err());
    }

    #[tokio::test]
    async fn the_folder_is_checked_again_after_the_yes() {
        let f = fx();
        let dir = f.home.join("Documents/proj");
        std::fs::create_dir_all(&dir).unwrap();
        f.tool
            .call(json!({"path": "~/Documents/proj"}), &ctx(&f, 1))
            .await
            .unwrap();
        // Replaced by a link out of home before the yes.
        std::fs::remove_dir(&dir).unwrap();
        let outside = f.home.parent().unwrap().join("elsewhere2");
        std::fs::create_dir_all(&outside).unwrap();
        if let Err(why) = make_link(&outside, &dir) {
            skipped("the_folder_is_checked_again_after_the_yes", &why);
        }
        match yes(&f, 2).await {
            Resolution::Ran(t) => assert!(!t.contains("now working"), "{t}"),
            other => panic!("{other:?}"),
        }
        assert!(f.state.get().is_none());
    }

    #[tokio::test]
    async fn file_tools_follow_the_project_and_moves_ask() {
        use super::super::file_ops::{EditFile, MoveFile};
        let f = fx();
        let proj = f.home.join("Documents/proj");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("a.txt"), "hello").unwrap();
        // The agent builds the context from the project state.
        f.state.set(proj.clone());
        let mut c = test_ctx(&f.state.get().unwrap());
        c.confirm = Some(Arc::clone(&f.reg));
        c.user_turn = 5;
        // Edits happen at once.
        let out = EditFile(f.ops.clone())
            .call(
                json!({"path": "a.txt", "find": "hello", "replace": "bye"}),
                &c,
            )
            .await
            .unwrap();
        assert!(out.starts_with("Edited line 1 of a.txt"), "{out}");
        assert_eq!(std::fs::read_to_string(proj.join("a.txt")).unwrap(), "bye");
        // A rename asks.
        let out = MoveFile(f.ops.clone())
            .call(json!({"from": "a.txt", "to": "b.txt"}), &c)
            .await
            .unwrap();
        assert!(out.starts_with("Staged"), "{out}");
        assert!(proj.join("a.txt").exists() && !proj.join("b.txt").exists());
        // Without a project (the normal workspace) a rename inside it is at once, as before.
        f.state.clear();
        std::fs::write(f.ws.join("m.txt"), "x").unwrap();
        let c2 = ctx(&f, 9);
        let out = MoveFile(f.ops.clone())
            .call(json!({"from": "m.txt", "to": "n.txt"}), &c2)
            .await
            .unwrap();
        assert!(out.starts_with("Moved"), "{out}");
    }

    #[tokio::test]
    async fn in_trust_mode_the_project_is_set_at_once_and_still_validated() {
        let f = fx();
        std::fs::create_dir_all(f.home.join("Documents/emily")).unwrap();
        let trusting = |turn| crate::testutil::with_trust(ctx(&f, turn), true);
        let out = f
            .tool
            .call(json!({"path": "~/Documents/emily"}), &trusting(1))
            .await
            .unwrap();
        assert!(
            out.starts_with("Done: now working in ~/Documents/emily"),
            "{out}"
        );
        assert_eq!(f.state.get().unwrap(), f.home.join("Documents/emily"));
        assert!(f.reg.question().is_none());
        // Protected folders are still refused.
        assert!(
            f.tool
                .call(json!({"path": "~/.ssh"}), &trusting(2))
                .await
                .is_err()
        );
        // After outside content was read this turn it asks, and says why.
        std::fs::create_dir_all(f.home.join("Documents/other2")).unwrap();
        let c = trusting(3);
        c.note_taint("web_search");
        let out = f
            .tool
            .call(json!({"path": "~/Documents/other2"}), &c)
            .await
            .unwrap();
        assert!(
            out.starts_with("Staged for the user's confirmation:"),
            "{out}"
        );
        assert!(
            out.contains("asking because I just read a web page"),
            "{out}"
        );
        assert_eq!(f.state.get().unwrap(), f.home.join("Documents/emily"));
    }
}
