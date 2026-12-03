//! Fast end of turn: a hands-free recording ends as soon as its early transcript is in and
//! looks finished, instead of waiting out `audio.end_silence_ms`. A wrong guess is recoverable:
//! the user may carry on before Emily has said or done anything, and then the turn is taken back
//! and the rest of the request is added to the first part.
//!
//! Nothing plays between the end of the recording and Emily's first word, so barge-in (which
//! only listens while she speaks) cannot notice the user carrying on. A [`ResumeWatcher`] does,
//! from the moment the recording is told to end until she speaks or does something.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use emily_audio::{AudioError, MicHub, ResumeWatcher, SpeechStart, VoiceGate};
use tokio::sync::mpsc::UnboundedSender;

use super::machine::{
    Event, FAST_END_MIN_SILENCE, FAST_END_RESUME_WINDOW, FastEnd, JobId, fast_end_decision,
    merges_after_fast_end,
};
use super::{CaptureSlot, Heard, Orchestrator, TaskMsg, merge_heard};
use crate::util::drop_off_loop;

/// `decision` with the pause that must have passed raised to `wanted_ms` when a plugin asks for
/// more than [`FAST_END_MIN_SILENCE`] (the decision itself only knows that one).
fn with_min_silence(decision: FastEnd, wanted_ms: Option<u32>, silence: Duration) -> FastEnd {
    let min = Duration::from_millis(u64::from(wanted_ms.unwrap_or(0)));
    if decision == FastEnd::No || min <= FAST_END_MIN_SILENCE {
        return decision;
    }
    match min.checked_sub(silence) {
        Some(left) if !left.is_zero() => FastEnd::After(left),
        _ => FastEnd::Now,
    }
}

/// The shortest quiet a fast end of turn may wait for: the plugin's minimum, or, when a
/// one-word answer is expected, the short-answer pause (never less: the turn has just been
/// given that much time to start, and a reply that plays at once cannot be taken back if the
/// user was only slow).
fn fast_end_floor(plugin_min_ms: Option<u32>, short_answer: bool) -> Option<u32> {
    if short_answer {
        Some(super::SHORT_ANSWER_END_SILENCE_MS)
    } else {
        plugin_min_ms
    }
}

/// What the user can still undo about a reply: set by the turn task as it goes (see
/// [`merges_after_fast_end`]).
#[derive(Default)]
pub(super) struct TurnFlags {
    /// Some of the reply has started playing.
    pub(super) spoke: AtomicBool,
    /// A tool has started (it may have had an effect).
    pub(super) tool_started: AtomicBool,
    /// The user carried on talking: when the turn ends cancelled, take its exchange back out of
    /// the conversation.
    pub(super) take_back: AtomicBool,
}

impl TurnFlags {
    /// Nothing has been said or done yet.
    fn untouched(&self) -> bool {
        !self.spoke.load(Ordering::SeqCst) && !self.tool_started.load(Ordering::SeqCst)
    }
}

/// The turn that followed a fast end of turn, kept for a short while in case the user carries on.
pub(super) struct FastEndTurn {
    pub(super) job: JobId,
    /// What was understood (the first part of the request, if they do carry on).
    pub(super) heard: Heard,
    /// When the recording ended.
    pub(super) ended_at: Instant,
    pub(super) flags: Arc<TurnFlags>,
}

/// The ear that is open for the rest of the request, and the flags of the turn it belongs to
/// (shared with the watcher, which stops when the turn is no longer untouched).
struct Listening {
    flags: Arc<TurnFlags>,
    _watcher: ResumeWatcher,
}

/// Everything about ending recordings early, from the decision to the take-back.
#[derive(Default)]
pub(super) struct FastEndState {
    /// When to look again at ending the recording early (the voice has not been quiet long
    /// enough yet).
    pub(super) deadline: Option<tokio::time::Instant>,
    /// The capture (`Orchestrator::next_capture_generation`) and pause the recording was told
    /// to end for.
    ending: Option<(u64, u32)>,
    /// Listening for the user to carry on; made when the recording is told to end.
    listening: Option<Listening>,
    /// The latest turn that began with a fast end of turn.
    pub(super) turn: Option<FastEndTurn>,
}

impl FastEndState {
    /// Has the recording been told to end for this pause of this capture?
    fn is_ending_for(&self, serial: u64, pause_id: u32) -> bool {
        self.ending == Some((serial, pause_id))
    }

    /// Open the ear: `on_speech` is called when the user starts talking, if Emily has not
    /// said or done anything by then.
    pub(super) fn listen(
        &mut self,
        hub: &MicHub,
        voice: Option<VoiceGate>,
        tx: UnboundedSender<TaskMsg>,
    ) -> Result<(), AudioError> {
        let flags = Arc::new(TurnFlags::default());
        let watched = Arc::clone(&flags);
        // The watcher is told the time by the audio it hears, so it may be a little late to
        // see speech that began just inside the window; `Orchestrator::on_resume_speech`
        // decides by when the speech began.
        let watcher = ResumeWatcher::start(
            hub,
            voice,
            Instant::now() + FAST_END_RESUME_WINDOW,
            move || watched.untouched(),
            move |found| {
                let _ = tx.send(TaskMsg::ResumeSpeech(found));
            },
        )?;
        self.stop_listening();
        self.listening = Some(Listening {
            flags,
            _watcher: watcher,
        });
        Ok(())
    }

    fn stop_listening(&mut self) {
        if let Some(listening) = self.listening.take() {
            drop_off_loop(listening);
        }
    }

    /// The recording of capture `serial` (whose audio is exactly the snapshot of pause
    /// `pause_id`, if any) is over. Was it ended early?
    pub(super) fn recording_finished(&mut self, serial: u64, pause_id: Option<u32>) -> bool {
        self.deadline = None;
        let ended_early = self
            .ending
            .take()
            .is_some_and(|ending| pause_id.map(|p| (serial, p)) == Some(ending));
        if !ended_early {
            self.stop_listening();
        }
        ended_early
    }

    /// A turn starts for `job`. When its recording ended early, it is remembered a while (the
    /// user may carry on). Returns the flags the turn reports to.
    pub(super) fn begin_turn(
        &mut self,
        ended_early: bool,
        job: JobId,
        heard: &Heard,
        ended_at: Instant,
    ) -> Arc<TurnFlags> {
        self.turn = None;
        match &self.listening {
            Some(listening) if ended_early => {
                let flags = Arc::clone(&listening.flags);
                self.turn = Some(FastEndTurn {
                    job,
                    heard: heard.clone(),
                    ended_at,
                    flags: Arc::clone(&flags),
                });
                flags
            }
            _ => {
                self.stop_listening();
                Arc::default()
            }
        }
    }

    /// The remembered turn, if it is the one of `job`.
    pub(super) fn take_turn(&mut self, job: JobId) -> Option<FastEndTurn> {
        self.turn.take_if(|t| t.job == job)
    }
}

impl Orchestrator {
    /// The early transcript of the current pause is in (or the voice has been quiet a bit
    /// longer): if it is good and finished, end the recording now instead of waiting out
    /// `audio.end_silence_ms`. Only for a hands-free recording, and only when someone listens
    /// for the user carrying on, which is what makes a wrong guess recoverable.
    pub(super) fn consider_fast_end(&mut self) {
        self.fast_end.deadline = None;
        if !self.rt.cfg.audio.use_fast_end() || self.rt.player.is_none() {
            return;
        }
        let Some(min_confidence) = self.machine.fast_end_min_confidence() else {
            return;
        };
        let Some(hub) = self.hub() else { return };
        let CaptureSlot::Live(live) = &self.capture else {
            return;
        };
        let serial = self.next_capture_generation;
        let Some(early) = self.early.as_mut().filter(|e| {
            e.serial == serial
                && e.awaiting.is_none()
                && !e.extended
                && !self.fast_end.is_ending_for(serial, e.id)
        }) else {
            return;
        };
        let Some((Some(heard), _)) = &early.done else {
            return;
        };
        // A "yes" to a waiting question runs its action as soon as the turn starts: not
        // something to take back.
        let confirming = self.rt.agent.as_ref().is_none_or(|a| match a.try_lock() {
            Ok(agent) => agent.has_pending_confirmation(),
            Err(_) => true,
        });
        if confirming {
            return;
        }
        let silence = Instant::now().saturating_duration_since(early.voice_end);
        let decision = fast_end_decision(
            &heard.text,
            heard.confidence,
            min_confidence,
            &self.machine.policy.end_phrases,
            silence,
        );
        let wanted = fast_end_floor(
            self.rt.plugins.listen_policy().min_end_silence_ms,
            self.rt.plugins.expects_short_answer(),
        );
        match with_min_silence(decision, wanted, silence) {
            FastEnd::No => {}
            FastEnd::After(wait) => {
                self.fast_end.deadline = Some(tokio::time::Instant::now() + wait);
            }
            FastEnd::Now => {
                if let Err(e) = self
                    .fast_end
                    .listen(&hub, self.voice.clone(), self.msgs_tx.clone())
                {
                    // Without an ear for the rest of the request a wrong guess cannot be
                    // taken back, so the recording ends the ordinary way.
                    tracing::warn!(
                        "no fast end of turn: cannot listen for the user carrying on: {e}"
                    );
                    return;
                }
                live.capture.end_now(early.id);
                self.fast_end.ending = Some((serial, early.id));
                tracing::info!(
                    quiet_ms = silence.as_millis() as u64,
                    stt_ms = heard.stt_ms,
                    "fast end of turn: the transcript is in and looks finished"
                );
            }
        }
    }

    /// The user started talking after a fast end of turn. If Emily has not said or done
    /// anything yet and it is soon enough, it is the rest of the same request: the turn is taken
    /// back and the recording starts where the first word was. Anything else is left to
    /// barge-in.
    pub(super) async fn on_resume_speech(&mut self, found: SpeechStart, now: Instant) {
        let Some(turn) = self.fast_end.turn.take() else {
            tracing::debug!("speech after a fast end, but there is no turn to take back");
            return;
        };
        let spoke = turn.flags.spoke.load(Ordering::SeqCst);
        let tool_started = turn.flags.tool_started.load(Ordering::SeqCst);
        let resumed_after = found.at.saturating_duration_since(turn.ended_at);
        if !self.machine.can_resume_after_fast_end(turn.job)
            || !merges_after_fast_end(resumed_after, spoke, tool_started)
        {
            tracing::debug!(spoke, tool_started, "too late to take the turn back");
            return;
        }
        turn.flags.take_back.store(true, Ordering::SeqCst);
        self.thinking_at = None;
        self.earcon(emily_audio::Cue::StillListening);
        let job = turn.job;
        tracing::info!(
            speech_ms = found.speech_ms,
            resumed_after_ms = resumed_after.as_millis() as u64,
            "speech right after a fast end: the same request goes on"
        );
        // Kept for `Action::RestoreFastEnd`, which the machine answers this event with.
        self.fast_end.turn = Some(turn);
        self.step(Event::ResumeAfterFastEnd { job, at: found.at }, now)
            .await;
    }

    /// The turn of `job` was taken back: its first part waits to be joined with the rest.
    pub(super) fn restore_fast_end(&mut self, job: JobId) {
        if let Some(turn) = self.fast_end.take_turn(job) {
            self.held = merge_heard(self.held.take(), Some(turn.heard));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn a_fast_end_never_comes_before_the_short_answer_pause() {
        let floor = super::super::SHORT_ANSWER_END_SILENCE_MS;
        assert_eq!(fast_end_floor(Some(1200), true), Some(floor));
        assert_eq!(fast_end_floor(None, true), Some(floor));
        assert_eq!(fast_end_floor(Some(1200), false), Some(1200));
        assert_eq!(fast_end_floor(None, false), None);
        // The decision wanted to end at 500 ms of quiet; the floor holds it until 700 ms.
        assert_eq!(
            with_min_silence(FastEnd::After(ms(0)), Some(floor), ms(500)),
            FastEnd::After(ms(u64::from(floor) - 500))
        );
        assert_eq!(
            with_min_silence(FastEnd::Now, Some(floor), ms(500)),
            FastEnd::After(ms(u64::from(floor) - 500))
        );
        assert_eq!(
            with_min_silence(FastEnd::Now, Some(floor), ms(floor.into())),
            FastEnd::Now
        );
    }

    #[test]
    fn a_plugin_that_wants_a_longer_pause_raises_the_fast_end_minimum() {
        // No wish, or one the built-in minimum already covers: the decision stands.
        for wanted in [None, Some(0), Some(500)] {
            assert_eq!(
                with_min_silence(FastEnd::After(ms(100)), wanted, ms(400)),
                FastEnd::After(ms(100))
            );
            assert_eq!(
                with_min_silence(FastEnd::Now, wanted, ms(900)),
                FastEnd::Now
            );
        }
        // A longer wish: wait for what is left of it, or end at once when it has passed.
        assert_eq!(
            with_min_silence(FastEnd::Now, Some(1200), ms(600)),
            FastEnd::After(ms(600))
        );
        assert_eq!(
            with_min_silence(FastEnd::After(ms(100)), Some(1200), ms(400)),
            FastEnd::After(ms(800))
        );
        assert_eq!(
            with_min_silence(FastEnd::Now, Some(1200), ms(1300)),
            FastEnd::Now
        );
        // A transcript that is not fit for a fast end stays that way.
        assert_eq!(
            with_min_silence(FastEnd::No, Some(1200), ms(2000)),
            FastEnd::No
        );
    }
}
