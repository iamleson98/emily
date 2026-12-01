//! Echo cancellation and barge-in for a conversation: switching the microphone hub to the
//! echo-cancelling unit, listening for the user talking over Emily, and switching back.

use std::time::Instant;

use emily_audio::{BargeInWatcher, MicHub};
use tokio::task::JoinHandle;

use super::machine::{Event, Phase};
use super::{Orchestrator, TaskMsg};
use crate::util::drop_off_loop;

/// Echo cancellation for the length of one conversation: the microphone hub is switched to the
/// echo-cancelling stream (which also plays Emily's voice) when the first turn starts and back
/// when the machine goes idle, and while it is on a watcher listens for the user talking over
/// her.
pub(super) struct EchoSession {
    /// The hub (the one that was switched, whatever a reload does to the runtime).
    pub(super) hub: Option<MicHub>,
    /// Switched on and not yet released.
    pub(super) engaged: bool,
    pub(super) watcher: Option<BargeInWatcher>,
    /// Switching back, in the background; the next conversation waits for it.
    pub(super) releasing: Option<JoinHandle<()>>,
    /// The "a device is named in the config" rule has been logged.
    pub(super) rule_logged: bool,
    /// Counts the engagements, so the result of one that is over is recognised.
    pub(super) generation: u64,
    /// The switch is being made in the background (see [`Orchestrator::engage_echo`]).
    pub(super) engaging: Option<JoinHandle<()>>,
    /// `false` while the switch is being made: replies wait for it before they play, because
    /// audio queued earlier would go to the normal output and the rest through the unit.
    pub(super) ready: tokio::sync::watch::Sender<bool>,
}

impl Default for EchoSession {
    fn default() -> Self {
        Self {
            hub: None,
            engaged: false,
            watcher: None,
            releasing: None,
            rule_logged: false,
            generation: 0,
            engaging: None,
            ready: tokio::sync::watch::channel(true).0,
        }
    }
}

impl Orchestrator {
    /// The user talked over Emily's reply. Only counts while a conversation is on the echo
    /// canceller and a reply is under way; anything else is a late or stray detection.
    pub(super) async fn on_barge_in(&mut self, at: Instant, speech_ms: u32, now: Instant) {
        if !self.echo.engaged || !self.machine.barge_in_allowed() {
            tracing::debug!(speech_ms, "ignoring a barge-in outside a reply");
            return;
        }
        tracing::info!(speech_ms, "barge-in");
        self.step(Event::BargeIn { at }, now).await;
    }

    /// Start of a turn: switch the microphone to the echo canceller (it also plays the reply),
    /// and listen for the user talking over it. Never fails: without the echo canceller
    /// everything works as before, minus talking over Emily.
    ///
    /// Opening the unit takes ~0.7 s, so it is done in the background while the model is asked
    /// for the reply. It is not done earlier, during the recording, because switching streams
    /// leaves a gap in the audio being recorded. What has to wait is playback: the reply's
    /// gate holds its first sentence until the unit is on (`EchoSession::ready`), so the whole
    /// reply goes through it, as before.
    pub(super) fn engage_echo(&mut self) {
        if self.echo.engaged {
            return;
        }
        let audio = &self.rt.cfg.audio;
        if !audio.echo_cancel {
            return;
        }
        if !audio.use_echo_cancel() {
            if !std::mem::replace(&mut self.echo.rule_logged, true) {
                tracing::info!(
                    "echo cancellation is off because an input or output device is set in the \
                     config (it needs the default devices); say \"stop\" or \"Hey Emily\" to \
                     interrupt"
                );
            }
            return;
        }
        let Some(hub) = self.hub() else { return };
        if self.rt.player.is_none() {
            return;
        }
        let watch = audio.use_barge_in();
        let voice = self.voice.clone();
        let tx = self.msgs_tx.clone();
        let done = self.msgs_tx.clone();
        let previous = self.echo.releasing.take();
        self.echo.generation += 1;
        let generation = self.echo.generation;
        self.echo.engaged = true;
        self.echo.hub = Some(hub.clone());
        self.echo.ready.send_replace(false);
        self.echo.engaging = Some(tokio::spawn(async move {
            // The last conversation's switch back must be over first.
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            // Opening the unit blocks: off the async threads. Its cost is logged
            // (`engage_ms`) to check it stays hidden behind the model's.
            let began = Instant::now();
            let link = hub.echo_link();
            let started = tokio::task::spawn_blocking(move || {
                hub.set_echo_cancel(true);
                if !watch {
                    return Ok(None);
                }
                BargeInWatcher::start(&hub, hub.echo_link(), voice, move |found| {
                    let _ = tx.send(TaskMsg::BargeIn {
                        at: found.at,
                        speech_ms: found.speech_ms,
                    });
                })
                .map(Some)
            })
            .await;
            tracing::info!(
                engage_ms = began.elapsed().as_millis() as u64,
                active = link.is_active(),
                "echo cancellation engaged for this conversation"
            );
            let watcher = match started {
                Ok(Ok(watcher)) => watcher,
                Ok(Err(e)) => {
                    tracing::warn!("could not listen for talking over Emily: {e}");
                    None
                }
                Err(e) => {
                    tracing::warn!("starting echo cancellation failed: {e}");
                    None
                }
            };
            let _ = done.send(TaskMsg::EchoEngaged {
                generation,
                watcher,
            });
        }));
    }

    /// The switch to the echo canceller is done: keep the watcher and let the reply play. A
    /// result from a conversation that is over already is dropped.
    pub(super) fn on_echo_engaged(&mut self, generation: u64, watcher: Option<BargeInWatcher>) {
        if !self.echo.engaged || generation != self.echo.generation {
            if let Some(watcher) = watcher {
                drop_off_loop(watcher);
            }
            return;
        }
        self.echo.engaging = None;
        self.echo.watcher = watcher;
        self.echo.ready.send_replace(true);
    }

    /// Stop listening for barge-in until the next conversation (the reducer
    /// decided it only hears things that are not the user). The unit and the playback go on.
    pub(super) fn stop_barge_in(&mut self) {
        if let Some(watcher) = self.echo.watcher.take() {
            drop_off_loop(watcher);
        }
    }

    /// Back to the plain microphone and speakers once the conversation is over.
    pub(super) fn sync_echo(&mut self) {
        if self.echo.engaged && self.machine.phase == Phase::Idle {
            self.release_echo();
        }
    }

    /// Stop listening for barge-in and switch the hub back (in the background; the audio of
    /// subscribers such as the wake word continues on the plain microphone).
    pub(super) fn release_echo(&mut self) {
        if !self.echo.engaged {
            return;
        }
        self.echo.engaged = false;
        // Nothing waits for a switch that is no longer wanted.
        self.echo.ready.send_replace(true);
        let engaging = self.echo.engaging.take();
        let watcher = self.echo.watcher.take();
        let Some(hub) = self.echo.hub.take() else {
            return;
        };
        // The previous release, if any, was awaited when this conversation engaged. A switch
        // still being made finishes first, so the two never overlap.
        self.echo.releasing = Some(tokio::spawn(async move {
            if let Some(engaging) = engaging {
                let _ = engaging.await;
            }
            let _ = tokio::task::spawn_blocking(move || {
                drop(watcher);
                hub.set_echo_cancel(false);
            })
            .await;
        }));
    }
}
