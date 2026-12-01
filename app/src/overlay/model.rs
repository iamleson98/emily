//! What the overlay shows and when, as a pure state machine.
//!
//! [`OverlayModel`] turns [`UiEvent`]s into a [`Frame`] for the page and into [`Cmd`]s for the
//! window (show, hide, destroy), using the time it is given. Nothing here touches a window, so
//! the whole lifecycle (appear on a conversation, fade 1.5 s after standing by, destroy the web
//! view after a minute hidden) is unit-tested.

use std::time::{Duration, Instant};

use emily_core::AssistantState;

use super::protocol::{Frame, Orb, TextKind};
use crate::orchestrator::progress::friendly_tool;
use crate::ui::UiEvent;

/// How long the overlay stays after Emily goes back to standing by.
pub const FADE_DELAY: Duration = Duration::from_millis(1500);
/// How long the page's fade-out takes before the window is taken off screen.
pub const FADE_ANIMATION: Duration = Duration::from_millis(450);
/// A web view that has been hidden this long is destroyed to free its memory.
pub const DESTROY_AFTER: Duration = Duration::from_secs(60);
/// How long a message ("Setup needed") stays up.
pub const NOTICE_FOR: Duration = Duration::from_secs(9);
/// Transcripts below this confidence get a "?" badge.
pub const LOW_CONFIDENCE: f32 = 0.6;

/// What the window host must do.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// Make sure the window exists and is on screen, then draw the current frame.
    Show,
    /// Draw the current frame.
    Push,
    /// Tell the page the microphone level.
    Level(f32),
    /// Make the orb pulse once (the wake word was heard).
    Pulse,
    /// Take the window off screen (the web view stays loaded).
    Hide,
    /// Destroy the window and web view.
    Destroy,
}

/// Is `text` a message that deserves the overlay when no conversation is running? The wake
/// word's own problems do not: they are shown in the menu-bar status only, so a microphone
/// that stays denied does not pop up a card every time it is retried.
fn is_overlay_notice(text: &str) -> bool {
    [
        "Setup needed",
        "Startup failed",
        "Microphone access denied",
        "Voice learned",
        "Training failed",
    ]
    .iter()
    .any(|prefix| text.starts_with(prefix))
}

/// The overlay's state.
#[derive(Debug, Clone)]
pub struct OverlayModel {
    frame: Frame,
    text_is_reply: bool,
    /// Emily went back to standing by at this moment: the fade-out starts [`FADE_DELAY`] later.
    standby_at: Option<Instant>,
    /// The window is taken off screen at this moment.
    hide_at: Option<Instant>,
    /// The window has been off screen since then.
    hidden_since: Option<Instant>,
    /// The window is on screen (or about to be taken off it).
    on_screen: bool,
}

impl Default for OverlayModel {
    fn default() -> Self {
        Self::new()
    }
}

impl OverlayModel {
    /// A hidden overlay.
    pub fn new() -> Self {
        Self {
            frame: Frame {
                orb: Orb::Idle,
                visible: false,
                active: false,
                heard: None,
                low_confidence: false,
                previous: None,
                text: String::new(),
                kind: TextKind::Status,
                card: None,
            },
            text_is_reply: false,
            standby_at: None,
            hide_at: None,
            hidden_since: None,
            on_screen: false,
        }
    }

    /// What the page should draw now.
    pub fn frame(&self) -> &Frame {
        &self.frame
    }

    /// The window is on screen (so the pointer should be tracked).
    pub fn on_screen(&self) -> bool {
        self.on_screen
    }

    /// Start (or continue) showing a conversation.
    fn activate(&mut self) -> Cmd {
        self.standby_at = None;
        self.hide_at = None;
        self.hidden_since = None;
        self.frame.visible = true;
        self.frame.active = true;
        if self.on_screen {
            Cmd::Push
        } else {
            self.on_screen = true;
            Cmd::Show
        }
    }

    fn status(&mut self, orb: Orb, text: impl Into<String>) {
        self.frame.orb = orb;
        self.frame.text = text.into();
        self.frame.previous = None;
        self.frame.kind = TextKind::Status;
        self.text_is_reply = false;
    }

    /// Apply one UI event.
    pub fn apply(&mut self, event: &UiEvent, now: Instant) -> Vec<Cmd> {
        match event {
            UiEvent::State(AssistantState::Listening) => {
                let cmd = self.activate();
                self.frame.heard = None;
                self.frame.low_confidence = false;
                self.status(Orb::Listening, "Listening\u{2026}");
                vec![cmd]
            }
            UiEvent::State(AssistantState::Transcribing) => {
                let cmd = self.activate();
                self.status(Orb::Thinking, "Transcribing\u{2026}");
                vec![cmd]
            }
            UiEvent::State(AssistantState::Thinking { tool }) => {
                let cmd = self.activate();
                match tool {
                    Some(tool) => {
                        self.status(Orb::Thinking, format!("Working: {}", friendly_tool(tool)))
                    }
                    None => self.status(Orb::Thinking, "Thinking\u{2026}"),
                }
                vec![cmd]
            }
            UiEvent::State(AssistantState::Speaking) => {
                let cmd = self.activate();
                self.frame.orb = Orb::Speaking;
                if !self.text_is_reply {
                    // The sentence follows in a moment; do not leave "Thinking…" up meanwhile.
                    self.frame.text.clear();
                    self.frame.previous = None;
                    self.frame.kind = TextKind::Reply;
                }
                vec![cmd]
            }
            UiEvent::WakeAck => {
                // Silent acknowledgement of "Hey Emily": the card appears and the orb pulses.
                let cmd = self.activate();
                self.frame.heard = None;
                self.frame.low_confidence = false;
                self.status(Orb::Listening, "Listening\u{2026}");
                vec![cmd, Cmd::Pulse]
            }
            UiEvent::Prompt(text) => {
                let cmd = self.activate();
                self.frame.heard = None;
                self.frame.low_confidence = false;
                self.status(Orb::Listening, text.trim());
                vec![cmd]
            }
            // A sentence that arrives after the conversation ended (its display task was still
            // waiting for the audio to reach it) must not bring the card back.
            UiEvent::Reply(_) if !self.frame.active => Vec::new(),
            UiEvent::Reply(sentence) => {
                let cmd = self.activate();
                self.frame.orb = Orb::Speaking;
                let sentence = sentence.trim();
                if !(self.text_is_reply && self.frame.text == sentence) {
                    // The sentence that was playing becomes the faded one above (a status line
                    // such as "Thinking…" never does).
                    self.frame.previous = (self.text_is_reply && !self.frame.text.is_empty())
                        .then(|| std::mem::take(&mut self.frame.text));
                }
                self.frame.text = sentence.to_owned();
                self.frame.kind = TextKind::Reply;
                self.text_is_reply = true;
                vec![cmd]
            }
            UiEvent::Transcript {
                text, confidence, ..
            } => {
                if !self.frame.active {
                    return Vec::new();
                }
                self.frame.heard = Some(text.trim().to_owned()).filter(|t| !t.is_empty());
                self.frame.low_confidence = *confidence < LOW_CONFIDENCE;
                vec![Cmd::Push]
            }
            UiEvent::FollowUp => {
                if !self.frame.active {
                    return Vec::new();
                }
                self.frame.orb = Orb::FollowUp;
                vec![Cmd::Push]
            }
            UiEvent::State(AssistantState::Idle) => {
                if !self.frame.active {
                    return Vec::new();
                }
                self.frame.active = false;
                self.frame.orb = Orb::Idle;
                self.standby_at = Some(now);
                vec![Cmd::Push]
            }
            UiEvent::State(AssistantState::Error(message)) => self.notice(message, now),
            UiEvent::Notice(text) if !self.frame.active && is_overlay_notice(text) => {
                self.notice(text, now)
            }
            // While a tool works the card shows what it has done so far; it never replaces a
            // sentence being spoken.
            UiEvent::Progress(text) if self.frame.active && self.frame.orb == Orb::Thinking => {
                let text = text.trim();
                if text.is_empty() {
                    return Vec::new();
                }
                self.status(Orb::Thinking, text);
                vec![Cmd::Push]
            }
            UiEvent::Progress(_) => Vec::new(),
            UiEvent::Level(level) => {
                if self.frame.visible && matches!(self.frame.orb, Orb::Listening | Orb::FollowUp) {
                    vec![Cmd::Level(*level)]
                } else {
                    Vec::new()
                }
            }
            // A card belongs to a running conversation: one that arrives after it ended (a
            // late tool call) must not bring the window back.
            UiEvent::Card(card) => {
                if !self.frame.active {
                    if card.is_none() {
                        self.frame.card = None;
                    }
                    return Vec::new();
                }
                self.frame.card.clone_from(card);
                vec![Cmd::Push]
            }
            UiEvent::Ready
            | UiEvent::Mode(_)
            | UiEvent::Wake(_)
            | UiEvent::AssistantDelta(_)
            | UiEvent::Task(_)
            | UiEvent::LastExchange { .. }
            | UiEvent::Notice(_)
            | UiEvent::Quit => Vec::new(),
        }
    }

    /// Show a message for [`NOTICE_FOR`].
    fn notice(&mut self, text: &str, now: Instant) -> Vec<Cmd> {
        let cmd = self.activate();
        self.frame.active = false;
        self.frame.orb = Orb::Notice;
        self.frame.heard = None;
        self.frame.low_confidence = false;
        self.frame.text = text.to_owned();
        self.frame.previous = None;
        self.frame.kind = TextKind::Notice;
        self.text_is_reply = false;
        // The usual fade starts FADE_DELAY after `standby_at`.
        self.standby_at = Some(now + NOTICE_FOR.saturating_sub(FADE_DELAY));
        vec![cmd]
    }

    /// Advance the lifecycle to `now`: start fading, take the window off screen, destroy it.
    pub fn tick(&mut self, now: Instant) -> Vec<Cmd> {
        let mut cmds = Vec::new();
        if let Some(at) = self.standby_at
            && now >= at + FADE_DELAY
        {
            self.standby_at = None;
            self.frame.visible = false;
            self.hide_at = Some(now + FADE_ANIMATION);
            cmds.push(Cmd::Push);
        }
        if let Some(at) = self.hide_at
            && now >= at
        {
            self.hide_at = None;
            self.on_screen = false;
            // The conversation is over: the next one starts without the old card.
            self.frame.card = None;
            self.hidden_since = Some(now);
            cmds.push(Cmd::Hide);
        }
        if let Some(since) = self.hidden_since
            && now >= since + DESTROY_AFTER
        {
            self.hidden_since = None;
            cmds.push(Cmd::Destroy);
        }
        cmds
    }

    /// When [`OverlayModel::tick`] next has something to do.
    pub fn next_deadline(&self) -> Option<Instant> {
        [
            self.standby_at.map(|t| t + FADE_DELAY),
            self.hide_at,
            self.hidden_since.map(|t| t + DESTROY_AFTER),
        ]
        .into_iter()
        .flatten()
        .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    fn state(s: AssistantState) -> UiEvent {
        UiEvent::State(s)
    }

    fn transcript(text: &str, confidence: f32) -> UiEvent {
        UiEvent::Transcript {
            text: text.into(),
            confidence,
            language: None,
        }
    }

    #[test]
    fn tool_progress_replaces_the_working_text_but_never_a_spoken_sentence() {
        let now = Instant::now();
        let mut m = OverlayModel::new();
        // No conversation: nothing to show.
        assert!(
            m.apply(&UiEvent::Progress("Wrote a.py".into()), now)
                .is_empty()
        );
        m.apply(
            &UiEvent::State(AssistantState::Thinking {
                tool: Some("deep_work".into()),
            }),
            now,
        );
        let cmds = m.apply(&UiEvent::Progress(" Wrote a.py ".into()), now);
        assert_eq!(cmds, vec![Cmd::Push]);
        assert_eq!(m.frame().text, "Wrote a.py");
        assert_eq!(m.frame().orb, Orb::Thinking);
        m.apply(&UiEvent::Reply("Done.".into()), now);
        assert!(
            m.apply(&UiEvent::Progress("Wrote b.py".into()), now)
                .is_empty()
        );
        assert_eq!(m.frame().text, "Done.");
    }

    #[test]
    fn the_sentence_being_spoken_follows_playback_with_the_last_one_above_it() {
        let now = Instant::now();
        let mut m = OverlayModel::new();
        m.apply(&state(AssistantState::Listening), now);
        m.apply(&state(AssistantState::Thinking { tool: None }), now);
        m.apply(&UiEvent::Reply("First sentence.".into()), now);
        // A status line is never shown as the "previous" sentence.
        assert_eq!(m.frame().previous, None);
        assert_eq!(m.frame().text, "First sentence.");
        m.apply(&UiEvent::Reply("  Second sentence, trimmed. ".into()), now);
        assert_eq!(m.frame().previous.as_deref(), Some("First sentence."));
        assert_eq!(m.frame().text, "Second sentence, trimmed.");
        // The same sentence again changes nothing.
        m.apply(&UiEvent::Reply("Second sentence, trimmed.".into()), now);
        assert_eq!(m.frame().previous.as_deref(), Some("First sentence."));
        m.apply(&UiEvent::Reply("Third.".into()), now);
        assert_eq!(
            m.frame().previous.as_deref(),
            Some("Second sentence, trimmed.")
        );
        // Speaking between sentences keeps what is on screen.
        m.apply(&state(AssistantState::Speaking), now);
        assert_eq!(m.frame().text, "Third.");
        assert_eq!(
            m.frame().previous.as_deref(),
            Some("Second sentence, trimmed.")
        );
    }

    #[test]
    fn a_long_sentence_is_kept_whole() {
        let now = Instant::now();
        let mut m = OverlayModel::new();
        m.apply(&state(AssistantState::Listening), now);
        let long = "word ".repeat(200).trim().to_owned();
        m.apply(&UiEvent::Reply(long.clone()), now);
        assert_eq!(m.frame().text, long);
    }

    #[test]
    fn status_and_notices_forget_the_previous_sentence() {
        let now = Instant::now();
        let mut m = OverlayModel::new();
        m.apply(&state(AssistantState::Listening), now);
        m.apply(&UiEvent::Reply("One.".into()), now);
        m.apply(&UiEvent::Reply("Two.".into()), now);
        assert!(m.frame().previous.is_some());
        m.apply(
            &state(AssistantState::Thinking {
                tool: Some("deep_work".into()),
            }),
            now,
        );
        assert_eq!(m.frame().previous, None);
        m.apply(&UiEvent::Reply("Three.".into()), now);
        assert_eq!(
            m.frame().previous,
            None,
            "the status line is not a sentence"
        );
        m.apply(&UiEvent::Reply("Four.".into()), now);
        m.apply(&state(AssistantState::Error("Oops".into())), now);
        assert_eq!(m.frame().previous, None);
        // A new turn starts clean.
        m.apply(&state(AssistantState::Listening), now);
        m.apply(&UiEvent::Reply("Five.".into()), now);
        assert_eq!(m.frame().previous, None);
    }

    #[test]
    fn starts_hidden_and_ignores_standby() {
        let mut m = OverlayModel::new();
        let now = Instant::now();
        assert!(!m.frame().visible);
        assert!(m.apply(&state(AssistantState::Idle), now).is_empty());
        assert_eq!(m.next_deadline(), None);
    }

    #[test]
    fn listening_shows_the_window_and_the_status() {
        let mut m = OverlayModel::new();
        let now = Instant::now();
        let cmds = m.apply(&state(AssistantState::Listening), now);
        assert_eq!(cmds, vec![Cmd::Show]);
        let f = m.frame();
        assert!(f.visible && f.active);
        assert_eq!(
            (f.orb, f.text.as_str()),
            (Orb::Listening, "Listening\u{2026}")
        );
        // A second state only redraws.
        assert_eq!(
            m.apply(&state(AssistantState::Transcribing), now),
            vec![Cmd::Push]
        );
    }

    #[test]
    fn what_was_heard_appears_in_quotes_with_a_badge_when_unsure() {
        let mut m = OverlayModel::new();
        let now = Instant::now();
        m.apply(&state(AssistantState::Listening), now);
        m.apply(&state(AssistantState::Transcribing), now);
        assert_eq!(
            m.apply(&transcript("  what time is it ", 0.9), now),
            vec![Cmd::Push]
        );
        assert_eq!(m.frame().heard.as_deref(), Some("what time is it"));
        assert!(!m.frame().low_confidence);
        m.apply(&transcript("what time is it", 0.4), now);
        assert!(m.frame().low_confidence);
        m.apply(&transcript("   ", 0.9), now);
        assert_eq!(m.frame().heard, None);
        // A new utterance forgets the old quote.
        m.apply(&transcript("hello", 0.9), now);
        m.apply(&state(AssistantState::Listening), now);
        assert_eq!(m.frame().heard, None);
        assert!(!m.frame().low_confidence);
    }

    #[test]
    fn a_transcript_without_a_conversation_is_ignored() {
        let mut m = OverlayModel::new();
        assert!(m.apply(&transcript("hi", 0.9), Instant::now()).is_empty());
    }

    #[test]
    fn thinking_names_the_tool() {
        let mut m = OverlayModel::new();
        let now = Instant::now();
        m.apply(&state(AssistantState::Listening), now);
        m.apply(&state(AssistantState::Thinking { tool: None }), now);
        assert_eq!(m.frame().text, "Thinking\u{2026}");
        assert_eq!(m.frame().orb, Orb::Thinking);
        m.apply(
            &state(AssistantState::Thinking {
                tool: Some("deep_work".into()),
            }),
            now,
        );
        assert_eq!(m.frame().text, "Working: deep work");
        assert_eq!(m.frame().kind, TextKind::Status);
    }

    #[test]
    fn the_reply_sentence_replaces_the_status_whatever_the_order() {
        let now = Instant::now();
        // Speaking first, then the sentence.
        let mut m = OverlayModel::new();
        m.apply(&state(AssistantState::Thinking { tool: None }), now);
        m.apply(&state(AssistantState::Speaking), now);
        assert_eq!(m.frame().text, "");
        m.apply(&UiEvent::Reply(" It is noon. ".into()), now);
        assert_eq!(m.frame().text, "It is noon.");
        assert_eq!(
            (m.frame().orb, m.frame().kind),
            (Orb::Speaking, TextKind::Reply)
        );
        // The sentence first, then Speaking: it must not be wiped.
        let mut m = OverlayModel::new();
        m.apply(&state(AssistantState::Thinking { tool: None }), now);
        m.apply(&UiEvent::Reply("It is noon.".into()), now);
        m.apply(&state(AssistantState::Speaking), now);
        assert_eq!(m.frame().text, "It is noon.");
        // A long tool after a spoken hint goes back to a status line.
        m.apply(
            &state(AssistantState::Thinking {
                tool: Some("weather".into()),
            }),
            now,
        );
        assert_eq!(m.frame().text, "Working: weather");
        m.apply(&state(AssistantState::Speaking), now);
        assert_eq!(m.frame().text, "");
    }

    #[test]
    fn follow_up_dims_the_orb_and_keeps_the_last_reply() {
        let mut m = OverlayModel::new();
        let now = Instant::now();
        m.apply(&state(AssistantState::Speaking), now);
        m.apply(&UiEvent::Reply("Anything else?".into()), now);
        assert_eq!(m.apply(&UiEvent::FollowUp, now), vec![Cmd::Push]);
        assert_eq!(m.frame().orb, Orb::FollowUp);
        assert_eq!(m.frame().text, "Anything else?");
        assert!(
            m.frame().active,
            "clicking the orb still stops the conversation"
        );
        // Speech starts: back to listening, quote and text cleared.
        m.apply(&state(AssistantState::Listening), now);
        assert_eq!(m.frame().orb, Orb::Listening);
        assert_eq!(m.frame().text, "Listening\u{2026}");
    }

    #[test]
    fn standby_fades_after_one_and_a_half_seconds_then_leaves_the_screen() {
        let t0 = Instant::now();
        let mut m = OverlayModel::new();
        m.apply(&state(AssistantState::Listening), t0);
        m.apply(&state(AssistantState::Idle), at(t0, 1000));
        assert!(!m.frame().active, "the orb now starts a conversation");
        assert_eq!(m.frame().orb, Orb::Idle);
        assert!(m.frame().visible);
        assert_eq!(m.next_deadline(), Some(at(t0, 2500)));

        assert!(m.tick(at(t0, 2499)).is_empty());
        assert_eq!(m.tick(at(t0, 2500)), vec![Cmd::Push]);
        assert!(!m.frame().visible);
        assert!(m.on_screen(), "the page is still fading");
        assert_eq!(m.next_deadline(), Some(at(t0, 2500) + FADE_ANIMATION));

        assert_eq!(m.tick(at(t0, 2500) + FADE_ANIMATION), vec![Cmd::Hide]);
        assert!(!m.on_screen());
    }

    #[test]
    fn the_web_view_is_destroyed_after_a_minute_hidden() {
        let t0 = Instant::now();
        let mut m = OverlayModel::new();
        m.apply(&state(AssistantState::Listening), t0);
        m.apply(&state(AssistantState::Idle), t0);
        m.tick(t0 + FADE_DELAY);
        let hidden = t0 + FADE_DELAY + FADE_ANIMATION;
        assert_eq!(m.tick(hidden), vec![Cmd::Hide]);
        assert!(m.tick(hidden + Duration::from_secs(59)).is_empty());
        assert_eq!(m.tick(hidden + DESTROY_AFTER), vec![Cmd::Destroy]);
        assert_eq!(m.next_deadline(), None);
        // A later conversation shows it again.
        assert_eq!(
            m.apply(
                &state(AssistantState::Listening),
                hidden + Duration::from_secs(120)
            ),
            vec![Cmd::Show]
        );
    }

    #[test]
    fn a_new_conversation_cancels_a_pending_fade_or_destroy() {
        let t0 = Instant::now();
        let mut m = OverlayModel::new();
        m.apply(&state(AssistantState::Listening), t0);
        m.apply(&state(AssistantState::Idle), t0);
        // Back before the fade: it just continues.
        assert_eq!(
            m.apply(&state(AssistantState::Listening), at(t0, 1000)),
            vec![Cmd::Push]
        );
        assert_eq!(m.next_deadline(), None);
        assert!(m.tick(at(t0, 5000)).is_empty());
        assert!(m.frame().visible);

        // Back while it fades out: shown again without recreating anything.
        m.apply(&state(AssistantState::Idle), at(t0, 6000));
        m.tick(at(t0, 7500));
        assert!(!m.frame().visible);
        assert_eq!(
            m.apply(&state(AssistantState::Listening), at(t0, 7600)),
            vec![Cmd::Push]
        );
        assert!(m.frame().visible);
        assert!(m.tick(at(t0, 9000)).is_empty());
    }

    #[test]
    fn levels_only_matter_while_the_microphone_is_open() {
        let mut m = OverlayModel::new();
        let now = Instant::now();
        assert!(m.apply(&UiEvent::Level(0.5), now).is_empty());
        m.apply(&state(AssistantState::Listening), now);
        assert_eq!(m.apply(&UiEvent::Level(0.5), now), vec![Cmd::Level(0.5)]);
        m.apply(&state(AssistantState::Speaking), now);
        assert!(m.apply(&UiEvent::Level(0.5), now).is_empty());
        m.apply(&UiEvent::FollowUp, now);
        assert_eq!(m.apply(&UiEvent::Level(0.1), now), vec![Cmd::Level(0.1)]);
    }

    #[test]
    fn setup_notices_show_and_clear_by_themselves() {
        let t0 = Instant::now();
        let mut m = OverlayModel::new();
        let cmds = m.apply(&UiEvent::Notice("Setup needed: speech model".into()), t0);
        assert_eq!(cmds, vec![Cmd::Show]);
        let f = m.frame();
        assert_eq!(
            (f.orb, f.kind, f.active),
            (Orb::Notice, TextKind::Notice, false)
        );
        assert_eq!(f.text, "Setup needed: speech model");
        assert_eq!(m.next_deadline(), Some(t0 + NOTICE_FOR));
        m.tick(t0 + NOTICE_FOR);
        assert!(!m.frame().visible);
    }

    #[test]
    fn ordinary_notices_are_left_to_the_tray() {
        let mut m = OverlayModel::new();
        let now = Instant::now();
        assert!(
            m.apply(&UiEvent::Notice("Config reloaded.".into()), now)
                .is_empty()
        );
        // And a setup notice never interrupts a conversation.
        m.apply(&state(AssistantState::Listening), now);
        assert!(
            m.apply(&UiEvent::Notice("Setup needed: x".into()), now)
                .is_empty()
        );
        assert_eq!(m.frame().orb, Orb::Listening);
    }

    #[test]
    fn unrelated_events_change_nothing() {
        let mut m = OverlayModel::new();
        let now = Instant::now();
        for e in [
            UiEvent::Ready,
            UiEvent::Mode(emily_core::config::AssistantMode::Wake),
            UiEvent::Wake(crate::ui::WakeStatus::Listening),
            UiEvent::AssistantDelta("hi".into()),
            UiEvent::Quit,
        ] {
            assert!(m.apply(&e, now).is_empty());
        }
    }

    #[test]
    fn a_reply_that_arrives_after_the_conversation_ended_does_not_bring_the_card_back() {
        let t0 = Instant::now();
        let mut m = OverlayModel::new();
        // Nothing at all running: ignored.
        assert!(m.apply(&UiEvent::Reply("Late.".into()), t0).is_empty());
        assert!(!m.frame().visible);

        // A conversation that ended and is fading out.
        m.apply(&state(AssistantState::Speaking), t0);
        m.apply(&UiEvent::Reply("It is noon.".into()), t0);
        m.apply(&state(AssistantState::Idle), at(t0, 100));
        assert!(!m.frame().active);
        let before = m.frame().clone();
        assert!(
            m.apply(&UiEvent::Reply("Stale sentence.".into()), at(t0, 200))
                .is_empty()
        );
        assert_eq!(*m.frame(), before, "nothing changed");
        // It still fades out on schedule, and a new conversation still works.
        assert_eq!(m.next_deadline(), Some(at(t0, 100) + FADE_DELAY));
        assert_eq!(
            m.apply(&state(AssistantState::Speaking), at(t0, 300)),
            vec![Cmd::Push]
        );
        assert_eq!(
            m.apply(&UiEvent::Reply("Fresh.".into()), at(t0, 310)),
            vec![Cmd::Push]
        );
        assert_eq!(m.frame().text, "Fresh.");

        // Nor does one revive a notice (setup needed) that is on its way out.
        let mut m = OverlayModel::new();
        m.apply(&UiEvent::Notice("Setup needed: speech model".into()), t0);
        assert!(
            m.apply(&UiEvent::Reply("Hello".into()), at(t0, 50))
                .is_empty()
        );
        assert_eq!(m.frame().text, "Setup needed: speech model");
    }

    #[test]
    fn the_wake_word_pulses_the_orb_without_a_sound() {
        let t0 = Instant::now();
        let mut m = OverlayModel::new();
        assert_eq!(m.apply(&UiEvent::WakeAck, t0), vec![Cmd::Show, Cmd::Pulse]);
        let f = m.frame();
        assert!(f.visible && f.active);
        assert_eq!(
            (f.orb, f.text.as_str()),
            (Orb::Listening, "Listening\u{2026}")
        );
        // Already on screen (a barge-in): just a redraw and the pulse.
        assert_eq!(m.apply(&UiEvent::WakeAck, t0), vec![Cmd::Push, Cmd::Pulse]);
    }

    #[test]
    fn prompts_for_training_are_shown_as_status_text() {
        let t0 = Instant::now();
        let mut m = OverlayModel::new();
        let text = "Say \u{201C}Hey Emily\u{201D} now\u{2026} (1/3)";
        assert_eq!(
            m.apply(&UiEvent::Prompt(format!(" {text} ")), t0),
            vec![Cmd::Show]
        );
        let f = m.frame();
        assert_eq!(
            (f.orb, f.text.as_str(), f.kind),
            (Orb::Listening, text, TextKind::Status)
        );
        assert!(f.active, "the orb stops the training when clicked");
        // The level follows the microphone while the prompt is up.
        assert_eq!(m.apply(&UiEvent::Level(0.4), t0), vec![Cmd::Level(0.4)]);
    }

    #[test]
    fn wake_word_trouble_never_pops_up_the_overlay() {
        let mut m = OverlayModel::new();
        let now = Instant::now();
        for text in [
            "Wake word unavailable: microphone access denied. Click to talk instead.",
            "Wake word stopped: the stream died. Click to talk instead.",
        ] {
            assert!(
                m.apply(&UiEvent::Notice(text.into()), now).is_empty(),
                "{text}"
            );
        }
        assert!(!m.frame().visible);
    }

    fn drill_card() -> emily_plugin::Card {
        emily_plugin::Card {
            title: "Drill".into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_plugin_card_belongs_to_the_conversation_and_goes_with_it() {
        let t0 = Instant::now();
        let mut m = OverlayModel::new();
        // A card with no conversation does not bring the window up.
        assert!(m.apply(&UiEvent::Card(Some(drill_card())), t0).is_empty());
        assert!(m.frame().card.is_none());

        m.apply(&state(AssistantState::Speaking), t0);
        let cmds = m.apply(&UiEvent::Card(Some(drill_card())), t0);
        assert_eq!(cmds, vec![Cmd::Push]);
        assert_eq!(m.frame().card, Some(drill_card()));
        assert_eq!(m.apply(&UiEvent::Card(None), t0), vec![Cmd::Push]);
        assert!(m.frame().card.is_none());

        // Left up at the end of the conversation, it is gone once the window is taken away.
        m.apply(&UiEvent::Card(Some(drill_card())), t0);
        m.apply(&state(AssistantState::Idle), t0);
        assert!(m.frame().card.is_some(), "it fades out with the rest");
        m.tick(at(t0, 1500));
        m.tick(at(t0, 1500 + 450));
        assert!(m.frame().card.is_none());
    }
}
