//! Shared test helpers: temp dirs, a tool context and a scripted fake provider.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use emily_llm::{ChatRequest, EventStream, LlmError, LlmProvider, StreamEvent};
use futures::StreamExt;
use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use crate::tools::ToolContext;

/// A temp directory removed on drop.
pub(crate) struct TempDir(PathBuf);

impl TempDir {
    pub(crate) fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        // `EMILY_TEST_TMP` overrides the base: on Windows the system temp folder is inside
        // `~\AppData`, a protected place, so tests whose tools check the real home folder rules
        // (deep_work, task) need a base outside it. CI sets it.
        let base = std::env::var_os("EMILY_TEST_TMP")
            .filter(|b| !b.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!(
            "emily-agent-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A tool context rooted at `workspace` with default config.
pub(crate) fn test_ctx(workspace: &Path) -> ToolContext {
    ToolContext {
        workspace: workspace.to_path_buf(),
        http: reqwest::Client::new(),
        config: Arc::new(emily_core::Config::default()),
        cancel: CancellationToken::new(),
        recent_history: Arc::new(Vec::new()),
        user_text: Arc::from(""),
        user_turn: 0,
        stt_confidence: None,
        progress: None,
        confirm: Some(Arc::new(crate::confirm::ConfirmRegistry::new())),
        taint: Arc::default(),
        prior_taint: Arc::default(),
        prior_private: false,
    }
}

/// `ctx` with trust mode (`agent.trust`) switched on or off.
pub(crate) fn with_trust(mut ctx: ToolContext, on: bool) -> ToolContext {
    let mut cfg = (*ctx.config).clone();
    cfg.agent.trust = on;
    ctx.config = Arc::new(cfg);
    ctx
}

/// One scripted model response.
pub(crate) struct Reply {
    pub events: Vec<Result<StreamEvent, LlmError>>,
    /// After yielding `events`, never finish (simulates a stalled stream).
    pub hang: bool,
}

impl Reply {
    pub(crate) fn ok(events: Vec<StreamEvent>) -> Self {
        Self {
            events: events.into_iter().map(Ok).collect(),
            hang: false,
        }
    }
    pub(crate) fn hanging(events: Vec<StreamEvent>) -> Self {
        Self {
            events: events.into_iter().map(Ok).collect(),
            hang: true,
        }
    }
}

type Responder = dyn Fn(usize, &ChatRequest) -> Reply + Send + Sync;

/// A provider that answers from a closure and records every request.
pub(crate) struct ScriptedProvider {
    responder: Box<Responder>,
    pub requests: Mutex<Vec<ChatRequest>>,
}

impl ScriptedProvider {
    pub(crate) fn new(
        f: impl Fn(usize, &ChatRequest) -> Reply + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            responder: Box::new(f),
            requests: Mutex::new(Vec::new()),
        })
    }

    /// Replies popped in order; panics (in the stream call) when exhausted.
    pub(crate) fn sequence(replies: Vec<Reply>) -> Arc<Self> {
        let queue = Mutex::new(replies.into_iter().map(Some).collect::<VecDeque<_>>());
        Self::new(move |_, _| {
            queue
                .lock()
                .expect("script lock")
                .pop_front()
                .flatten()
                .expect("scripted provider ran out of replies")
        })
    }

    pub(crate) fn requests(&self) -> Vec<ChatRequest> {
        self.requests.lock().expect("requests lock").clone()
    }
}

impl LlmProvider for ScriptedProvider {
    fn stream(&self, request: ChatRequest) -> BoxFuture<'_, Result<EventStream, LlmError>> {
        let n = {
            let mut reqs = self.requests.lock().expect("requests lock");
            reqs.push(request.clone());
            reqs.len() - 1
        };
        let reply = (self.responder)(n, &request);
        Box::pin(async move {
            let head = futures::stream::iter(reply.events);
            let stream: EventStream = if reply.hang {
                head.chain(futures::stream::pending()).boxed()
            } else {
                head.boxed()
            };
            Ok(stream)
        })
    }

    fn id(&self) -> &str {
        "scripted"
    }
}

// ---- platform helpers for tests that start programs or make links ---------------------------

/// Records a fact about this test run: printed, and appended to the file named by
/// `EMILY_CI_FACTS` when set (CI shows those lines as notices, so a skipped check is seen even
/// though the test passes).
pub(crate) fn ci_fact(text: &str) {
    use std::io::Write;
    println!("CI-FACT: {text}");
    if let Some(path) = std::env::var_os("EMILY_CI_FACTS").filter(|p| !p.is_empty())
        && let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let _ = writeln!(f, "{}", text.replace(['\n', '\r'], " "));
    }
}

/// Says that `test` skipped (part of) its check, and why. Never a silent pass.
pub(crate) fn skipped(test: &str, why: &str) {
    ci_fact(&format!("{test} skipped: {why}"));
}

/// A POSIX shell for test scripts: `/bin/sh`; on Windows the `sh.exe` of Git for Windows (on
/// every CI runner and on any PC that has git). `None` when there is none.
pub(crate) fn posix_sh() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        Some(PathBuf::from("/bin/sh"))
    }
    #[cfg(windows)]
    {
        let mut places = Vec::new();
        for var in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
            if let Some(base) = std::env::var_os(var).filter(|b| !b.is_empty()) {
                let git = PathBuf::from(base).join("Git");
                places.push(git.join("bin").join("sh.exe"));
                places.push(git.join("usr").join("bin").join("sh.exe"));
            }
        }
        places.into_iter().find(|p| p.is_file())
    }
}

/// A program that runs `script` in [`posix_sh`] and ignores one more argument appended by the
/// caller (a coding agent's task): `[sh, -c, script, sh]`.
pub(crate) fn sh_program(script: &str) -> Option<Vec<String>> {
    let sh = posix_sh()?;
    Some(vec![
        sh.to_string_lossy().into_owned(),
        "-c".into(),
        script.into(),
        "sh".into(),
    ])
}

/// A program that sleeps for the number of seconds given as its last argument (appended by the
/// caller): `/bin/sleep`; on Windows `Start-Sleep` in Windows PowerShell.
pub(crate) fn sleeper() -> Vec<String> {
    #[cfg(unix)]
    {
        vec!["/bin/sleep".into()]
    }
    #[cfg(windows)]
    {
        vec![
            windows_powershell(),
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            "Start-Sleep".into(),
        ]
    }
}

/// A program that prints `text` (one word: `cmd.exe`'s `echo` would print the quotes around
/// several) and exits with status 0: `/bin/echo`; on Windows `cmd.exe`'s `echo`.
pub(crate) fn printer(text: &str) -> Vec<String> {
    #[cfg(unix)]
    {
        vec!["/bin/echo".into(), text.into()]
    }
    #[cfg(windows)]
    {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        vec![
            format!("{root}\\System32\\cmd.exe"),
            "/d".into(),
            "/c".into(),
            "echo".into(),
            text.into(),
        ]
    }
}

/// Windows PowerShell 5.1, found under `SystemRoot` (never through `PATH`).
#[cfg(windows)]
pub(crate) fn windows_powershell() -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    format!("{root}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe")
}

/// What [`make_link`] made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinkKind {
    Symlink,
    /// An NTFS junction (Windows, folders only): made when a symlink is not allowed.
    #[cfg_attr(not(windows), allow(dead_code))]
    Junction,
}

/// Makes `link` point to `target` (which should exist, so its kind is known). Unix: a
/// symlink. Windows: a symlink when allowed (Developer Mode or an administrator), otherwise a
/// junction for a folder; a file link without that right is an error saying why, and the
/// caller skips that check with [`skipped`].
pub(crate) fn make_link(target: &Path, link: &Path) -> Result<LinkKind, String> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
            .map(|()| LinkKind::Symlink)
            .map_err(|e| format!("could not make a symlink: {e}"))
    }
    #[cfg(windows)]
    {
        let is_dir = target.is_dir();
        let made = if is_dir {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        };
        match made {
            Ok(()) => Ok(LinkKind::Symlink),
            Err(e) if !is_dir => Err(format!(
                "this account may not make file symlinks ({e}); Developer Mode or an \
                 administrator is needed"
            )),
            Err(_) => {
                let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
                let out = std::process::Command::new(format!("{root}\\System32\\cmd.exe"))
                    .args(["/d", "/c", "mklink", "/J"])
                    .arg(link)
                    .arg(target)
                    .output()
                    .map_err(|e| format!("could not start mklink: {e}"))?;
                if out.status.success() {
                    Ok(LinkKind::Junction)
                } else {
                    Err(format!(
                        "neither a symlink nor a junction could be made: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ))
                }
            }
        }
    }
}
