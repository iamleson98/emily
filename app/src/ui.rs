//! What the orchestrator tells the outside world (tray, terminal).

use javis_core::AssistantState;
use javis_core::config::AssistantMode;

/// What the wake-word detector is doing, for the status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeStatus {
    /// The mode does not use it (click-only, off), or nothing has been decided yet.
    NotUsed,
    /// The model is being downloaded; Emily works in click mode until it is ready.
    SettingUp,
    /// The detector is running (it may be paused while Emily listens to the user).
    Listening,
    /// It could not be started; the message says why ("microphone access denied", "download
    /// failed, retrying"). Click mode still works, and it is tried again later.
    Unavailable(String),
}

/// Something the UI should show.
#[derive(Debug, Clone, PartialEq)]
pub enum UiEvent {
    /// Components are loaded and the first input will be handled.
    Ready,
    /// The assistant changed state.
    State(AssistantState),
    /// The reply is over and the microphone is open for a follow-up.
    FollowUp,
    /// The mode in effect changed (from the menu, or after a config reload).
    Mode(AssistantMode),
    /// The wake-word detector changed status.
    Wake(WakeStatus),
    /// The wake word was heard: pulse the orb (there is no beep over the user's first words).
    WakeAck,
    /// Microphone level while recording, 0 to 1 (about 15 per second).
    Level(f32),
    /// An instruction for the user while Emily learns their voice ("Say "Hey Emily" now…").
    Prompt(String),
    /// The sentence being spoken now (or a hint, or a notice).
    Reply(String),
    /// What the recogniser heard, shown right away so misrecognitions are visible.
    Transcript {
        /// The transcript.
        text: String,
        /// Recogniser confidence, 0 to 1.
        confidence: f32,
        /// Detected language code.
        language: Option<String>,
    },
    /// A long-running tool reported progress ("Wrote parser.py"); shown while Emily is working.
    Progress(String),
    /// The background task's status line ("Working on: chess program, 2 min"), or `None` when
    /// no task runs. Not spoken; the menu bar shows it.
    Task(Option<String>),
    /// A fragment of the assistant's reply as it streams in.
    AssistantDelta(String),
    /// A finished exchange.
    LastExchange {
        /// What the user said.
        user: String,
        /// What the assistant answered.
        assistant: String,
    },
    /// A one-line message (setup needed, reload result, ...).
    Notice(String),
    /// The orchestrator has finished shutting down.
    Quit,
}

/// Receives [`UiEvent`]s. Implementations must be cheap and never block: they are called from
/// the orchestrator loop.
pub trait UiSink: Send + Sync {
    /// Deliver one event.
    fn emit(&self, event: UiEvent);
}

/// Shorten `text` to at most `max` characters, ending with an ellipsis when cut.
pub fn truncate_chars(text: &str, max: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation() {
        assert_eq!(truncate_chars("short", 10), "short");
        assert_eq!(truncate_chars("  spaced \n out  ", 20), "spaced out");
        let long = "a".repeat(100);
        let cut = truncate_chars(&long, 60);
        assert_eq!(cut.chars().count(), 60);
        assert!(cut.ends_with('…'));
        // Multi-byte characters are never split.
        assert_eq!(truncate_chars("héllo wörld", 6).chars().count(), 6);
    }
}
