//! One notification when the wake word stays down.
//!
//! The menu-bar status already says why the wake word is unavailable, but nobody watches the
//! menu. After [`DOWN_FOR`] of it being down, a single macOS notification says why and how to
//! fix it. It is not repeated until the wake word has worked again and then failed again.

use std::time::{Duration, Instant};

use super::Orchestrator;
use super::machine::Phase;
use crate::ui::WakeStatus;

/// How long the wake word must stay unavailable before the user is told.
pub(super) const DOWN_FOR: Duration = Duration::from_secs(120);

/// Tracks how long the wake word has been down. Pure, so it is tested without a clock.
#[derive(Debug, Default)]
pub(super) struct WakeDownWatch {
    /// When it went down, while it is down.
    since: Option<Instant>,
    /// The user has been told about this outage.
    told: bool,
}

impl WakeDownWatch {
    /// Look at the current status. Returns `true` once per outage, when it is time to tell the
    /// user. A status that is neither failing nor working (still setting up) changes nothing.
    /// `can_tell` is false while a conversation runs or the microphone is muted: the notice then
    /// waits (it is not lost) until it is true.
    pub(super) fn observe(&mut self, status: &WakeStatus, now: Instant, can_tell: bool) -> bool {
        match status {
            WakeStatus::Unavailable(_) => {
                let since = *self.since.get_or_insert(now);
                if can_tell && !self.told && now.duration_since(since) >= DOWN_FOR {
                    self.told = true;
                    return true;
                }
                false
            }
            WakeStatus::NotUsed => {
                self.recovered();
                false
            }
            WakeStatus::SettingUp | WakeStatus::Listening => false,
        }
    }

    /// The microphone delivered real audio again: the next outage is a new one.
    pub(super) fn recovered(&mut self) {
        self.since = None;
        self.told = false;
    }
}

/// What to do about `why` (the text of [`WakeStatus::Unavailable`]), in plain words.
pub fn advice(why: &str) -> &'static str {
    let why = why.to_lowercase();
    if why.contains("denied") || why.contains("permission") {
        "Allow Emily in System Settings > Privacy & Security > Microphone, then try again."
    } else if why.contains("no microphone") {
        "Plug in a microphone, or choose one in Settings > Voice."
    } else if why.contains("can't be recognised") {
        "Choose another wake phrase in the config file (Settings > This computer)."
    } else if why.contains("download") || why.contains("missing") {
        "Check your internet connection. Emily keeps trying. You can still click to talk."
    } else {
        "You can still click to talk. Click the menu-bar icon and choose \"Something wrong?\"."
    }
}

/// The notification text for an outage.
pub fn message(why: &str) -> String {
    format!("The wake word is off: {why}. {}", advice(why))
}

impl Orchestrator {
    /// Called on every idle tick: tell the user once if the wake word has been down too long.
    pub(super) fn check_wake_down(&mut self) {
        let status = self.wake_status();
        let idle = self.machine.phase == Phase::Idle && !self.machine.policy.muted;
        if self.wake_down.observe(&status, Instant::now(), idle)
            && let WakeStatus::Unavailable(why) = status
        {
            tracing::info!(%why, "telling the user the wake word is down");
            (self.notifier)(self.rt.cfg.agent.display_name(), &message(&why));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn down() -> WakeStatus {
        WakeStatus::Unavailable("microphone access denied".into())
    }

    #[test]
    fn it_speaks_once_after_two_minutes_and_again_only_after_a_recovery() {
        let t0 = Instant::now();
        let mut w = WakeDownWatch::default();
        assert!(!w.observe(&down(), t0, true));
        assert!(!w.observe(&down(), t0 + Duration::from_secs(119), true));
        assert!(w.observe(&down(), t0 + DOWN_FOR, true));
        assert!(!w.observe(&down(), t0 + DOWN_FOR * 3, true), "only once");
        // Setting up is not a recovery.
        assert!(!w.observe(&WakeStatus::SettingUp, t0 + DOWN_FOR * 4, true));
        assert!(!w.observe(&down(), t0 + DOWN_FOR * 5, true));
        w.recovered();
        let t1 = t0 + DOWN_FOR * 6;
        assert!(!w.observe(&down(), t1, true));
        assert!(w.observe(&down(), t1 + DOWN_FOR, true));
    }

    #[test]
    fn the_notice_waits_while_busy_or_muted_and_is_not_lost() {
        let t0 = Instant::now();
        let mut w = WakeDownWatch::default();
        assert!(!w.observe(&down(), t0, true));
        assert!(!w.observe(&down(), t0 + DOWN_FOR * 2, false), "busy");
        assert!(w.observe(&down(), t0 + DOWN_FOR * 3, true), "now idle");
        assert!(!w.observe(&down(), t0 + DOWN_FOR * 4, true));
    }

    #[test]
    fn leaving_wake_mode_forgets_the_outage() {
        let t0 = Instant::now();
        let mut w = WakeDownWatch::default();
        w.observe(&down(), t0, true);
        w.observe(&WakeStatus::NotUsed, t0 + Duration::from_secs(60), true);
        assert!(
            !w.observe(&down(), t0 + DOWN_FOR, true),
            "the clock restarted"
        );
    }

    #[test]
    fn the_message_says_why_and_how_to_fix_it() {
        let m = message("microphone access denied");
        assert!(m.contains("microphone access denied") && m.contains("Privacy & Security"));
        assert!(message("download failed, retrying").contains("internet"));
        assert!(message("no microphone found").contains("Plug in"));
        assert!(!message("no microphone found").contains("Privacy"));
        assert!(message("odd").contains("Something wrong?"));
    }
}
