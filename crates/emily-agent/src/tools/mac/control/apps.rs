//! `apps`: open, quit, focus and list applications.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::{enum_field, run_program};
use crate::error::AgentError;
use crate::tools::mac::osa::{self, Lang};
use crate::tools::{Tool, ToolContext, opt_str_field, str_field};

const ACTIONS: &[&str] = &["open", "quit", "list", "focus"];
/// Apps that must never be quit through this tool.
const PROTECTED: &[&str] = &["emily", "finder", "loginwindow"];

/// Names of visible (non-background) running apps, one per line.
pub(super) const LIST_SCRIPT: &str = r#"function run(argv) {
  const se = Application('System Events');
  return se.processes.whose({backgroundOnly: false}).name().join('\n');
}"#;

/// Argument: process name. Quits it normally (it may still ask to save); never launches it.
pub(super) const QUIT_SCRIPT: &str = r#"on run argv
	set n to item 1 of argv
	tell application "System Events"
		set isRunning to ((name of every process) contains n)
	end tell
	if not isRunning then return "not running"
	tell application n to quit
	return "ok"
end run"#;

/// Argument: app name. Brings it to the front (launching it if needed).
pub(super) const FOCUS_SCRIPT: &str = r#"on run argv
	tell application (item 1 of argv) to activate
	return "ok"
end run"#;

/// Names of the visible running apps.
pub(crate) async fn visible_running_apps() -> Result<Vec<String>, AgentError> {
    let out = osa::run(Lang::JavaScript, LIST_SCRIPT, &[], osa::DEFAULT_TIMEOUT).await?;
    Ok(parse_lines(&out))
}

pub(crate) fn parse_lines(out: &str) -> Vec<String> {
    let mut names: Vec<String> = out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    names.sort_by_key(|n| n.to_lowercase());
    names.dedup();
    names
}

fn alnum_lower(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Match score of `query` against an app `name`: higher is better, `None` for no match.
fn score(query: &str, name: &str) -> Option<u32> {
    let q = alnum_lower(query);
    if q.is_empty() {
        return None;
    }
    let n = alnum_lower(name);
    if n == q {
        return Some(100);
    }
    if n.starts_with(&q) {
        return Some(80);
    }
    let word_prefix = name
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| !w.is_empty() && alnum_lower(w).starts_with(&q));
    if word_prefix {
        return Some(60);
    }
    if n.contains(&q) {
        return Some(40);
    }
    None
}

/// The best fuzzy match for `query` ("chrome" finds "Google Chrome"); ties go to the shorter
/// name, then alphabetical order.
pub(crate) fn best_match<'a>(query: &str, names: &'a [String]) -> Option<&'a String> {
    names
        .iter()
        .filter_map(|n| score(query, n).map(|s| (s, n)))
        .max_by(|(sa, a), (sb, b)| {
            sa.cmp(sb)
                .then_with(|| b.len().cmp(&a.len()))
                .then_with(|| b.to_lowercase().cmp(&a.to_lowercase()))
        })
        .map(|(_, n)| n)
}

/// Whether the app may not be quit by the assistant.
pub(crate) fn is_protected(name: &str) -> bool {
    let n = name.trim().trim_end_matches(".app").to_lowercase();
    PROTECTED.contains(&n.as_str())
}

/// Every installed app as (display name, path).
fn installed_apps() -> Vec<(String, PathBuf)> {
    let mut dirs: Vec<PathBuf> = vec!["/Applications".into(), "/System/Applications".into()];
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(Path::new(&home).join("Applications"));
    }
    let mut roots = dirs.clone();
    roots.extend(dirs.iter().map(|d| d.join("Utilities")));
    let mut apps = Vec::new();
    for dir in roots {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(OsStr::to_str) == Some("app")
                && let Some(stem) = path.file_stem().and_then(OsStr::to_str)
            {
                apps.push((stem.to_owned(), path));
            }
        }
    }
    apps
}

/// The installed app that `name` refers to (display name and path), or an error that lists the
/// close matches (names sharing a word with the request) for the model to offer.
fn resolve_installed(
    name: &str,
    installed: &[(String, PathBuf)],
) -> Result<(String, PathBuf), String> {
    let names: Vec<String> = installed.iter().map(|(n, _)| n.clone()).collect();
    if let Some(best) = best_match(name, &names)
        && let Some((n, path)) = installed.iter().find(|(n, _)| n == best)
    {
        return Ok((n.clone(), path.clone()));
    }
    let words: Vec<String> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3)
        .map(str::to_lowercase)
        .collect();
    let mut close: Vec<&str> = names
        .iter()
        .filter(|n| {
            let l = n.to_lowercase();
            words.iter().any(|w| l.contains(w.as_str()))
        })
        .map(String::as_str)
        .collect();
    close.sort_unstable();
    close.dedup();
    close.truncate(8);
    Err(if close.is_empty() {
        format!("no installed app is called \"{name}\". Ask the user which app they mean.")
    } else {
        format!(
            "no installed app is called \"{name}\". Close matches: {}. Ask the user which one.",
            close.join("; ")
        )
    })
}

fn name_arg(input: &Value) -> Result<&str, AgentError> {
    let name = str_field(input, "name")?;
    if name.chars().count() > 100 || name.chars().any(char::is_control) {
        return Err(AgentError::tool("that is not a valid app name"));
    }
    Ok(name)
}

/// The `apps` tool.
pub struct Apps;

#[async_trait]
impl Tool for Apps {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "apps".into(),
            description: "Manage applications on the user's Mac: open an app (`name` can be \
                          approximate, e.g. \"chrome\"), quit it (asks it to quit normally), \
                          focus (bring to front), or list the visible running apps."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ACTIONS},
                    "name": {"type": "string", "description": "App name for open, quit, focus."}
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, input: &Value) -> Option<String> {
        let name = opt_str_field(input, "name")?;
        match input.get("action").and_then(Value::as_str)? {
            "open" => Some(format!("Opening {name}.")),
            "quit" => Some(format!("Quitting {name}.")),
            "focus" => Some(format!("Switching to {name}.")),
            _ => None,
        }
    }

    fn sensitive(&self) -> bool {
        true
    }

    fn sensitive_for(&self, input: &Value) -> bool {
        input.get("action").and_then(Value::as_str) != Some("list")
    }

    fn confirm_summary(&self, input: &Value) -> Option<String> {
        let name = crate::tools::summary_excerpt(opt_str_field(input, "name")?, 40);
        match input.get("action").and_then(Value::as_str)? {
            "open" => Some(format!("open the app {name}")),
            "quit" => Some(format!("quit the app {name}")),
            "focus" => Some(format!("switch to the app {name}")),
            _ => None,
        }
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        match enum_field(&input, "action", ACTIONS)?.as_str() {
            "list" => {
                let apps = visible_running_apps().await?;
                Ok(if apps.is_empty() {
                    "No visible apps are running.".into()
                } else {
                    format!("Running apps: {}.", apps.join(", "))
                })
            }
            "open" => {
                let name = name_arg(&input)?;
                let installed = installed_apps();
                // Only an app that is really installed is opened: handing an arbitrary name
                // to LaunchServices could start something the user never meant.
                let (label, path) =
                    resolve_installed(name, &installed).map_err(AgentError::tool)?;
                let target = path.into_os_string();
                let out = run_program(
                    "/usr/bin/open",
                    &[OsStr::new("-a"), &target],
                    Duration::from_secs(15),
                )
                .await?;
                if out.status.success() {
                    Ok(format!("Opened {label}."))
                } else {
                    Err(AgentError::tool(format!(
                        "could not find or open an app called \"{name}\""
                    )))
                }
            }
            action => {
                let name = name_arg(&input)?;
                if is_protected(name) {
                    return Err(AgentError::tool(format!(
                        "{name} cannot be quit or switched by me"
                    )));
                }
                let running = visible_running_apps().await?;
                let resolved = match best_match(name, &running) {
                    Some(r) => r.clone(),
                    None if action == "focus" => {
                        let names: Vec<String> =
                            installed_apps().into_iter().map(|(n, _)| n).collect();
                        best_match(name, &names)
                            .cloned()
                            .ok_or_else(|| AgentError::tool(format!("no app matches \"{name}\"")))?
                    }
                    None => return Ok(format!("{name} is not running.")),
                };
                if action == "quit" && is_protected(&resolved) {
                    return Err(AgentError::tool(format!("{resolved} cannot be quit by me")));
                }
                let script = if action == "quit" {
                    QUIT_SCRIPT
                } else {
                    FOCUS_SCRIPT
                };
                let out = osa::run(
                    Lang::AppleScript,
                    script,
                    &[&resolved],
                    osa::DEFAULT_TIMEOUT,
                )
                .await?;
                Ok(match (action, out.as_str()) {
                    ("quit", "not running") => format!("{resolved} is not running."),
                    ("quit", _) => format!(
                        "Asked {resolved} to quit. It may still be asking about unsaved work."
                    ),
                    _ => format!("Brought {resolved} to the front."),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake() -> Vec<String> {
        [
            "Google Chrome",
            "Safari",
            "Visual Studio Code",
            "Activity Monitor",
            "System Settings",
            "Chromium",
            "Calendar",
            "Calculator",
            "Notes",
            "Notion",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
    }

    #[test]
    fn fuzzy_matching() {
        let apps = fake();
        assert_eq!(best_match("chrome", &apps).unwrap(), "Google Chrome");
        assert_eq!(best_match("CHROMIUM", &apps).unwrap(), "Chromium");
        assert_eq!(best_match("safari", &apps).unwrap(), "Safari");
        assert_eq!(best_match("code", &apps).unwrap(), "Visual Studio Code");
        assert_eq!(best_match("settings", &apps).unwrap(), "System Settings");
        assert_eq!(best_match("cal", &apps).unwrap(), "Calendar");
        assert_eq!(best_match("not", &apps).unwrap(), "Notes");
        assert_eq!(
            best_match("system settings", &apps).unwrap(),
            "System Settings"
        );
        assert!(best_match("photoshop", &apps).is_none());
        assert!(best_match("   ", &apps).is_none());
    }

    #[test]
    fn only_installed_apps_are_opened() {
        let installed: Vec<(String, PathBuf)> = fake()
            .into_iter()
            .map(|n| {
                let p = PathBuf::from(format!("/Applications/{n}.app"));
                (n, p)
            })
            .collect();
        let (label, path) = resolve_installed("chrome", &installed).unwrap();
        assert_eq!(label, "Google Chrome");
        assert_eq!(path, Path::new("/Applications/Google Chrome.app"));
        // Not installed: an error, with the apps that share a word as suggestions.
        let err = resolve_installed("Google Docs", &installed).unwrap_err();
        assert!(err.contains("Close matches: Google Chrome"), "{err}");
        let err = resolve_installed("photoshop", &installed).unwrap_err();
        assert!(
            err.contains("no installed app") && !err.contains("Close"),
            "{err}"
        );
        // A path or flag is just a name that matches nothing.
        assert!(resolve_installed("/usr/bin/true", &installed).is_err());
        assert!(resolve_installed("--help", &installed).is_err());
    }

    #[test]
    fn protects_core_apps() {
        for n in ["Emily", "finder", "loginwindow", "Finder.app"] {
            assert!(is_protected(n), "{n}");
        }
        assert!(!is_protected("Safari"));
    }

    #[test]
    fn parses_running_list() {
        assert_eq!(
            parse_lines("Safari\n\nFinder\nSafari\n"),
            vec!["Finder", "Safari"]
        );
    }

    #[test]
    fn flags_per_action() {
        for a in ["open", "quit", "focus"] {
            assert!(
                Apps.sensitive_for(&json!({"action": a, "name": "x"})),
                "{a}"
            );
        }
        assert!(!Apps.sensitive_for(&json!({"action": "list"})));
        assert!(!Apps.untrusted());
    }

    #[test]
    fn hint() {
        assert_eq!(
            Apps.spoken_hint(&json!({"action": "open", "name": "Safari"}))
                .unwrap(),
            "Opening Safari."
        );
        assert!(Apps.spoken_hint(&json!({"action": "list"})).is_none());
    }

    #[tokio::test]
    async fn refuses_protected_and_bad_input() {
        let ctx = crate::testutil::test_ctx(Path::new("/tmp"));
        assert!(
            Apps.call(json!({"action": "quit", "name": "Finder"}), &ctx)
                .await
                .is_err()
        );
        assert!(
            Apps.call(json!({"action": "quit", "name": "emily"}), &ctx)
                .await
                .is_err()
        );
        assert!(Apps.call(json!({"action": "open"}), &ctx).await.is_err());
        assert!(Apps.call(json!({"action": "dance"}), &ctx).await.is_err());
    }
}
