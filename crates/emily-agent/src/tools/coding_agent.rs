//! `coding_agent`: delegate to an external coding agent CLI (e.g. `claude -p`).

use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::{Tool, ToolContext, str_field};
use crate::error::AgentError;

const STDOUT_TAIL_CHARS: usize = 4000;
const STDERR_TAIL_CHARS: usize = 1000;

/// Runs the configured coding-agent command with the task as its last argument.
pub struct CodingAgent {
    command: Vec<String>,
    timeout: Duration,
}

impl CodingAgent {
    /// `command` is the program followed by fixed arguments; the task is appended.
    pub fn new(command: Vec<String>, timeout: Duration) -> Self {
        Self { command, timeout }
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
    use std::os::windows::process::CommandExt;
    /// Do not flash a console window.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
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

#[async_trait]
impl Tool for CodingAgent {
    fn sensitive(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "coding_agent".into(),
            description: "Run the user's coding agent on a programming task inside the workspace \
                          folder: it can edit and run code in real projects. Slow (minutes). Use \
                          only when the user asks for it or the task needs running code; confirm \
                          the task first. Give a complete, explicit task."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "task": {"type": "string", "description": "Complete, self-contained task description."}
                },
                "required": ["task"],
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, _input: &Value) -> Option<String> {
        Some("Handing that to the coding agent. This may take a while.".into())
    }

    fn timeout(&self) -> Duration {
        // The call enforces its own deadline; this outer bound only guards against a hang.
        self.timeout + Duration::from_secs(15)
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let task = str_field(&input, "task")?;
        let (program, args) = self
            .command
            .split_first()
            .ok_or_else(|| AgentError::tool("no coding agent command configured"))?;
        std::fs::create_dir_all(&ctx.workspace)?;
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(args)
            .arg(task)
            .current_dir(&ctx.workspace)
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
        cmd.creation_flags(0x0800_0000);
        let child = cmd
            .spawn()
            .map_err(|e| AgentError::tool(format!("could not start `{program}`: {e}")))?;
        let pgid = child.id();

        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                terminate_group(pgid);
                Err(AgentError::Cancelled)
            }
            res = tokio::time::timeout(self.timeout, child.wait_with_output()) => match res {
                Err(_) => {
                    terminate_group(pgid);
                    Err(AgentError::tool(format!(
                        "the coding agent timed out after {} seconds and was stopped",
                        self.timeout.as_secs()
                    )))
                }
                Ok(Err(e)) => Err(AgentError::tool(format!("coding agent failed: {e}"))),
                Ok(Ok(out)) => {
                    let text = format_outcome(
                        &String::from_utf8_lossy(&out.stdout),
                        &String::from_utf8_lossy(&out.stderr),
                        &out.status.to_string(),
                        out.status.success(),
                    );
                    if out.status.success() { Ok(text) } else { Err(AgentError::Tool(text)) }
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, test_ctx};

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

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_command_in_workspace_with_task_last() {
        let tmp = TempDir::new("coding");
        let ctx = test_ctx(&tmp.path().join("ws"));
        let tool = CodingAgent::new(
            vec!["/bin/echo".into(), "--flag".into()],
            Duration::from_secs(10),
        );
        let out = tool.call(json!({"task": "do it"}), &ctx).await.unwrap();
        assert!(out.starts_with("--flag do it"), "{out}");
        assert!(out.contains("[exit status:"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failure_timeout_and_cancel() {
        let tmp = TempDir::new("coding2");
        let ctx = test_ctx(&tmp.path().join("ws"));
        let fail = CodingAgent::new(
            vec![
                "/bin/sh".into(),
                "-c".into(),
                "echo oops >&2; exit 3".into(),
                "sh".into(),
            ],
            Duration::from_secs(10),
        );
        let err = fail.call(json!({"task": "x"}), &ctx).await.unwrap_err();
        assert!(err.to_string().contains("oops"));

        let slow = CodingAgent::new(vec!["/bin/sleep".into()], Duration::from_millis(100));
        let err = slow.call(json!({"task": "5"}), &ctx).await.unwrap_err();
        assert!(err.to_string().contains("timed out"));

        let slow = CodingAgent::new(vec!["/bin/sleep".into()], Duration::from_secs(30));
        let cancel = ctx.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel.cancel();
        });
        assert!(matches!(
            slow.call(json!({"task": "5"}), &ctx).await,
            Err(AgentError::Cancelled)
        ));
    }

    #[tokio::test]
    async fn missing_binary_is_a_tool_error() {
        let tmp = TempDir::new("coding3");
        let ctx = test_ctx(&tmp.path().join("ws"));
        let tool = CodingAgent::new(vec!["/definitely/not/here".into()], Duration::from_secs(1));
        assert!(tool.call(json!({"task": "x"}), &ctx).await.is_err());
    }

    /// Spawns a shell that starts a long-lived grandchild and records its pid.
    #[cfg(unix)]
    fn grandchild_command(pidfile: &std::path::Path) -> Vec<String> {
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
    async fn pid_from(path: &std::path::Path) -> i32 {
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
    async fn timeout_kills_grandchildren() {
        let tmp = TempDir::new("pg-timeout");
        let ctx = test_ctx(&tmp.path().join("ws"));
        let pidfile = tmp.path().join("pid");
        let tool = CodingAgent::new(grandchild_command(&pidfile), Duration::from_millis(500));
        let err = tool.call(json!({"task": "x"}), &ctx).await.unwrap_err();
        assert!(err.to_string().contains("timed out"));
        let pid = pid_from(&pidfile).await;
        assert!(gone(pid).await, "grandchild {pid} survived the timeout");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_kills_grandchildren() {
        let tmp = TempDir::new("pg-cancel");
        let ctx = test_ctx(&tmp.path().join("ws"));
        let pidfile = tmp.path().join("pid");
        let tool = CodingAgent::new(grandchild_command(&pidfile), Duration::from_secs(30));
        let cancel = ctx.cancel.clone();
        let pf = pidfile.clone();
        tokio::spawn(async move {
            pid_from(&pf).await;
            cancel.cancel();
        });
        let res = tool.call(json!({"task": "x"}), &ctx).await;
        assert!(matches!(res, Err(AgentError::Cancelled)));
        let pid = pid_from(&pidfile).await;
        assert!(gone(pid).await, "grandchild {pid} survived the cancel");
    }

    #[test]
    fn coding_agent_is_sensitive() {
        assert!(CodingAgent::new(vec!["x".into()], Duration::from_secs(1)).sensitive());
    }
}
