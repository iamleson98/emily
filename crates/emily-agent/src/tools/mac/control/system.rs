//! `open_url` (links and Apple Maps directions) and `screen_power` (lock, display sleep).

use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::{enum_field, run_program};
use crate::error::AgentError;
use crate::tools::mac::osa::{self, Lang};
use crate::tools::{Tool, ToolContext, opt_str_field};

const MAX_URL_CHARS: usize = 2048;
const MAX_PLACE_CHARS: usize = 300;
const CGSESSION: &str =
    "/System/Library/CoreServices/Menu Extras/User.menu/Contents/Resources/CGSession";

/// Lock the screen with ctrl-cmd-q (fallback when CGSession is missing).
pub(super) const LOCK_SCRIPT: &str = r#"tell application "System Events"
	keystroke "q" using {control down, command down}
end tell"#;

/// Validate a link the model wants opened: http(s) or `maps:` only.
pub(crate) fn validate_url(raw: &str) -> Result<String, AgentError> {
    let url = raw.trim();
    if url.is_empty() {
        return Err(AgentError::tool("the URL is empty"));
    }
    if url.chars().count() > MAX_URL_CHARS {
        return Err(AgentError::tool("the URL is too long"));
    }
    if url.chars().any(char::is_control) {
        return Err(AgentError::tool("the URL contains control characters"));
    }
    let url = url.replace(' ', "%20");
    let lower = url.to_ascii_lowercase();
    let host_ok = |rest: &str| {
        rest.chars()
            .next()
            .is_some_and(|c| c != '/' && c != '?' && c != '#')
    };
    let allowed = if let Some(rest) = lower.strip_prefix("https://") {
        host_ok(rest)
    } else if let Some(rest) = lower.strip_prefix("http://") {
        host_ok(rest)
    } else {
        lower.starts_with("maps:")
    };
    if allowed {
        Ok(url)
    } else {
        Err(AgentError::tool(
            "only http(s) links and maps: queries can be opened (no file:, javascript: or app \
             schemes)",
        ))
    }
}

/// Apple Maps URL for directions to `to` (from `from`, or the current location).
pub(crate) fn directions_url(to: &str, from: Option<&str>) -> Result<String, AgentError> {
    let to = to.trim();
    if to.is_empty() || to.chars().count() > MAX_PLACE_CHARS || to.chars().any(char::is_control) {
        return Err(AgentError::tool("`directions_to` is not a valid place"));
    }
    let mut url = format!("https://maps.apple.com/?daddr={}", urlencoding::encode(to));
    if let Some(from) = from.map(str::trim).filter(|f| !f.is_empty()) {
        if from.chars().count() > MAX_PLACE_CHARS || from.chars().any(char::is_control) {
            return Err(AgentError::tool("`from` is not a valid place"));
        }
        url.push_str(&format!("&saddr={}", urlencoding::encode(from)));
    }
    Ok(url)
}

/// Opens a link or Apple Maps directions.
pub struct OpenUrl;

#[async_trait]
impl Tool for OpenUrl {
    fn egress(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "open_url".into(),
            description: "Open a web link (http/https) or a maps: query in the user's default \
                          app, or open Apple Maps directions with `directions_to` (and optional \
                          `from`, default is the current location). Give either `url` or \
                          `directions_to`."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "An http(s) or maps: link."},
                    "directions_to": {"type": "string", "description": "Destination for Apple Maps directions."},
                    "from": {"type": "string", "description": "Starting point for directions."}
                },
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, input: &Value) -> Option<String> {
        Some(if input.get("directions_to").is_some() {
            "Opening directions.".into()
        } else {
            "Opening that.".into()
        })
    }

    fn cached_hints(&self) -> Vec<String> {
        vec!["Opening directions.".into(), "Opening that.".into()]
    }

    // Not sensitive: opening a public web page in the browser is harmless, even when a page
    // Emily read suggested it, so it never asks. The egress guard still asks when the link
    // could carry private text out (after a file, clipboard or screen read).

    fn confirm_summary(&self, input: &Value) -> Option<String> {
        if let Some(to) = opt_str_field(input, "directions_to") {
            return Some(format!(
                "open Apple Maps directions to {}",
                crate::tools::summary_excerpt(to, 50)
            ));
        }
        let url = opt_str_field(input, "url")?;
        Some(if url.to_ascii_lowercase().starts_with("maps:") {
            "open a search in Apple Maps".to_owned()
        } else {
            format!("open {} in your browser", crate::tools::summary_url(url))
        })
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let (url, what) = match (
            opt_str_field(&input, "url"),
            opt_str_field(&input, "directions_to"),
        ) {
            (Some(_), Some(_)) => {
                return Err(AgentError::tool(
                    "give either `url` or `directions_to`, not both",
                ));
            }
            (Some(u), None) => (validate_url(u)?, "the link".to_owned()),
            (None, Some(to)) => (
                directions_url(to, opt_str_field(&input, "from"))?,
                format!("directions to {to}"),
            ),
            (None, None) => return Err(AgentError::tool("give a `url` or `directions_to`")),
        };
        let out = run_program(
            "/usr/bin/open",
            &[OsStr::new(&url)],
            Duration::from_secs(10),
        )
        .await?;
        if out.status.success() {
            Ok(format!("Opened {what}."))
        } else {
            Err(AgentError::tool("macOS could not open that link"))
        }
    }
}

/// What `screen_power` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PowerAction {
    Lock,
    DisplaySleep,
}

/// Locks the screen or puts the display to sleep.
pub struct ScreenPower;

#[async_trait]
impl Tool for ScreenPower {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "screen_power".into(),
            description:
                "Lock the Mac's screen (`lock`) or turn the display off (`display_sleep`).".into(),
            input_schema: json!({
                "type": "object",
                "properties": {"action": {"type": "string", "enum": ["lock", "display_sleep"]}},
                "required": ["action"],
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, input: &Value) -> Option<String> {
        Some(
            if input.get("action").and_then(Value::as_str) == Some("lock") {
                "Locking the screen."
            } else {
                "Turning the display off."
            }
            .into(),
        )
    }

    fn cached_hints(&self) -> Vec<String> {
        vec![
            "Locking the screen.".into(),
            "Turning the display off.".into(),
        ]
    }

    fn sensitive(&self) -> bool {
        true
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let action = match enum_field(&input, "action", &["lock", "display_sleep"])?.as_str() {
            "lock" => PowerAction::Lock,
            _ => PowerAction::DisplaySleep,
        };
        match action {
            PowerAction::DisplaySleep => {
                let out = run_program(
                    "/usr/bin/pmset",
                    &[OsStr::new("displaysleepnow")],
                    Duration::from_secs(10),
                )
                .await?;
                if out.status.success() {
                    Ok("Display turned off.".into())
                } else {
                    Err(AgentError::tool("could not put the display to sleep"))
                }
            }
            PowerAction::Lock => {
                if Path::new(CGSESSION).exists() {
                    let out = run_program(
                        CGSESSION,
                        &[OsStr::new("-suspend")],
                        Duration::from_secs(10),
                    )
                    .await?;
                    if !out.status.success() {
                        return Err(AgentError::tool("could not lock the screen"));
                    }
                } else {
                    osa::run(Lang::AppleScript, LOCK_SCRIPT, &[], osa::DEFAULT_TIMEOUT).await?;
                }
                Ok("Screen locked.".into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_web_and_maps_links() {
        assert_eq!(
            validate_url(" https://example.com/a b ").unwrap(),
            "https://example.com/a%20b"
        );
        assert!(validate_url("HTTP://example.com").is_ok());
        assert!(validate_url("maps:?q=coffee").is_ok());
    }

    #[test]
    fn refuses_other_schemes() {
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "tel:123",
            "x-apple.systempreferences:com.apple.preference",
            "slack://open",
            "ftp://example.com",
            "example.com",
            "https://",
            "https:///path",
            "",
            "https://a.com/\nfoo",
        ] {
            assert!(validate_url(bad).is_err(), "{bad:?}");
        }
        assert!(validate_url(&format!("https://a.com/{}", "x".repeat(3000))).is_err());
    }

    #[test]
    fn builds_directions() {
        assert_eq!(
            directions_url("Golden Gate Bridge, SF", None).unwrap(),
            "https://maps.apple.com/?daddr=Golden%20Gate%20Bridge%2C%20SF"
        );
        assert_eq!(
            directions_url("A&B", Some("1 Main St")).unwrap(),
            "https://maps.apple.com/?daddr=A%26B&saddr=1%20Main%20St"
        );
        assert_eq!(
            directions_url("X", Some("  ")).unwrap(),
            "https://maps.apple.com/?daddr=X"
        );
        assert!(directions_url("  ", None).is_err());
    }

    #[test]
    fn flags() {
        assert!(!OpenUrl.sensitive(), "opening a page never asks");
        assert!(OpenUrl.egress());
        assert!(!OpenUrl.untrusted());
        assert!(ScreenPower.sensitive());
        assert!(!ScreenPower.untrusted());
    }

    #[tokio::test]
    async fn open_url_rejects_before_running() {
        let ctx = crate::testutil::test_ctx(Path::new("/tmp"));
        assert!(OpenUrl.call(json!({}), &ctx).await.is_err());
        assert!(
            OpenUrl
                .call(json!({"url": "file:///etc/hosts"}), &ctx)
                .await
                .is_err()
        );
        assert!(
            OpenUrl
                .call(json!({"url": "https://a.com", "directions_to": "x"}), &ctx)
                .await
                .is_err()
        );
        assert!(
            ScreenPower
                .call(json!({"action": "reboot"}), &ctx)
                .await
                .is_err()
        );
    }
}
