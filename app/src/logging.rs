//! Tracing setup: a daily-rotating log file plus an optional stderr layer.

use std::io::IsTerminal;

use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{Builder, Rotation};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

/// How many rotated log files to keep.
const KEEP_LOG_FILES: usize = 7;

/// Where a command wants its logs to go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sinks {
    /// Log file (and stderr when attached to a terminal).
    FileAndConsole,
    /// Log file and stderr, even when stderr is not a terminal (`emily run --no-tray`).
    FileAndStderr,
    /// Log file, and stderr only for warnings unless `-v` is given. Used by interactive
    /// text commands so that log lines do not drown the conversation.
    FileQuietConsole,
    /// Stderr only (commands that should not write a log file: `keys`, `config`, ...).
    ConsoleOnly,
}

/// Keeps the background log writer alive; drop it at exit to flush.
#[must_use = "dropping the guard stops file logging"]
pub struct LogGuard {
    _file: Option<WorkerGuard>,
}

/// The default `EnvFilter` directive for a verbosity level (`-v` count).
///
/// The directive `emily` matches every target that starts with `emily`, which covers the app and
/// all `emily-*` library crates.
pub fn default_directive(verbosity: u8) -> &'static str {
    match verbosity {
        0 => "warn,emily=info",
        1 => "warn,emily=debug",
        _ => "info,emily=trace",
    }
}

fn filter(verbosity: u8, quiet: bool) -> EnvFilter {
    if let Ok(env) = std::env::var("RUST_LOG")
        && !env.trim().is_empty()
        && let Ok(f) = EnvFilter::try_new(env)
    {
        return f;
    }
    let directive = if quiet && verbosity == 0 {
        "warn"
    } else {
        default_directive(verbosity)
    };
    EnvFilter::new(directive)
}

/// Install the global tracing subscriber. Never fails: if the log file cannot be created the
/// process logs to stderr only (and says so).
pub fn init(verbosity: u8, sinks: Sinks) -> LogGuard {
    let quiet = sinks == Sinks::FileQuietConsole;
    let console_wanted = std::io::stderr().is_terminal()
        || matches!(sinks, Sinks::ConsoleOnly | Sinks::FileAndStderr);

    let mut file_note = None;
    let mut guard = None;
    let file_layer = if sinks == Sinks::ConsoleOnly {
        None
    } else {
        match file_writer() {
            Ok((writer, g)) => {
                guard = Some(g);
                Some(
                    tracing_subscriber::fmt::layer()
                        .with_writer(writer)
                        .with_ansi(false)
                        .with_filter(filter(verbosity, false)),
                )
            }
            Err(e) => {
                file_note = Some(e);
                None
            }
        }
    };
    let console_layer = (console_wanted || file_layer.is_none()).then(|| {
        tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_target(false)
            .with_filter(filter(verbosity, quiet))
    });

    // `try_init` fails only if a subscriber is already installed (e.g. in tests); ignore.
    let _ = tracing_subscriber::registry()
        .with(file_layer)
        .with(console_layer)
        .try_init();
    if let Some(note) = file_note {
        tracing::warn!("file logging disabled: {note}");
    }
    LogGuard { _file: guard }
}

fn file_writer() -> Result<(tracing_appender::non_blocking::NonBlocking, WorkerGuard), String> {
    let dir = emily_core::paths::log_dir().map_err(|e| e.to_string())?;
    emily_core::paths::ensure_dir(&dir).map_err(|e| e.to_string())?;
    let appender = Builder::new()
        .rotation(Rotation::DAILY)
        .filename_prefix("emily.log")
        .max_log_files(KEEP_LOG_FILES)
        .build(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(tracing_appender::non_blocking(appender))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbosity_maps_to_directives() {
        assert_eq!(default_directive(0), "warn,emily=info");
        assert_eq!(default_directive(1), "warn,emily=debug");
        assert_eq!(default_directive(2), "info,emily=trace");
        assert_eq!(default_directive(9), "info,emily=trace");
    }

    #[test]
    fn directives_parse() {
        for v in 0..3 {
            assert!(EnvFilter::try_new(default_directive(v)).is_ok());
        }
    }
}
