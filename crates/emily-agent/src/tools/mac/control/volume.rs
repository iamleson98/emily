//! `volume`: the Mac's output volume and mute.

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::enum_field;
use crate::error::AgentError;
use crate::tools::mac::osa::{self, Lang};
use crate::tools::{Tool, ToolContext};

const ACTIONS: &[&str] = &["get", "set", "up", "down", "mute", "unmute"];
const STEP: i64 = 10;

/// Output: "<volume>\t<muted>".
pub(super) const GET_SCRIPT: &str = r#"on run argv
	set s to get volume settings
	return ((output volume of s) as text) & tab & ((output muted of s) as text)
end run"#;

/// Argument: level 0-100.
pub(super) const SET_SCRIPT: &str = r#"on run argv
	set volume output volume (item 1 of argv as integer)
	return "ok"
end run"#;

/// Argument: "true" or "false".
pub(super) const MUTE_SCRIPT: &str = r#"on run argv
	set volume output muted (item 1 of argv is "true")
	return "ok"
end run"#;

/// Parse the `get` reply into (volume, muted). The volume is `None` for outputs without a
/// software volume (some HDMI/USB devices report "missing value").
pub(crate) fn parse_state(raw: &str) -> (Option<i64>, bool) {
    let mut parts = raw.split('\t');
    let volume = parts.next().and_then(|v| v.trim().parse::<i64>().ok());
    let muted = parts.next().is_some_and(|m| m.trim() == "true");
    (volume, muted)
}

/// Clamp a requested level to 0..=100, rejecting non-integers.
pub(crate) fn level_arg(input: &Value) -> Result<i64, AgentError> {
    let v = input
        .get("level")
        .ok_or_else(|| AgentError::tool("`set` needs a `level` from 0 to 100"))?;
    let n = v
        .as_i64()
        .or_else(|| v.as_f64().map(|f| f.round() as i64))
        .ok_or_else(|| AgentError::tool("`level` must be a number from 0 to 100"))?;
    if (0..=100).contains(&n) {
        Ok(n)
    } else {
        Err(AgentError::tool("`level` must be between 0 and 100"))
    }
}

/// New level after a step up or down.
pub(crate) fn stepped(current: i64, up: bool) -> i64 {
    (if up { current + STEP } else { current - STEP }).clamp(0, 100)
}

fn describe(volume: Option<i64>, muted: bool) -> String {
    match (volume, muted) {
        (Some(v), true) => format!("Volume is {v}%, muted."),
        (Some(v), false) => format!("Volume is {v}%."),
        (None, true) => "Output is muted.".into(),
        (None, false) => "Output volume is not adjustable on this device.".into(),
    }
}

async fn state() -> Result<(Option<i64>, bool), AgentError> {
    let raw = osa::run(Lang::AppleScript, GET_SCRIPT, &[], osa::DEFAULT_TIMEOUT).await?;
    Ok(parse_state(&raw))
}

async fn set_level(level: i64) -> Result<(), AgentError> {
    osa::run(
        Lang::AppleScript,
        SET_SCRIPT,
        &[&level.to_string()],
        osa::DEFAULT_TIMEOUT,
    )
    .await
    .map(|_| ())
}

/// The `volume` tool.
pub struct Volume;

#[async_trait]
impl Tool for Volume {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "volume".into(),
            description: "Read or change the Mac's output volume: get, set (with `level` 0-100), \
                          up or down (by 10), mute, unmute."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ACTIONS},
                    "level": {"type": "integer", "minimum": 0, "maximum": 100,
                              "description": "Target volume for `set`."}
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        match enum_field(&input, "action", ACTIONS)?.as_str() {
            "get" => {
                let (v, m) = state().await?;
                Ok(describe(v, m))
            }
            "set" => {
                let level = level_arg(&input)?;
                set_level(level).await?;
                Ok(format!("Volume set to {level}%."))
            }
            action @ ("up" | "down") => {
                let (current, _) = state().await?;
                let current = current.ok_or_else(|| {
                    AgentError::tool("this output device has no adjustable volume")
                })?;
                let level = stepped(current, action == "up");
                set_level(level).await?;
                Ok(format!("Volume {action} to {level}%."))
            }
            action => {
                let mute = action == "mute";
                osa::run(
                    Lang::AppleScript,
                    MUTE_SCRIPT,
                    &[if mute { "true" } else { "false" }],
                    osa::DEFAULT_TIMEOUT,
                )
                .await?;
                Ok(if mute { "Muted." } else { "Unmuted." }.into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_state() {
        assert_eq!(parse_state("45\tfalse"), (Some(45), false));
        assert_eq!(parse_state("0\ttrue"), (Some(0), true));
        assert_eq!(parse_state("missing value\tfalse"), (None, false));
    }

    #[test]
    fn validates_level() {
        assert_eq!(level_arg(&json!({"level": 30})).unwrap(), 30);
        assert_eq!(level_arg(&json!({"level": 30.4})).unwrap(), 30);
        assert!(level_arg(&json!({"level": 101})).is_err());
        assert!(level_arg(&json!({"level": -1})).is_err());
        assert!(level_arg(&json!({"level": "loud"})).is_err());
        assert!(level_arg(&json!({})).is_err());
    }

    #[test]
    fn steps_clamp() {
        assert_eq!(stepped(95, true), 100);
        assert_eq!(stepped(5, false), 0);
        assert_eq!(stepped(50, true), 60);
    }

    #[test]
    fn flags_and_text() {
        assert!(!Volume.sensitive());
        assert!(!Volume.untrusted());
        assert_eq!(describe(Some(40), true), "Volume is 40%, muted.");
    }

    #[tokio::test]
    async fn rejects_bad_input_before_running() {
        let ctx = crate::testutil::test_ctx(std::path::Path::new("/tmp"));
        assert!(Volume.call(json!({"action": "set"}), &ctx).await.is_err());
        assert!(
            Volume
                .call(json!({"action": "set", "level": 500}), &ctx)
                .await
                .is_err()
        );
        assert!(Volume.call(json!({"action": "boom"}), &ctx).await.is_err());
    }
}
