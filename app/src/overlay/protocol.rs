//! What the overlay is told to draw: the types the model produces and the window draws.

use emily_plugin::Card;

/// The orb's look. The animation is picked from this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Orb {
    /// Standing by (shown dimmed while the card fades out).
    Idle,
    /// Recording the user; the orb follows the microphone level.
    Listening,
    /// Transcribing or waiting for the model or a tool.
    Thinking,
    /// Playing the reply.
    Speaking,
    /// Waiting for the user to carry on.
    FollowUp,
    /// Showing a message (setup needed).
    Notice,
}

/// What kind of text the card shows (status text is dimmer than a reply).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextKind {
    /// "Listening…", "Thinking…", "Working: deep work".
    Status,
    /// A sentence of the reply being spoken.
    Reply,
    /// A message for the user.
    Notice,
}

/// Everything the window needs to draw itself.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    /// The orb.
    pub orb: Orb,
    /// Shown (fading in) or hidden (fading out).
    pub visible: bool,
    /// A conversation is running: clicking the orb stops it. Otherwise clicking starts one.
    pub active: bool,
    /// What the recogniser heard, shown in quotes above the text.
    pub heard: Option<String>,
    /// The recogniser was unsure about `heard`.
    pub low_confidence: bool,
    /// The sentence spoken just before `text`, shown faded above it (reply text only).
    pub previous: Option<String>,
    /// The main line: in full, never shortened (the card grows and then scrolls).
    pub text: String,
    /// How to style it.
    pub kind: TextKind,
    /// A plugin's card, shown above the text (see [`Card`]).
    pub card: Option<Card>,
}

impl Frame {
    /// What a hidden overlay holds: nothing to show.
    pub fn hidden() -> Self {
        Self {
            orb: Orb::Idle,
            visible: false,
            active: false,
            heard: None,
            low_confidence: false,
            previous: None,
            text: String::new(),
            kind: TextKind::Status,
            card: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hidden_frame_shows_nothing_and_is_not_a_conversation() {
        let f = Frame::hidden();
        assert!(!f.visible && !f.active);
        assert_eq!(f.orb, Orb::Idle);
        assert!(f.text.is_empty() && f.heard.is_none() && f.previous.is_none());
        assert!(f.card.is_none());
    }
}
