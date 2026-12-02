//! `ui_look` and `ui_act` through Windows UI Automation (see the parent module).
//!
//! The Windows twin of `mac/control/ui.rs`: the same tool names, schemas, element numbering,
//! answers and safety rules. Roles are UI Automation control types, shown to the model with the
//! same words as on the Mac (`Edit` is a "text field"; see `policy::ROLES`).
//!
//! - `scripts`: the four constant PowerShell scripts (UI Automation through .NET).
//! - `policy`: what is never touched, what is staged for the user's yes, keys and SendKeys.
//! - `engine`: shared state, formatting, planning, judging and the two tools.
//!
//! `policy`, `scripts` and `engine` are plain Rust; the unit tests also run on other systems
//! (`tools/mod.rs` compiles them for tests there). Only `RealPs` needs Windows.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::error::AgentError;
use crate::tools::Tool;

mod engine;
mod policy;
mod scripts;

use engine::{Env, Runner};

/// Runs the scripts with Windows PowerShell.
struct RealPs;

#[async_trait]
impl Runner for RealPs {
    async fn run(
        &self,
        script: &'static str,
        env: Env,
        timeout: Duration,
    ) -> Result<String, AgentError> {
        let refs: Vec<(&str, &str)> = env.iter().map(|(n, v)| (*n, v.as_str())).collect();
        super::ps::run(script, &refs, timeout).await
    }
}

/// The tools of this group: `ui_look` and `ui_act`, sharing one list of numbered elements.
pub fn tools() -> Vec<Arc<dyn Tool>> {
    engine::make_tools(Arc::new(RealPs))
}

#[cfg(test)]
mod tests {
    use super::scripts::{CLICK_SCRIPT, LOOK_SCRIPT, PROBE_SCRIPT, TYPE_SCRIPT};
    use super::*;
    use crate::testutil::test_ctx;
    use serde_json::json;

    /// Every script is valid PowerShell (the parser, not a run: nothing is touched).
    #[tokio::test]
    async fn scripts_parse() {
        for (name, script) in [
            ("look", LOOK_SCRIPT),
            ("probe", PROBE_SCRIPT),
            ("click", CLICK_SCRIPT),
            ("type", TYPE_SCRIPT),
        ] {
            let errors = super::super::ps::parse_errors(script).await;
            assert!(errors.is_empty(), "{name}: {errors:?}");
        }
    }

    /// Each script, encoded the way `ps::run` sends it, fits on a command line.
    #[test]
    fn encoded_scripts_fit_on_a_command_line() {
        for script in [LOOK_SCRIPT, PROBE_SCRIPT, CLICK_SCRIPT, TYPE_SCRIPT] {
            let encoded = super::super::ps::encode_command(script);
            assert!(encoded.len() < 31_000, "{} characters", encoded.len());
        }
    }

    /// The PowerShell escaping of typed text gives what the Rust reference gives.
    #[tokio::test]
    async fn typed_text_is_escaped_the_same_in_powershell() {
        let s = TYPE_SCRIPT;
        let start = s.find("function EscKeys").expect("EscKeys");
        let end = start + s[start..].find("\n$f=Pick").expect("end of EscKeys");
        let script: &'static str = Box::leak(
            format!("{}\nWrite-Output (EscKeys $env:EMILY_X)\n", &s[start..end]).into_boxed_str(),
        );
        for text in [
            "hello",
            "a+b",
            "100% sure (really) ~^",
            "{braces} [brackets]",
            "Xin chào, thế giới",
            "a\"b'c $(Write-Output pwned)",
        ] {
            let out = super::super::ps::run(script, &[("EMILY_X", text)], Duration::from_secs(30))
                .await
                .unwrap();
            assert_eq!(out, policy::sendkeys_escape(text), "{text}");
        }
    }

    /// Asking for an app that is not running is a clean error (the script reads the window
    /// list, so it needs a desktop session, which the Windows CI runners have).
    #[tokio::test]
    async fn an_app_that_is_not_running_is_a_clean_error() {
        let tools = tools();
        let ctx = test_ctx(std::path::Path::new("."));
        let err = tools[0]
            .call(json!({"app": "emily-no-such-app-zzz"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not running"), "{err}");
    }

    /// Open Notepad, look at it, type into it, close it without saving. Needs an interactive
    /// desktop (UI Automation, SendKeys), so it is not run by default:
    /// `cargo test -p emily-agent notepad -- --ignored`.
    #[tokio::test]
    #[ignore = "needs an interactive desktop; opens and closes Notepad"]
    async fn notepad_look_type_and_close() {
        let mut child = std::process::Command::new("notepad.exe")
            .spawn()
            .expect("start notepad");
        tokio::time::sleep(Duration::from_secs(3)).await;
        let tools = tools();
        let ctx = test_ctx(std::path::Path::new("."));
        let looked = tools[0].call(json!({"app": "notepad"}), &ctx).await;
        let typed = tools[1]
            .call(json!({"action": "type", "text": "hello from emily"}), &ctx)
            .await;
        // Close without saving: stop the process.
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::process::Command::new("taskkill")
            .args(["/IM", "notepad.exe", "/F"])
            .output();
        let looked = looked.expect("ui_look notepad");
        assert!(looked.contains("[1]"), "{looked}");
        let typed = typed.expect("ui_act type");
        assert!(typed.contains("Done"), "{typed}");
    }
}
