//! Desktop notifications for finished background tasks.
//!
//! macOS: the text goes to `osascript` as separate command-line arguments of a fixed script
//! (`on run argv ... item 1 of argv`), never spliced into the script and never through a shell,
//! so nothing a model wrote can be interpreted as code.
//!
//! Windows: a fixed PowerShell script shows a tray balloon (Windows 10/11 turn it into a
//! toast). The text travels in environment variables, never inside the script.

use std::sync::Arc;
#[cfg(any(target_os = "macos", windows))]
use std::time::Duration;

/// Posts a notification: `(title, body)`. A seam, so that tests never notify.
pub type Notifier = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Longest notification body, in characters.
#[cfg(any(target_os = "macos", windows))]
const MAX_BODY_CHARS: usize = 220;
/// Longest notification title, in characters.
#[cfg(any(target_os = "macos", windows))]
const MAX_TITLE_CHARS: usize = 60;
/// How long `osascript` may take.
#[cfg(target_os = "macos")]
const POST_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the PowerShell balloon may take: it starts slowly and stays up a few seconds.
#[cfg(windows)]
const POST_TIMEOUT: Duration = Duration::from_secs(15);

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

/// The fixed PowerShell script of the Windows notifier. It has no quotes, so the command-line
/// quoting cannot change it, and the text comes from the two `EMILY_NOTIFY_*` variables.
#[cfg(windows)]
const BALLOON_SCRIPT: &str = "Add-Type -AssemblyName System.Windows.Forms,System.Drawing; \
$n = New-Object System.Windows.Forms.NotifyIcon; \
$n.Icon = [System.Drawing.SystemIcons]::Information; \
$n.BalloonTipTitle = $env:EMILY_NOTIFY_TITLE; \
$n.BalloonTipText = $env:EMILY_NOTIFY_BODY; \
$n.Visible = $true; \
$n.ShowBalloonTip(5000); \
Start-Sleep -Seconds 7; \
$n.Dispose()";

/// The real notifier: a tray balloon from PowerShell, in the background and without a window.
#[cfg(windows)]
pub fn system() -> Notifier {
    Arc::new(|title, body| {
        let body = clean_or(body, MAX_BODY_CHARS, "Done");
        let title = clean_or(title, MAX_TITLE_CHARS, "Emily");
        tokio::spawn(async move {
            // CREATE_NO_WINDOW: no console window flashes up.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let run = tokio::process::Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-Command",
                    BALLOON_SCRIPT,
                ])
                .env("EMILY_NOTIFY_TITLE", title)
                .env("EMILY_NOTIFY_BODY", body)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .kill_on_drop(true)
                .status();
            match tokio::time::timeout(POST_TIMEOUT, run).await {
                Ok(Ok(status)) if status.success() => {}
                Ok(Ok(status)) => tracing::debug!(%status, "the notification was not posted"),
                Ok(Err(e)) => tracing::debug!("could not run powershell: {e}"),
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
#[cfg(any(target_os = "macos", windows))]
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

#[cfg(any(target_os = "macos", windows))]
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
}
