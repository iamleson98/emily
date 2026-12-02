//! Desktop notifications for finished background tasks.
//!
//! macOS: the text goes to `osascript` as separate command-line arguments of a fixed script
//! (`on run argv ... item 1 of argv`), never spliced into the script and never through a shell,
//! so nothing a model wrote can be interpreted as code.
//!
//! Windows: a fixed PowerShell script shows a tray balloon (Windows 10/11 turn it into a
//! toast). The text travels in environment variables, never inside the script. A real toast
//! through the WinRT API would need an AppUserModelID registered by the installer; the balloon
//! needs nothing.

use std::sync::Arc;
#[cfg(any(target_os = "macos", windows))]
use std::time::Duration;

/// Posts a notification: `(title, body)`. A seam, so that tests never notify.
pub type Notifier = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Longest notification body, in characters (a Windows balloon takes at most 255).
const MAX_BODY_CHARS: usize = 220;
/// Longest notification title, in characters (a Windows balloon takes at most 63).
const MAX_TITLE_CHARS: usize = 60;
/// How long `osascript` may take.
#[cfg(target_os = "macos")]
const POST_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the PowerShell balloon may take: it starts slowly (more so on a busy PC) and stays
/// up seven seconds. Ending it early would leave a dead icon in the tray until the mouse passes.
#[cfg(windows)]
const POST_TIMEOUT: Duration = Duration::from_secs(30);

/// The real notifier: runs `osascript` in the background.
#[cfg(target_os = "macos")]
pub fn system() -> Notifier {
    Arc::new(|title, body| {
        let args = script_args(title, body);
        tokio::spawn(async move {
            let run = tokio::process::Command::new("osascript")
                .args(&args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .status();
            match tokio::time::timeout(POST_TIMEOUT, run).await {
                Ok(Ok(status)) if status.success() => {}
                Ok(Ok(status)) => tracing::debug!(%status, "the notification was not posted"),
                Ok(Err(e)) => tracing::debug!("could not run osascript: {e}"),
                Err(_) => tracing::debug!("osascript timed out"),
            }
        });
    })
}

/// The first part of the Windows notifier's script: the tray icon is made and given the text,
/// but not shown. Tests run this part alone (nothing appears on the screen).
macro_rules! balloon_setup {
    () => {
        "$ErrorActionPreference = [System.Management.Automation.ActionPreference]::Stop; \
Add-Type -AssemblyName System.Windows.Forms,System.Drawing; \
$n = New-Object System.Windows.Forms.NotifyIcon; \
$n.Icon = [System.Drawing.SystemIcons]::Information; \
$n.BalloonTipTitle = $env:EMILY_NOTIFY_TITLE; \
$n.BalloonTipText = $env:EMILY_NOTIFY_BODY; "
    };
}

/// [`balloon_setup!`] as a constant, for the tests.
#[cfg_attr(not(windows), allow(dead_code))]
const BALLOON_SETUP: &str = balloon_setup!();

/// The fixed PowerShell script of the Windows notifier: a tray balloon (Windows 10/11 show it as
/// a toast). It has no quotes, so the command-line quoting cannot change it, and the text comes
/// from the two `EMILY_NOTIFY_*` variables. The icon is removed even when showing it fails, so
/// no dead icon stays in the tray; any error ends PowerShell with a non-zero status.
#[cfg_attr(not(windows), allow(dead_code))]
const BALLOON_SCRIPT: &str = concat!(
    balloon_setup!(),
    "try { $n.Visible = $true; $n.ShowBalloonTip(5000); Start-Sleep -Seconds 7 } \
     finally { $n.Dispose() }"
);

/// What the Windows notifier starts: Windows PowerShell from the system folder (found through
/// `SystemRoot`, never through `PATH`), its arguments, and the variables that carry the text.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug)]
struct BalloonRun {
    program: std::path::PathBuf,
    args: [&'static str; 5],
    env: [(&'static str, String); 2],
}

/// The PowerShell call for one notification. `system_root` is the `SystemRoot` variable;
/// `C:\Windows` when it is missing.
#[cfg_attr(not(windows), allow(dead_code))]
fn balloon_run(system_root: Option<std::ffi::OsString>, title: &str, body: &str) -> BalloonRun {
    let root = system_root
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| "C:\\Windows".into());
    BalloonRun {
        program: std::path::PathBuf::from(root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe"),
        args: [
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
        ],
        env: [
            (
                "EMILY_NOTIFY_TITLE",
                clean_or(title, MAX_TITLE_CHARS, "Emily"),
            ),
            ("EMILY_NOTIFY_BODY", clean_or(body, MAX_BODY_CHARS, "Done")),
        ],
    }
}

/// The real notifier: a tray balloon from PowerShell, in the background and without a window.
#[cfg(windows)]
pub fn system() -> Notifier {
    Arc::new(|title, body| {
        let run = balloon_run(std::env::var_os("SystemRoot"), title, body);
        tokio::spawn(async move {
            // CREATE_NO_WINDOW: no console window flashes up.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let status = tokio::process::Command::new(&run.program)
                .args(run.args)
                .arg(BALLOON_SCRIPT)
                .envs(run.env)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .kill_on_drop(true)
                .status();
            match tokio::time::timeout(POST_TIMEOUT, status).await {
                Ok(Ok(status)) if status.success() => {}
                Ok(Ok(status)) => tracing::debug!(%status, "the notification was not posted"),
                Ok(Err(e)) => tracing::debug!("could not run {}: {e}", run.program.display()),
                Err(_) => tracing::debug!("the notification timed out"),
            }
        });
    })
}

/// Other systems: no notifications.
#[cfg(not(any(target_os = "macos", windows)))]
pub fn system() -> Notifier {
    Arc::new(|_, _| {})
}

/// Text that is safe as one `osascript` argument: control characters become spaces, whitespace
/// collapses, it is cut to `max` characters, and it cannot start with `-` (which `osascript`
/// would read as an option).
pub fn clean(text: &str, max: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    let flat = flat.trim_start_matches('-').trim_start();
    let mut out: String = flat.chars().take(max).collect();
    if flat.chars().count() > max {
        out.push('…');
    }
    out
}

/// The arguments of the `osascript` call: a fixed script, then the body and the title as
/// arguments of `on run argv`.
#[cfg(target_os = "macos")]
pub fn script_args(title: &str, body: &str) -> Vec<String> {
    vec![
        "-e".into(),
        "on run argv".into(),
        "-e".into(),
        "display notification (item 1 of argv) with title (item 2 of argv)".into(),
        "-e".into(),
        "end run".into(),
        clean_or(body, MAX_BODY_CHARS, "Done"),
        clean_or(title, MAX_TITLE_CHARS, "Emily"),
    ]
}

fn clean_or(text: &str, max: usize, fallback: &str) -> String {
    let cleaned = clean(text, max);
    if cleaned.is_empty() {
        fallback.to_owned()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn the_script_is_fixed_and_the_text_travels_as_arguments() {
        let hostile = "x\" & (do shell script \"rm -rf ~\") & \"";
        let args = script_args("Emily", hostile);
        assert_eq!(args[1], "on run argv");
        assert_eq!(
            args[3],
            "display notification (item 1 of argv) with title (item 2 of argv)"
        );
        assert_eq!(args[5], "end run");
        // The hostile text is only ever a separate argument.
        assert_eq!(args[6], hostile);
        assert_eq!(args[7], "Emily");
        assert_eq!(args.len(), 8);
        assert!(!args[1..6].iter().any(|a| a.contains("rm -rf")));
    }

    #[test]
    fn text_is_flattened_bounded_and_cannot_look_like_an_option() {
        assert_eq!(clean("a\nb\t c", 50), "a b c");
        assert_eq!(clean("-e do shell script", 50), "e do shell script");
        assert_eq!(clean("  ---  ", 50), "");
        assert_eq!(clean(&"é".repeat(300), 10), format!("{}…", "é".repeat(10)));
        assert_eq!(clean_or("   ", 10, "Done"), "Done");
    }

    /// Text a model might write to break out of a script: quotes of both kinds, PowerShell's
    /// sub-expressions and escape character, a line break, a variable.
    const HOSTILE: &str = "x\"; Stop-Computer; '$(Remove-Item C:\\ -Recurse)`n\n$env:USERPROFILE";

    #[test]
    fn the_windows_script_is_fixed_and_the_text_travels_in_variables() {
        // No quotes and no escape character: the command-line quoting cannot change it.
        for c in ['"', '\'', '`', '\n', '\r'] {
            assert!(!BALLOON_SCRIPT.contains(c), "{c:?} in the script");
        }
        assert!(BALLOON_SCRIPT.starts_with(BALLOON_SETUP));
        assert!(BALLOON_SETUP.contains("$n.BalloonTipTitle = $env:EMILY_NOTIFY_TITLE;"));
        assert!(BALLOON_SETUP.contains("$n.BalloonTipText = $env:EMILY_NOTIFY_BODY;"));
        // Nothing is shown before the setup is done, and the icon always goes away.
        assert!(!BALLOON_SETUP.contains("Visible"));
        assert!(BALLOON_SCRIPT.contains("finally { $n.Dispose() }"));

        let run = balloon_run(Some("D:\\Win".into()), "Emily", HOSTILE);
        let tail: std::path::PathBuf = ["System32", "WindowsPowerShell", "v1.0", "powershell.exe"]
            .iter()
            .collect();
        assert!(run.program.starts_with("D:\\Win"), "{:?}", run.program);
        assert!(run.program.ends_with(&tail), "{:?}", run.program);
        assert_eq!(run.args.last(), Some(&"-Command"));
        // The hostile text is only in the variable, flattened to one line.
        assert!(!run.args.iter().any(|a| a.contains("Stop-Computer")));
        assert_eq!(run.env[0], ("EMILY_NOTIFY_TITLE", "Emily".to_owned()));
        assert_eq!(run.env[1].0, "EMILY_NOTIFY_BODY");
        assert_eq!(run.env[1].1, clean(HOSTILE, MAX_BODY_CHARS));
        assert!(!run.env[1].1.contains('\n'));
    }

    #[test]
    fn the_windows_text_fits_a_balloon_and_is_never_empty() {
        let run = balloon_run(None, "  ", &"word ".repeat(200));
        assert!(run.program.starts_with("C:\\Windows"), "{:?}", run.program);
        assert_eq!(run.env[0].1, "Emily");
        // A balloon takes 63 characters of title and 255 of text.
        let long = balloon_run(Some(std::ffi::OsString::new()), &"t".repeat(500), "");
        assert!(long.env[0].1.chars().count() <= 63);
        assert_eq!(long.env[1].1, "Done");
        assert!(run.env[1].1.chars().count() <= 255);
        assert!(run.env[1].1.ends_with('…'));
    }

    /// Windows PowerShell for the tests below.
    #[cfg(windows)]
    fn powershell(script: &str, env: &[(&str, String)]) -> std::process::Output {
        let run = balloon_run(std::env::var_os("SystemRoot"), "", "");
        std::process::Command::new(&run.program)
            .args(run.args)
            .arg(script)
            .envs(env.iter().map(|(k, v)| (*k, v.as_str())))
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run powershell.exe")
    }

    /// The whole script is valid PowerShell (parsed, not run: nothing is shown).
    #[cfg(windows)]
    #[test]
    fn the_windows_script_parses() {
        let out = powershell(
            "$t = $null; $e = $null; \
             [void][System.Management.Automation.Language.Parser]::ParseInput($env:EMILY_SCRIPT, [ref]$t, [ref]$e); \
             foreach ($x in $e) { Write-Output $x.Message }; exit $e.Count",
            &[("EMILY_SCRIPT", BALLOON_SCRIPT.to_owned())],
        );
        assert!(
            out.status.success(),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The setup part runs for real: the tray icon is made (never made visible) and holds the
    /// hostile text exactly as it was cleaned, so no part of it ran as code.
    #[cfg(windows)]
    #[test]
    fn the_windows_balloon_gets_the_text_unchanged() {
        let run = balloon_run(std::env::var_os("SystemRoot"), HOSTILE, HOSTILE);
        let check = format!(
            "{BALLOON_SETUP}try {{ \
             if ($n.BalloonTipTitle -cne $env:EMILY_NOTIFY_TITLE) {{ exit 2 }}; \
             if ($n.BalloonTipText -cne $env:EMILY_NOTIFY_BODY) {{ exit 3 }}; \
             if ($n.Visible) {{ exit 4 }} \
             }} finally {{ $n.Dispose() }}; exit 0"
        );
        let out = powershell(&check, &run.env);
        assert!(
            out.status.success(),
            "status {:?}: {}{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
