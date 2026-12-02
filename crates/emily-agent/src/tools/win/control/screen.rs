//! `screen_context`: what the user is looking at (front app, window, browser tab).
//!
//! The front app and window title come from the foreground window. For a web browser the tab
//! title is the window title and the address is read from the address bar with UI Automation
//! (no browser extension and no debugging port needed).

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use crate::error::AgentError;
use crate::tools::win::ps;
use crate::tools::{Tool, ToolContext};

/// Output: a JSON object with app, window, browser, tab, url, browserError.
pub(super) const SCRIPT: &str = concat!(
    win_helper!(),
    ps_app_info!(),
    r##"Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$browsers = @{ chrome = 'Google Chrome'; msedge = 'Microsoft Edge'; firefox = 'Firefox'; brave = 'Brave'; opera = 'Opera'; vivaldi = 'Vivaldi'; arc = 'Arc'; chromium = 'Chromium' }
$out = [ordered]@{ app = $null; window = $null; browser = $null; tab = $null; url = $null; browserError = $null }
$bhwnd = $null
$btitle = ''
$front = [EmilyWin]::Foreground()
if ($front) {
  $f = $front.Split("`t")
  $info = Get-AppInfo ([int]$f[1]) $f[2]
  $out.app = $info.name
  if ($f[2]) { $out.window = $f[2] }
  if ($browsers.ContainsKey($info.proc.ToLower())) {
    $out.browser = $browsers[$info.proc.ToLower()]
    $bhwnd = $f[0]
    $btitle = $f[2]
  }
}
if (-not $bhwnd) {
  foreach ($line in [EmilyWin]::ListWindows()) {
    $w = $line.Split("`t")
    $proc = (Get-AppInfo ([int]$w[1]) $w[2]).proc.ToLower()
    if ($browsers.ContainsKey($proc)) {
      $out.browser = $browsers[$proc]
      $bhwnd = $w[0]
      $btitle = $w[2]
      break
    }
  }
}
if ($bhwnd) {
  $out.tab = $btitle -replace '\s+[-–—]\s+(Personal\s+[-–—]\s+)?(Google Chrome|Microsoft.{0,2}Edge|Mozilla Firefox|Brave|Opera|Vivaldi|Arc|Chromium)\s*$', ''
  try {
    $root = [System.Windows.Automation.AutomationElement]::FromHandle([IntPtr][int64]$bhwnd)
    $byClass = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::ClassNameProperty, 'OmniboxViewViews')
    $byId = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::AutomationIdProperty, 'urlbar-input')
    $cond = New-Object System.Windows.Automation.OrCondition($byClass, $byId)
    $bar = $null
    for ($attempt = 0; $attempt -lt 3 -and $null -eq $bar; $attempt++) {
      $bar = $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $cond)
      if ($null -eq $bar) { Start-Sleep -Milliseconds 400 }
    }
    if ($null -eq $bar) { throw 'the address bar was not found' }
    $value = $bar.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern).Current.Value
    if ($value) {
      $value = $value.Trim()
      if ($value -notmatch '^[a-zA-Z][a-zA-Z0-9+.-]*://|^(about|view-source|data|javascript):') { $value = 'https://' + $value }
      $out.url = $value
    }
  } catch {
    $out.browserError = $_.Exception.Message
  }
}
ConvertTo-Json -InputObject $out -Compress
"##
);

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Turn the script's JSON into text for the model.
pub(crate) fn format_context(raw: &str) -> Result<String, AgentError> {
    let v: Value = serde_json::from_str(raw)
        .map_err(|_| AgentError::tool("could not read what is on screen"))?;
    let mut lines = Vec::new();
    match text(&v, "app") {
        Some(app) => lines.push(format!("Frontmost app: {app}")),
        None => lines.push("No frontmost app found.".into()),
    }
    if let Some(w) = text(&v, "window") {
        lines.push(format!("Window title: {w}"));
    }
    if let Some(b) = text(&v, "browser") {
        if let Some(err) = text(&v, "browserError") {
            lines.push(format!(
                "Browser {b}: could not read the address of the active tab ({err})"
            ));
            if let Some(t) = text(&v, "tab") {
                lines.push(format!("Active tab title: {t}"));
            }
        } else {
            lines.push(format!("Browser: {b}"));
            if let Some(t) = text(&v, "tab") {
                lines.push(format!("Active tab title: {t}"));
            }
            if let Some(u) = text(&v, "url") {
                lines.push(format!("Active tab URL: {u}"));
            }
        }
    }
    Ok(lines.join("\n"))
}

/// The `screen_context` tool.
pub struct ScreenContext;

#[async_trait]
impl Tool for ScreenContext {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "screen_context".into(),
            description: "What the user is looking at right now: the frontmost app, its window \
                          title, and, if a web browser is open, the active tab's title and URL \
                          (fetch the URL to summarize \"this page\"). Use for \"what am I \
                          looking at\", \"summarize this page\"."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        }
    }

    fn fixed_hint(&self) -> Option<String> {
        Some("Let me look.".into())
    }

    // Window and tab titles come from the web.
    fn untrusted(&self) -> bool {
        true
    }

    /// The user's own private text: what it says may not leave the machine unasked (see
    /// [`Tool::egress`]).
    fn source(&self) -> crate::tools::trust::Source {
        crate::tools::trust::Source::Private
    }

    async fn call(&self, _input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let raw = ps::run(SCRIPT, &[], ps::DEFAULT_TIMEOUT).await?;
        format_context(&raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_browser_tab() {
        let raw = r#"{"app":"Google Chrome","window":"Rust - Google Chrome","browser":"Google Chrome","tab":"Rust","url":"https://rust-lang.org","browserError":null}"#;
        let s = format_context(raw).unwrap();
        assert!(s.contains("Frontmost app: Google Chrome"));
        assert!(s.contains("Window title: Rust - Google Chrome"));
        assert!(s.contains("Active tab title: Rust"));
        assert!(s.contains("Active tab URL: https://rust-lang.org"));
    }

    #[test]
    fn plain_app_has_no_browser_lines() {
        let raw = r#"{"app":"Notepad","window":"Untitled - Notepad","browser":null,"tab":null,"url":null,"browserError":null}"#;
        let s = format_context(raw).unwrap();
        assert_eq!(
            s,
            "Frontmost app: Notepad\nWindow title: Untitled - Notepad"
        );
        assert!(
            format_context(r#"{"app":null}"#)
                .unwrap()
                .contains("No frontmost app")
        );
    }

    #[test]
    fn browser_errors_are_reported() {
        let raw = r#"{"app":"Notepad","window":"x","browser":"Firefox","tab":"Docs","url":null,"browserError":"the address bar was not found"}"#;
        let s = format_context(raw).unwrap();
        assert!(s.contains("Browser Firefox: could not read the address"));
        assert!(s.contains("address bar was not found") && s.contains("Active tab title: Docs"));
        assert!(format_context("garbage").is_err());
    }

    #[test]
    fn flags() {
        assert!(ScreenContext.untrusted());
        assert!(!ScreenContext.sensitive());
    }

    /// Read-only: the script runs and returns the shape `format_context` reads.
    #[cfg(windows)]
    #[tokio::test]
    async fn reads_the_screen_context() {
        let ctx = crate::testutil::test_ctx(std::path::Path::new("."));
        let out = ScreenContext.call(json!({}), &ctx).await.unwrap();
        assert!(
            out.contains("Frontmost app") || out.contains("No frontmost app"),
            "{out}"
        );
    }
}
