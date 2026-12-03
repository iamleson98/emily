//! The sandbox behind `run_check`: the environment a check gets, the `sandbox-exec` profile, and
//! the process runner that stops everything a check started.
//!
//! The profile starts from `(deny default)` (like the Codex seatbelt base policy): processes may
//! start and signal each other inside the sandbox, system folders and the project's toolchains
//! can be read, only the workspace and a private temp folder can be written, and there is no
//! network, no Apple events, no launch services, no keychain.
//!
//! Only macOS has a runner today ([`SandboxRunner`] refuses elsewhere), so on other systems the
//! environment, profile and process code here is unused until the Windows sandbox lands
//! (docs/plans/windows-parity.md, Batch 4).
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use super::run_check::{End, RunOutput};

/// Bytes of output kept from the start, and (twice) from the end, while a check runs.
const CAPTURE_HEAD_BYTES: usize = 256 * 1024;
const CAPTURE_TAIL_BYTES: usize = 256 * 1024;
/// How long to wait for the output readers once the process is gone.
const DRAIN_GRACE: Duration = Duration::from_secs(2);
/// How often the process tree is looked at while a check runs.
const TREE_POLL: Duration = Duration::from_millis(150);

/// `PATH` entries put in front of the inherited one (Homebrew on Apple silicon and Intel).
const PATH_PREFIX: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/local/go/bin";
const DEFAULT_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

// ---------------------------------------------------------------------------------------------
// The environment
// ---------------------------------------------------------------------------------------------

/// Variables a check may inherit. Everything else (keys, tokens, `AWS_*`, `GITHUB_*`, library
/// injection like `DYLD_*`, Emily's own settings) is left out, because a list of what to keep
/// cannot miss a secret with an unusual name.
const KEPT_VARS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "LANG",
    "LANGUAGE",
    "TZ",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "RUST_BACKTRACE",
    "GOPATH",
    "GOROOT",
    "NVM_DIR",
    "NVM_BIN",
    "PYENV_ROOT",
    "PYENV_VERSION",
    "VIRTUAL_ENV",
    "BUN_INSTALL",
    "JAVA_HOME",
    "DEVELOPER_DIR",
    "SDKROOT",
    "MACOSX_DEPLOYMENT_TARGET",
];

/// Whether a check may inherit the environment variable `name`.
pub(crate) fn is_kept_var(name: &str) -> bool {
    KEPT_VARS.contains(&name) || name.starts_with("LC_")
}

/// `vars` reduced to the ones in [`KEPT_VARS`] (and `LC_*`).
pub(crate) fn scrub_env(vars: Vec<(String, String)>) -> Vec<(String, String)> {
    vars.into_iter().filter(|(k, _)| is_kept_var(k)).collect()
}

/// The newest `~/.nvm/versions/node/*/bin`, when nvm is used.
fn nvm_bin(home: &str) -> Option<String> {
    let dir = Path::new(home).join(".nvm/versions/node");
    let mut versions: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    versions.sort();
    versions
        .pop()
        .map(|v| v.join("bin").to_string_lossy().into_owned())
}

/// The environment a check runs with: the kept variables, a `PATH` that finds the usual
/// developer tools, `TMPDIR` and the caches in the run's private folder `private`, and settings
/// that keep tools quiet, non-interactive and offline.
pub(crate) fn check_env(inherited: Vec<(String, String)>, private: &Path) -> Vec<(String, String)> {
    let mut env: BTreeMap<String, String> = scrub_env(inherited).into_iter().collect();
    let mut front = Vec::new();
    if let Some(home) = env.get("HOME") {
        front.push(format!("{home}/.cargo/bin"));
        front.push(format!("{home}/go/bin"));
        front.push(format!("{home}/.bun/bin"));
        front.push(format!("{home}/.local/bin"));
        front.push(format!("{home}/.pyenv/shims"));
        front.extend(nvm_bin(home));
    }
    let existing = match env.get("PATH") {
        Some(p) if !p.is_empty() => p.clone(),
        _ => DEFAULT_PATH.to_owned(),
    };
    front.push(PATH_PREFIX.to_owned());
    front.push(existing);
    env.insert("PATH".into(), front.join(":"));
    // A Go build cache that survives between runs (see `GO_CACHE_BELOW_HOME`).
    if let Some(home) = env.get("HOME") {
        let cache = format!("{home}/{GO_CACHE_BELOW_HOME}");
        env.insert("GOCACHE".into(), cache);
    }
    let p = private.to_string_lossy();
    for (k, v) in [
        ("TMPDIR", format!("{p}/")),
        ("TEMP", p.to_string()),
        ("TMP", p.to_string()),
        ("XDG_CACHE_HOME", format!("{p}/cache")),
        ("PIP_CONFIG_FILE", "/dev/null".into()),
        ("NPM_CONFIG_USERCONFIG", "/dev/null".into()),
        ("GIT_CONFIG_GLOBAL", "/dev/null".into()),
        ("npm_config_cache", format!("{p}/npm")),
        ("PIP_CACHE_DIR", format!("{p}/pip")),
        ("CLANG_MODULE_CACHE_PATH", format!("{p}/clang")),
        ("NO_COLOR", "1".into()),
        ("CI", "true".into()),
        ("CARGO_TERM_COLOR", "never".into()),
        ("CARGO_NET_OFFLINE", "true".into()),
        ("GOPROXY", "off".into()),
        ("GOTOOLCHAIN", "local".into()),
        ("GIT_TERMINAL_PROMPT", "0".into()),
        ("PIP_NO_INPUT", "1".into()),
        ("PIP_DISABLE_PIP_VERSION_CHECK", "1".into()),
        ("NO_UPDATE_NOTIFIER", "1".into()),
        ("NPM_CONFIG_UPDATE_NOTIFIER", "false".into()),
        ("DENO_NO_UPDATE_CHECK", "1".into()),
        ("DOTNET_NOLOGO", "1".into()),
        ("DOTNET_CLI_TELEMETRY_OPTOUT", "1".into()),
    ] {
        env.insert(k.into(), v);
    }
    // Python bytecode is not written into the project.
    env.insert("PYTHONDONTWRITEBYTECODE".into(), "1".into());
    env.into_iter().collect()
}

// ---------------------------------------------------------------------------------------------
// The profile
// ---------------------------------------------------------------------------------------------

/// What the sandbox profile needs to know about the machine.
#[derive(Debug, Clone)]
pub(crate) struct SandboxPaths {
    /// The workspace (canonical): the one place, besides `private`, that may be written.
    pub workspace: PathBuf,
    /// The home folder (canonical).
    pub home: PathBuf,
    /// This run's private temp folder (canonical).
    pub private: PathBuf,
}

/// System folders every tool needs to read.
const SYSTEM_READ: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/System",
    "/Library",
    "/Applications",
    "/opt",
    "/etc",
    "/private/etc",
    "/dev",
    "/private/var/db",
    "/private/var/select",
    "/var/db",
];

/// Folders below home that hold toolchains and package caches: readable, never writable.
const TOOLCHAINS_BELOW_HOME: &[&str] = &[
    ".cargo",
    ".rustup",
    "go",
    ".npm",
    ".nvm",
    ".pyenv",
    ".bun",
    ".local/bin",
    "Library/Developer/Toolchains",
    "Library/Python",
    GO_CACHE_BELOW_HOME,
];

/// The Go build cache the checks share, in Emily's own cache folder: the one place besides the
/// workspace and the private temp folder where a check may write. A cold Go build compiles the
/// standard library again (minutes); this keeps it warm.
pub(crate) const GO_CACHE_BELOW_HOME: &str = "Library/Caches/emily/check-go-build";

/// Credentials and private data below home: unreadable even inside a toolchain folder.
const CREDENTIALS_BELOW_HOME: &[&str] = &[
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".npmrc",
    ".pypirc",
    ".netrc",
    ".ssh",
    ".aws",
    ".gnupg",
    ".docker",
    ".kube",
    ".config/gh",
    ".config/emily",
    ".claude",
    ".claude.json",
    ".local/share/keyrings",
    "Library/Keychains",
    "Library/Messages",
    "Library/Mail",
    "Library/Cookies",
    "Library/Application Support/emily",
    "Library/Application Support/javis",
];

/// Project marker files cargo, go and others look for in the folders above the workspace.
const ANCESTOR_FILES: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    ".cargo/config.toml",
    ".cargo/config",
    "go.work",
    "go.mod",
    "package.json",
    "pyproject.toml",
];

/// Mach services compilers and runtimes need (name lookups, logging, certificates). Launch
/// services, the pasteboard and the security server are not among them.
const MACH_SERVICES: &[&str] = &[
    "com.apple.system.opendirectoryd.libinfo",
    "com.apple.system.logger",
    "com.apple.logd",
    "com.apple.logd.events",
    "com.apple.system.notification_center",
    "com.apple.FSEvents",
    "com.apple.fseventsd",
];

/// Services that stay refused whatever else is allowed.
const REFUSED_MACH_SERVICES: &[&str] = &[
    "com.apple.coreservices.launchservicesd",
    "com.apple.lsd.mapdb",
    "com.apple.lsd.modifydb",
    "com.apple.lsd.open",
    "com.apple.pasteboard.1",
    "com.apple.SecurityServer",
    "com.apple.securityd",
    "com.apple.secd",
    "com.apple.security.agent",
];

/// A string for the sandbox profile language: quoted, with `\` and `"` escaped.
pub(crate) fn sbpl_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `s` as a regular expression that matches it literally, for a profile `(regex #"...")`.
fn regex_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if "\\^$.|?*+()[]{}".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The `sandbox-exec` profile for `p`. Later rules win over earlier ones.
pub(crate) fn sandbox_profile(p: &SandboxPaths) -> String {
    let q = |path: &Path| sbpl_quote(&path.to_string_lossy());
    let mut s = String::from("(version 1)\n(deny default)\n");
    s.push_str(";; Programs may start, and signal each other inside the sandbox.\n");
    s.push_str("(allow process-exec)\n(allow process-fork)\n");
    s.push_str(
        "(allow signal (target same-sandbox))\n(allow process-info* (target same-sandbox))\n",
    );
    s.push_str("(allow sysctl-read)\n(allow file-read-metadata)\n(allow ipc-posix-sem)\n");
    s.push_str(";; The few system services compilers and runtimes ask.\n(allow mach-lookup\n");
    for name in MACH_SERVICES {
        s.push_str(&format!("  (global-name {})\n", sbpl_quote(name)));
    }
    s.push_str(")\n");

    s.push_str(";; No network at all (not even local unix sockets).\n(deny network*)\n");

    s.push_str(";; Reading: the system, then the workspace and the toolchains. The rest of the\n");
    s.push_str(";; home folder is closed.\n(allow file-read*\n  (literal \"/\")\n");
    for dir in SYSTEM_READ {
        s.push_str(&format!("  (subpath {})\n", sbpl_quote(dir)));
    }
    s.push_str(")\n");
    s.push_str(&format!("(deny file-read* (subpath {}))\n", q(&p.home)));
    s.push_str("(allow file-read*\n");
    s.push_str(&format!("  (subpath {})\n", q(&p.workspace)));
    s.push_str(&format!("  (subpath {})\n", q(&p.private)));
    for rel in TOOLCHAINS_BELOW_HOME {
        s.push_str(&format!("  (subpath {})\n", q(&p.home.join(rel))));
    }
    // Python's user packages: version folders below `~/.local/lib`.
    s.push_str(&format!(
        "  (regex #\"^{}/\\.local/lib/python[^/]*(/|$)\")\n",
        regex_literal(&p.home.to_string_lossy())
    ));
    // The folders above the workspace: only the project marker files cargo and go look for (the
    // folders themselves can be looked at by name, not listed).
    for ancestor in p.workspace.ancestors().skip(1) {
        if !ancestor.starts_with(&p.home) || ancestor == p.home {
            break;
        }
        for name in ANCESTOR_FILES {
            s.push_str(&format!("  (literal {})\n", q(&ancestor.join(name))));
        }
    }
    s.push_str(")\n");
    s.push_str(";; Credentials stay closed, even inside a toolchain folder.\n(deny file-read*\n");
    for rel in CREDENTIALS_BELOW_HOME {
        s.push_str(&format!("  (subpath {})\n", q(&p.home.join(rel))));
    }
    s.push_str(")\n");

    s.push_str(";; Writing only to the workspace and this run's private temp folder.\n");
    s.push_str("(allow file-write*\n");
    s.push_str(&format!("  (subpath {})\n", q(&p.workspace)));
    s.push_str(&format!("  (subpath {})\n", q(&p.private)));
    s.push_str(&format!(
        "  (subpath {})\n",
        q(&p.home.join(GO_CACHE_BELOW_HOME))
    ));
    for dev in ["/dev/null", "/dev/zero", "/dev/dtracehelper", "/dev/tty"] {
        s.push_str(&format!("  (literal {})\n", sbpl_quote(dev)));
    }
    s.push_str(")\n");
    s.push_str(
        ";; Git data runs outside this sandbox later (hooks, config): never writable, not\n",
    );
    s.push_str(";; renamable, in the workspace or in a repository inside it.\n");
    s.push_str(&format!(
        "(deny file-write* (subpath {}) (regex #\"^{}(/.*)?/\\.git(/|$)\"))\n",
        q(&p.workspace.join(".git")),
        regex_literal(&p.workspace.to_string_lossy())
    ));

    s.push_str(";; Never available, whatever else is allowed above.\n");
    s.push_str("(deny appleevent-send)\n(deny job-creation)\n(deny mach-lookup\n");
    for name in REFUSED_MACH_SERVICES {
        s.push_str(&format!("  (global-name {})\n", sbpl_quote(name)));
    }
    s.push_str(")\n");
    s
}

// ---------------------------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct Capture {
    head: Vec<u8>,
    tail: Vec<u8>,
}

impl Capture {
    fn push(&mut self, chunk: &[u8]) {
        let room = CAPTURE_HEAD_BYTES.saturating_sub(self.head.len());
        let (a, b) = chunk.split_at(room.min(chunk.len()));
        self.head.extend_from_slice(a);
        if !b.is_empty() {
            self.tail.extend_from_slice(b);
            if self.tail.len() > CAPTURE_TAIL_BYTES * 2 {
                let cut = self.tail.len() - CAPTURE_TAIL_BYTES;
                self.tail.drain(..cut);
            }
        }
    }

    fn text(&self) -> String {
        let mut bytes = self.head.clone();
        bytes.extend_from_slice(&self.tail);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

async fn pump<R: tokio::io::AsyncRead + Unpin>(mut reader: R, capture: Arc<Mutex<Capture>>) {
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => capture
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(&buf[..n]),
        }
    }
}

/// A process as `ps` lists it: its number, its parent, and when it started (the start time tells
/// a process from a later one that got the same number).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub start: String,
}

/// Processes from `ps -axo pid=,ppid=,lstart=`.
pub(crate) fn parse_ps(text: &str) -> Vec<Proc> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let pid = it.next()?.parse().ok()?;
            let ppid = it.next()?.parse().ok()?;
            let start = it.collect::<Vec<_>>().join(" ");
            Some(Proc { pid, ppid, start })
        })
        .collect()
}

/// Every process in `table` that descends from one of `roots` (the roots excluded).
pub(crate) fn descendants(table: &[Proc], roots: &HashSet<u32>) -> Vec<Proc> {
    let mut found: Vec<Proc> = Vec::new();
    loop {
        let before = found.len();
        for p in table {
            let child_of_known = roots.contains(&p.ppid) || found.iter().any(|f| f.pid == p.ppid);
            if child_of_known && !roots.contains(&p.pid) && !found.iter().any(|f| f.pid == p.pid) {
                found.push(p.clone());
            }
        }
        if found.len() == before {
            return found;
        }
    }
}

async fn process_table() -> Vec<Proc> {
    let out = tokio::process::Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid=,lstart="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await;
    out.map(|o| parse_ps(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default()
}

/// SIGKILL these pids (the crate forbids `unsafe`, so this goes through `kill(1)`).
fn kill_numbers(pids: &[u32]) {
    if pids.is_empty() {
        return;
    }
    let mut cmd = std::process::Command::new("/bin/kill");
    cmd.arg("-KILL").arg("--");
    for pid in pids {
        cmd.arg(pid.to_string());
    }
    let _ = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// What a run has seen start below it: pid and start time.
pub(crate) type Seen = Arc<Mutex<HashMap<u32, String>>>;

/// SIGKILL the recorded processes that are still the same ones (same pid and start time): a
/// pid that has since been given to another process is left alone.
pub(crate) fn kill_recorded(seen: &Seen) {
    let recorded: Vec<(u32, String)> = seen
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(p, s)| (*p, s.clone()))
        .collect();
    if recorded.is_empty() {
        return;
    }
    // Synchronous on purpose: this also runs from a destructor.
    let table = std::process::Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid=,lstart="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|o| parse_ps(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default();
    let alive: Vec<u32> = recorded
        .iter()
        .filter(|(pid, start)| table.iter().any(|p| p.pid == *pid && p.start == *start))
        .map(|(pid, _)| *pid)
        .collect();
    kill_numbers(&alive);
}

/// Stops everything a run started when dropped (a cancelled future, a panic): the process
/// group, the recorded descendants, and the process-tree poller.
struct GroupGuard {
    pgid: Option<u32>,
    seen: Seen,
    tracker: Option<tokio::task::JoinHandle<()>>,
    armed: AtomicBool,
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if let Some(t) = &self.tracker {
            t.abort();
        }
        if self.armed.load(Ordering::Relaxed) {
            super::run_command::kill_group(self.pgid);
            kill_recorded(&self.seen);
        }
    }
}

/// Run `cmd` (with `stdin` written to it, if any) in its own process group with output captured,
/// until it ends, `timeout` passes or `cancel` fires. Afterwards everything it started is
/// stopped: the process group, and every process seen below it while it ran (a daemon that left
/// the group is still found by its parent chain).
pub(crate) async fn run_process_with(
    mut cmd: tokio::process::Command,
    timeout: Duration,
    cancel: &CancellationToken,
    stdin: Option<Vec<u8>>,
) -> Result<RunOutput, String> {
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(super::CREATE_NO_WINDOW);
    let program = cmd.as_std().get_program().to_string_lossy().into_owned();
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("could not start `{program}`: {e}"))?;
    let root = child.id();
    let seen: Seen = Arc::default();
    // Remember every process that descends from the program while it runs.
    let tracker = root.map(|root| {
        let seen = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(TREE_POLL).await;
                record_descendants(&seen, root).await;
            }
        })
    });
    let mut guard = GroupGuard {
        pgid: root,
        seen: Arc::clone(&seen),
        tracker,
        armed: AtomicBool::new(true),
    };
    if let (Some(data), Some(mut pipe)) = (stdin, child.stdin.take()) {
        tokio::spawn(async move {
            let _ = pipe.write_all(&data).await;
            // Closing the pipe tells the program the input has ended.
        });
    }
    let capture = Arc::new(Mutex::new(Capture::default()));
    let mut readers = Vec::new();
    if let Some(out) = child.stdout.take() {
        readers.push(tokio::spawn(pump(out, Arc::clone(&capture))));
    }
    if let Some(err) = child.stderr.take() {
        readers.push(tokio::spawn(pump(err, Arc::clone(&capture))));
    }
    let end = tokio::select! {
        biased;
        _ = cancel.cancelled() => End::Cancelled,
        r = tokio::time::timeout(timeout, child.wait()) => match r {
            Ok(Ok(status)) => End::Exit(status.code()),
            Ok(Err(e)) => {
                return Err(format!("waiting for `{program}` failed: {e}"));
            }
            Err(_) => End::TimedOut,
        },
    };
    if let Some(t) = guard.tracker.take() {
        t.abort();
    }
    // Always: the program may have left helpers behind.
    super::run_command::kill_group(guard.pgid);
    if !matches!(end, End::Exit(_)) {
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
    // One last look: processes that started since the last poll.
    if let Some(root) = root {
        record_descendants(&seen, root).await;
    }
    let sweep = Arc::clone(&seen);
    let _ = tokio::task::spawn_blocking(move || kill_recorded(&sweep)).await;
    let drained = tokio::time::timeout(DRAIN_GRACE, async {
        for r in readers.iter_mut() {
            let _ = r.await;
        }
    })
    .await
    .is_ok();
    if !drained {
        for r in &readers {
            r.abort();
        }
    }
    // Again, now that the output is drained: something may have started while it was.
    super::run_command::kill_group(guard.pgid);
    let sweep = Arc::clone(&seen);
    let _ = tokio::task::spawn_blocking(move || kill_recorded(&sweep)).await;
    guard.armed.store(false, Ordering::Relaxed);
    let output = capture.lock().unwrap_or_else(|e| e.into_inner()).text();
    Ok(RunOutput { end, output })
}

/// Add the processes now below `root` (or below anything already recorded) to `seen`.
async fn record_descendants(seen: &Seen, root: u32) {
    let table = process_table().await;
    let mut known = seen.lock().unwrap_or_else(|e| e.into_inner());
    let mut roots: HashSet<u32> = known.keys().copied().collect();
    roots.insert(root);
    for p in descendants(&table, &roots) {
        known.entry(p.pid).or_insert(p.start);
    }
}

/// Stop every process whose environment, command line or folder names `private` (the run's
/// private temp folder): a program that double-forked away from its parent chain still carries
/// `TMPDIR` in its environment. Only processes of this user are listed by `ps -E`.
pub(crate) fn sweep_private(private: &Path) {
    let needle = private.to_string_lossy().into_owned();
    let Ok(out) = std::process::Command::new("/bin/ps")
        .args(["-axEww", "-o", "pid=,lstart=,command="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return;
    };
    let own = std::process::id();
    let pids: Vec<u32> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.contains(&needle))
        .filter_map(|l| l.split_whitespace().next()?.parse().ok())
        .filter(|p| *p != own)
        .collect();
    kill_numbers(&pids);
}

/// [`run_process_with`] without input.
pub(crate) async fn run_process(
    cmd: tokio::process::Command,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<RunOutput, String> {
    run_process_with(cmd, timeout, cancel, None).await
}

// ---------------------------------------------------------------------------------------------
// The runner
// ---------------------------------------------------------------------------------------------

use async_trait::async_trait;

use super::check_plan::Plan;
use super::run_check::CheckRunner;

/// Runs checks under `sandbox-exec` (macOS). Elsewhere it refuses: nothing runs unsandboxed.
pub struct SandboxRunner;

#[cfg(target_os = "macos")]
const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";
/// How long the sandbox probe may take.
#[cfg(target_os = "macos")]
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// A private temp folder for one run, removed when dropped.
#[cfg(target_os = "macos")]
struct PrivateDir(PathBuf);

#[cfg(target_os = "macos")]
impl PrivateDir {
    fn create() -> std::io::Result<Self> {
        use std::sync::atomic::AtomicU32;
        static N: AtomicU32 = AtomicU32::new(0);
        let base = super::platform_paths::canonicalize(&std::env::temp_dir())?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let dir = base.join(format!(
            "emily-check-{}-{}-{nanos}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(super::platform_paths::canonicalize(&dir)?))
    }
}

#[cfg(target_os = "macos")]
impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[async_trait]
impl CheckRunner for SandboxRunner {
    #[cfg(target_os = "macos")]
    async fn run(&self, plan: &Plan, cancel: &CancellationToken) -> Result<RunOutput, String> {
        use super::platform_paths::canonicalize;
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .ok_or("the home folder is unknown, so the sandbox cannot be set up")?;
        let private = PrivateDir::create()
            .map_err(|e| format!("a private temp folder could not be made: {e}"))?;
        // The shared Go cache: made here (outside the sandbox) so the profile can name it.
        let _ = std::fs::create_dir_all(home.join(GO_CACHE_BELOW_HOME));
        let profile = sandbox_profile(&SandboxPaths {
            workspace: plan.workspace.clone(),
            home: canonicalize(&home).unwrap_or(home),
            private: private.0.clone(),
        });
        // The sandbox must really apply (it cannot nest inside another sandbox): probe it with
        // a harmless program first. A check never runs unsandboxed.
        let mut probe = tokio::process::Command::new(SANDBOX_EXEC);
        probe.arg("-p").arg(&profile).arg("/usr/bin/true");
        match run_process(probe, PROBE_TIMEOUT, cancel).await {
            Ok(RunOutput {
                end: End::Exit(Some(0)),
                ..
            }) => {}
            Ok(RunOutput {
                end: End::Cancelled,
                ..
            }) => {
                return Ok(RunOutput {
                    end: End::Cancelled,
                    output: String::new(),
                });
            }
            Ok(other) => {
                return Err(format!(
                    "the sandbox could not be applied ({}), so the check was not run; it never \
                     runs without the sandbox",
                    super::coding_agent::tail_chars(other.output.trim(), 200)
                ));
            }
            Err(e) => {
                return Err(format!(
                    "the sandbox is not available ({e}), so the check was not run; it never runs \
                     without the sandbox"
                ));
            }
        }
        let inherited: Vec<(String, String)> = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        let mut cmd = tokio::process::Command::new(SANDBOX_EXEC);
        cmd.arg("-p")
            .arg(profile)
            .arg(&plan.program)
            .args(&plan.args)
            .current_dir(&plan.cwd)
            .env_clear()
            .envs(check_env(inherited, &private.0));
        let run = run_process_with(cmd, plan.timeout, cancel, plan.stdin.clone()).await;
        // Whatever escaped the process tree still carries the private folder in its environment.
        let swept = private.0.clone();
        let _ = tokio::task::spawn_blocking(move || sweep_private(&swept)).await;
        let run = run?;
        // `sandbox-exec` itself reports a program it could not find (exit status 71).
        if run.end == End::Exit(Some(71)) && run.output.contains("execvp() of") {
            return Err(format!(
                "`{}` is not installed (or not on the PATH), so the check was not run",
                plan.program.rsplit('/').next().unwrap_or(&plan.program)
            ));
        }
        Ok(run)
    }

    #[cfg(not(target_os = "macos"))]
    async fn run(&self, _plan: &Plan, _cancel: &CancellationToken) -> Result<RunOutput, String> {
        Err(
            "checks need the macOS sandbox, which is not available on this system, so the check \
             was not run (it never runs without the sandbox)"
                .into(),
        )
    }
}
