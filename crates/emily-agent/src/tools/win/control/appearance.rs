//! `appearance`: switch between dark and light mode.

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::enum_field;
use crate::error::AgentError;
use crate::tools::win::ps;
use crate::tools::{Tool, ToolContext};

const MODES: &[&str] = &["dark", "light", "toggle"];

/// Argument `EMILY_MODE`: dark | light | toggle. Sets the app and the system theme (the two
/// values Windows Settings changes) and tells open windows. Output: "true" when dark mode is
/// now on.
pub(super) const SCRIPT: &str = concat!(
    win_helper!(),
    r##"$key = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize'
if (-not (Test-Path $key)) { New-Item -Path $key -Force | Out-Null }
$current = (Get-ItemProperty -Path $key).AppsUseLightTheme
if ($null -eq $current) { $current = 1 }
switch ($env:EMILY_MODE) {
  'dark' { $light = 0 }
  'light' { $light = 1 }
  'toggle' { if ($current -eq 0) { $light = 1 } else { $light = 0 } }
  default { throw 'unknown mode' }
}
Set-ItemProperty -Path $key -Name AppsUseLightTheme -Value $light -Type DWord
Set-ItemProperty -Path $key -Name SystemUsesLightTheme -Value $light -Type DWord
[EmilyWin]::SettingChanged('ImmersiveColorSet')
if ($light -eq 0) { 'true' } else { 'false' }
"##
);

/// The `appearance` tool.
pub struct Appearance;

#[async_trait]
impl Tool for Appearance {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "appearance".into(),
            description: "Switch the computer between dark mode and light mode, or toggle it."
                .into(),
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
        let out = ps::run(SCRIPT, &[("EMILY_MODE", &mode)], ps::DEFAULT_TIMEOUT).await?;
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
        let ctx = crate::testutil::test_ctx(std::path::Path::new("."));
        assert!(
            Appearance
                .call(json!({"mode": "purple"}), &ctx)
                .await
                .is_err()
        );
        assert!(Appearance.call(json!({}), &ctx).await.is_err());
    }
}
