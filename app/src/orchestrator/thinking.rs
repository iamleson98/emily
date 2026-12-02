//! The "thinking" tick: a very soft sound when the answer is slow.
//!
//! After the user stops talking, Emily's first word is usually a second or two away. When it is
//! more than [`TICK_AFTER`] away, one soft tick says "still working" so the silence does not
//! feel like a hang. It is skipped when audio starts first, or when the turn ended, was taken
//! back or was cancelled.

use std::time::Duration;

use emily_audio::Cue;

use super::Orchestrator;
use super::machine::Phase;

/// How long after the end of speech the tick plays, if nothing has been said yet.
pub(super) const TICK_AFTER: Duration = Duration::from_millis(2500);

/// Is the tick still wanted? Only while the turn is being understood or answered and nothing
/// plays yet.
pub(super) fn wanted(phase: &Phase, audio_playing: bool) -> bool {
    !audio_playing
        && matches!(
            phase,
            Phase::Transcribing { .. }
                | Phase::Responding {
                    speaking: false,
                    ..
                }
        )
}

impl Orchestrator {
    /// The end of the user's speech was just signalled: start the clock for the tick.
    pub(super) fn arm_thinking_tick(&mut self) {
        self.thinking_at = Some(tokio::time::Instant::now() + TICK_AFTER);
    }

    /// The clock ran out: tick if nothing has been said yet.
    pub(super) fn thinking_tick(&mut self) {
        self.thinking_at = None;
        let playing = self.rt.player.as_ref().is_some_and(|p| p.is_busy());
        if wanted(&self.machine.phase, playing) {
            self.earcon(Cue::Thinking);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_ticks_only_while_waiting_in_silence() {
        let job = 1;
        let responding = |speaking| Phase::Responding { job, speaking };
        assert!(wanted(&Phase::Transcribing { job }, false));
        assert!(wanted(&responding(false), false));
        // Audio started first.
        assert!(!wanted(&responding(true), false));
        assert!(!wanted(&responding(false), true));
        // The turn was taken back, cancelled or finished.
        assert!(!wanted(&Phase::Idle, false));
        assert!(!wanted(
            &Phase::Listening {
                hold: false,
                pressed_at: std::time::Instant::now(),
                speech_started: true
            },
            false
        ));
    }
}
