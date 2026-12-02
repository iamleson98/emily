//! `screen_context`: what the user is looking at (front app, window, browser tab).

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use crate::error::AgentError;
use crate::tools::mac::osa::{self, Lang};
use crate::tools::{Tool, ToolContext};

/// Output: a JSON object with app, window, windowDenied, browser, tab, url, browserError.
pub(super) const SCRIPT: &str = r#"function run(argv) {
  const BROWSERS = ['Safari', 'Google Chrome', 'Arc', 'Brave Browser', 'Microsoft Edge',
                    'Chromium', 'Vivaldi', 'Opera'];
  const se = Application('System Events');
  const out = {app: null, window: null, windowDenied: false,
               browser: null, tab: null, url: null, browserError: null};
  const front = se.applicationProcesses.whose({frontmost: true});
  const names = front.name();
  out.app = names.length ? names[0] : null;
  if (out.app) {
    try {
      const wins = front[0].windows;
      if (wins.length > 0) { out.window = wins[0].name(); }
    } catch (e) { out.windowDenied = true; }
  }
  const running = se.applicationProcesses.name();
  const b = BROWSERS.indexOf(out.app) >= 0 ? out.app : BROWSERS.find(x => running.indexOf(x) >= 0);
  if (b) {
    out.browser = b;
    try {
      const win = Application(b).windows[0];
      const tab = b === 'Safari' ? win.currentTab() : win.activeTab();
      out.tab = b === 'Safari' ? tab.name() : tab.title();
      out.url = tab.url();
    } catch (e) { out.browserError = String(e); }
  }
  return JSON.stringify(out);
}"#;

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
    } else if v.get("windowDenied").and_then(Value::as_bool) == Some(true) {
        lines.push(
            "Window title unavailable: tell the user window titles need Accessibility \
             permission (System Settings → Privacy & Security → Accessibility)."
                .into(),
        );
    }
    if let Some(b) = text(&v, "browser") {
        if let Some(err) = text(&v, "browserError") {
            let hint = osa::explain_error(&err);
            lines.push(format!(
                "Browser {b}: could not read the active tab ({hint})"
            ));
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
        let raw = osa::run(Lang::JavaScript, SCRIPT, &[], osa::DEFAULT_TIMEOUT).await?;
        format_context(&raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_browser_tab() {
        let raw = r#"{"app":"Safari","window":"Rust","windowDenied":false,"browser":"Safari","tab":"Rust","url":"https://rust-lang.org","browserError":null}"#;
        let s = format_context(raw).unwrap();
        assert!(s.contains("Frontmost app: Safari"));
        assert!(s.contains("Window title: Rust"));
        assert!(s.contains("Active tab URL: https://rust-lang.org"));
    }

    #[test]
    fn explains_missing_accessibility() {
        let raw = r#"{"app":"Notes","window":null,"windowDenied":true,"browser":null,"tab":null,"url":null,"browserError":null}"#;
        let s = format_context(raw).unwrap();
        assert!(s.contains("Frontmost app: Notes"));
        assert!(s.contains("Accessibility"));
    }

    #[test]
    fn browser_errors_are_explained() {
        let raw = r#"{"app":"Notes","window":"x","windowDenied":false,"browser":"Arc","tab":null,"url":null,"browserError":"Error: Not authorized to send Apple events (-1743)"}"#;
        let s = format_context(raw).unwrap();
        assert!(s.contains("Automation"));
        assert!(format_context("garbage").is_err());
    }

    #[test]
    fn flags() {
        assert!(ScreenContext.untrusted());
        assert!(!ScreenContext.sensitive());
    }
}
