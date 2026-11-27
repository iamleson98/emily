//! `appearance`: switch between dark and light mode.

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::enum_field;
use crate::error::AgentError;
use crate::tools::mac::osa::{self, Lang};
use crate::tools::{Tool, ToolContext};

const MODES: &[&str] = &["dark", "light", "toggle"];

/// Argument: dark | light | toggle. Output: "true" when dark mode is now on.
pub(super) const SCRIPT: &str = r#"on run argv
	set m to item 1 of argv
	tell application "System Events"
		tell appearance preferences
			if m is "toggle" then
				set dark mode to not dark mode
			else
				set dark mode to (m is "dark")
			end if
			return dark mode as text
		end tell
	end tell
end run"#;

/// The `appearance` tool.
pub struct Appearance;

#[async_trait]
impl Tool for Appearance {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "appearance".into(),
            description: "Switch the Mac between dark mode and light mode, or toggle it.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {"mode": {"type": "string", "enum": MODES}},
                "required": ["mode"],
                "additionalProperties": false
            }),
        }
    }

    fn sensitive(&self) -> bool {
        true
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let mode = enum_field(&input, "mode", MODES)?;
        let out = osa::run(Lang::AppleScript, SCRIPT, &[&mode], osa::DEFAULT_TIMEOUT).await?;
        Ok(if out == "true" {
            "Dark mode is on."
        } else {
            "Light mode is on."
        }
        .into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags() {
        assert!(Appearance.sensitive());
        assert!(Appearance.sensitive_for(&json!({"mode": "dark"})));
        assert!(!Appearance.untrusted());
    }

    #[tokio::test]
    async fn rejects_unknown_mode() {
        let ctx = crate::testutil::test_ctx(std::path::Path::new("/tmp"));
        assert!(
            Appearance
                .call(json!({"mode": "purple"}), &ctx)
                .await
                .is_err()
        );
        assert!(Appearance.call(json!({}), &ctx).await.is_err());
    }
}
