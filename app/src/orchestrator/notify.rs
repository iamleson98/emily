//! macOS notifications for finished background tasks.
//!
//! The text goes to `osascript` as separate command-line arguments of a fixed script
//! (`on run argv ... item 1 of argv`), never spliced into the script and never through a shell,
//! so nothing a model wrote can be interpreted as code.

use std::sync::Arc;
use std::time::Duration;

/// Posts a notification: `(title, body)`. A seam, so that tests never notify.
pub type Notifier = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// Longest notification body, in characters.
const MAX_BODY_CHARS: usize = 220;
/// Longest notification title, in characters.
const MAX_TITLE_CHARS: usize = 60;
/// How long `osascript` may take.
const POST_TIMEOUT: Duration = Duration::from_secs(5);

/// The real notifier: runs `osascript` in the background.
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
pub fn script_args(title: &str, body: &str) -> Vec<String> {
    vec![
        "-e".into(),
        "on run argv".into(),
        "-e".into(),
        "display notification (item 1 of argv) with title (item 2 of argv)".into(),
        "-e".into(),
        "end run".into(),
        clean_or(body, MAX_BODY_CHARS, "Done"),
        clean_or(title, MAX_TITLE_CHARS, "Javis"),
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

    #[test]
    fn the_script_is_fixed_and_the_text_travels_as_arguments() {
        let hostile = "x\" & (do shell script \"rm -rf ~\") & \"";
        let args = script_args("Javis", hostile);
        assert_eq!(args[1], "on run argv");
        assert_eq!(
            args[3],
            "display notification (item 1 of argv) with title (item 2 of argv)"
        );
        assert_eq!(args[5], "end run");
        // The hostile text is only ever a separate argument.
        assert_eq!(args[6], hostile);
        assert_eq!(args[7], "Javis");
        assert_eq!(args.len(), 8);
        assert!(!args[1..6].iter().any(|a| a.contains("rm -rf")));
    }

    #[test]
    fn text_is_flattened_bounded_and_cannot_look_like_an_option() {
        assert_eq!(clean("a\nb\t c", 50), "a b c");
        assert_eq!(clean("-e do shell script", 50), "e do shell script");
        assert_eq!(clean("  ---  ", 50), "");
        assert_eq!(clean(&"é".repeat(300), 10), format!("{}…", "é".repeat(10)));
        let args = script_args("", "   ");
        assert_eq!((args[6].as_str(), args[7].as_str()), ("Done", "Javis"));
    }
}
