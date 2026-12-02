//! Words for screen readers: what the orb is and what the card says.
//!
//! The orb is a picture, so without a label a screen reader would find an unnamed button. The
//! labels are plain functions of the frame, so they are tested without a window.

use super::protocol::{Frame, Orb};

/// The orb's label: what it is doing now, and what a click does.
pub fn orb_label(frame: &Frame, name: &str) -> String {
    let state = match frame.orb {
        Orb::Idle => format!("{name} is waiting"),
        Orb::Listening => format!("{name} is listening"),
        Orb::Thinking => format!("{name} is thinking"),
        Orb::Speaking => format!("{name} is speaking"),
        Orb::FollowUp => format!("{name} is waiting for you to carry on"),
        Orb::Notice => format!("{name} has a message"),
    };
    let click = if frame.active { "stop" } else { "talk" };
    format!("{state}. Click to {click}.")
}

/// What the card says, for a screen reader: what was heard, then the line. `None` when the card
/// is empty.
pub fn card_label(frame: &Frame) -> Option<String> {
    let text = frame.text.trim();
    let heard = frame.heard.as_deref().map(str::trim).unwrap_or_default();
    match (heard.is_empty(), text.is_empty()) {
        (true, true) => None,
        (false, true) => Some(format!("You said: {heard}")),
        (true, false) => Some(text.to_owned()),
        (false, false) => Some(format!("You said: {heard}. {text}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_orb_says_what_it_does_and_what_a_click_does() {
        let mut f = Frame::hidden();
        assert_eq!(orb_label(&f, "Emily"), "Emily is waiting. Click to talk.");
        f.orb = Orb::Speaking;
        f.active = true;
        assert_eq!(orb_label(&f, "Nova"), "Nova is speaking. Click to stop.");
    }

    #[test]
    fn the_card_reads_what_was_heard_then_the_line() {
        let mut f = Frame::hidden();
        assert_eq!(card_label(&f), None);
        f.text = "  It is sunny. ".into();
        assert_eq!(card_label(&f).as_deref(), Some("It is sunny."));
        f.heard = Some("weather".into());
        assert_eq!(
            card_label(&f).as_deref(),
            Some("You said: weather. It is sunny.")
        );
        f.text.clear();
        assert_eq!(card_label(&f).as_deref(), Some("You said: weather"));
    }
}
