//! Finding and starting the browser: Emily's own Chromium window with its own profile.
//!
//! The profile lives in Emily's data folder (`browser-profile`), so a sign-in the user does in
//! Emily's window is still there next time, and it is never the user's real browser profile.
//! The browser is started with `--remote-debugging-port=0`: it picks a free local port and
//! writes it into `DevToolsActivePort` in the profile folder, where [`launch`] reads it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::process::{Child, Command};

use crate::error::AgentError;
use crate::tools::pdf::{Os, browser_candidates, pick_browser};

/// How long a starting browser has to write its debugging address.
const START_TIMEOUT: Duration = Duration::from_secs(20);

/// Said when no Chromium browser is installed.
pub(crate) const NO_BROWSER: &str = "I cannot open a browser window: no Chromium browser was \
     found (Google Chrome or Brave). Tell the user to install Google Chrome. Meanwhile fetch_url \
     reads pages and open_url opens one in their own browser.";

/// The first Chromium browser installed (Chrome, then the others in the order the PDF maker
/// uses).
pub(crate) fn find_browser() -> Result<PathBuf, AgentError> {
    let home = crate::tools::platform_paths::home_dir();
    let candidates = browser_candidates(Os::current(), home.as_deref(), &|k| std::env::var(k).ok());
    pick_browser(&candidates, Path::is_file).ok_or_else(|| AgentError::tool(NO_BROWSER))
}

/// Emily's browser profile folder.
pub(crate) fn default_profile() -> Result<PathBuf, AgentError> {
    Ok(emily_core::paths::data_dir()?.join("browser-profile"))
}

/// Lexically clean a path: `.` dropped, `..` resolved (never above the root).
fn lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The profile folder must be inside Emily's data folder or the system temp folder: the browser
/// is never pointed at the user's own profile.
pub(crate) fn check_profile_dir(
    profile: &Path,
    data_dir: Option<&Path>,
    temp_dir: &Path,
) -> Result<(), AgentError> {
    if !profile.is_absolute() {
        return Err(AgentError::tool(
            "the browser profile folder must be absolute",
        ));
    }
    let p = lexical(profile);
    let inside = |root: &Path| {
        let root = lexical(root);
        p.starts_with(&root) && p != root
    };
    if data_dir.is_some_and(inside) || inside(temp_dir) {
        Ok(())
    } else {
        Err(AgentError::tool(
            "the browser profile must be inside Emily's data folder",
        ))
    }
}

/// The settings the browser starts with in Emily's profile: it never offers to save a password,
/// fills in nothing by itself and shows no permission questions. Merged into what is there.
pub(crate) fn seed_preferences(profile: &Path) -> std::io::Result<()> {
    let dir = profile.join("Default");
    std::fs::create_dir_all(&dir)?;
    let file = dir.join("Preferences");
    let mut prefs: Value = std::fs::read_to_string(&file)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    let wanted = json!({
        "credentials_enable_service": false,
        "credentials_enable_autosignin": false,
        "profile": {
            "password_manager_enabled": false,
            "default_content_setting_values": {
                "notifications": 2, "geolocation": 2, "media_stream_mic": 2,
                "media_stream_camera": 2, "automatic_downloads": 2
            }
        },
        "autofill": {"profile_enabled": false, "credit_card_enabled": false},
        "payments": {"can_make_payment_enabled": false},
        "browser": {"check_default_browser": false},
        "download": {"prompt_for_download": false}
    });
    merge(&mut prefs, &wanted);
    std::fs::write(&file, serde_json::to_vec(&prefs).unwrap_or_default())
}

fn merge(into: &mut Value, from: &Value) {
    match (into, from) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                merge(a.entry(k.clone()).or_insert(Value::Null), v);
            }
        }
        (slot, v) => *slot = v.clone(),
    }
}

/// How to start the browser.
#[derive(Debug, Clone)]
pub(crate) struct LaunchOptions {
    /// The browser program.
    pub exe: PathBuf,
    /// The profile folder.
    pub profile: PathBuf,
    /// No window (tests only).
    pub headless: bool,
}

/// The command line arguments (without the program).
pub(crate) fn browser_args(opts: &LaunchOptions) -> Vec<String> {
    let mut args = vec![
        format!("--user-data-dir={}", opts.profile.display()),
        "--remote-debugging-port=0".to_owned(),
        "--no-first-run".to_owned(),
        "--no-default-browser-check".to_owned(),
        "--disable-sync".to_owned(),
        "--disable-extensions".to_owned(),
        "--disable-background-networking".to_owned(),
        "--use-mock-keychain".to_owned(),
        "--password-store=basic".to_owned(),
        "--deny-permission-prompts".to_owned(),
    ];
    if opts.headless {
        args.push("--headless=new".to_owned());
    }
    args.push("about:blank".to_owned());
    args
}

/// A browser that is running: its debugging address, and the process when Emily started it.
pub(crate) struct Started {
    /// `ws://127.0.0.1:<port>/devtools/browser/<id>`.
    pub ws_url: String,
    /// The process.
    pub child: Option<Child>,
}

/// The address in a `DevToolsActivePort` file: port on the first line, path on the second.
pub(crate) fn parse_active_port(text: &str) -> Option<(u16, String)> {
    let mut lines = text.lines();
    let port: u16 = lines.next()?.trim().parse().ok()?;
    let path = lines.next()?.trim();
    (port != 0 && path.starts_with('/')).then(|| (port, path.to_owned()))
}

async fn read_active_port(profile: &Path) -> Option<(u16, String)> {
    let text = tokio::fs::read_to_string(profile.join("DevToolsActivePort"))
        .await
        .ok()?;
    parse_active_port(&text)
}

/// The processes in `ps` output (`pid command` per line) that were started with exactly this
/// profile folder: the command line holds `--user-data-dir=<profile>` followed by the end or
/// another argument. Never this process itself.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn stale_pids(ps_output: &str, profile: &Path, me: u32) -> Vec<u32> {
    let flag = format!("--user-data-dir={}", profile.display());
    ps_output
        .lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let (pid, command) = line.split_once(char::is_whitespace)?;
            let pid: u32 = pid.parse().ok()?;
            let at = command.find(&flag)?;
            let rest = &command[at + flag.len()..];
            let exact = rest.is_empty() || rest.starts_with(" --") || rest.starts_with(" about:");
            (exact && pid != me).then_some(pid)
        })
        .collect()
}

#[cfg(unix)]
async fn running_with_profile(profile: &Path) -> Vec<u32> {
    let out = Command::new("ps")
        .args(["-axww", "-o", "pid=,command="])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .await;
    match out {
        Ok(o) => stale_pids(
            &String::from_utf8_lossy(&o.stdout),
            profile,
            std::process::id(),
        ),
        Err(_) => Vec::new(),
    }
}

/// End a browser an earlier run left on this profile (a crashed Emily): its debugging port is
/// open to every program on the computer, so it is never taken over. Only processes started
/// with this exact profile folder are touched.
async fn end_stale_browser(profile: &Path) {
    #[cfg(unix)]
    {
        for signal in ["-TERM", "-KILL"] {
            let pids = running_with_profile(profile).await;
            if pids.is_empty() {
                break;
            }
            tracing::info!(
                count = pids.len(),
                "ending a browser left on Emily's profile"
            );
            for pid in pids {
                let _ = Command::new("kill")
                    .args([signal, &pid.to_string()])
                    .stderr(std::process::Stdio::null())
                    .status()
                    .await;
            }
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
    }
    // Windows: the leftover address file below is removed, and a browser still holding the
    // profile makes the start fail with a clear message.
    let _ = tokio::fs::remove_file(profile.join("DevToolsActivePort")).await;
}

/// Start the browser and return its debugging address.
pub(crate) async fn launch(opts: &LaunchOptions) -> Result<Started, AgentError> {
    let data = emily_core::paths::data_dir().ok();
    check_profile_dir(&opts.profile, data.as_deref(), &std::env::temp_dir())?;
    std::fs::create_dir_all(&opts.profile)?;
    if let Err(e) = seed_preferences(&opts.profile) {
        tracing::warn!("browser preferences not written: {e}");
    }
    end_stale_browser(&opts.profile).await;
    let mut child = Command::new(&opts.exe)
        .args(browser_args(opts))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| AgentError::tool(format!("could not start the browser: {e}")))?;
    let deadline = tokio::time::Instant::now() + START_TIMEOUT;
    loop {
        if let Some((port, path)) = read_active_port(&opts.profile).await {
            return Ok(Started {
                ws_url: format!("ws://127.0.0.1:{port}{path}"),
                child: Some(child),
            });
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(AgentError::tool(format!(
                "the browser closed right away ({status}); if Emily's browser window is open \
                 already, ask the user to close it and try again"
            )));
        }
        if tokio::time::Instant::now() >= deadline {
            let _ = child.start_kill();
            return Err(AgentError::tool("the browser did not start in time"));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    #[test]
    fn the_profile_must_be_in_emilys_data_folder_or_a_temp_folder() {
        // A path with no drive is not absolute on Windows.
        let abs = |p: &str| PathBuf::from(format!("{}{p}", if cfg!(windows) { "C:" } else { "" }));
        let data = abs("/Users/u/Library/Application Support/emily");
        let temp = abs("/var/folders/x/T");
        let ok = |p: &str| check_profile_dir(&abs(p), Some(&data), &temp).is_ok();
        assert!(ok(
            "/Users/u/Library/Application Support/emily/browser-profile"
        ));
        assert!(ok("/var/folders/x/T/emily-test-profile"));
        // The user's own browser profiles, and escapes.
        assert!(!ok("/Users/u/Library/Application Support/Google/Chrome"));
        assert!(!ok(
            "/Users/u/Library/Application Support/emily/../Google/Chrome"
        ));
        assert!(!ok(
            "/var/folders/x/T/../../../Users/u/Library/Application Support/Google/Chrome"
        ));
        assert!(!ok("/Users/u/Library/Application Support/emily"));
        assert!(!ok("/Users/u/Library/Application Support/emily-evil/x"));
        assert!(check_profile_dir(Path::new("relative/profile"), Some(&data), &temp).is_err());
        assert!(check_profile_dir(&abs("/tmp/x/y"), None, &abs("/tmp/x")).is_ok());
        assert!(
            check_profile_dir(&abs("/home/u/.config/google-chrome"), None, &abs("/tmp")).is_err()
        );
    }

    #[test]
    fn the_command_line_isolates_the_browser() {
        let args = browser_args(&LaunchOptions {
            exe: "/x/chrome".into(),
            profile: "/data/emily/browser-profile".into(),
            headless: false,
        });
        for want in [
            "--user-data-dir=/data/emily/browser-profile",
            "--remote-debugging-port=0",
            "--no-first-run",
            "--disable-sync",
            "--disable-extensions",
            "--password-store=basic",
            "--use-mock-keychain",
            "--deny-permission-prompts",
        ] {
            assert!(args.iter().any(|a| a == want), "{want}");
        }
        assert_eq!(args.last().unwrap(), "about:blank");
        assert!(!args.iter().any(|a| a.starts_with("--headless")));
        // Never a remote address or a wide-open origin list.
        assert!(
            !args
                .iter()
                .any(|a| a.contains("remote-allow-origins") || a.contains("0.0.0.0"))
        );
        let headless = browser_args(&LaunchOptions {
            exe: "/x/chrome".into(),
            profile: "/p".into(),
            headless: true,
        });
        assert!(headless.iter().any(|a| a == "--headless=new"));
    }

    #[test]
    fn the_active_port_file_is_read() {
        assert_eq!(
            parse_active_port("9222\n/devtools/browser/abc-123\n"),
            Some((9222, "/devtools/browser/abc-123".into()))
        );
        assert_eq!(parse_active_port("9222\n"), None);
        assert_eq!(parse_active_port("0\n/devtools/browser/x"), None);
        assert_eq!(parse_active_port("x\n/devtools/browser/x"), None);
        assert_eq!(parse_active_port("9222\nhttp://evil/"), None);
        assert_eq!(parse_active_port(""), None);
    }

    #[test]
    fn preferences_switch_off_passwords_and_autofill_and_keep_the_rest() {
        let dir = TempDir::new("browser-prefs");
        let file = dir.path().join("Default/Preferences");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            r#"{"profile": {"name": "Emily", "password_manager_enabled": true}, "other": 1}"#,
        )
        .unwrap();
        seed_preferences(dir.path()).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(v["profile"]["password_manager_enabled"], false);
        assert_eq!(v["profile"]["name"], "Emily");
        assert_eq!(v["other"], 1);
        assert_eq!(v["autofill"]["credit_card_enabled"], false);
        assert_eq!(v["credentials_enable_service"], false);
        // No file yet: it is made.
        let fresh = TempDir::new("browser-prefs-fresh");
        seed_preferences(fresh.path()).unwrap();
        assert!(fresh.path().join("Default/Preferences").is_file());
    }

    #[test]
    fn only_processes_started_with_exactly_this_profile_are_found() {
        let profile = Path::new("/Users/u/Library/Application Support/emily/browser-profile");
        let ps = "\
  101 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --user-data-dir=/Users/u/Library/Application Support/emily/browser-profile --remote-debugging-port=0 --no-first-run about:blank
  102 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --user-data-dir=/Users/u/Library/Application Support/emily/browser-profile
  103 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --user-data-dir=/Users/u/Library/Application Support/emily/browser-profile-other --no-first-run
  104 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome
  105 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --user-data-dir=/Users/u/Library/Application Support/Google/Chrome
  106 vim notes-about-user-data-dir=/Users/u/Library/Application Support/emily/browser-profile.txt
  107 /Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Helper --type=renderer --user-data-dir=/Users/u/Library/Application Support/emily/browser-profile --lang=en
  bad line
 4242 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --user-data-dir=/Users/u/Library/Application Support/emily/browser-profile --x
";
        // This process (4242) is never in the list; 106's flag is followed by ".txt", not an
        // argument.
        assert_eq!(stale_pids(ps, profile, 4242), [101, 102, 107]);
    }
}
