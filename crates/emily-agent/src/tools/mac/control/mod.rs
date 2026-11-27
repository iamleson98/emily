//! Music, volume, apps, appearance, clipboard, Shortcuts, what is on screen, links and screen
//! power.
//!
//! Scripts are constants run through [`super::osa`]; names, queries and levels reach them only
//! as arguments. Programs are started directly (no shell).

use std::ffi::OsStr;
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::error::AgentError;
use crate::tools::Tool;

pub mod appearance;
pub mod apps;
pub mod clipboard;
pub mod media;
pub mod screen;
pub mod screen_read;
pub mod shortcuts;
pub mod system;
pub mod ui;
pub mod volume;

/// The tools of this group.
pub fn tools() -> Vec<Arc<dyn Tool>> {
    let mut tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(media::Media),
        Arc::new(volume::Volume),
        Arc::new(apps::Apps),
        Arc::new(appearance::Appearance),
        Arc::new(clipboard::ClipboardRead),
        Arc::new(clipboard::ClipboardWrite),
        Arc::new(shortcuts::ShortcutsList),
        Arc::new(shortcuts::ShortcutsRun),
        Arc::new(screen::ScreenContext),
        Arc::new(screen_read::ScreenRead),
        Arc::new(system::OpenUrl),
        Arc::new(system::ScreenPower),
    ];
    tools.extend(ui::tools());
    tools
}

/// The lower-cased enum field `key` of `input`, checked against `allowed`.
pub(crate) fn enum_field(input: &Value, key: &str, allowed: &[&str]) -> Result<String, AgentError> {
    let value = input
        .get(key)
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AgentError::tool(format!("missing required argument `{key}`")))?;
    if allowed.contains(&value.as_str()) {
        Ok(value)
    } else {
        Err(AgentError::tool(format!(
            "unknown {key} `{value}`; use one of: {}",
            allowed.join(", ")
        )))
    }
}

/// Run `program` directly with `args` and wait for it, killing it on timeout.
pub(crate) async fn run_program(
    program: &str,
    args: &[&OsStr],
    timeout: Duration,
) -> Result<Output, AgentError> {
    let child = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| AgentError::tool(format!("could not run {program}: {e}")))?;
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(r) => r.map_err(|e| AgentError::tool(format!("{program} failed: {e}"))),
        Err(_) => Err(AgentError::tool(format!(
            "{program} did not finish within {} seconds",
            timeout.as_secs()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn enum_field_validates() {
        let v = json!({"action": " Play "});
        assert_eq!(
            enum_field(&v, "action", &["play", "pause"]).unwrap(),
            "play"
        );
        assert!(enum_field(&json!({"action": "x"}), "action", &["play"]).is_err());
        assert!(enum_field(&json!({}), "action", &["play"]).is_err());
    }

    #[test]
    fn all_tools_have_valid_unique_names() {
        let tools = tools();
        let names: Vec<String> = tools.iter().map(|t| t.spec().name).collect();
        assert_eq!(names.len(), 14);
        for n in &names {
            assert!(crate::tools::is_valid_tool_name(n), "{n}");
        }
        let mut sorted = names.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), names.len());
    }

    /// Compile (never run) every embedded script.
    #[cfg(target_os = "macos")]
    #[test]
    fn embedded_scripts_compile() {
        use crate::tools::mac::osa::Lang;
        let scripts: Vec<(&str, Lang, &str)> = vec![
            ("media_music", Lang::AppleScript, media::MUSIC_SCRIPT),
            ("media_spotify", Lang::JavaScript, media::SPOTIFY_SCRIPT),
            ("volume_get", Lang::AppleScript, volume::GET_SCRIPT),
            ("volume_set", Lang::AppleScript, volume::SET_SCRIPT),
            ("volume_mute", Lang::AppleScript, volume::MUTE_SCRIPT),
            ("apps_list", Lang::JavaScript, apps::LIST_SCRIPT),
            ("apps_quit", Lang::AppleScript, apps::QUIT_SCRIPT),
            ("apps_focus", Lang::AppleScript, apps::FOCUS_SCRIPT),
            ("appearance", Lang::AppleScript, appearance::SCRIPT),
            ("screen", Lang::JavaScript, screen::SCRIPT),
            (
                "screen_window",
                Lang::JavaScript,
                screen_read::WINDOW_SCRIPT,
            ),
            ("screen_ocr", Lang::JavaScript, screen_read::OCR_SCRIPT),
            ("lock", Lang::AppleScript, system::LOCK_SCRIPT),
            ("ui_look", Lang::JavaScript, ui::LOOK_SCRIPT),
            ("ui_act", Lang::JavaScript, ui::ACT_SCRIPT),
        ];
        let dir = crate::testutil::TempDir::new("osacompile");
        for (name, lang, text) in scripts {
            let (flag, ext) = match lang {
                Lang::AppleScript => ("AppleScript", "applescript"),
                Lang::JavaScript => ("JavaScript", "js"),
            };
            let src = dir.path().join(format!("{name}.{ext}"));
            let out = dir.path().join(format!("{name}.scpt"));
            std::fs::write(&src, text).unwrap();
            let result = std::process::Command::new("osacompile")
                .args(["-l", flag, "-o"])
                .arg(&out)
                .arg(&src)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{name} failed to compile: {}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
    }
}
