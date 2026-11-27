//! Run AppleScript (or JavaScript for Automation) through `osascript`.
//!
//! The script text is always a constant written in this crate. Values from the model or the
//! user are passed as separate arguments (`on run argv` / `function run(argv)`), never pasted
//! into the script, so they cannot change what the script does.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;

use crate::error::AgentError;

/// Default time limit of one script. Calendar queries over many events can be slow.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

/// Script language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    /// AppleScript: the script receives its arguments in `on run argv`.
    AppleScript,
    /// JavaScript for Automation: the script receives them in `function run(argv)`.
    JavaScript,
}

impl Lang {
    fn flag(self) -> &'static str {
        match self {
            Lang::AppleScript => "AppleScript",
            Lang::JavaScript => "JavaScript",
        }
    }
}

/// Run `script` with `args` and return its trimmed standard output.
///
/// Errors carry a message the model can act on; a missing Automation permission says where the
/// user can grant it.
pub async fn run(
    lang: Lang,
    script: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<String, AgentError> {
    let mut child = tokio::process::Command::new("osascript")
        .arg("-l")
        .arg(lang.flag())
        .arg("-")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| AgentError::tool(format!("could not start osascript: {e}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(script.as_bytes())
            .await
            .map_err(|e| AgentError::tool(format!("could not send the script: {e}")))?;
        // Dropping stdin closes it, so osascript starts running the script.
    }
    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(r) => r.map_err(|e| AgentError::tool(format!("osascript failed: {e}")))?,
        Err(_) => {
            return Err(AgentError::tool(format!(
                "the app did not answer within {} seconds",
                timeout.as_secs()
            )));
        }
    };
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned());
    }
    Err(AgentError::tool(explain_error(&String::from_utf8_lossy(
        &output.stderr,
    ))))
}

/// Turn an `osascript` error into advice for the model.
pub fn explain_error(stderr: &str) -> String {
    let stderr = stderr.trim();
    if stderr.contains("-1743") || stderr.contains("Not authorized to send Apple events") {
        return "macOS has not allowed Emily to control this app. Tell the user to open System \
                Settings → Privacy & Security → Automation and turn on the app under Emily, \
                then try again."
            .into();
    }
    if stderr.contains("-25211") || stderr.contains("-1719") || stderr.contains("assistive access")
    {
        return "Turn on System Settings → Privacy & Security → Accessibility → Emily.".into();
    }
    if stderr.contains("-1728") || stderr.contains("Can't get") {
        return format!("not found: {}", last_line(stderr));
    }
    if stderr.contains("-600") || stderr.contains("isn't running") {
        return "the app is not running or did not respond".into();
    }
    format!("the app reported an error: {}", last_line(stderr))
}

fn last_line(s: &str) -> &str {
    s.lines().last().unwrap_or(s).trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_errors_say_where_to_grant_access() {
        let e = explain_error(
            "execution error: Not authorized to send Apple events to Reminders. (-1743)",
        );
        assert!(e.contains("Privacy & Security → Automation"));
        assert!(explain_error("x (-600)").contains("not running"));
        assert!(explain_error("error: Can't get list \"Foo\". (-1728)").starts_with("not found"));
        assert!(explain_error("boom").contains("boom"));
        let ax = explain_error("osascript is not allowed assistive access. (-25211)");
        assert!(ax.contains("Privacy & Security → Accessibility → Emily"));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn arguments_are_data_not_code() {
        let script = "on run argv\nreturn item 1 of argv\nend run";
        let tricky = "\" & (do shell script \"echo pwned\") & \"";
        let out = run(Lang::AppleScript, script, &[tricky], DEFAULT_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(out, tricky);
        let js = "function run(argv) { return argv.length + ':' + argv[0]; }";
        let out = run(Lang::JavaScript, js, &["a b"], DEFAULT_TIMEOUT)
            .await
            .unwrap();
        assert_eq!(out, "1:a b");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn script_errors_are_reported() {
        let err = run(Lang::AppleScript, "error \"nope\"", &[], DEFAULT_TIMEOUT)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("nope"), "{err}");
    }
}
