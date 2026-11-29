//! `apps`: open, quit, focus and list applications.
//!
//! "Running apps" are the windows in the Alt-Tab list (visible, titled, not cloaked). Apps to
//! open are the Start menu apps (`Get-StartApps`), started through `shell:AppsFolder`; only an
//! app that is really in the Start menu is opened, never an arbitrary name or path.

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::enum_field;
use crate::error::AgentError;
use crate::tools::win::ps;
use crate::tools::{Tool, ToolContext, opt_str_field, str_field};

const ACTIONS: &[&str] = &["open", "quit", "list", "focus"];
/// Apps that must never be quit through this tool (lower case, without `.exe`): Emily herself,
/// File Explorer (the Finder of Windows) and the sign-in process.
const PROTECTED: &[&str] = &[
    "emily",
    "explorer",
    "windows explorer",
    "file explorer",
    "winlogon",
];

/// One line per window in the Alt-Tab list: `handle<TAB>process id<TAB>process name<TAB>app
/// name<TAB>window title`.
pub(super) const LIST_SCRIPT: &str = concat!(
    win_helper!(),
    ps_app_info!(),
    r##"foreach ($line in [EmilyWin]::ListWindows()) {
  $f = $line.Split("`t")
  $title = $f[2]
  if ($title -eq 'Program Manager') { continue }
  $info = Get-AppInfo ([int]$f[1]) $title
  Write-Output ($f[0] + "`t" + $f[1] + "`t" + $info.proc + "`t" + $info.name + "`t" + $title)
}
"##
);

/// One line per Start menu app: `name<TAB>AppID`.
pub(super) const INSTALLED_SCRIPT: &str = r##"Get-StartApps | ForEach-Object {
  $name = ([string]$_.Name) -replace '[\t\r\n]', ' '
  Write-Output ($name + "`t" + $_.AppID)
}
"##;

/// Argument `EMILY_APPID`: an AppID taken from [`INSTALLED_SCRIPT`]. Starts that app.
pub(super) const OPEN_SCRIPT: &str = r##"$id = $env:EMILY_APPID
if (-not $id) { throw 'no app given' }
Start-Process -FilePath ('shell:AppsFolder\' + $id)
'ok'
"##;

/// Argument `EMILY_HWNDS`: window handles (comma separated, from [`LIST_SCRIPT`]). Asks each
/// window to close like its close button does; the app may still ask about unsaved work.
pub(super) const QUIT_SCRIPT: &str = concat!(
    win_helper!(),
    r##"$any = $false
foreach ($h in $env:EMILY_HWNDS.Split(',')) {
  if ([EmilyWin]::Close([int64]$h)) { $any = $true }
}
if ($any) { 'ok' } else { 'not running' }
"##
);

/// Argument `EMILY_HWND`: a window handle. Brings it to the front (restoring it if minimized).
pub(super) const FOCUS_SCRIPT: &str = concat!(
    win_helper!(),
    r##"$h = [int64]$env:EMILY_HWND
if (-not [EmilyWin]::Exists($h)) { 'gone' }
elseif ([EmilyWin]::Focus($h)) { 'ok' }
else { 'blocked' }
"##
);

/// A window of a running app.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Window {
    pub hwnd: i64,
    pub pid: u32,
    /// The process name without `.exe` ("chrome").
    pub process: String,
    /// The name the user knows ("Google Chrome").
    pub name: String,
    pub title: String,
}

/// Parse the output of [`LIST_SCRIPT`], skipping lines that are not well formed.
pub(crate) fn parse_windows(out: &str) -> Vec<Window> {
    out.lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() < 5 {
                return None;
            }
            let name = f[3].trim();
            if name.is_empty() {
                return None;
            }
            Some(Window {
                hwnd: f[0].trim().parse().ok()?,
                pid: f[1].trim().parse().ok()?,
                process: f[2].trim().to_owned(),
                name: name.to_owned(),
                title: f[4].trim().to_owned(),
            })
        })
        .collect()
}

/// Parse the output of [`INSTALLED_SCRIPT`] into (name, AppID); the first of equal names wins.
pub(crate) fn parse_installed(out: &str) -> Vec<(String, String)> {
    let mut apps: Vec<(String, String)> = Vec::new();
    for line in out.lines() {
        let Some((name, id)) = line.split_once('\t') else {
            continue;
        };
        let (name, id) = (name.trim(), id.trim());
        if name.is_empty() || id.is_empty() || id.chars().any(char::is_control) {
            continue;
        }
        if !apps.iter().any(|(n, _)| n == name) {
            apps.push((name.to_owned(), id.to_owned()));
        }
    }
    apps
}

/// Sorted, de-duplicated names (case-insensitive).
pub(crate) fn unique_names(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut names: Vec<String> = names.into_iter().filter(|n| !n.is_empty()).collect();
    names.sort_by_key(|n| n.to_lowercase());
    names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    names
}

/// The windows of this computer's running apps.
async fn running_windows() -> Result<Vec<Window>, AgentError> {
    let out = ps::run(LIST_SCRIPT, &[], ps::DEFAULT_TIMEOUT).await?;
    Ok(parse_windows(&out))
}

/// Names of the apps that have a window.
pub(crate) async fn visible_running_apps() -> Result<Vec<String>, AgentError> {
    let wins = running_windows().await?;
    Ok(unique_names(wins.into_iter().map(|w| w.name)))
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
    let n = name.trim().to_lowercase();
    let n = n.strip_suffix(".exe").unwrap_or(&n);
    PROTECTED.contains(&n)
}

/// The running app that `query` refers to: its name and its windows (front-most first), found by
/// the app name ("Google Chrome") and then by the process name ("chrome"). Windows of Emily
/// herself (`own_pid`) are never included.
pub(crate) fn resolve_running<'a>(
    query: &str,
    wins: &'a [Window],
    own_pid: u32,
) -> Option<(String, Vec<&'a Window>)> {
    let wins: Vec<&Window> = wins.iter().filter(|w| w.pid != own_pid).collect();
    let names = unique_names(wins.iter().map(|w| w.name.clone()));
    if let Some(label) = best_match(query, &names) {
        let found: Vec<&Window> = wins
            .iter()
            .copied()
            .filter(|w| w.name.eq_ignore_ascii_case(label))
            .collect();
        return Some((label.clone(), found));
    }
    let procs = unique_names(wins.iter().map(|w| w.process.clone()));
    let proc = best_match(query, &procs)?;
    let found: Vec<&Window> = wins
        .iter()
        .copied()
        .filter(|w| w.process.eq_ignore_ascii_case(proc))
        .collect();
    let label = found.first()?.name.clone();
    Some((label, found))
}

/// The installed app that `name` refers to (display name and AppID), or an error that lists the
/// close matches (names sharing a word with the request) for the model to offer.
fn resolve_installed(
    name: &str,
    installed: &[(String, String)],
) -> Result<(String, String), String> {
    let names: Vec<String> = installed.iter().map(|(n, _)| n.clone()).collect();
    if let Some(best) = best_match(name, &names)
        && let Some((n, id)) = installed.iter().find(|(n, _)| n == best)
    {
        return Ok((n.clone(), id.clone()));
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

/// Start an installed app by name (Start menu only).
async fn open_installed(name: &str) -> Result<String, AgentError> {
    let out = ps::run(INSTALLED_SCRIPT, &[], ps::DEFAULT_TIMEOUT).await?;
    let installed = parse_installed(&out);
    // Only an app that is really installed is opened: handing an arbitrary name to the shell
    // could start something the user never meant.
    let (label, id) = resolve_installed(name, &installed).map_err(AgentError::tool)?;
    ps::run(OPEN_SCRIPT, &[("EMILY_APPID", &id)], ps::DEFAULT_TIMEOUT)
        .await
        .map_err(|_| AgentError::tool(format!("could not open an app called \"{name}\"")))?;
    Ok(format!("Opened {label}."))
}

/// The `apps` tool.
pub struct Apps;

#[async_trait]
impl Tool for Apps {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "apps".into(),
            description: "Manage applications on the user's computer: open an app (`name` can be \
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
            "open" => open_installed(name_arg(&input)?).await,
            action => {
                let name = name_arg(&input)?;
                if is_protected(name) {
                    return Err(AgentError::tool(format!(
                        "{name} cannot be quit or switched by me"
                    )));
                }
                let wins = running_windows().await?;
                let Some((label, found)) = resolve_running(name, &wins, std::process::id()) else {
                    if action == "focus" {
                        // Like the Mac: switching to an app that is not running starts it.
                        return open_installed(name).await;
                    }
                    return Ok(format!("{name} is not running."));
                };
                if is_protected(&label) || found.iter().any(|w| is_protected(&w.process)) {
                    return Err(AgentError::tool(format!(
                        "{label} cannot be quit or switched by me"
                    )));
                }
                if action == "quit" {
                    let handles: Vec<String> = found.iter().map(|w| w.hwnd.to_string()).collect();
                    let out = ps::run(
                        QUIT_SCRIPT,
                        &[("EMILY_HWNDS", &handles.join(","))],
                        ps::DEFAULT_TIMEOUT,
                    )
                    .await?;
                    return Ok(if out == "not running" {
                        format!("{label} is not running.")
                    } else {
                        format!("Asked {label} to quit. It may still be asking about unsaved work.")
                    });
                }
                // The first window is the front-most one.
                let hwnd = found.first().map(|w| w.hwnd).unwrap_or_default();
                let out = ps::run(
                    FOCUS_SCRIPT,
                    &[("EMILY_HWND", &hwnd.to_string())],
                    ps::DEFAULT_TIMEOUT,
                )
                .await?;
                Ok(match out.as_str() {
                    "gone" => format!("{label} is not running."),
                    "blocked" => format!(
                        "Windows did not let me bring {label} to the front; its taskbar icon \
                         may be flashing instead."
                    ),
                    _ => format!("Brought {label} to the front."),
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
            "Microsoft Edge",
            "Visual Studio Code",
            "Task Manager",
            "Settings",
            "Chromium",
            "Calendar",
            "Calculator",
            "Notepad",
            "Notion",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
    }

    fn win(hwnd: i64, pid: u32, process: &str, name: &str, title: &str) -> Window {
        Window {
            hwnd,
            pid,
            process: process.into(),
            name: name.into(),
            title: title.into(),
        }
    }

    #[test]
    fn fuzzy_matching() {
        let apps = fake();
        assert_eq!(best_match("chrome", &apps).unwrap(), "Google Chrome");
        assert_eq!(best_match("CHROMIUM", &apps).unwrap(), "Chromium");
        assert_eq!(best_match("edge", &apps).unwrap(), "Microsoft Edge");
        assert_eq!(best_match("code", &apps).unwrap(), "Visual Studio Code");
        assert_eq!(best_match("task manager", &apps).unwrap(), "Task Manager");
        assert_eq!(best_match("cal", &apps).unwrap(), "Calendar");
        assert_eq!(best_match("notep", &apps).unwrap(), "Notepad");
        assert_eq!(best_match("not", &apps).unwrap(), "Notion");
        assert!(best_match("photoshop", &apps).is_none());
        assert!(best_match("   ", &apps).is_none());
    }

    #[test]
    fn only_installed_apps_are_opened() {
        let installed: Vec<(String, String)> = fake()
            .into_iter()
            .map(|n| {
                let id = format!("Vendor.{}!App", n.replace(' ', ""));
                (n, id)
            })
            .collect();
        let (label, id) = resolve_installed("chrome", &installed).unwrap();
        assert_eq!(label, "Google Chrome");
        assert_eq!(id, "Vendor.GoogleChrome!App");
        // Not installed: an error, with the apps that share a word as suggestions.
        let err = resolve_installed("Google Docs", &installed).unwrap_err();
        assert!(err.contains("Close matches: Google Chrome"), "{err}");
        let err = resolve_installed("photoshop", &installed).unwrap_err();
        assert!(
            err.contains("no installed app") && !err.contains("Close"),
            "{err}"
        );
        // A path or flag is just a name that matches nothing.
        assert!(resolve_installed("C:\\Windows\\System32\\cmd.exe", &installed).is_err());
        assert!(resolve_installed("--help", &installed).is_err());
    }

    #[test]
    fn parses_installed_apps() {
        let out = "Notepad\tMicrosoft.WindowsNotepad_8wekyb3d8bbwe!App\n\
                   Notepad\t{1AC14E77}\\notepad.exe\n\
                   \n\
                   Broken line\n\
                   Calculator\tMicrosoft.WindowsCalculator_8wekyb3d8bbwe!App\n";
        let apps = parse_installed(out);
        assert_eq!(apps.len(), 2);
        assert_eq!(apps[0].0, "Notepad");
        assert!(apps[0].1.starts_with("Microsoft.WindowsNotepad"));
    }

    #[test]
    fn protects_core_apps() {
        for n in [
            "Emily",
            "explorer",
            "Windows Explorer",
            "File Explorer",
            "explorer.exe",
            "winlogon",
        ] {
            assert!(is_protected(n), "{n}");
        }
        assert!(!is_protected("Chrome"));
    }

    #[test]
    fn parses_window_list() {
        let out = "100\t10\tchrome\tGoogle Chrome\tRust - Google Chrome\n\
                   101\t10\tchrome\tGoogle Chrome\tNew Tab - Google Chrome\n\
                   bad line\n\
                   200\t20\tnotepad\tNotepad\tUntitled - Notepad\n";
        let wins = parse_windows(out);
        assert_eq!(wins.len(), 3);
        assert_eq!(
            wins[0],
            win(100, 10, "chrome", "Google Chrome", "Rust - Google Chrome")
        );
        assert_eq!(
            unique_names(wins.into_iter().map(|w| w.name)),
            vec!["Google Chrome", "Notepad"]
        );
    }

    #[test]
    fn resolves_running_apps_by_name_or_process() {
        let wins = vec![
            win(1, 10, "chrome", "Google Chrome", "A"),
            win(2, 10, "chrome", "Google Chrome", "B"),
            win(3, 20, "Code", "Visual Studio Code", "main.rs"),
            win(4, 30, "emily", "Emily", "Emily"),
            win(5, 40, "msedge", "Microsoft Edge", "Bing"),
        ];
        let (label, found) = resolve_running("chrome", &wins, 99).unwrap();
        assert_eq!(label, "Google Chrome");
        assert_eq!(found.iter().map(|w| w.hwnd).collect::<Vec<_>>(), vec![1, 2]);
        // By process name when the app name does not match.
        let (label, found) = resolve_running("msedge", &wins, 99).unwrap();
        assert_eq!(label, "Microsoft Edge");
        assert_eq!(found.len(), 1);
        // Emily's own windows are never found.
        assert!(resolve_running("emily", &wins, 30).is_none());
        assert!(resolve_running("photoshop", &wins, 99).is_none());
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
            Apps.spoken_hint(&json!({"action": "open", "name": "Edge"}))
                .unwrap(),
            "Opening Edge."
        );
        assert!(Apps.spoken_hint(&json!({"action": "list"})).is_none());
    }

    #[tokio::test]
    async fn refuses_protected_and_bad_input() {
        let ctx = crate::testutil::test_ctx(std::path::Path::new("."));
        assert!(
            Apps.call(json!({"action": "quit", "name": "File Explorer"}), &ctx)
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

    /// Read-only: listing the windows of the machine the tests run on.
    #[cfg(windows)]
    #[tokio::test]
    async fn lists_running_apps() {
        let ctx = crate::testutil::test_ctx(std::path::Path::new("."));
        let out = Apps.call(json!({"action": "list"}), &ctx).await.unwrap();
        assert!(
            out.starts_with("Running apps: ") || out.starts_with("No visible apps"),
            "{out}"
        );
    }
}
