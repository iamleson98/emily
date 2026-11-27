//! Shared voice-session state, published by the orchestrator and shown by the UI.

use std::fmt;

/// What the assistant is doing right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssistantState {
    /// Waiting for the hotkey.
    Idle,
    /// Recording the user.
    Listening,
    /// Running speech-to-text.
    Transcribing,
    /// Waiting on the model or tools. `tool` names the running tool, if any.
    Thinking {
        /// Running tool, if any.
        tool: Option<String>,
    },
    /// Playing the reply.
    Speaking,
    /// Something failed; returns to Idle on the next turn.
    Error(String),
}

impl AssistantState {
    /// Short label for menus and logs.
    pub fn label(&self) -> String {
        match self {
            Self::Idle => "Ready".into(),
            Self::Listening => "Listening…".into(),
            Self::Transcribing => "Transcribing…".into(),
            Self::Thinking { tool: None } => "Thinking…".into(),
            Self::Thinking { tool: Some(t) } => format!("Using {t}…"),
            Self::Speaking => "Speaking…".into(),
            Self::Error(e) => format!("Error: {e}"),
        }
    }
}

impl fmt::Display for AssistantState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label())
    }
}
