//! What Rust and the overlay page say to each other.
//!
//! Rust to page: JavaScript source passed to `evaluate_script`, built here so every string is
//! encoded as JSON (never spliced in by hand). Page to Rust: short plain-text messages through
//! `window.ipc.postMessage`.

use emily_plugin::Card;
use serde_json::{Value, json};

/// The orb's look. The page picks the animation from this.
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

impl Orb {
    /// The name the page uses (`data-orb` in the HTML).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Listening => "listening",
            Self::Thinking => "thinking",
            Self::Speaking => "speaking",
            Self::FollowUp => "followup",
            Self::Notice => "notice",
        }
    }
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

impl TextKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Reply => "reply",
            Self::Notice => "notice",
        }
    }
}

/// Everything the page needs to draw itself.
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
    /// The main line: in full, never shortened (the page grows and then scrolls).
    pub text: String,
    /// How to style it.
    pub kind: TextKind,
    /// A plugin's card, shown above the text (see [`Card`]).
    pub card: Option<Card>,
}

impl Frame {
    /// The frame as the JSON object the page's `update` receives.
    pub fn to_json(&self) -> Value {
        json!({
            "orb": self.orb.as_str(),
            "visible": self.visible,
            "active": self.active,
            "heard": self.heard,
            "low": self.low_confidence,
            "prev": self.previous,
            "text": self.text,
            "kind": self.kind.as_str(),
            "card": self.card,
        })
    }
}

/// Serialise a JSON value so it can sit inside a JavaScript expression. JSON is almost a
/// subset of JavaScript; the exceptions are the line and paragraph separators, which older
/// engines reject inside string literals, so they are escaped.
fn js_literal(value: &Value) -> String {
    value
        .to_string()
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// The script that makes the page show `frame`.
pub fn update_script(frame: &Frame) -> String {
    format!(
        "window.emily&&window.emily.update({})",
        js_literal(&frame.to_json())
    )
}

/// The script that reports the microphone level (clamped to 0..1; NaN counts as silence).
pub fn level_script(level: f32) -> String {
    let level = if level.is_finite() {
        level.clamp(0.0, 1.0)
    } else {
        0.0
    };
    format!("window.emily&&window.emily.level({level:.3})")
}

/// The script that makes the orb pulse once (the wake word was heard).
pub fn pulse_script() -> &'static str {
    "window.emily&&window.emily.pulse&&window.emily.pulse()"
}

/// A message from the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageMessage {
    /// The page finished loading and can be drawn on.
    Ready,
    /// The orb was clicked during a conversation.
    Stop,
    /// The orb was clicked while idle.
    Start,
}

/// Decode what the page posted. Anything else is ignored.
pub fn parse_page_message(raw: &str) -> Option<PageMessage> {
    match raw.trim() {
        "ready" => Some(PageMessage::Ready),
        "stop" => Some(PageMessage::Stop),
        "start" => Some(PageMessage::Start),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame() -> Frame {
        Frame {
            orb: Orb::Speaking,
            visible: true,
            active: true,
            heard: Some("what's the weather".into()),
            low_confidence: false,
            previous: Some("Good morning.".into()),
            text: "It is sunny.".into(),
            kind: TextKind::Reply,
            card: None,
        }
    }

    /// The JSON argument of an `update(...)` script.
    fn argument(script: &str) -> Value {
        let inner = script
            .strip_prefix("window.emily&&window.emily.update(")
            .and_then(|s| s.strip_suffix(')'))
            .expect("shape of the script");
        serde_json::from_str(inner).expect("valid JSON")
    }

    #[test]
    fn a_frame_encodes_every_field() {
        let v = argument(&update_script(&frame()));
        assert_eq!(
            v,
            json!({
                "orb": "speaking", "visible": true, "active": true,
                "heard": "what's the weather", "low": false,
                "prev": "Good morning.",
                "text": "It is sunny.", "kind": "reply", "card": null,
            })
        );
    }

    #[test]
    fn nothing_heard_is_null() {
        let mut f = frame();
        f.heard = None;
        assert!(argument(&update_script(&f))["heard"].is_null());
    }

    #[test]
    fn no_previous_sentence_is_null() {
        let mut f = frame();
        f.previous = None;
        assert!(argument(&update_script(&f))["prev"].is_null());
    }

    #[test]
    fn hostile_text_stays_inside_its_string() {
        for nasty in [
            "He said \"stop\" and left",
            "back\\slash and \\\" mix",
            "line one\nline two\r\ttabbed",
            "</script><script>alert(1)</script>",
            "');window.emily.level(1);('",
            "emoji \u{1F600} and accents \u{e9}\u{e8}",
            "separators \u{2028} and \u{2029} here",
            "control \u{0} \u{1b} chars",
            "${template} `ticks`",
        ] {
            let mut f = frame();
            f.text = nasty.to_owned();
            f.heard = Some(nasty.to_owned());
            f.previous = Some(nasty.to_owned());
            let script = update_script(&f);
            let v = argument(&script);
            assert_eq!(v["text"], nasty, "{nasty:?}");
            assert_eq!(v["heard"], nasty, "{nasty:?}");
            assert_eq!(v["prev"], nasty, "{nasty:?}");
            // One call, nothing after it.
            assert!(script.ends_with(')'));
            assert!(!script.contains('\u{2028}') && !script.contains('\u{2029}'));
            assert!(!script.contains('\n'), "no raw newline in {script:?}");
        }
    }

    #[test]
    fn orb_names_match_the_page() {
        let html = include_str!("overlay.html");
        for orb in [
            Orb::Idle,
            Orb::Listening,
            Orb::Thinking,
            Orb::Speaking,
            Orb::FollowUp,
            Orb::Notice,
        ] {
            assert!(
                html.contains(&format!("data-orb=\"{}\"", orb.as_str())),
                "the page has no style for {}",
                orb.as_str()
            );
        }
    }

    #[test]
    fn the_page_defines_what_rust_calls() {
        let html = include_str!("overlay.html");
        assert!(html.contains("update: function"));
        assert!(html.contains("level: function"));
        assert!(html.contains("pulse: function"));
        for message in ["'ready'", "'stop'", "'start'"] {
            assert!(html.contains(message), "{message}");
        }
    }

    #[test]
    fn levels_are_clamped() {
        assert_eq!(level_script(0.5), "window.emily&&window.emily.level(0.500)");
        assert_eq!(level_script(7.0), "window.emily&&window.emily.level(1.000)");
        assert_eq!(
            level_script(-1.0),
            "window.emily&&window.emily.level(0.000)"
        );
        assert_eq!(
            level_script(f32::NAN),
            "window.emily&&window.emily.level(0.000)"
        );
        assert_eq!(
            level_script(f32::INFINITY),
            "window.emily&&window.emily.level(0.000)"
        );
    }

    #[test]
    fn page_messages() {
        assert_eq!(parse_page_message("ready"), Some(PageMessage::Ready));
        assert_eq!(parse_page_message(" stop\n"), Some(PageMessage::Stop));
        assert_eq!(parse_page_message("start"), Some(PageMessage::Start));
        assert_eq!(parse_page_message("quit"), None);
        assert_eq!(parse_page_message(""), None);
    }

    #[test]
    fn a_card_is_encoded_with_its_rows_ruby_and_tones() {
        use emily_plugin::{Card, Segment, Tone};
        let mut f = frame();
        f.card = Some(Card {
            title: "Repeat".into(),
            rows: vec![vec![
                Segment {
                    text: "元気".into(),
                    ruby: Some("げんき".into()),
                    tone: Tone::Good,
                },
                Segment {
                    text: "です".into(),
                    ruby: None,
                    tone: Tone::Normal,
                },
            ]],
            footer: Some("VOICEVOX:No.7".into()),
        });
        assert_eq!(
            argument(&update_script(&f))["card"],
            json!({
                "title": "Repeat",
                "rows": [[
                    {"text": "元気", "ruby": "げんき", "tone": "good"},
                    {"text": "です", "ruby": null, "tone": "normal"},
                ]],
                "footer": "VOICEVOX:No.7",
            })
        );
    }
}
