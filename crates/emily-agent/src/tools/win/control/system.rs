//! `open_url` (links and map directions) and `screen_power` (lock, display sleep).

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::enum_field;
use crate::error::AgentError;
use crate::tools::win::ps;
use crate::tools::{Tool, ToolContext, opt_str_field};

const MAX_URL_CHARS: usize = 2048;
const MAX_PLACE_CHARS: usize = 300;

/// Argument `EMILY_URL`: an http(s) link checked by [`validate_url`]. Opens it in the default
/// browser (the script checks the start again, so nothing else can be started).
pub(super) const OPEN_SCRIPT: &str = r##"if ($env:EMILY_URL -notmatch '^https?://[^/?#\s]') { throw 'only http and https links can be opened' }
Start-Process -FilePath $env:EMILY_URL
'ok'
"##;

/// Turn the displays off (the same message the Mac's `pmset displaysleepnow` stands for).
pub(super) const DISPLAY_SLEEP_SCRIPT: &str = concat!(
    win_helper!(),
    r##"[EmilyWin]::MonitorOff()
'ok'
"##
);

/// Validate a link the model wants opened: http(s) only.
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
        false
    };
    if allowed {
        Ok(url)
    } else {
        Err(AgentError::tool(
            "only http(s) links can be opened (no file:, javascript: or app schemes)",
        ))
    }
}

/// Google Maps URL for directions to `to` (from `from`, or the current location).
pub(crate) fn directions_url(to: &str, from: Option<&str>) -> Result<String, AgentError> {
    let to = to.trim();
    if to.is_empty() || to.chars().count() > MAX_PLACE_CHARS || to.chars().any(char::is_control) {
        return Err(AgentError::tool("`directions_to` is not a valid place"));
    }
    let mut url = format!(
        "https://www.google.com/maps/dir/?api=1&destination={}",
        urlencoding::encode(to)
    );
    if let Some(from) = from.map(str::trim).filter(|f| !f.is_empty()) {
        if from.chars().count() > MAX_PLACE_CHARS || from.chars().any(char::is_control) {
            return Err(AgentError::tool("`from` is not a valid place"));
        }
        url.push_str(&format!("&origin={}", urlencoding::encode(from)));
    }
    Ok(url)
}

/// Opens a link or map directions.
pub struct OpenUrl;

#[async_trait]
impl Tool for OpenUrl {
    fn egress(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "open_url".into(),
            description: "Open a web link (http/https) in the user's default browser, or open \
                          map directions with `directions_to` (and optional `from`, default is \
                          the current location). Give either `url` or `directions_to`."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "An http(s) link."},
                    "directions_to": {"type": "string", "description": "Destination for map directions."},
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
                "open map directions to {}",
                crate::tools::summary_excerpt(to, 50)
            ));
        }
        let url = opt_str_field(input, "url")?;
        Some(format!(
            "open {} in your browser",
            crate::tools::summary_url(url)
        ))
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
        ps::run(OPEN_SCRIPT, &[("EMILY_URL", &url)], ps::DEFAULT_TIMEOUT)
            .await
            .map_err(|_| AgentError::tool("Windows could not open that link"))?;
        Ok(format!("Opened {what}."))
    }
}

/// What `screen_power` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PowerAction {
    Lock,
    DisplaySleep,
}

/// `rundll32.exe` in the Windows system folder.
fn rundll32() -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| "C:\\Windows".into());
    std::path::Path::new(&root)
        .join("System32")
        .join("rundll32.exe")
}

/// Lock the session: `rundll32.exe user32.dll,LockWorkStation`, started directly (no shell).
async fn lock_workstation() -> Result<(), AgentError> {
    let mut child = tokio::process::Command::new(rundll32())
        .arg("user32.dll,LockWorkStation")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| AgentError::tool(format!("could not run rundll32: {e}")))?;
    match tokio::time::timeout(Duration::from_secs(10), child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(_) => Err(AgentError::tool("could not lock the screen")),
        Err(_) => Err(AgentError::tool("locking the screen timed out")),
    }
}

/// Locks the screen or puts the display to sleep.
pub struct ScreenPower;

#[async_trait]
impl Tool for ScreenPower {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "screen_power".into(),
            description:
                "Lock the computer's screen (`lock`) or turn the display off (`display_sleep`)."
                    .into(),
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
                ps::run(DISPLAY_SLEEP_SCRIPT, &[], ps::DEFAULT_TIMEOUT)
                    .await
                    .map_err(|_| AgentError::tool("could not put the display to sleep"))?;
                Ok("Display turned off.".into())
            }
            PowerAction::Lock => {
                lock_workstation().await?;
                Ok("Screen locked.".into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_web_links() {
        assert_eq!(
            validate_url(" https://example.com/a b ").unwrap(),
            "https://example.com/a%20b"
        );
        assert!(validate_url("HTTP://example.com").is_ok());
    }

    #[test]
    fn refuses_other_schemes() {
        for bad in [
            "file:///C:/Windows/win.ini",
            "javascript:alert(1)",
            "tel:123",
            "ms-settings:privacy",
            "ms-windows-store://home",
            "maps:?q=coffee",
            "slack://open",
            "ftp://example.com",
            "\\\\server\\share",
            "C:\\Windows\\System32\\cmd.exe",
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
            "https://www.google.com/maps/dir/?api=1&destination=Golden%20Gate%20Bridge%2C%20SF"
        );
        assert_eq!(
            directions_url("A&B", Some("1 Main St")).unwrap(),
            "https://www.google.com/maps/dir/?api=1&destination=A%26B&origin=1%20Main%20St"
        );
        assert_eq!(
            directions_url("X", Some("  ")).unwrap(),
            "https://www.google.com/maps/dir/?api=1&destination=X"
        );
        assert!(directions_url("  ", None).is_err());
        assert!(directions_url("a\nb", None).is_err());
        // The built link passes the same check as a link from the model.
        assert!(validate_url(&directions_url("Hà Nội", None).unwrap()).is_ok());
    }

    #[test]
    fn summaries_and_flags() {
        assert!(!OpenUrl.sensitive(), "opening a page never asks");
        assert!(OpenUrl.egress());
        assert!(!OpenUrl.untrusted());
        assert!(ScreenPower.sensitive());
        assert!(!ScreenPower.untrusted());
        assert_eq!(
            OpenUrl
                .confirm_summary(&json!({"url": "https://example.com/docs?q=1"}))
                .unwrap(),
            "open example.com/docs in your browser"
        );
        assert!(
            OpenUrl
                .confirm_summary(&json!({"directions_to": "Hanoi"}))
                .unwrap()
                .contains("directions to Hanoi")
        );
    }

    #[tokio::test]
    async fn open_url_rejects_before_running() {
        let ctx = crate::testutil::test_ctx(std::path::Path::new("."));
        assert!(OpenUrl.call(json!({}), &ctx).await.is_err());
        assert!(
            OpenUrl
                .call(json!({"url": "file:///C:/Windows/win.ini"}), &ctx)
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
