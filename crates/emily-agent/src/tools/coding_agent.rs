//! `coding_agent`: delegate to an external coding agent CLI (e.g. `claude -p`), as a background
//! job.
//!
//! The tool starts the CLI in the project folder on its own task and returns at once; the job is
//! tracked in the shared [`JobRegistry`] (kind [`JobKind::Code`]), so `task_status` and
//! `cancel_task` work on it and the end is announced. What is announced is built by code, not by
//! the CLI's words: the changes from `git diff` (files changed, up to three names, lines added and
//! removed), and the result of the project's own tests when one is obvious, run through the same
//! sandboxed runner as `run_check`. Without a test command the line says "Checks: not run".

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::dev_tools::safe_git;
use super::run_check::{
    CHECKS_PREFIX, CheckRunner, End, SandboxRunner, build_report, detect_check_command, plan_check,
};
use super::{Tool, ToolContext, opt_str_field, str_field};
use crate::error::AgentError;
use crate::jobs::{JobHandle, JobKind, JobOutcome, JobRegistry, JobReporter};

const STDOUT_TAIL_CHARS: usize = 4000;
const STDERR_TAIL_CHARS: usize = 1000;
/// Longest job title kept, in characters.
const MAX_TITLE_CHARS: usize = 40;
/// Time limit of the project's own tests after the agent finished.
const FINAL_CHECK_TIMEOUT: Duration = Duration::from_secs(600);
/// File names spoken in the summary.
const MAX_NAMED_FILES: usize = 3;

/// Runs the configured coding-agent command with the task as its last argument.
pub struct CodingAgent {
    inner: Arc<Inner>,
    jobs: JobRegistry,
}

struct Inner {
    command: Vec<String>,
    timeout: Duration,
    runner: Arc<dyn CheckRunner>,
}

impl CodingAgent {
    /// `command` is the program followed by fixed arguments; the task is appended. Its jobs are
    /// tracked in `jobs`.
    pub fn new(command: Vec<String>, timeout: Duration, jobs: JobRegistry) -> Self {
        Self {
            inner: Arc::new(Inner {
                command,
                timeout,
                runner: Arc::new(SandboxRunner),
            }),
            jobs,
        }
    }

    /// Run the project's tests with `runner` instead of the sandbox (tests).
    #[cfg(test)]
    fn with_runner(mut self, runner: Arc<dyn CheckRunner>) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.runner = runner;
        }
        self
    }
}

/// The last `max` characters of `text`.
pub(crate) fn tail_chars(text: &str, max: usize) -> &str {
    let count = text.chars().count();
    if count <= max {
        return text;
    }
    let skip = count - max;
    match text.char_indices().nth(skip) {
        Some((i, _)) => &text[i..],
        None => text,
    }
}

/// Format the process outcome for the model.
pub(crate) fn format_outcome(stdout: &str, stderr: &str, status: &str, success: bool) -> String {
    let out = tail_chars(stdout.trim(), STDOUT_TAIL_CHARS);
    let mut text = String::new();
    if out.is_empty() {
        text.push_str("(no output)");
    } else {
        text.push_str(out);
    }
    if (!success || out.is_empty()) && !stderr.trim().is_empty() {
        text.push_str("\n[stderr]\n");
        text.push_str(tail_chars(stderr.trim(), STDERR_TAIL_CHARS));
    }
    text.push_str(&format!("\n[{status}]"));
    text
}

/// Send SIGTERM to the whole process group led by `pgid` (the crate forbids `unsafe`, so this
/// goes through `kill(1)`). Failures are ignored: the group may already be gone.
#[cfg(unix)]
pub(crate) fn terminate_group(pgid: Option<u32>) {
    let Some(pgid) = pgid else { return };
    let status = std::process::Command::new("/bin/kill")
        .args(["-TERM", "--"])
        .arg(format!("-{pgid}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if let Err(e) = status {
        tracing::debug!("could not signal the coding agent's process group: {e}");
    }
}

/// Windows has no process groups: stop the process and every child it started with
/// `taskkill /T /F` (the crate forbids `unsafe`, so no Job Object). Failures are ignored: the
/// process may already be gone.
#[cfg(windows)]
pub(crate) fn terminate_group(pid: Option<u32>) {
    kill_process_tree(pid);
}

/// Kill the process `pid` and all of its children with `taskkill.exe /T /F`. Shared with
/// `run_command`. `taskkill` needs the parent alive to walk the tree, so call it before the
/// parent is killed on its own.
#[cfg(windows)]
pub(crate) fn kill_process_tree(pid: Option<u32>) {
    use super::CREATE_NO_WINDOW;
    use std::os::windows::process::CommandExt;
    let Some(pid) = pid else { return };
    let root = std::env::var_os("SystemRoot")
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| "C:\\Windows".into());
    let exe = std::path::Path::new(&root)
        .join("System32")
        .join("taskkill.exe");
    let status = std::process::Command::new(exe)
        .args(["/T", "/F", "/PID"])
        .arg(pid.to_string())
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if let Err(e) = status {
        tracing::debug!("could not stop the process tree: {e}");
    }
}

/// How the CLI's run ended.
enum AgentEnd {
    Exited {
        success: bool,
        status: String,
        stdout: String,
        stderr: String,
    },
    TimedOut,
    Cancelled,
    StartFailed(String),
}

/// Run the CLI with `task` as its last argument in `workspace`, until it ends, `timeout` passes
/// or `cancel` fires (the whole process group is stopped in the last two cases).
async fn run_agent(
    command: &[String],
    task: &str,
    workspace: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
) -> AgentEnd {
    let Some((program, args)) = command.split_first() else {
        return AgentEnd::StartFailed("no coding agent command configured".into());
    };
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .arg(task)
        .current_dir(workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Backstop: the leader is killed if this future is dropped.
        .kill_on_drop(true);
    // Its own process group, so the whole tree can be stopped at once.
    #[cfg(unix)]
    cmd.process_group(0);
    // No console window; the tree is stopped with `taskkill /T`.
    #[cfg(windows)]
    cmd.creation_flags(super::CREATE_NO_WINDOW);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return AgentEnd::StartFailed(format!("could not start `{program}`: {e}")),
    };
    let pgid = child.id();
    let mut stdout = child.stdout.take().map(|r| tokio::spawn(read_all(r)));
    let mut stderr = child.stderr.take().map(|r| tokio::spawn(read_all(r)));
    // The exit and the end of its output are both under the time limit and the cancel: a
    // child the agent left behind (a dev server) can hold the pipes open after it exits.
    // `child` stays alive (only borrowed) until the tree is stopped: on Windows `taskkill /T`
    // finds the children through the living parent.
    let ended = tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        res = tokio::time::timeout(timeout, async {
            let status = child.wait().await;
            let out = joined(&mut stdout).await;
            let err = joined(&mut stderr).await;
            (status, out, err)
        }) => Some(res),
    };
    match ended {
        None => {
            terminate_group(pgid);
            abort_readers([stdout, stderr]);
            AgentEnd::Cancelled
        }
        Some(Err(_)) => {
            terminate_group(pgid);
            abort_readers([stdout, stderr]);
            AgentEnd::TimedOut
        }
        Some(Ok((Err(e), _, _))) => {
            abort_readers([stdout, stderr]);
            AgentEnd::StartFailed(format!("coding agent failed: {e}"))
        }
        Some(Ok((Ok(status), stdout, stderr))) => AgentEnd::Exited {
            success: status.success(),
            status: status.to_string(),
            stdout,
            stderr,
        },
    }
}

/// The text a reader task collected, once its pipe closed (the task stays, to be aborted).
async fn joined(reader: &mut Option<tokio::task::JoinHandle<Vec<u8>>>) -> String {
    match reader {
        Some(r) => String::from_utf8_lossy(&r.await.unwrap_or_default()).into_owned(),
        None => String::new(),
    }
}

/// Everything a pipe gives until it closes.
async fn read_all(mut pipe: impl tokio::io::AsyncRead + Unpin) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    let _ = pipe.read_to_end(&mut buf).await;
    buf
}

/// Stop reading the output of a run that was stopped (a survivor could hold a pipe open).
fn abort_readers(readers: [Option<tokio::task::JoinHandle<Vec<u8>>>; 2]) {
    for r in readers.into_iter().flatten() {
        r.abort();
    }
}

// ---------------------------------------------------------------------------------------------
// What changed
// ---------------------------------------------------------------------------------------------

/// One file that differs between two snapshots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileChange {
    pub path: String,
    pub added: u64,
    pub removed: u64,
}

/// What the agent changed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Changes {
    pub files: Vec<FileChange>,
    /// Commits made while it ran.
    pub commits: u64,
    /// Whether the line counts are known (git); without git only the files are.
    pub lines_known: bool,
}

/// A folder's state, taken before and after the agent ran.
enum Snapshot {
    /// An exact tree of the folder's files (ignored files left out), and the commit at that
    /// time.
    Git { tree: String, head: Option<String> },
    /// Not a git folder: size and modification time of each file.
    Files(BTreeMap<String, (u128, u64)>),
    /// Git is there but could not be read (an error, or it took too long): nothing can be said.
    Unknown(String),
}

/// Private place for the snapshots' objects and index, so nothing is written into the
/// repository, and the user's index is never touched.
struct SnapDir(PathBuf);

impl SnapDir {
    fn create() -> std::io::Result<Self> {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "emily-snap-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(dir.join("objects"))?;
        Ok(Self(dir))
    }

    fn env(&self, repo_objects: &Path) -> Vec<(&'static str, String)> {
        vec![
            (
                "GIT_INDEX_FILE",
                self.0.join("index").to_string_lossy().into_owned(),
            ),
            (
                "GIT_OBJECT_DIRECTORY",
                self.0.join("objects").to_string_lossy().into_owned(),
            ),
            (
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                repo_objects.to_string_lossy().into_owned(),
            ),
        ]
    }
}

impl Drop for SnapDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The repository's object folder, as an absolute path (`None`: not a git folder).
async fn repo_objects(dir: &Path) -> Option<PathBuf> {
    let out = safe_git(dir, &["rev-parse", "--git-path", "objects"], &[])
        .await
        .ok()?;
    let p = PathBuf::from(out.trim());
    Some(if p.is_absolute() { p } else { dir.join(p) })
}

/// Files below `dir` with their size and modification time, for a folder without git. Build
/// output, dependencies and hidden folders are left out.
fn file_states(dir: &Path) -> BTreeMap<String, (u128, u64)> {
    const SKIPPED: &[&str] = &["target", "node_modules", "__pycache__", "venv", "dist"];
    const MAX_FILES: usize = 20_000;
    let mut out = BTreeMap::new();
    let walker = ignore::WalkBuilder::new(dir)
        .follow_links(false)
        .filter_entry(|e| !e.file_name().to_str().is_some_and(|n| SKIPPED.contains(&n)))
        .build();
    for entry in walker.flatten() {
        if out.len() >= MAX_FILES {
            break;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let nanos = meta
            .modified()
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        let rel = entry.path().strip_prefix(dir).unwrap_or(entry.path());
        out.insert(rel.to_string_lossy().into_owned(), (nanos, meta.len()));
    }
    out
}

/// Take a snapshot of `dir`: with git, the exact tree of everything in it that is not ignored,
/// built in a temporary index (nothing in the repository changes); without git, the file states.
async fn take_snapshot(dir: &Path, snap: &SnapDir) -> Snapshot {
    let Some(objects) = repo_objects(dir).await else {
        let dir = dir.to_path_buf();
        return Snapshot::Files(
            tokio::task::spawn_blocking(move || file_states(&dir))
                .await
                .unwrap_or_default(),
        );
    };
    let env = snap.env(&objects);
    let _ = std::fs::remove_file(snap.0.join("index"));
    let built = async {
        safe_git(dir, &["add", "-A", "--", "."], &env).await?;
        safe_git(dir, &["write-tree"], &env).await
    }
    .await;
    match built {
        Ok(tree) => {
            let head = safe_git(dir, &["rev-parse", "--verify", "HEAD"], &[])
                .await
                .ok()
                .map(|h| h.trim().to_owned());
            Snapshot::Git {
                tree: tree.trim().to_owned(),
                head,
            }
        }
        Err(why) => Snapshot::Unknown(why),
    }
}

/// `git diff --numstat -z` output ("12\t3\tsrc/a.rs\0"; binary files show "-") as file changes.
pub(crate) fn parse_numstat(text: &str) -> Vec<FileChange> {
    text.split('\0')
        .filter_map(|rec| {
            let mut parts = rec.trim_start_matches('\n').splitn(3, '\t');
            let (added, removed, path) = (parts.next()?, parts.next()?, parts.next()?);
            Some(FileChange {
                path: path.to_owned(),
                added: added.parse().unwrap_or(0),
                removed: removed.parse().unwrap_or(0),
            })
        })
        .collect()
}

/// What changed between two snapshots.
async fn compare(
    dir: &Path,
    snap: &SnapDir,
    before: &Snapshot,
    after: &Snapshot,
) -> Result<Changes, String> {
    match (before, after) {
        (
            Snapshot::Git {
                tree: a,
                head: head_before,
            },
            Snapshot::Git {
                tree: b,
                head: head_after,
            },
        ) => {
            let objects = repo_objects(dir).await.ok_or("the repository is gone")?;
            let env = snap.env(&objects);
            let out = if a == b {
                String::new()
            } else {
                safe_git(
                    dir,
                    &[
                        "diff",
                        "--numstat",
                        "-z",
                        "--no-renames",
                        "--no-ext-diff",
                        "--no-textconv",
                        a,
                        b,
                    ],
                    &env,
                )
                .await?
            };
            let commits = match (head_before, head_after) {
                (_, None) => 0,
                (Some(h0), Some(_)) => {
                    let range = format!("{h0}..HEAD");
                    safe_git(dir, &["rev-list", "--count", &range], &[])
                        .await
                        .ok()
                        .and_then(|c| c.trim().parse().ok())
                        .unwrap_or(0)
                }
                (None, Some(_)) => safe_git(dir, &["rev-list", "--count", "HEAD"], &[])
                    .await
                    .ok()
                    .and_then(|c| c.trim().parse().ok())
                    .unwrap_or(0),
            };
            Ok(Changes {
                files: parse_numstat(&out),
                commits,
                lines_known: true,
            })
        }
        (Snapshot::Files(a), Snapshot::Files(b)) => {
            let mut files = Vec::new();
            for (path, state) in b {
                if a.get(path) != Some(state) {
                    files.push(FileChange {
                        path: path.clone(),
                        added: 0,
                        removed: 0,
                    });
                }
            }
            for path in a.keys().filter(|p| !b.contains_key(*p)) {
                files.push(FileChange {
                    path: path.clone(),
                    added: 0,
                    removed: 0,
                });
            }
            Ok(Changes {
                files,
                commits: 0,
                lines_known: false,
            })
        }
        (Snapshot::Unknown(why), _) | (_, Snapshot::Unknown(why)) => Err(why.clone()),
        _ => Err("the folder changed from a repository to something else".into()),
    }
}

fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn plural(n: u64, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

/// "It changed 5 files (a.rs, b.rs, c.rs and 2 more): 40 lines added, 12 removed. It made 2
/// commits." Built from the counts, in code, in words a voice can say.
pub(crate) fn describe_changes(changes: &Changes) -> String {
    let commits = if changes.commits > 0 {
        format!(" It made {}.", plural(changes.commits, "commit", "commits"))
    } else {
        String::new()
    };
    // Without git only some files can be seen: say so, whatever was found.
    let limits = if changes.lines_known {
        ""
    } else {
        " I could not look inside hidden folders, build or dependency folders (target, node_modules \
         and the like), or past 20,000 files."
    };
    if changes.files.is_empty() {
        if !changes.lines_known {
            return format!("It changed no files I could see.{limits}");
        }
        return if changes.commits > 0 {
            format!(
                "It made {}; the files are the same as before.",
                plural(changes.commits, "commit", "commits")
            )
        } else {
            "It changed no files that git tracks.".into()
        };
    }
    let shown: Vec<&str> = changes
        .files
        .iter()
        .take(MAX_NAMED_FILES)
        .map(|c| base_name(&c.path))
        .collect();
    let hidden = changes.files.len() - shown.len();
    let names = match (shown.as_slice(), hidden) {
        ([one], 0) => (*one).to_owned(),
        ([a, b], 0) => format!("{a} and {b}"),
        ([a, b, c], 0) => format!("{a}, {b} and {c}"),
        (list, more) => format!("{} and {more} more", list.join(", ")),
    };
    let lines = if changes.lines_known {
        let added: u64 = changes.files.iter().map(|c| c.added).sum();
        let removed: u64 = changes.files.iter().map(|c| c.removed).sum();
        format!(
            ": {} added, {removed} removed",
            plural(added, "line", "lines")
        )
    } else {
        String::new()
    };
    format!(
        "It changed {} ({names}){lines}.{limits}{commits}",
        plural(changes.files.len() as u64, "file", "files")
    )
}

/// The result of the project's own tests: the "Checks:" line, and whether a check found a
/// problem.
struct CheckResult {
    line: String,
    problem: bool,
}

/// Run the project's own tests, when one is obvious, and say what happened on one line:
/// "Checks: cargo test: passed (54 tests)", or "Checks: not run". `None` when cancelled.
async fn checks_line(
    runner: &dyn CheckRunner,
    workspace: &Path,
    cancel: &CancellationToken,
) -> Option<CheckResult> {
    let not_run = || {
        Some(CheckResult {
            line: format!("{CHECKS_PREFIX} not run"),
            problem: false,
        })
    };
    let Some(command) = detect_check_command(workspace) else {
        return not_run();
    };
    let mut plan = match plan_check(command, None, workspace) {
        Ok(plan) => plan,
        Err(e) => {
            tracing::info!("the project's check was not run: {e}");
            return not_run();
        }
    };
    plan.timeout = FINAL_CHECK_TIMEOUT;
    match runner.run(&plan, cancel).await {
        Ok(run) if run.end == End::Cancelled => None,
        Ok(run) => {
            let report = build_report(&plan, &run);
            Some(CheckResult {
                line: format!("{CHECKS_PREFIX} {}", report.headline),
                problem: report.outcome.is_problem(),
            })
        }
        Err(e) => {
            tracing::info!("the project's check was not run: {e}");
            not_run()
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The job
// ---------------------------------------------------------------------------------------------

/// The job title: whitespace collapsed, at most [`MAX_TITLE_CHARS`] long; the first words of the
/// task when none was given.
fn title_from(input: &Value, task: &str) -> String {
    let raw = opt_str_field(input, "title")
        .map(str::to_owned)
        .unwrap_or_else(|| {
            task.split_whitespace()
                .take(5)
                .collect::<Vec<_>>()
                .join(" ")
        });
    let flat = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let flat = flat.trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '\u{201c}' | '\u{201d}'));
    let title: String = flat.chars().take(MAX_TITLE_CHARS).collect();
    let title = title.trim();
    if title.is_empty() {
        "coding task".into()
    } else {
        title.to_owned()
    }
}

/// What the job says when it ended.
struct Ending {
    outcome: JobOutcome,
    summary: String,
    detail: Option<String>,
}

fn ending(outcome: JobOutcome, summary: impl Into<String>) -> Ending {
    Ending {
        outcome,
        summary: summary.into(),
        detail: None,
    }
}

async fn run_job(
    inner: Arc<Inner>,
    handle: JobHandle,
    task: String,
    workspace: PathBuf,
    reporter: JobReporter,
) {
    let cancel = handle.cancel_token();
    reporter.progress(None, Some("The coding agent is working".into()));
    let snaps = SnapDir::create().ok();
    let before = match &snaps {
        Some(dir) => Some(take_snapshot(&workspace, dir).await),
        None => None,
    };
    let end = run_agent(&inner.command, &task, &workspace, inner.timeout, &cancel).await;
    let done = match end {
        AgentEnd::Cancelled => ending(JobOutcome::Cancelled, "The task was cancelled."),
        AgentEnd::StartFailed(e) => ending(JobOutcome::Failed, e),
        AgentEnd::Exited {
            success: false,
            status,
            stdout,
            stderr,
        } => ending(
            JobOutcome::Failed,
            format_outcome(&stdout, &stderr, &status, false),
        ),
        AgentEnd::Exited {
            success: true,
            stdout,
            ..
        } => {
            match changes_and_checks(
                &inner,
                &reporter,
                &workspace,
                &cancel,
                snaps.as_ref(),
                before.as_ref(),
                true,
            )
            .await
            {
                Some((changes, checks)) => Ending {
                    outcome: if checks.problem {
                        // A check on the final result found a problem: not finished.
                        JobOutcome::Unfinished
                    } else {
                        JobOutcome::Done
                    },
                    summary: format!("The coding agent finished. {changes}\n{}", checks.line),
                    // The agent's own words, kept as unverified next to the real checks.
                    detail: Some(tail_chars(stdout.trim(), STDOUT_TAIL_CHARS).to_owned())
                        .filter(|d| !d.is_empty()),
                },
                None => ending(JobOutcome::Cancelled, "The task was cancelled."),
            }
        }
        AgentEnd::TimedOut => {
            let minutes = inner.timeout.as_secs().div_ceil(60).max(1);
            let unit = if minutes == 1 { "minute" } else { "minutes" };
            let limit = format!(
                "The coding agent was stopped at the {minutes} {unit} limit, so it may be unfinished."
            );
            match changes_and_checks(
                &inner,
                &reporter,
                &workspace,
                &cancel,
                snaps.as_ref(),
                before.as_ref(),
                false,
            )
            .await
            {
                Some((changes, checks)) => ending(
                    JobOutcome::Unfinished,
                    format!("{limit} {changes}\n{}", checks.line),
                ),
                None => ending(JobOutcome::Cancelled, "The task was cancelled."),
            }
        }
    };
    tracing::info!(outcome = ?done.outcome, "coding agent job ended");
    handle.finish_with_detail(done.outcome, done.summary, done.detail);
}

/// What to say after the CLI stopped: the changes, and the "Checks:" line (the project's tests
/// are run only when the CLI finished normally). `None` when cancelled meanwhile.
async fn changes_and_checks(
    inner: &Inner,
    reporter: &JobReporter,
    workspace: &Path,
    cancel: &CancellationToken,
    snaps: Option<&SnapDir>,
    before: Option<&Snapshot>,
    run_tests: bool,
) -> Option<(String, CheckResult)> {
    let changes = match (snaps, before) {
        (Some(snaps), Some(before)) => {
            let after = take_snapshot(workspace, snaps).await;
            match compare(workspace, snaps, before, &after).await {
                Ok(changes) => {
                    reporter.progress(
                        Some(changes.files.iter().map(|c| c.path.clone()).collect()),
                        None,
                    );
                    describe_changes(&changes)
                }
                Err(why) => format!("I could not list what it changed: {why}."),
            }
        }
        _ => "I could not list what it changed.".to_owned(),
    };
    let checks = if run_tests {
        reporter.progress(None, Some("Running the project's tests".into()));
        checks_line(inner.runner.as_ref(), workspace, cancel).await?
    } else {
        CheckResult {
            line: format!("{CHECKS_PREFIX} not run"),
            problem: false,
        }
    };
    Some((changes, checks))
}

#[async_trait]
impl Tool for CodingAgent {
    fn sensitive(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "coding_agent".into(),
            description: "Run the user's coding agent on a programming task inside the workspace \
                          folder: it can edit and run code in real projects. It runs in the \
                          BACKGROUND for minutes: this call returns at once and the result is \
                          announced when it is done (cancel_task stops it). Use only when the \
                          user asks for it or the task needs running code; confirm the task \
                          first. Give a complete, explicit task."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "task": {"type": "string", "description": "Complete, self-contained task description."},
                    "title": {"type": "string", "description": "2 to 5 words in the user's language, e.g. \"fix parser tests\"; spoken in the announcement."}
                },
                "required": ["task"],
                "additionalProperties": false
            }),
        }
    }

    fn fixed_hint(&self) -> Option<String> {
        Some("Handing that to the coding agent. This may take a while.".into())
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let task = str_field(&input, "task")?.to_owned();
        if self.inner.command.is_empty() {
            return Err(AgentError::tool("no coding agent command configured"));
        }
        let title = title_from(&input, &task);
        std::fs::create_dir_all(&ctx.workspace)?;
        // It runs real code in the folder: never in the home folder itself or a protected place.
        if let Some(env) = super::file_ops::FileEnv::from_env() {
            super::file_ops::validate_workspace(
                &super::platform_paths::canonicalize(&ctx.workspace)?,
                &env,
            )?;
        }
        let handle = self
            .jobs
            .start_kind(&title, JobKind::Code)
            .map_err(AgentError::tool)?;
        tracing::info!(%title, "coding agent started in the background");
        let reporter = handle.reporter();
        tokio::spawn(run_job(
            Arc::clone(&self.inner),
            handle,
            task,
            ctx.workspace.clone(),
            reporter,
        ));
        Ok(format!(
            "Started the coding agent on \"{title}\" in the background. Nothing is ready yet: the \
             result will be announced when it is done (it can take many minutes). Tell the user in \
             one short sentence that it has started and that they can keep talking meanwhile. Do \
             not wait for it and do not describe changes that do not exist yet; use task_status \
             if they ask how it is going."
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{FinishedJob, JobStatus};
    use crate::testutil::{TempDir, posix_sh, printer, sh_program, skipped, sleeper, test_ctx};
    use crate::tools::run_check::FakeRunner;

    /// A fake agent that runs `script` in a POSIX shell (on Windows the `sh.exe` of Git for
    /// Windows), or `None` after saying why `test` cannot run here.
    fn sh_agent(test: &str, script: &str) -> Option<Vec<String>> {
        let program = sh_program(script);
        if program.is_none() {
            skipped(
                test,
                "no POSIX shell here (Git for Windows' sh.exe was not found)",
            );
        }
        program
    }

    /// A path as a shell or git config value: `/` between the parts, also on Windows.
    fn fwd(p: &Path) -> String {
        p.to_string_lossy().replace('\\', "/")
    }

    #[test]
    fn tail_is_char_safe() {
        assert_eq!(tail_chars("abc", 10), "abc");
        assert_eq!(tail_chars("abcdef", 2), "ef");
        assert_eq!(tail_chars("ééé", 2), "éé");
        let long = "x".repeat(5000);
        assert_eq!(
            tail_chars(&long, STDOUT_TAIL_CHARS).len(),
            STDOUT_TAIL_CHARS
        );
    }

    #[test]
    fn outcome_formatting() {
        assert_eq!(
            format_outcome("done\n", "", "exit status: 0", true),
            "done\n[exit status: 0]"
        );
        let failed = format_outcome("", "boom", "exit status: 1", false);
        assert!(failed.starts_with("(no output)\n[stderr]\nboom"));
    }

    fn change(path: &str, added: u64, removed: u64) -> FileChange {
        FileChange {
            path: path.into(),
            added,
            removed,
        }
    }

    impl Changes {
        fn default_without_git() -> Self {
            Changes {
                files: vec![],
                commits: 0,
                lines_known: false,
            }
        }
    }

    fn changes(files: Vec<FileChange>, commits: u64) -> Changes {
        Changes {
            files,
            commits,
            lines_known: true,
        }
    }

    #[test]
    fn numstat_z_is_parsed_and_binary_files_count_as_zero() {
        let parsed = parse_numstat("12\t3\tsrc/a.rs\0-\t-\timg/logo.png\0 0\t5\tREADME.md\0");
        assert_eq!(
            parsed,
            vec![
                change("src/a.rs", 12, 3),
                change("img/logo.png", 0, 0),
                change("README.md", 0, 5)
            ]
        );
        assert!(parse_numstat("").is_empty());
        // A name with a space or a tab-free odd character stays whole.
        assert_eq!(
            parse_numstat("1\t0\tmy file (1).txt\0"),
            vec![change("my file (1).txt", 1, 0)]
        );
    }

    #[test]
    fn the_spoken_changes_come_from_the_counts_in_plain_words() {
        assert_eq!(
            describe_changes(&changes(vec![], 0)),
            "It changed no files that git tracks."
        );
        assert_eq!(
            describe_changes(&changes(vec![change("src/a.rs", 10, 2)], 0)),
            "It changed 1 file (a.rs): 10 lines added, 2 removed."
        );
        assert_eq!(
            describe_changes(&changes(vec![change("a.rs", 1, 0)], 0)),
            "It changed 1 file (a.rs): 1 line added, 0 removed."
        );
        assert_eq!(
            describe_changes(&changes(
                vec![change("a.rs", 1, 0), change("x/b.rs", 2, 3)],
                0
            )),
            "It changed 2 files (a.rs and b.rs): 3 lines added, 3 removed."
        );
        assert_eq!(
            describe_changes(&changes(
                vec![change("a", 1, 0), change("b", 1, 0), change("c", 1, 1)],
                0
            )),
            "It changed 3 files (a, b and c): 3 lines added, 1 removed."
        );
        let five: Vec<FileChange> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|n| change(n, 4, 1))
            .collect();
        let text = describe_changes(&changes(five, 2));
        assert_eq!(
            text,
            "It changed 5 files (a, b, c and 2 more): 20 lines added, 5 removed. It made 2 commits."
        );
        assert!(!text.contains('\u{2212}') && !text.contains('+'));
        // Without git there are no line counts to give.
        let no_lines = Changes {
            files: vec![change("a.py", 0, 0)],
            commits: 0,
            lines_known: false,
        };
        assert_eq!(
            describe_changes(&no_lines),
            "It changed 1 file (a.py). I could not look inside hidden folders, build or dependency folders (target, node_modules and the like), or past 20,000 files."
        );
        assert_eq!(
            describe_changes(&Changes::default_without_git()),
            "It changed no files I could see. I could not look inside hidden folders, build or dependency folders (target, node_modules and the like), or past 20,000 files."
        );
        // Commits alone are said too.
        assert_eq!(
            describe_changes(&changes(vec![], 1)),
            "It made 1 commit; the files are the same as before."
        );
    }

    #[test]
    fn titles_are_made_from_the_task_when_none_is_given() {
        let t = |input: Value, task: &str| title_from(&input, task);
        assert_eq!(
            t(json!({}), "fix the failing parser tests please now"),
            "fix the failing parser tests"
        );
        assert_eq!(t(json!({"title": " \"Parser fix\" "}), "x"), "Parser fix");
        assert_eq!(t(json!({}), "   "), "coding task");
    }

    /// A git repository in `ws` with one commit holding `files`.
    fn repo(ws: &Path, files: &[(&str, &str)]) {
        std::fs::create_dir_all(ws).unwrap();
        for (name, text) in files {
            std::fs::write(ws.join(name), text).unwrap();
        }
        for args in [
            vec!["init", "-q"],
            vec!["add", "-A"],
            vec![
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                "x",
                "--allow-empty",
            ],
        ] {
            let ok = std::process::Command::new("git")
                .args(&args)
                .current_dir(ws)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        }
    }

    fn agent(
        command: &[impl AsRef<str>],
        timeout: Duration,
        runner: Arc<FakeRunner>,
    ) -> (CodingAgent, JobRegistry) {
        let jobs = JobRegistry::new();
        let tool = CodingAgent::new(
            command.iter().map(|s| s.as_ref().to_owned()).collect(),
            timeout,
            jobs.clone(),
        )
        .with_runner(runner);
        (tool, jobs)
    }

    async fn run_to_end(tool: &CodingAgent, jobs: &JobRegistry, ctx: &ToolContext) -> FinishedJob {
        tool.call(json!({"task": "go", "title": "agent job"}), ctx)
            .await
            .unwrap();
        jobs.wait_idle().await;
        let JobStatus::Idle { last: Some(job) } = jobs.status() else {
            panic!("the job should have finished");
        };
        job
    }

    /// The script of a fake agent that writes a new file of two lines.
    const WRITE_TWO_LINES: &str = "printf 'a\\nb\\n' > new.txt";

    #[tokio::test]
    async fn the_summary_is_built_by_code_from_git_and_the_tests() {
        let Some(write) = sh_agent(
            "the_summary_is_built_by_code_from_git_and_the_tests",
            WRITE_TWO_LINES,
        ) else {
            return;
        };
        let tmp = TempDir::new("ca-ok");
        let ws = tmp.path().join("ws");
        repo(&ws, &[("Cargo.toml", "[package]\n")]);
        let runner = FakeRunner::exit(0, "test result: ok. 3 passed; 0 failed; 0 ignored;\n");
        let (tool, jobs) = agent(&write, Duration::from_secs(20), Arc::clone(&runner));
        let job = run_to_end(&tool, &jobs, &test_ctx(&ws)).await;
        assert_eq!(job.kind, JobKind::Code);
        assert_eq!(job.outcome, JobOutcome::Done, "{}", job.summary);
        assert_eq!(
            job.summary,
            "The coding agent finished. It changed 1 file (new.txt): 2 lines added, 0 removed.\n\
             Checks: cargo test: passed (3 tests)"
        );
        assert_eq!(job.files, ["new.txt"]);
        let plans = runner.plans.lock().unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].label, "cargo test");
    }

    #[tokio::test]
    async fn failing_tests_and_a_missing_test_command_are_reported_as_they_are() {
        let Some(write) = sh_agent(
            "failing_tests_and_a_missing_test_command_are_reported_as_they_are",
            WRITE_TWO_LINES,
        ) else {
            return;
        };
        let tmp = TempDir::new("ca-checks");
        let ws = tmp.path().join("ws");
        repo(&ws, &[("pytest.ini", "[pytest]\n")]);
        let runner = FakeRunner::exit(1, "=== 2 failed, 52 passed in 1.5s ===\n");
        let (tool, jobs) = agent(&write, Duration::from_secs(20), runner);
        let job = run_to_end(&tool, &jobs, &test_ctx(&ws)).await;
        assert!(
            job.summary
                .ends_with("Checks: pytest: failed (2 of 54 tests failed)"),
            "{}",
            job.summary
        );

        // No obvious test command: not run, and the runner is never asked.
        let tmp = TempDir::new("ca-nocheck");
        let ws = tmp.path().join("ws");
        repo(&ws, &[("notes.txt", "x\n")]);
        let runner = FakeRunner::exit(0, "");
        let (tool, jobs) = agent(&write, Duration::from_secs(20), Arc::clone(&runner));
        let job = run_to_end(&tool, &jobs, &test_ctx(&ws)).await;
        assert!(
            job.summary.ends_with("\nChecks: not run"),
            "{}",
            job.summary
        );
        assert!(runner.plans.lock().unwrap().is_empty());

        // A check that could not run (no sandbox) is "not run", never "passed".
        let tmp = TempDir::new("ca-refused");
        let ws = tmp.path().join("ws");
        repo(&ws, &[("go.mod", "module x\n")]);
        let (tool, jobs) = agent(
            &write,
            Duration::from_secs(20),
            FakeRunner::refusing("no sandbox"),
        );
        let job = run_to_end(&tool, &jobs, &test_ctx(&ws)).await;
        assert!(
            job.summary.ends_with("\nChecks: not run"),
            "{}",
            job.summary
        );
    }

    #[tokio::test]
    async fn a_folder_without_git_lists_the_files_but_no_line_counts() {
        let Some(write) = sh_agent(
            "a_folder_without_git_lists_the_files_but_no_line_counts",
            WRITE_TWO_LINES,
        ) else {
            return;
        };
        let tmp = TempDir::new("ca-nogit");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("old.txt"), "x\n").unwrap();
        let (tool, jobs) = agent(&write, Duration::from_secs(20), FakeRunner::exit(0, ""));
        let job = run_to_end(&tool, &jobs, &test_ctx(&ws)).await;
        assert_eq!(job.outcome, JobOutcome::Done);
        assert_eq!(
            job.summary,
            "The coding agent finished. It changed 1 file (new.txt). I could not look inside hidden folders, build or dependency folders (target, node_modules and the like), or past 20,000 files.\nChecks: not run"
        );
    }

    /// A job whose agent runs `script` in a repository that holds `files`, with the tests
    /// faked. `None` (after saying why) when there is no POSIX shell.
    async fn job_with(
        tag: &str,
        files: &[(&str, &str)],
        before: &str,
        script: &str,
    ) -> Option<(FinishedJob, PathBuf, TempDir)> {
        let program = sh_agent(tag, script)?;
        let tmp = TempDir::new(tag);
        let ws = tmp.path().join("ws");
        repo(&ws, files);
        if !before.is_empty() {
            let ok = std::process::Command::new(posix_sh()?)
                .args(["-c", before])
                .current_dir(&ws)
                .status()
                .unwrap()
                .success();
            assert!(ok, "{before}");
        }
        let (tool, jobs) = agent(&program, Duration::from_secs(30), FakeRunner::exit(0, ""));
        let job = run_to_end(&tool, &jobs, &test_ctx(&ws)).await;
        Some((job, ws, tmp))
    }

    #[tokio::test]
    async fn nothing_changed_is_only_said_when_it_is_true() {
        let Some((job, _, _t)) = job_with("ca-none", &[("a.txt", "x\n")], "", "true").await else {
            return;
        };
        assert!(
            job.summary.contains("It changed no files that git tracks."),
            "{}",
            job.summary
        );
        // A file that was only touched (same content) is not a change either.
        let Some((job, _, _t)) = job_with("ca-touch", &[("a.txt", "x\n")], "", "touch a.txt").await
        else {
            return;
        };
        assert!(
            job.summary.contains("It changed no files that git tracks."),
            "{}",
            job.summary
        );
        // A change that leaves the file count and line counts alone is still a change.
        let Some((job, _, _t)) =
            job_with("ca-swap", &[("a.txt", "x\n")], "", "echo y > a.txt").await
        else {
            return;
        };
        assert!(
            job.summary
                .contains("It changed 1 file (a.txt): 1 line added, 1 removed."),
            "{}",
            job.summary
        );
        // Same line count, other content: a binary-looking swap of a pair of files.
        let Some((job, _, _t)) = job_with(
            "ca-two",
            &[("a.txt", "1\n"), ("b.txt", "2\n")],
            "",
            "mv a.txt t && mv b.txt a.txt && mv t b.txt",
        )
        .await
        else {
            return;
        };
        assert!(
            job.summary.contains("It changed 2 files"),
            "{}",
            job.summary
        );
    }

    #[tokio::test]
    async fn edits_new_files_and_deletes_are_all_seen_with_their_lines() {
        let Some((job, _, _t)) = job_with(
            "ca-all",
            &[
                ("a.txt", "1\n2\n3\n"),
                ("b.txt", "1\n2\n"),
                ("keep.txt", "k\n"),
            ],
            "",
            "echo more >> a.txt; rm b.txt; printf 'x\\ny\\n' > c.txt",
        )
        .await
        else {
            return;
        };
        assert_eq!(
            job.summary,
            "The coding agent finished. It changed 3 files (a.txt, b.txt and c.txt): 3 lines added, 2 removed.\nChecks: not run"
        );
        assert_eq!(job.files, ["a.txt", "b.txt", "c.txt"]);
    }

    #[tokio::test]
    async fn work_that_was_already_uncommitted_is_not_the_agents() {
        let Some((job, ws, _t)) = job_with(
            "ca-dirty",
            &[("a.txt", "1\n")],
            "echo more >> a.txt; echo p > pre.txt",
            "echo z > z.txt",
        )
        .await
        else {
            return;
        };
        assert!(
            job.summary
                .contains("It changed 1 file (z.txt): 1 line added, 0 removed."),
            "{}",
            job.summary
        );
        // The user's own state is as it was.
        assert_eq!(std::fs::read_to_string(ws.join("pre.txt")).unwrap(), "p\n");
    }

    #[tokio::test]
    async fn the_repository_is_not_touched_by_the_snapshots() {
        let Some(write) = sh_agent(
            "the_repository_is_not_touched_by_the_snapshots",
            WRITE_TWO_LINES,
        ) else {
            return;
        };
        let tmp = TempDir::new("ca-pure");
        let ws = tmp.path().join("ws");
        repo(&ws, &[("a.txt", "1\n")]);
        std::fs::write(ws.join("untracked.txt"), "u\n").unwrap();
        let index_before = std::fs::read(ws.join(".git/index")).unwrap();
        let objects = |p: &Path| -> usize {
            let mut n = 0;
            let mut stack = vec![p.join(".git/objects")];
            while let Some(d) = stack.pop() {
                for e in std::fs::read_dir(d).unwrap().flatten() {
                    if e.path().is_dir() {
                        stack.push(e.path());
                    } else {
                        n += 1;
                    }
                }
            }
            n
        };
        let objects_before = objects(&ws);
        let (tool, jobs) = agent(&write, Duration::from_secs(20), FakeRunner::exit(0, ""));
        let job = run_to_end(&tool, &jobs, &test_ctx(&ws)).await;
        assert_eq!(job.outcome, JobOutcome::Done);
        assert_eq!(std::fs::read(ws.join(".git/index")).unwrap(), index_before);
        assert_eq!(
            objects(&ws),
            objects_before,
            "no object was added to the repository"
        );
    }

    /// Unix only: it makes a file unreadable through its permission bits.
    #[cfg(unix)]
    #[tokio::test]
    async fn when_git_cannot_read_the_folder_nothing_is_claimed() {
        use std::os::unix::fs::PermissionsExt;
        let write = sh_program(WRITE_TWO_LINES).unwrap();
        let tmp = TempDir::new("ca-unknown");
        let ws = tmp.path().join("ws");
        repo(&ws, &[("a.txt", "1\n")]);
        // A file git cannot read makes `git add` fail: the changes cannot be known.
        std::fs::write(ws.join("locked.txt"), "x\n").unwrap();
        std::fs::set_permissions(
            ws.join("locked.txt"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        if std::fs::read(ws.join("locked.txt")).is_ok() {
            return; // running as a user that can read anything
        }
        let (tool, jobs) = agent(&write, Duration::from_secs(20), FakeRunner::exit(0, ""));
        let job = run_to_end(&tool, &jobs, &test_ctx(&ws)).await;
        std::fs::set_permissions(
            ws.join("locked.txt"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(
            job.summary.contains("I could not list what it changed"),
            "{}",
            job.summary
        );
        assert!(
            !job.summary.contains("It changed no files"),
            "{}",
            job.summary
        );
    }

    #[tokio::test]
    async fn commits_the_agent_made_are_counted() {
        let Some((job, _, _t)) = job_with(
            "ca-commit",
            &[("a.txt", "1\n")],
            "",
            "echo z > z.txt; git add -A; git -c user.name=t -c user.email=t@t commit -qm z; echo y > y.txt; git add -A; git -c user.name=t -c user.email=t@t commit -qm y",
        )
        .await
        else {
            return;
        };
        assert!(
            job.summary.contains(
                "It changed 2 files (y.txt and z.txt): 2 lines added, 0 removed. It made 2 commits."
            ),
            "{}",
            job.summary
        );
    }

    #[tokio::test]
    async fn a_repository_that_runs_code_for_git_does_not_get_to() {
        let Some(write) = sh_agent(
            "a_repository_that_runs_code_for_git_does_not_get_to",
            WRITE_TWO_LINES,
        ) else {
            return;
        };
        // A hook, a filter and an external diff that would leave a mark if git ran them.
        let tmp = TempDir::new("ca-evil");
        let ws = tmp.path().join("ws");
        repo(
            &ws,
            &[
                ("a.txt", "1\n"),
                (".gitattributes", "*.txt filter=evil diff=evil\n"),
            ],
        );
        let mark = tmp.path().join("mark");
        let config = format!(
            "[filter \"evil\"]\n\tclean = touch {m}; cat\n\tsmudge = touch {m}; cat\n[diff \"evil\"]\n\ttextconv = touch {m}; cat\n[core]\n\tfsmonitor = touch {m}\n\thooksPath = {h}\n",
            m = fwd(&mark),
            h = fwd(&tmp.path().join("hooks"))
        );
        let mut text = std::fs::read_to_string(ws.join(".git/config")).unwrap();
        text.push_str(&config);
        std::fs::write(ws.join(".git/config"), text).unwrap();
        let (tool, jobs) = agent(&write, Duration::from_secs(20), FakeRunner::exit(0, ""));
        let job = run_to_end(&tool, &jobs, &test_ctx(&ws)).await;
        assert_eq!(job.outcome, JobOutcome::Done, "{}", job.summary);
        assert!(
            !mark.exists(),
            "git ran something the repository configured"
        );
    }

    #[tokio::test]
    async fn a_failing_check_after_the_agent_means_not_finished_and_its_words_are_unverified() {
        let Some(script) = sh_agent(
            "a_failing_check_after_the_agent_means_not_finished_and_its_words_are_unverified",
            "echo z > z.txt; echo 'I fixed everything and all tests pass'",
        ) else {
            return;
        };
        let tmp = TempDir::new("ca-failcheck");
        let ws = tmp.path().join("ws");
        repo(&ws, &[("Cargo.toml", "[package]\n")]);
        let runner = FakeRunner::exit(101, "test result: FAILED. 1 passed; 1 failed;\n");
        let (tool, jobs) = agent(&script, Duration::from_secs(20), runner);
        let job = run_to_end(&tool, &jobs, &test_ctx(&ws)).await;
        assert_eq!(job.outcome, JobOutcome::Unfinished, "{}", job.summary);
        assert!(
            job.summary
                .ends_with("Checks: cargo test: failed (1 of 2 tests failed)"),
            "{}",
            job.summary
        );
        assert!(!job.summary.contains("all tests pass"));
        assert_eq!(
            job.detail.as_deref(),
            Some("I fixed everything and all tests pass")
        );
    }

    #[tokio::test]
    async fn a_failing_agent_fails_the_job_and_a_slow_one_ends_unfinished() {
        let Some(fail) = sh_agent(
            "a_failing_agent_fails_the_job_and_a_slow_one_ends_unfinished",
            "echo oops >&2; exit 3",
        ) else {
            return;
        };
        let tmp = TempDir::new("ca-fail");
        let ws = tmp.path().join("ws");
        repo(&ws, &[("a.txt", "x\n")]);
        let (tool, jobs) = agent(&fail, Duration::from_secs(10), FakeRunner::exit(0, ""));
        let job = run_to_end(&tool, &jobs, &test_ctx(&ws)).await;
        assert_eq!(job.outcome, JobOutcome::Failed);
        assert!(job.summary.contains("oops"), "{}", job.summary);

        let (tool, jobs) = agent(
            &sleeper(),
            Duration::from_millis(100),
            FakeRunner::exit(0, ""),
        );
        let ctx = test_ctx(&ws);
        tool.call(json!({"task": "5", "title": "slow"}), &ctx)
            .await
            .unwrap();
        jobs.wait_idle().await;
        let job = jobs.last_finished().unwrap();
        assert_eq!(job.outcome, JobOutcome::Unfinished);
        assert!(job.summary.contains("limit"), "{}", job.summary);
        assert!(
            job.summary.ends_with("\nChecks: not run"),
            "{}",
            job.summary
        );
    }

    #[tokio::test]
    async fn a_missing_binary_fails_the_job() {
        let tmp = TempDir::new("ca-missing");
        let ws = tmp.path().join("ws");
        let (tool, jobs) = agent(
            &["/definitely/not/here"],
            Duration::from_secs(1),
            FakeRunner::exit(0, ""),
        );
        let job = run_to_end(&tool, &jobs, &test_ctx(&ws)).await;
        assert_eq!(job.outcome, JobOutcome::Failed);
        assert!(job.summary.contains("could not start"), "{}", job.summary);
    }

    #[tokio::test]
    async fn the_call_returns_at_once_and_cancel_task_stops_the_job() {
        let tmp = TempDir::new("ca-cancel");
        let ws = tmp.path().join("ws");
        let (tool, jobs) = agent(&sleeper(), Duration::from_secs(60), FakeRunner::exit(0, ""));
        let ctx = test_ctx(&ws);
        let out = tokio::time::timeout(
            Duration::from_secs(5),
            tool.call(json!({"task": "30", "title": "long one"}), &ctx),
        )
        .await
        .expect("the call must not wait for the agent")
        .unwrap();
        assert!(out.contains("Started the coding agent"), "{out}");
        let running = jobs.running_jobs();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].kind, JobKind::Code);
        // The turn ending does not stop it; only cancel_task does.
        ctx.cancel.cancel();
        assert!(jobs.is_running());
        assert!(matches!(
            jobs.cancel_one(Some("long one")),
            crate::jobs::CancelResult::Cancelled(_)
        ));
        jobs.wait_idle().await;
        assert_eq!(jobs.last_finished().unwrap().outcome, JobOutcome::Cancelled);
    }

    /// Spawns a shell that starts a long-lived grandchild and records its pid.
    #[cfg(unix)]
    fn grandchild_command(pidfile: &Path) -> Vec<String> {
        vec![
            "/bin/sh".into(),
            "-c".into(),
            format!("sleep 60 & echo $! > '{}'; wait", pidfile.display()),
            "sh".into(),
        ]
    }

    #[cfg(unix)]
    fn alive(pid: i32) -> bool {
        std::process::Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[cfg(unix)]
    async fn pid_from(path: &Path) -> i32 {
        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(path)
                && let Ok(pid) = text.trim().parse()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("grandchild never started");
    }

    #[cfg(unix)]
    async fn gone(pid: i32) -> bool {
        for _ in 0..100 {
            if !alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_and_cancel_kill_grandchildren() {
        let tmp = TempDir::new("ca-pg");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        for cancel in [false, true] {
            let pidfile = tmp.path().join(format!("pid-{cancel}"));
            let command = grandchild_command(&pidfile);
            let timeout = if cancel {
                Duration::from_secs(60)
            } else {
                Duration::from_millis(500)
            };
            let token = CancellationToken::new();
            if cancel {
                let (t, pf) = (token.clone(), pidfile.clone());
                tokio::spawn(async move {
                    pid_from(&pf).await;
                    t.cancel();
                });
            }
            let end = run_agent(&command, "x", &ws, timeout, &token).await;
            assert!(
                matches!(
                    (&end, cancel),
                    (AgentEnd::Cancelled, true) | (AgentEnd::TimedOut, false)
                ),
                "cancel={cancel}"
            );
            let pid = pid_from(&pidfile).await;
            assert!(
                gone(pid).await,
                "grandchild {pid} survived (cancel={cancel})"
            );
        }
    }

    /// An agent that only talks: its words are kept as the detail, and nothing is claimed.
    #[tokio::test]
    async fn an_agent_that_only_talks_changed_nothing() {
        let tmp = TempDir::new("ca-talk");
        let ws = tmp.path().join("ws");
        repo(&ws, &[("a.txt", "x\n")]);
        let (tool, jobs) = agent(
            &printer("finished"),
            Duration::from_secs(20),
            FakeRunner::exit(0, ""),
        );
        let job = run_to_end(&tool, &jobs, &test_ctx(&ws)).await;
        assert_eq!(job.outcome, JobOutcome::Done, "{}", job.summary);
        assert!(
            job.summary.contains("It changed no files that git tracks."),
            "{}",
            job.summary
        );
        // The task ("go") is the agent's last argument, so the printer says it too.
        assert_eq!(job.detail.as_deref(), Some("finished go"));
    }

    /// An agent that exits but leaves a child holding its output (a dev server) does not hang
    /// the job: the time limit and a cancel still end it.
    #[tokio::test]
    async fn an_agent_whose_child_keeps_its_output_open_still_ends() {
        const T: &str = "an_agent_whose_child_keeps_its_output_open_still_ends";
        // The background `sleep` inherits the agent's stdout; the agent itself exits at once.
        let Some(command) = sh_agent(T, "sleep 30 & echo $! > ../child.pid; echo started") else {
            return;
        };
        let tmp = TempDir::new("ca-held");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let stop_child = || {
            // The unix group stop already ended it; on Windows the orphan is stopped here.
            if let Ok(pid) = std::fs::read_to_string(tmp.path().join("child.pid")) {
                let _ = std::process::Command::new(posix_sh().unwrap())
                    .args(["-c", &format!("kill {} 2>/dev/null", pid.trim())])
                    .status();
            }
        };
        // The time limit.
        let started = std::time::Instant::now();
        let end = run_agent(
            &command,
            "go",
            &ws,
            Duration::from_secs(2),
            &CancellationToken::new(),
        )
        .await;
        stop_child();
        assert!(
            matches!(end, AgentEnd::TimedOut),
            "the job hung on the pipe"
        );
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "{:?}",
            started.elapsed()
        );
        // A cancel.
        let token = CancellationToken::new();
        let t = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            t.cancel();
        });
        let started = std::time::Instant::now();
        let end = run_agent(&command, "go", &ws, Duration::from_secs(120), &token).await;
        stop_child();
        assert!(matches!(end, AgentEnd::Cancelled), "cancel did not end it");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "{:?}",
            started.elapsed()
        );
    }

    /// Windows: a grandchild started by the agent dies with it, on a timeout and on a cancel
    /// (`taskkill /T`).
    #[cfg(windows)]
    #[tokio::test]
    async fn timeout_and_cancel_kill_grandchildren_on_windows() {
        let tmp = TempDir::new("ca-tree");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let alive = |pid: u32| {
            std::process::Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).contains(&pid.to_string()))
                .unwrap_or(false)
        };
        for cancel in [false, true] {
            let pidfile = tmp.path().join(format!("pid-{cancel}.txt"));
            // The task ("x") is appended after the script block, which ignores it.
            let script = format!(
                "& {{ $p = Start-Process -PassThru -WindowStyle Hidden -FilePath 'powershell.exe' \
                 -ArgumentList '-NoProfile -Command Start-Sleep 60'; \
                 Set-Content -Encoding ascii -Path '{}' -Value $p.Id; Wait-Process -Id $p.Id }}",
                pidfile.display()
            );
            let command = vec![
                crate::testutil::windows_powershell(),
                "-NoProfile".to_owned(),
                "-NonInteractive".to_owned(),
                "-Command".to_owned(),
                script,
            ];
            let read_pid = |path: PathBuf| async move {
                for _ in 0..300 {
                    if let Ok(text) = std::fs::read_to_string(&path)
                        && let Ok(pid) = text.trim().parse::<u32>()
                    {
                        return Some(pid);
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                None
            };
            let token = CancellationToken::new();
            if cancel {
                let (t, pf) = (token.clone(), pidfile.clone());
                tokio::spawn(async move {
                    read_pid(pf).await;
                    t.cancel();
                });
            }
            let timeout = if cancel {
                Duration::from_secs(120)
            } else {
                Duration::from_secs(10)
            };
            let end = run_agent(&command, "x", &ws, timeout, &token).await;
            assert!(
                matches!(
                    (&end, cancel),
                    (AgentEnd::Cancelled, true) | (AgentEnd::TimedOut, false)
                ),
                "cancel={cancel}"
            );
            let pid = read_pid(pidfile)
                .await
                .expect("the grandchild wrote its pid");
            let mut gone = false;
            for _ in 0..100 {
                if !alive(pid) {
                    gone = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert!(gone, "grandchild {pid} survived (cancel={cancel})");
        }
    }

    #[test]
    fn coding_agent_is_sensitive() {
        let tool = CodingAgent::new(vec!["x".into()], Duration::from_secs(1), JobRegistry::new());
        assert!(tool.sensitive());
    }
}
