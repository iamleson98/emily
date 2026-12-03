//! The voice-session state machine as a pure reducer.
//!
//! [`next`] takes the current [`Machine`], one [`Event`] and the current time, and returns the
//! new machine plus the [`Action`]s the imperative shell must perform. It never touches audio,
//! the network or the clock, so every rule from the spec (tap versus hold, barge-in, "Sorry, I
//! didn't catch that", ...) is unit-tested below.
//!
//! The shell (see `orchestrator::Orchestrator`) executes actions in order and feeds the results
//! back as events. Long-running work (transcription, the agent turn) is identified by a
//! [`JobId`]; events carrying a stale id are ignored, which is what makes barge-in safe: a
//! cancelled turn may still be winding down while the next utterance is already being recorded.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use emily_agent::JobOutcome;
use emily_agent::tools::run_check::split_checks_line;
use emily_audio::Cue;
use emily_core::AssistantState;
use emily_core::config::{AssistantMode, Config, HotkeyMode};

use super::intent::{EndIntent, EndPhrases, looks_unfinished};
use crate::errors::{self, Msg};

/// A press shorter than this in hold mode is a tap and starts a hands-free recording.
pub const TAP_THRESHOLD: Duration = Duration::from_millis(250);
/// Transcripts below this confidence are treated as "not heard" and never reach the model.
pub const MIN_CONFIDENCE: f32 = 0.25;
/// A hands-free recording is abandoned if no speech starts within this long.
pub const NO_SPEECH_TIMEOUT: Duration = Duration::from_secs(10);

/// Non-speech after speech that starts a speculative transcription while the microphone is
/// still open (see `Orchestrator::on_pause`). The recorder counts the quiet after its own
/// hangover, so the voice has really been quiet for longer when this fires (the pause reports
/// how long). The recogniser needs about 350 ms, so every millisecond here is a millisecond
/// off the reply; a pause that turns out to be a breath costs only a discarded recognition,
/// which stops at once (the recogniser's abort flag) and is replaced by the next pause's.
/// At 32 ms nearly every tiny gap between words started a decode (830 discarded against 392
/// used in the logs). The pause fires on a whole 16 ms VAD frame at or past this value (96 ms is
/// exactly six frames) after the recorder's 150 ms hangover, so about 250 ms of real quiet;
/// with the ~350 ms decode the transcript is ready at about 600 ms, close to
/// [`FAST_END_MIN_SILENCE`] (500 ms), so fast end of turn is hardly delayed.
pub const PAUSE_AFTER: Duration = Duration::from_millis(96);
/// When the early transcript looks cut off, the pause may last this long in total before the
/// recording ends (instead of `audio.end_silence_ms`).
pub const UNFINISHED_PAUSE: Duration = Duration::from_secs(3);

/// Fast end of turn (hands-free only): once the early transcript of the current pause is ready
/// and looks finished, the recording ends as soon as the voice has been quiet this long (counted
/// from when it really stopped), instead of waiting for `audio.end_silence_ms`.
pub const FAST_END_MIN_SILENCE: Duration = Duration::from_millis(500);
/// After a fast end, speech that starts within this long is taken as the rest of the same
/// request, provided Emily has not yet said or done anything (see [`merges_after_fast_end`]).
pub const FAST_END_RESUME_WINDOW: Duration = Duration::from_millis(2500);

/// After a transcript that looks cut off, how long to wait for the user to start talking again.
pub const CONTINUE_WAIT: Duration = Duration::from_secs(4);
/// Most times one request may be extended by listening again after an unfinished transcript.
pub const MAX_CONTINUATIONS: u8 = 2;

/// Utterances spoken inside a follow-up window must be at least this well recognised: a
/// television in the next room should not be able to keep a conversation alive. Kept low
/// enough for accented speech; the speech must still start inside the follow-up window, and
/// that window is what really keeps a TV out.
pub const FOLLOW_UP_MIN_CONFIDENCE: f32 = 0.45;
/// Consecutive "nothing usable was heard" results after which a conversation gives up.
pub const MAX_MISSES: u8 = 3;
/// False barge-ins (a "barge-in" after which nothing usable was heard) after which barge-in is
/// turned off for the rest of the conversation: it keeps hearing something that is not the user.
pub const MAX_FALSE_BARGE_INS: u8 = 2;

/// Announcements waiting for the conversation to pause; the oldest are dropped beyond this.
pub const MAX_QUEUED_ANNOUNCEMENTS: usize = 4;
/// Longest spoken summary in an announcement, in characters: about two sentences. The whole
/// summary is in the notification.
const MAX_SPOKEN_SUMMARY_CHARS: usize = 220;
/// Room below which a summary's text is left out so that a line made by code stays whole.
const MIN_BODY_ROOM: usize = 40;
/// Said after a summary that was cut short.
const MORE_IN_NOTIFICATION: &str = "The rest is in the notification.";

/// Identifies one utterance from the end of recording through the end of the reply.
pub type JobId = u64;

/// What to do about ending a hands-free recording early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FastEnd {
    /// End the recording now.
    Now,
    /// The transcript is fine but the voice has not been quiet long enough: end it after this.
    After(Duration),
    /// Keep the normal end silence (or the longer one for an unfinished sentence).
    No,
}

/// Is the transcript just "thank you" or "thanks" (any case, any punctuation)?
fn is_plain_thanks(text: &str) -> bool {
    let words: Vec<String> = text
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect();
    matches!(
        words
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice(),
        ["thank", "you"] | ["thanks"]
    )
}

/// Decide whether the early transcript (`text`, recognised with `confidence`) of the current
/// pause allows ending the recording now. `silence` is how long the voice has really been quiet.
/// `min_confidence` is the threshold the final transcript will have to pass anyway, so a fast
/// end never ends a recording the normal path would have rejected or waited longer for.
pub fn fast_end_decision(
    text: &str,
    confidence: f32,
    min_confidence: f32,
    end_phrases: &EndPhrases,
    silence: Duration,
) -> FastEnd {
    if text.trim().is_empty() || confidence < min_confidence {
        return FastEnd::No;
    }
    if looks_unfinished(text) && end_phrases.classify(text).is_none() {
        return FastEnd::No;
    }
    match FAST_END_MIN_SILENCE.checked_sub(silence) {
        Some(left) if !left.is_zero() => FastEnd::After(left),
        _ => FastEnd::Now,
    }
}

/// After a fast end, is speech that starts `resumed_after` later the rest of the same request?
/// Only while the reply has not been heard at all (`spoke`) and no tool has started
/// (`tool_started`: it might have changed something that cannot be called back).
pub fn merges_after_fast_end(resumed_after: Duration, spoke: bool, tool_started: bool) -> bool {
    !spoke && !tool_started && resumed_after <= FAST_END_RESUME_WINDOW
}

/// Requests from outside the orchestrator (hotkey, menu, terminal, signals).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    /// The push-to-talk key went down.
    HotkeyDown,
    /// The push-to-talk key came up.
    HotkeyUp,
    /// A hands-free toggle press (terminal Enter, the "Talk" menu item).
    Toggle,
    /// Abort whatever is happening and go back to idle.
    Cancel,
    /// Re-read the configuration file.
    ReloadConfig,
    /// Switch between wake word, click-only and off (from the tray menu).
    SetMode(AssistantMode),
    /// Learn the user's own pronunciation of the wake word (from the tray menu).
    TrainWake,
    /// Mute (`true`) or unmute the microphone's automatic opening from the tray menu: no wake
    /// word, no follow-up window, no talking over a reply. A click or the hotkey still listens.
    /// Not saved.
    Mute(bool),
    /// Shut down gracefully.
    Shutdown,
}

/// Everything that can happen to the session.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// An external request.
    Input(Input),
    /// The wake word (or the stop phrase) was heard.
    Wake {
        /// Which keyword fired.
        kind: WakeKind,
        /// Emily itself was saying its name at the time (or just before), so the detection is
        /// probably its own voice.
        own_name: bool,
        /// When the detector made the detection; the recording starts from here so that the
        /// words right after "Hey Emily" are kept.
        at: Instant,
    },
    /// The user started talking over Emily's reply (heard on the echo-cancelled microphone).
    BargeIn {
        /// Where the recording should start: a little before their first word, so it is in it.
        at: Instant,
    },
    /// The user carried on talking after a fast end of turn, before anything was said or done
    /// (the shell checked [`merges_after_fast_end`]): drop that turn and listen for the rest of
    /// the request, which is joined to what was already understood.
    ResumeAfterFastEnd {
        /// The job that was cancelled.
        job: JobId,
        /// Where the recording should start: a little before their first word.
        at: Instant,
    },
    /// Learning the wake word finished (or could not start).
    TrainingFinished,
    /// Nobody spoke within the follow-up window. `nudge` is what a plugin asks to be said once
    /// before the window is given up on (a learner who is thinking), if anything.
    FollowUpTimeout {
        /// The spoken nudge, when a plugin asked for one.
        nudge: Option<String>,
    },
    /// The VAD heard the start of speech.
    SpeechStarted,
    /// The VAD heard trailing silence after speech.
    SpeechEnded,
    /// The recording hit its maximum length.
    MaxDuration,
    /// No speech began within [`NO_SPEECH_TIMEOUT`].
    NoSpeechTimeout,
    /// The microphone opened.
    CaptureStarted,
    /// The microphone could not be opened; `spoken` is the message to say aloud.
    CaptureFailed {
        /// Short, human message.
        spoken: String,
    },
    /// The recording was finalised.
    Captured {
        /// Utterance id (from [`Action::FinishCapture`]).
        job: JobId,
        /// Milliseconds of detected speech.
        speech_ms: u32,
        /// The microphone delivered digital silence: macOS does this when permission is denied.
        silent_input: bool,
    },
    /// Finalising the recording failed.
    CaptureLost {
        /// Utterance id (from [`Action::FinishCapture`]).
        job: JobId,
        /// Short, human message.
        spoken: String,
    },
    /// Speech recognition finished.
    Transcribed {
        /// Utterance id.
        job: JobId,
        /// The transcript was empty.
        empty: bool,
        /// Recogniser confidence, 0 to 1.
        confidence: f32,
        /// What was heard (checked against the end phrases).
        text: String,
        /// The user already got extra time to finish this sentence (the microphone stayed open
        /// longer because the early transcript looked unfinished), so it is not held to wait
        /// for more.
        patient: bool,
        /// A plugin grades this turn from the audio itself (a pronunciation drill): the
        /// transcript is only a hint, so its confidence is not held against it.
        graded: bool,
        /// A plugin wants doubtful (low confidence) transcripts of speech passed on, not
        /// rejected: a learner's short Japanese is often heard as doubtful English. An empty
        /// transcript is still a miss. A bare "thank you" does not end the conversation.
        keep_doubtful: bool,
    },
    /// Speech recognition failed.
    TranscribeFailed {
        /// Utterance id.
        job: JobId,
        /// Short, human message.
        spoken: String,
    },
    /// The running turn moved to a new visible state.
    JobProgress {
        /// Utterance id.
        job: JobId,
        /// The new state.
        state: AssistantState,
    },
    /// The turn task ended (always sent, even after errors or cancellation).
    JobFinished {
        /// Utterance id.
        job: JobId,
    },
    /// The background task (`deep_work`) ended. It is independent of the conversation: nothing
    /// here starts, stops or is stopped by it. The result is announced when that is polite.
    TaskFinished {
        /// Short name of the task ("chess program").
        title: String,
        /// How it ended.
        outcome: JobOutcome,
        /// The sub-agent's spoken summary (or an honest message).
        summary: String,
    },
    /// Something to say when the conversation allows (a timer or alarm rang): queued like a
    /// task result, never over the user or over Emily mid-sentence. `attention` plays a cue
    /// first.
    Announce {
        /// The sentence to say.
        text: String,
        /// Play an attention cue before speaking.
        attention: bool,
    },
    /// Periodic housekeeping.
    Tick,
}

/// Side effects requested by the reducer.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Show this state in the UI.
    Publish(AssistantState),
    /// Play an earcon.
    Cue(Cue),
    /// End the conversation if it has been idle too long (and consolidate its memories).
    ExpireSession,
    /// Open the microphone. With `preroll_from`, the recording starts with the audio heard
    /// since then (a wake word's trailing edge), so nothing right after it is lost.
    StartCapture {
        /// Include the audio since this moment.
        preroll_from: Option<Instant>,
    },
    /// Show, without a sound, that the wake word was heard (the orb pulses).
    WakeAck,
    /// Stop recording and collect the utterance.
    FinishCapture {
        /// Utterance id.
        job: JobId,
    },
    /// Stop recording and throw the audio away.
    CancelCapture,
    /// Show that the microphone is open for a follow-up.
    ShowFollowUp,
    /// Start the follow-up window (`Policy::follow_up`).
    ArmFollowUpTimeout,
    /// Stop the follow-up window.
    DisarmFollowUpTimeout,
    /// End the agent's conversation now (its memories are consolidated).
    EndSession,
    /// Apply and remember a new mode.
    SetMode(AssistantMode),
    /// Start the no-speech watchdog.
    ArmNoSpeechTimeout,
    /// Stop the no-speech watchdog.
    DisarmNoSpeechTimeout,
    /// Start the watchdog for the rest of an unfinished sentence ([`CONTINUE_WAIT`]); it ends
    /// with [`Event::NoSpeechTimeout`] like the other one.
    ArmContinueTimeout,
    /// Keep this job's transcript: the user has not finished, more will follow.
    HoldTranscript {
        /// Utterance id.
        job: JobId,
    },
    /// Forget any kept transcript (the request was cancelled).
    DropHeld,
    /// Put the transcript of this (just cancelled) job back as the kept first part of the
    /// request: the turn was dropped because the user carried on talking.
    RestoreFastEnd {
        /// Utterance id.
        job: JobId,
    },
    /// Run speech recognition on the captured utterance.
    Transcribe {
        /// Utterance id.
        job: JobId,
    },
    /// Run the agent on the transcript.
    StartTurn {
        /// Utterance id.
        job: JobId,
    },
    /// Speak a short fixed message.
    Speak {
        /// Utterance id.
        job: JobId,
        /// What to say.
        text: String,
    },
    /// Cancel the running transcription or turn and silence the speaker immediately.
    CancelJob,
    /// Stop listening for the user talking over Emily for the rest of this conversation (it
    /// kept hearing something that was not the user). The next conversation starts it again.
    StopBargeIn,
    /// Pre-open the model connection while the user is still talking.
    WarmProvider,
    /// Start loading the speech models (recogniser and voice) in the background: they are
    /// unloaded while idle, and a conversation has just begun or may carry on. Cheap when they
    /// are already loaded.
    PrewarmModels,
    /// Reload the configuration.
    Reload,
    /// Start learning the user's pronunciation of the wake word.
    StartTraining,
    /// Abandon the wake-word training.
    CancelTraining,
    /// Show a one-line message in the UI.
    Notify(String),
    /// Wind everything down and exit.
    Shutdown,
}

/// What decides how inputs are interpreted.
#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    /// Hold-to-talk or toggle.
    pub mode: HotkeyMode,
    /// Wake word, click-only or off.
    pub assistant: AssistantMode,
    /// How long the microphone stays open for a follow-up after a reply (zero: never).
    pub follow_up: Duration,
    /// Whole-utterance phrases that end the conversation.
    pub end_phrases: EndPhrases,
    /// Presses shorter than this are taps.
    pub tap_threshold: Duration,
    /// Recordings with less speech than this are discarded silently.
    pub min_speech_ms: u32,
    /// Transcripts below this confidence are not sent to the model.
    pub min_confidence: f32,
    /// The same, for what is said inside a follow-up window.
    pub follow_up_min_confidence: f32,
    /// Follow-up turns allowed in a row without a new wake word or click (0: no limit).
    pub max_follow_ups: u32,
    /// When set, a press speaks this hint instead of listening (a component is missing).
    pub setup_hint: Option<String>,
    /// The user muted the microphone: nothing opens it by itself (wake word, follow-up window,
    /// talking over a reply). Clicks and the hotkey still work.
    pub muted: bool,
}

impl Policy {
    /// Derive the policy from the configuration.
    pub fn from_config(cfg: &Config, setup_hint: Option<String>) -> Self {
        Self {
            mode: cfg.hotkey.mode,
            assistant: cfg.assistant.mode,
            follow_up: Duration::from_secs(u64::from(cfg.assistant.follow_up_secs)),
            end_phrases: EndPhrases::new(&cfg.assistant.end_phrases, &cfg.assistant.wake_phrase),
            tap_threshold: TAP_THRESHOLD,
            min_speech_ms: cfg.audio.min_speech_ms,
            min_confidence: MIN_CONFIDENCE,
            follow_up_min_confidence: FOLLOW_UP_MIN_CONFIDENCE,
            max_follow_ups: cfg.assistant.max_follow_ups,
            setup_hint,
            muted: false,
        }
    }
}

/// Where the session is in the listen, transcribe, think, speak cycle.
#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    /// Standing by: waiting for the wake word, a click or the hotkey.
    Idle,
    /// The reply is over and the microphone is open for a follow-up: speech starts a new
    /// utterance in the same conversation, silence ends it.
    FollowUp {
        /// The microphone has opened.
        opened: bool,
    },
    /// The microphone is open (or opening).
    Listening {
        /// The key is physically held: only releasing it ends the recording.
        hold: bool,
        /// When the key went down.
        pressed_at: Instant,
        /// The VAD has heard speech.
        speech_started: bool,
    },
    /// The recording is being finalised (a few milliseconds).
    Finishing {
        /// Utterance id.
        job: JobId,
    },
    /// Speech recognition is running.
    Transcribing {
        /// Utterance id.
        job: JobId,
    },
    /// The agent (or a fixed message) is being thought, generated and spoken.
    Responding {
        /// Utterance id.
        job: JobId,
        /// Audio is playing. A "thinking" update (a tool running after the spoken hint has
        /// finished) clears it again, and the next audio sets it once more.
        speaking: bool,
    },
    /// Learning the user's pronunciation of the wake word: the microphone and the overlay
    /// belong to the training until it finishes or is cancelled.
    Training,
    /// Shutting down; everything is ignored.
    ShuttingDown,
}

/// The reducer's state.
#[derive(Debug, Clone, PartialEq)]
pub struct Machine {
    /// Current phase.
    pub phase: Phase,
    /// Interpretation rules; replaced on config reload.
    pub policy: Policy,
    next_job: JobId,
    /// What happens when the running job finishes.
    after_reply: After,
    /// The utterance being recorded began as a follow-up (not a wake word or a click).
    from_follow_up: bool,
    /// Consecutive utterances that yielded nothing usable.
    misses: u8,
    /// Follow-up turns taken since the conversation was started by a wake word or a click.
    follow_ups: u32,
    /// A plugin's nudge was spoken since the user last said something.
    nudged: bool,
    /// The conversation was started by the wake word: the microphone opens without a beep
    /// (it would play over the first words).
    quiet_start: bool,
    /// The recording that was just finished was a held key (a deliberate release).
    last_hold: bool,
    /// The microphone is open again for the rest of an unfinished sentence, whose first part
    /// the shell keeps.
    continuing: bool,
    /// Times the current request was extended this way.
    continuations: u8,
    /// The recording being listened to (or transcribed) began with a barge-in: if it holds no
    /// usable speech, the barge-in was false.
    barge_listening: bool,
    /// False barge-ins in this conversation.
    false_barge_ins: u8,
    /// Barge-in is turned off for the rest of this conversation.
    barge_off: bool,
    /// The job that is a short spoken notice (not a real reply): nobody can talk over those.
    notice_job: Option<JobId>,
    /// Finished background tasks, as the sentences to say, waiting for the conversation to
    /// pause. They are spoken one at a time, right after the current reply.
    announcements: VecDeque<(String, Option<Cue>)>,
}

/// Where the conversation goes once a reply (or notice) has been spoken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum After {
    /// Back to standing by.
    Standby,
    /// Keep the microphone open for a follow-up.
    FollowUp,
}

/// The sentence that announces a finished task: "Your chess program is ready." and the
/// sub-agent's summary. A failure says so without reading out the error; a task the user
/// cancelled is not announced at all.
pub fn announcement(title: &str, outcome: JobOutcome, summary: &str) -> Option<String> {
    let (head, with_summary) = match outcome {
        JobOutcome::Done => (errors::say(Msg::TaskReady(title)), true),
        JobOutcome::Unfinished => (errors::say(Msg::TaskUnfinished(title)), true),
        JobOutcome::Failed => (errors::say(Msg::TaskFailed(title)), false),
        JobOutcome::Cancelled => return None,
    };
    // The "Checks:" line is made by code from what really ran: it is always spoken whole, and
    // the model's text is shortened around it.
    let (body, checks) = split_checks_line(summary);
    let room = MAX_SPOKEN_SUMMARY_CHARS.saturating_sub(checks.map_or(0, |c| c.chars().count() + 1));
    // Too little room left for a whole sentence: say only the line.
    let mut summary = if room < MIN_BODY_ROOM {
        String::new()
    } else {
        brief(body, room)
    };
    if let Some(checks) = checks {
        if !summary.is_empty() {
            summary.push(' ');
        }
        summary.push_str(checks);
    }
    Some(if with_summary && !summary.is_empty() {
        format!("{head} {summary}")
    } else {
        head
    })
}

/// `text` on one line, cut to whole sentences within `max` characters (or, when the first
/// sentence is longer, to whole words), with [`MORE_IN_NOTIFICATION`] after a cut.
pub(crate) fn brief(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let mut kept = String::new();
    for sentence in flat.split_inclusive(['.', '!', '?']) {
        if kept.chars().count() + sentence.chars().count() > max {
            break;
        }
        kept.push_str(sentence);
    }
    let mut kept = kept.trim().to_owned();
    if kept.is_empty() {
        for word in flat.split(' ') {
            if kept.chars().count() + word.chars().count() + 1 > max {
                break;
            }
            if !kept.is_empty() {
                kept.push(' ');
            }
            kept.push_str(word);
        }
        kept = format!("{}.", kept.trim_end_matches([',', ';', ':']));
    }
    format!("{kept} {MORE_IN_NOTIFICATION}")
}

/// What the wake-word detector should be doing right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeDesire {
    /// Not running (mode is not "wake", setup is incomplete, or shutting down).
    Off,
    /// Running but ignoring audio: the conversation capture owns the microphone.
    Paused,
    /// Running and listening.
    Active,
}

/// Should the wake-word detector run, and may it hear anything? It listens while standing by
/// and while Emily thinks or speaks (that is how "Hey Emily" or "Emily, stop" interrupts a
/// reply). It is paused while the user's own utterance is being recorded and transcribed, and
/// in the follow-up window, where any speech already continues the conversation.
pub fn wake_desire(machine: &Machine) -> WakeDesire {
    if machine.policy.assistant != AssistantMode::Wake
        || machine.policy.setup_hint.is_some()
        || machine.policy.muted
    {
        return WakeDesire::Off;
    }
    match machine.phase {
        Phase::Idle | Phase::Responding { .. } => WakeDesire::Active,
        // Detections are ignored in these phases, so the detector should not even decode: the
        // user is talking to Emily (or Emily is learning their voice).
        Phase::FollowUp { .. }
        | Phase::Listening { .. }
        | Phase::Finishing { .. }
        | Phase::Transcribing { .. }
        | Phase::Training => WakeDesire::Paused,
        Phase::ShuttingDown => WakeDesire::Off,
    }
}

/// Which keyword the detector heard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeKind {
    /// "Hey Emily".
    Wake,
    /// "Emily, stop".
    Stop,
}

/// Which kind of press started or ended something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Hotkey,
    Toggle,
    Wake,
}

/// Tap or hold?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressKind {
    /// Released quickly: start a hands-free recording.
    Tap,
    /// Held long enough to be the whole utterance.
    Hold,
}

/// Classify a key press by how long it was held.
pub fn classify_press(held: Duration, threshold: Duration) -> PressKind {
    if held < threshold {
        PressKind::Tap
    } else {
        PressKind::Hold
    }
}

/// Did the recogniser produce something worth sending to the model?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Heard {
    /// Usable text.
    Understood,
    /// Empty or too uncertain.
    NotCaught,
}

/// Decide whether a transcript is usable.
pub fn classify_transcript(empty: bool, confidence: f32, min_confidence: f32) -> Heard {
    if empty || !confidence.is_finite() || confidence < min_confidence {
        Heard::NotCaught
    } else {
        Heard::Understood
    }
}

impl Machine {
    /// A machine in the idle phase.
    pub fn new(policy: Policy) -> Self {
        Self {
            phase: Phase::Idle,
            policy,
            next_job: 1,
            after_reply: After::Standby,
            from_follow_up: false,
            misses: 0,
            follow_ups: 0,
            nudged: false,
            quiet_start: false,
            last_hold: false,
            continuing: false,
            continuations: 0,
            barge_listening: false,
            false_barge_ins: 0,
            barge_off: false,
            notice_job: None,
            announcements: VecDeque::new(),
        }
    }

    /// Number of finished-task announcements waiting to be spoken.
    #[cfg(test)]
    pub fn queued_announcements(&self) -> usize {
        self.announcements.len()
    }

    fn alloc_job(&mut self) -> JobId {
        let id = self.next_job;
        self.next_job += 1;
        id
    }

    /// Speak `text` as a job of its own (after an optional cue) and show Speaking. The
    /// conversation ends afterwards unless the caller says otherwise.
    fn notice(&mut self, text: String, cue: Option<Cue>, out: &mut Vec<Action>) {
        let job = self.alloc_job();
        self.phase = Phase::Responding {
            job,
            speaking: true,
        };
        self.notice_job = Some(job);
        self.barge_listening = false;
        self.after_reply = After::Standby;
        out.extend(cue.map(Action::Cue));
        out.push(Action::Publish(AssistantState::Speaking));
        out.push(Action::Speak { job, text });
    }

    /// Nobody spoke in the follow-up window, but a plugin asked for a nudge: say it, once, and
    /// open the window again. The next silence ends the conversation as usual.
    fn nudge(&mut self, text: String, out: &mut Vec<Action>) {
        tracing::info!("nobody spoke in the follow-up window; nudging once");
        self.nudged = true;
        out.push(Action::DisarmFollowUpTimeout);
        out.push(Action::CancelCapture);
        self.notice(text, None, out);
        self.after_reply = After::FollowUp;
    }

    /// Stand by. Forgets everything about the conversation that just ended.
    fn go_idle(&mut self, out: &mut Vec<Action>) {
        self.phase = Phase::Idle;
        self.after_reply = After::Standby;
        self.from_follow_up = false;
        self.misses = 0;
        self.follow_ups = 0;
        self.nudged = false;
        self.quiet_start = false;
        self.continuing = false;
        self.continuations = 0;
        self.barge_listening = false;
        self.false_barge_ins = 0;
        self.barge_off = false;
        self.notice_job = None;
        out.push(Action::Publish(AssistantState::Idle));
    }

    /// A finished background task: say so now when standing by, otherwise wait for the
    /// conversation to pause (never over the user or over Emily mid-sentence).
    fn task_finished(
        &mut self,
        title: &str,
        outcome: JobOutcome,
        summary: &str,
        out: &mut Vec<Action>,
    ) {
        let Some(text) = announcement(title, outcome, summary) else {
            return;
        };
        self.announce(text, None, out);
    }

    /// Queue a sentence to say (with an optional cue before it) and speak it at once when
    /// standing by.
    fn announce(&mut self, text: String, cue: Option<Cue>, out: &mut Vec<Action>) {
        if self.policy.assistant == AssistantMode::Off {
            // Emily is switched off: stay quiet (the notification and the menu still tell).
            return;
        }
        if self.announcements.len() >= MAX_QUEUED_ANNOUNCEMENTS {
            self.announcements.pop_front();
        }
        self.announcements.push_back((text, cue));
        if self.phase == Phase::Idle {
            self.speak_next_announcement(out);
        }
    }

    /// Standing by with nothing waiting to be said: the only moment Emily may start talking on
    /// her own about something that is not urgent (a schedule, a check-in).
    pub fn is_idle(&self) -> bool {
        self.phase == Phase::Idle && self.announcements.is_empty()
    }

    /// Whether Emily is switched off (she then says nothing unprompted).
    pub fn is_off(&self) -> bool {
        self.policy.assistant == AssistantMode::Off
    }

    /// May an announcement be spoken now (Emily is on, so the user has not switched it off)?
    fn can_announce(&self) -> bool {
        self.policy.assistant != AssistantMode::Off
    }

    /// If standing by (or a reply has just ended) and something waits, speak it and keep the
    /// microphone open for the user's answer afterwards. It is not called when the user cancels
    /// ("Emily, stop" must be followed by quiet); the next idle tick picks the queue up.
    fn speak_next_announcement(&mut self, out: &mut Vec<Action>) {
        if !self.can_announce() || !matches!(self.phase, Phase::Idle | Phase::Responding { .. }) {
            return;
        }
        let Some((text, cue)) = self.announcements.pop_front() else {
            return;
        };
        self.notice(text, cue, out);
        self.after_reply = After::FollowUp;
    }

    /// May the microphone be reopened after a reply? Not when follow-ups are off, Emily is off
    /// or incomplete, or the user has already followed up as often as allowed in a row.
    fn wants_follow_up(&self) -> bool {
        !self.policy.follow_up.is_zero()
            && !self.policy.muted
            && self.policy.assistant != AssistantMode::Off
            && self.policy.setup_hint.is_none()
            && (self.policy.max_follow_ups == 0 || self.follow_ups < self.policy.max_follow_ups)
    }

    /// Open the microphone and wait for the user to carry on.
    fn enter_follow_up(&mut self, out: &mut Vec<Action>) {
        self.phase = Phase::FollowUp { opened: false };
        self.after_reply = After::Standby;
        out.push(Action::PrewarmModels);
        out.push(Action::StartCapture { preroll_from: None });
        out.push(Action::ArmFollowUpTimeout);
        out.push(Action::ShowFollowUp);
    }

    /// Nothing usable was heard. The first such miss of a follow-up is ignored silently (a
    /// cough, a chair); after that Emily asks again, and after [`MAX_MISSES`] in a row it
    /// gives up.
    fn missed(&mut self, speak: bool, out: &mut Vec<Action>) {
        if self.barge_listening {
            self.false_barge_in(out);
            return;
        }
        let first_false_start = self.from_follow_up && self.misses == 0;
        self.misses += 1;
        let keep_going = self.misses < MAX_MISSES && self.wants_follow_up();
        if !keep_going {
            tracing::info!(
                misses = self.misses,
                "conversation ended: gave up after too many misses"
            );
        }
        self.from_follow_up = false;
        if first_false_start && keep_going {
            self.enter_follow_up(out);
        } else if speak {
            let text = errors::say(Msg::DidntCatch);
            self.notice(text, None, out);
            if keep_going {
                self.after_reply = After::FollowUp;
            }
        } else {
            out.push(Action::Cue(Cue::Cancelled));
            self.go_idle(out);
        }
    }

    /// The recording that followed a barge-in held nothing usable: what interrupted Emily was
    /// not the user (her own voice leaking back, a noise). Say nothing (an apology would be
    /// spoken over by the next false barge-in), count it as a miss so that the conversation
    /// always ends, and after [`MAX_FALSE_BARGE_INS`] of them stop listening for barge-in.
    fn false_barge_in(&mut self, out: &mut Vec<Action>) {
        self.barge_listening = false;
        self.false_barge_ins += 1;
        self.misses += 1;
        tracing::info!(
            false_barge_ins = self.false_barge_ins,
            misses = self.misses,
            "false barge-in: nothing usable was heard after it"
        );
        if self.false_barge_ins >= MAX_FALSE_BARGE_INS && !self.barge_off {
            self.barge_off = true;
            tracing::info!(
                "barge-in turned off for this conversation: it kept hearing something that was \
                 not you"
            );
            out.push(Action::StopBargeIn);
        }
        let keep_going = self.misses < MAX_MISSES && self.wants_follow_up();
        if !keep_going {
            tracing::info!(
                misses = self.misses,
                "conversation ended: gave up after too many misses"
            );
        }
        self.from_follow_up = false;
        if keep_going {
            self.enter_follow_up(out);
        } else {
            out.push(Action::Cue(Cue::Cancelled));
            self.go_idle(out);
        }
    }

    /// Start a session: listen, or explain what is missing. `preroll_from` is when the wake
    /// word was detected, so that the words spoken right after it are part of the recording.
    fn start_session(
        &mut self,
        source: Source,
        from_idle: bool,
        now: Instant,
        preroll_from: Option<Instant>,
        out: &mut Vec<Action>,
    ) {
        self.start_listening(source, from_idle, now, preroll_from, false, out);
    }

    /// `barge_in`: the user talked over the reply, so this goes on with the same conversation
    /// (its misses, follow-ups and false barge-ins carry on) instead of starting a new one.
    fn start_listening(
        &mut self,
        source: Source,
        from_idle: bool,
        now: Instant,
        preroll_from: Option<Instant>,
        barge_in: bool,
        out: &mut Vec<Action>,
    ) {
        if let Some(hint) = self.policy.setup_hint.clone() {
            self.notice(hint, Some(Cue::Error), out);
            return;
        }
        let hold = self.policy.mode == HotkeyMode::Hold && source == Source::Hotkey;
        self.phase = Phase::Listening {
            hold,
            pressed_at: now,
            speech_started: false,
        };
        self.after_reply = After::Standby;
        self.from_follow_up = false;
        if !barge_in {
            self.misses = 0;
            self.follow_ups = 0;
            self.false_barge_ins = 0;
            self.barge_off = false;
        }
        self.barge_listening = barge_in;
        self.notice_job = None;
        self.quiet_start = source == Source::Wake;
        self.continuing = false;
        self.continuations = 0;
        if from_idle {
            out.push(Action::ExpireSession);
        }
        // Whisper has to be ready when the user stops talking (a second or more from now) and
        // the voice when the first sentence of the reply is: load both now, in parallel.
        out.push(Action::PrewarmModels);
        if self.quiet_start {
            // No earcon over the first words: the orb pulses instead.
            out.push(Action::WakeAck);
        }
        out.push(Action::StartCapture { preroll_from });
        if !hold {
            out.push(Action::ArmNoSpeechTimeout);
        }
    }

    /// The user pressed, clicked or spoke during a follow-up window: the microphone is
    /// already open, so recording simply continues as an utterance of its own.
    fn follow_up_press(
        &mut self,
        source: Source,
        opened: bool,
        now: Instant,
        out: &mut Vec<Action>,
    ) {
        let hold = self.policy.mode == HotkeyMode::Hold && source == Source::Hotkey;
        self.phase = Phase::Listening {
            hold,
            pressed_at: now,
            speech_started: false,
        };
        // An explicit press is a new request, not a chain of follow-ups.
        self.from_follow_up = false;
        self.barge_listening = false;
        self.follow_ups = 0;
        self.quiet_start = false;
        self.continuing = false;
        self.continuations = 0;
        out.push(Action::DisarmFollowUpTimeout);
        if opened {
            out.push(Action::Cue(Cue::ListenStart));
            out.push(Action::WarmProvider);
            out.push(Action::Publish(AssistantState::Listening));
        }
        if !hold {
            out.push(Action::ArmNoSpeechTimeout);
        }
    }

    fn finish_listening(&mut self, out: &mut Vec<Action>) {
        let job = self.alloc_job();
        self.last_hold = matches!(self.phase, Phase::Listening { hold: true, .. });
        self.phase = Phase::Finishing { job };
        out.push(Action::DisarmNoSpeechTimeout);
        out.push(Action::Cue(Cue::ListenStop));
        out.push(Action::FinishCapture { job });
    }

    fn press(&mut self, source: Source, now: Instant, out: &mut Vec<Action>) {
        if self.policy.assistant == AssistantMode::Off && self.phase == Phase::Idle {
            out.push(Action::Notify(
                "Emily is off. Choose a mode from the menu to turn it on.".into(),
            ));
            return;
        }
        match self.phase.clone() {
            Phase::Idle => self.start_session(source, true, now, None, out),
            Phase::FollowUp { opened } => self.follow_up_press(source, opened, now, out),
            Phase::Responding { .. } => {
                // Barge-in: silence everything at once, then listen. The old turn may still be
                // winding down; its events carry a stale job id and are ignored.
                out.push(Action::CancelJob);
                self.start_session(source, false, now, None, out);
            }
            Phase::Listening { hold, .. } => {
                if source == Source::Toggle || !hold {
                    self.finish_listening(out);
                }
                // else: a repeated key-down while the key is already held.
            }
            Phase::Finishing { .. }
            | Phase::Transcribing { .. }
            | Phase::Training
            | Phase::ShuttingDown => {
                tracing::debug!("press ignored while busy");
            }
        }
    }

    /// "Hey Emily": start a conversation, or interrupt the reply. "Emily, stop": silence it.
    fn wake(
        &mut self,
        kind: WakeKind,
        own_name: bool,
        detected_at: Instant,
        out: &mut Vec<Action>,
    ) {
        if self.policy.assistant != AssistantMode::Wake {
            return;
        }
        if own_name && matches!(self.phase, Phase::Idle | Phase::Responding { .. }) {
            // Emily was saying its name (or had just finished): this is its own voice.
            tracing::debug!("ignoring the wake word: Emily was saying its own name");
            return;
        }
        match (kind, self.phase.clone()) {
            (WakeKind::Wake, Phase::Idle) => {
                self.start_session(Source::Wake, true, detected_at, Some(detected_at), out);
            }
            (WakeKind::Wake, Phase::Responding { .. }) => {
                out.push(Action::CancelJob);
                self.start_session(Source::Wake, false, detected_at, Some(detected_at), out);
            }
            // "Emily, stop" while thinking or speaking: stop the audio and end the conversation.
            (WakeKind::Stop, Phase::Responding { .. }) => self.cancel(out),
            // Nothing to stop. Detections are ignored while the user is being heard: in the
            // follow-up window the microphone is already open for their words, and the
            // detector is paused while they are recorded, transcribed or being trained on.
            _ => {}
        }
    }

    /// The user talked over the reply: what "Hey Emily" does while she is answering (stop the
    /// audio, cancel the turn, listen from the first word), and nothing at any other time.
    fn barge_in(&mut self, at: Instant, now: Instant, out: &mut Vec<Action>) {
        if !self.barge_in_allowed() {
            return;
        }
        out.push(Action::CancelJob);
        self.start_listening(Source::Wake, false, now, Some(at), true, out);
    }

    /// The user carried on after a fast end of turn: cancel the turn that had started and listen
    /// for the rest, as for an unfinished sentence (the first part is kept and joined). Nothing
    /// is lost if the "speech" turns out to be noise: the kept part is then answered as it was.
    fn resume_after_fast_end(
        &mut self,
        job: JobId,
        at: Instant,
        now: Instant,
        out: &mut Vec<Action>,
    ) {
        if !self.can_resume_after_fast_end(job) {
            return;
        }
        tracing::info!("the user carried on after a fast end of turn; taking the turn back");
        let continuations = self.continuations.max(1);
        out.push(Action::CancelJob);
        out.push(Action::RestoreFastEnd { job });
        self.start_listening(Source::Wake, false, now, Some(at), true, out);
        self.barge_listening = false;
        self.continuing = true;
        self.continuations = continuations;
        out.push(Action::ArmContinueTimeout);
    }

    /// Is `job` a reply that has not started to be heard, so it can still be taken back?
    pub fn can_resume_after_fast_end(&self, job: JobId) -> bool {
        self.notice_job != Some(job)
            && self.policy.assistant != AssistantMode::Off
            && matches!(
                self.phase,
                Phase::Responding { job: current, speaking: false } if current == job
            )
    }

    /// The confidence the transcript of the recording being made must reach, for a fast end.
    /// `None`: this recording cannot end early (a held key, or nothing to answer).
    pub fn fast_end_min_confidence(&self) -> Option<f32> {
        if self.policy.assistant == AssistantMode::Off
            || self.policy.setup_hint.is_some()
            || !matches!(self.phase, Phase::Listening { hold: false, .. })
        {
            return None;
        }
        Some(if self.from_follow_up && !self.continuing {
            self.policy
                .min_confidence
                .max(self.policy.follow_up_min_confidence)
        } else {
            self.policy.min_confidence
        })
    }

    /// Can the user talk over what is playing now? Only over a real reply: a short notice ("Sorry,
    /// I didn't catch that") is not worth interrupting, and its own sound would only trigger
    /// another false barge-in. Not once barge-in was turned off for the conversation.
    pub fn barge_in_allowed(&self) -> bool {
        self.policy.assistant != AssistantMode::Off
            && !self.policy.muted
            && !self.barge_off
            && matches!(self.phase, Phase::Responding { job, .. } if self.notice_job != Some(job))
    }

    fn release(&mut self, now: Instant, out: &mut Vec<Action>) {
        if let Phase::Listening {
            hold: true,
            pressed_at,
            speech_started,
        } = self.phase
        {
            match classify_press(
                now.saturating_duration_since(pressed_at),
                self.policy.tap_threshold,
            ) {
                PressKind::Hold => self.finish_listening(out),
                PressKind::Tap => {
                    // A tap: keep recording hands-free until the VAD hears the end of speech.
                    self.phase = Phase::Listening {
                        hold: false,
                        pressed_at,
                        speech_started,
                    };
                    if !speech_started {
                        out.push(Action::ArmNoSpeechTimeout);
                    }
                }
            }
        }
    }

    /// Forget a kept half-sentence (the shell drops its copy).
    fn drop_held(&mut self, out: &mut Vec<Action>) {
        if self.continuing {
            self.continuing = false;
            out.push(Action::DropHeld);
        }
    }

    fn cancel(&mut self, out: &mut Vec<Action>) {
        self.drop_held(out);
        match self.phase {
            Phase::Listening { .. } => {
                out.push(Action::DisarmNoSpeechTimeout);
                out.push(Action::CancelCapture);
                out.push(Action::Cue(Cue::Cancelled));
                self.go_idle(out);
            }
            Phase::FollowUp { .. } => {
                out.push(Action::DisarmFollowUpTimeout);
                out.push(Action::CancelCapture);
                out.push(Action::Cue(Cue::Cancelled));
                self.go_idle(out);
            }
            Phase::Finishing { .. } => {
                // The recording is being finalised off the loop; its result is ignored when it
                // arrives (it carries a stale job id).
                out.push(Action::CancelCapture);
                out.push(Action::Cue(Cue::Cancelled));
                self.go_idle(out);
            }
            Phase::Transcribing { .. } | Phase::Responding { .. } => {
                out.push(Action::CancelJob);
                self.go_idle(out);
            }
            Phase::Training => {
                out.push(Action::CancelTraining);
                self.go_idle(out);
            }
            Phase::Idle | Phase::ShuttingDown => {}
        }
    }

    /// Start learning the user's voice, when nothing else is going on.
    fn train_wake(&mut self, out: &mut Vec<Action>) {
        if self.phase == Phase::Idle {
            self.phase = Phase::Training;
            out.push(Action::StartTraining);
        } else {
            out.push(Action::Notify(
                "Busy right now; train the wake word when Emily is idle.".into(),
            ));
        }
    }

    /// A new mode from the menu. Turning Emily off ends whatever is happening, silently.
    fn set_mode(&mut self, mode: AssistantMode, out: &mut Vec<Action>) {
        if self.policy.assistant == mode {
            return;
        }
        self.policy.assistant = mode;
        out.push(Action::SetMode(mode));
        if mode == AssistantMode::Off {
            let was_idle = self.phase == Phase::Idle;
            self.cancel(out);
            // `cancel` plays the "cancelled" blip; turning off should not beep.
            out.retain(|a| *a != Action::Cue(Cue::Cancelled));
            if was_idle {
                out.push(Action::Publish(AssistantState::Idle));
            }
        }
    }

    /// Mute or unmute. Muting while the follow-up window is open closes it (the microphone
    /// stops listening and Emily goes idle), silently.
    fn mute(&mut self, muted: bool, out: &mut Vec<Action>) {
        self.policy.muted = muted;
        if muted && matches!(self.phase, Phase::FollowUp { .. }) {
            out.push(Action::DisarmFollowUpTimeout);
            out.push(Action::CancelCapture);
            self.go_idle(out);
            out.push(Action::Publish(AssistantState::Idle));
        }
    }

    fn shutdown(&mut self, out: &mut Vec<Action>) {
        self.drop_held(out);
        match self.phase {
            Phase::Listening { .. } => {
                out.push(Action::DisarmNoSpeechTimeout);
                out.push(Action::CancelCapture);
            }
            Phase::FollowUp { .. } => {
                out.push(Action::DisarmFollowUpTimeout);
                out.push(Action::CancelCapture);
            }
            Phase::Finishing { .. } => out.push(Action::CancelCapture),
            Phase::Transcribing { .. } | Phase::Responding { .. } => out.push(Action::CancelJob),
            Phase::Training => out.push(Action::CancelTraining),
            Phase::Idle | Phase::ShuttingDown => {}
        }
        self.phase = Phase::ShuttingDown;
        out.push(Action::Shutdown);
    }

    /// A transcript the model should see, or a request to end the conversation.
    fn understood(
        &mut self,
        job: JobId,
        text: &str,
        patient: bool,
        plugin_listens: bool,
        now: Instant,
        out: &mut Vec<Action>,
    ) {
        match self.policy.end_phrases.classify(text) {
            // A graded turn is often a short kana the recogniser wrote as "Thank you.": the
            // plugin decides from the audio, so it is not a goodbye.
            Some(EndIntent::Thanks) if plugin_listens && is_plain_thanks(text) => {
                tracing::info!("\"thank you\" kept as a turn for the plugin, not a goodbye");
                self.begin_turn(job, out);
            }
            Some(EndIntent::Thanks) => {
                tracing::info!("conversation ended by the user");
                out.push(Action::EndSession);
                let text = errors::say(Msg::Welcome);
                self.notice(text, None, out);
            }
            Some(EndIntent::Quiet) => {
                tracing::info!("conversation ended by the user");
                // No words: the soft "done" cue is the whole answer.
                out.push(Action::EndSession);
                out.push(Action::Cue(Cue::ListenStop));
                self.go_idle(out);
            }
            None if !patient && self.should_continue(text) => {
                self.continuations += 1;
                self.continuing = true;
                // The microphone reopens quietly: the user is mid-sentence.
                self.quiet_start = true;
                self.phase = Phase::Listening {
                    hold: false,
                    pressed_at: now,
                    speech_started: false,
                };
                tracing::info!(
                    continuations = self.continuations,
                    "transcript looks unfinished; listening for the rest"
                );
                out.push(Action::HoldTranscript { job });
                out.push(Action::Publish(AssistantState::Listening));
                out.push(Action::StartCapture { preroll_from: None });
                out.push(Action::ArmContinueTimeout);
            }
            None => self.begin_turn(job, out),
        }
    }

    /// Should this transcript be held while the user finishes the sentence? Not after a key
    /// that was held down (released on purpose), not past the cap, not when Emily is off.
    fn should_continue(&self, text: &str) -> bool {
        !self.last_hold
            && self.continuations < MAX_CONTINUATIONS
            && self.policy.assistant != AssistantMode::Off
            && self.policy.setup_hint.is_none()
            && looks_unfinished(text)
    }

    /// The request is complete: run the agent on it.
    fn begin_turn(&mut self, job: JobId, out: &mut Vec<Action>) {
        self.phase = Phase::Responding {
            job,
            speaking: false,
        };
        self.after_reply = After::FollowUp;
        if self.from_follow_up {
            self.follow_ups += 1;
        }
        self.from_follow_up = false;
        self.misses = 0;
        self.nudged = false;
        self.continuing = false;
        self.continuations = 0;
        self.barge_listening = false;
        self.notice_job = None;
        out.push(Action::Publish(AssistantState::Thinking { tool: None }));
        out.push(Action::StartTurn { job });
    }

    /// Nothing more came after an unfinished sentence: answer what was kept (the shell has it
    /// under no particular job, so this one takes it).
    fn answer_held(&mut self, out: &mut Vec<Action>) {
        let job = self.alloc_job();
        self.begin_turn(job, out);
    }

    fn step(&mut self, event: Event, now: Instant, out: &mut Vec<Action>) {
        if self.phase == Phase::ShuttingDown {
            return;
        }
        match event {
            Event::Input(Input::Shutdown) => self.shutdown(out),
            Event::Input(Input::HotkeyDown) => self.press(Source::Hotkey, now, out),
            Event::Input(Input::Toggle) => self.press(Source::Toggle, now, out),
            Event::Input(Input::HotkeyUp) => self.release(now, out),
            Event::Input(Input::Cancel) => self.cancel(out),
            Event::Input(Input::SetMode(mode)) => self.set_mode(mode, out),
            Event::Input(Input::TrainWake) => self.train_wake(out),
            Event::Input(Input::Mute(muted)) => self.mute(muted, out),
            Event::TrainingFinished => {
                if self.phase == Phase::Training {
                    self.go_idle(out);
                    self.speak_next_announcement(out);
                }
            }
            // Always rebuild: a finished reload is parked until Emily is idle, so a save made
            // during a conversation still takes effect afterwards.
            Event::Input(Input::ReloadConfig) => out.push(Action::Reload),
            Event::Wake { kind, own_name, at } => self.wake(kind, own_name, at, out),
            Event::BargeIn { at } => self.barge_in(at, now, out),
            Event::ResumeAfterFastEnd { job, at } => self.resume_after_fast_end(job, at, now, out),
            Event::FollowUpTimeout { nudge } if matches!(self.phase, Phase::FollowUp { .. }) => {
                match nudge.filter(|_| !self.nudged) {
                    Some(text) => self.nudge(text, out),
                    None => {
                        // Nobody answered: say goodbye softly.
                        tracing::info!(
                            "conversation ended: no speech started in the follow-up window"
                        );
                        out.push(Action::DisarmFollowUpTimeout);
                        out.push(Action::CancelCapture);
                        out.push(Action::Cue(Cue::ListenStop));
                        self.go_idle(out);
                        self.speak_next_announcement(out);
                    }
                }
            }
            // A stray timeout outside a follow-up window changes nothing.
            Event::FollowUpTimeout { .. } => {}
            Event::TaskFinished {
                title,
                outcome,
                summary,
            } => self.task_finished(&title, outcome, &summary, out),
            Event::Announce { text, attention } => {
                self.announce(text, attention.then_some(Cue::ListenStart), out);
            }
            Event::CaptureStarted => match &mut self.phase {
                Phase::Listening { .. } => {
                    // After the wake word the orb has already pulsed; a beep would be heard
                    // over the first words.
                    if !self.quiet_start {
                        out.push(Action::Cue(Cue::ListenStart));
                    }
                    out.push(Action::WarmProvider);
                    out.push(Action::Publish(AssistantState::Listening));
                }
                // No cue: the conversation is still going, the dim orb says the mic is open.
                Phase::FollowUp { opened } => *opened = true,
                _ => out.push(Action::CancelCapture),
            },
            Event::CaptureFailed { spoken } => match self.phase {
                Phase::Listening { .. } if self.continuing => {
                    // Cannot listen for the rest: answer what was heard.
                    out.push(Action::DisarmNoSpeechTimeout);
                    self.answer_held(out);
                }
                Phase::Listening { .. } => {
                    out.push(Action::DisarmNoSpeechTimeout);
                    self.notice(spoken, Some(Cue::Error), out);
                }
                Phase::FollowUp { .. } => {
                    // Not worth a spoken apology: the conversation was over anyway.
                    out.push(Action::DisarmFollowUpTimeout);
                    out.push(Action::Notify(
                        "Couldn't reopen the microphone for a follow-up.".into(),
                    ));
                    self.go_idle(out);
                }
                _ => {}
            },
            Event::SpeechStarted => match &mut self.phase {
                Phase::Listening { speech_started, .. } => {
                    *speech_started = true;
                    out.push(Action::DisarmNoSpeechTimeout);
                }
                Phase::FollowUp { .. } => {
                    // The user carries on: the same recording becomes their next utterance.
                    self.phase = Phase::Listening {
                        hold: false,
                        pressed_at: now,
                        speech_started: true,
                    };
                    self.from_follow_up = true;
                    out.push(Action::DisarmFollowUpTimeout);
                    out.push(Action::WarmProvider);
                    out.push(Action::Publish(AssistantState::Listening));
                }
                _ => {}
            },
            Event::SpeechEnded => {
                if matches!(self.phase, Phase::Listening { hold: false, .. }) {
                    self.finish_listening(out);
                }
            }
            Event::MaxDuration => {
                if matches!(self.phase, Phase::Listening { .. }) {
                    self.finish_listening(out);
                }
            }
            Event::NoSpeechTimeout => {
                if matches!(
                    self.phase,
                    Phase::Listening {
                        hold: false,
                        speech_started: false,
                        ..
                    }
                ) {
                    if self.continuing {
                        tracing::info!("no more speech; answering what was heard");
                        out.push(Action::CancelCapture);
                        self.answer_held(out);
                    } else if self.barge_listening {
                        // Something cut Emily off but nobody went on talking: a false barge-in,
                        // not the end of the conversation. Keep listening for a follow-up.
                        tracing::info!("no speech after a barge-in; still listening");
                        out.push(Action::CancelCapture);
                        self.false_barge_in(out);
                    } else {
                        tracing::info!(
                            from_barge_in = self.barge_listening,
                            "stopped listening: no speech started within 10 s"
                        );
                        self.cancel(out);
                    }
                }
            }
            Event::Captured {
                job: captured,
                speech_ms,
                silent_input,
            } => {
                if let Phase::Finishing { job } = self.phase
                    && job == captured
                {
                    if self.continuing && (silent_input || speech_ms < self.policy.min_speech_ms) {
                        // Only a cough or a click after the pause: answer what was said.
                        tracing::info!("no more speech; answering what was heard");
                        self.answer_held(out);
                    } else if silent_input {
                        // A denied microphone permission looks like silence: say so, whatever
                        // `speech_ms` is, instead of treating it as an accidental tap.
                        out.push(Action::Notify(errors::MIC_PERMISSION_STATUS.to_owned()));
                        let text = errors::say(Msg::MicPermission);
                        self.notice(text, Some(Cue::Error), out);
                    } else if speech_ms < self.policy.min_speech_ms {
                        // An accidental tap or a cough: stay quiet apart from the soft cue.
                        self.missed(false, out);
                    } else {
                        self.phase = Phase::Transcribing { job };
                        out.push(Action::Publish(AssistantState::Transcribing));
                        out.push(Action::Transcribe { job });
                    }
                }
            }
            Event::CaptureLost { job, spoken } => {
                if self.phase == (Phase::Finishing { job }) {
                    if self.continuing {
                        self.answer_held(out);
                    } else {
                        self.notice(spoken, Some(Cue::Error), out);
                    }
                }
            }
            Event::Transcribed {
                job,
                empty,
                confidence,
                text,
                patient,
                graded,
                keep_doubtful,
            } => {
                if self.phase == (Phase::Transcribing { job }) {
                    // What is said in a follow-up window must be understood well: it did not
                    // start with the wake word, so background speech must not get through.
                    let min = if self.from_follow_up && !self.continuing {
                        self.policy
                            .min_confidence
                            .max(self.policy.follow_up_min_confidence)
                    } else {
                        self.policy.min_confidence
                    };
                    // A plugin may want doubtful transcripts kept. A graded turn is judged
                    // from the audio, so even an empty one is passed on, whatever it says. A
                    // turn the plugin only wants kept must have a word (an empty one is a normal
                    // miss); its end phrases still work, and a bare "thank you" is a turn
                    // ("Thank you." is a common misreading of a short sound).
                    let doubtful = empty || !confidence.is_finite() || confidence < min;
                    // At least one real word: punctuation alone is not speech.
                    let has_word = text.chars().any(char::is_alphanumeric);
                    if doubtful && graded {
                        tracing::info!(confidence, "graded turn kept despite low confidence");
                        self.begin_turn(job, out);
                    } else if doubtful && keep_doubtful && has_word {
                        tracing::info!(confidence, "doubtful turn kept for the plugin");
                        self.understood(job, &text, true, true, now, out);
                    } else {
                        match classify_transcript(empty, confidence, min) {
                            Heard::NotCaught if self.continuing => {
                                tracing::info!(
                                    "no usable speech after an unfinished sentence; answering what was heard"
                                );
                                self.answer_held(out);
                            }
                            Heard::NotCaught => {
                                tracing::info!(
                                    confidence,
                                    threshold = min,
                                    empty,
                                    follow_up = self.from_follow_up,
                                    misses = self.misses + 1,
                                    "transcript rejected as not caught"
                                );
                                self.missed(true, out);
                            }
                            Heard::Understood => self.understood(
                                job,
                                &text,
                                patient,
                                graded || keep_doubtful,
                                now,
                                out,
                            ),
                        }
                    }
                }
            }
            Event::TranscribeFailed { job, spoken } => {
                if self.phase == (Phase::Transcribing { job }) {
                    if self.continuing {
                        self.answer_held(out);
                    } else {
                        self.notice(spoken, Some(Cue::Error), out);
                    }
                }
            }
            Event::JobProgress { job, state } => {
                if let Phase::Responding {
                    job: current,
                    speaking,
                } = &mut self.phase
                    && *current == job
                {
                    match state {
                        AssistantState::Speaking if *speaking => {}
                        AssistantState::Speaking => {
                            *speaking = true;
                            out.push(Action::Publish(state));
                        }
                        // The shell only reports Thinking once the audio has run out (for
                        // example a long tool after its spoken hint), so show it, and expect
                        // Speaking again when the next sentence is queued.
                        AssistantState::Thinking { .. } => {
                            *speaking = false;
                            out.push(Action::Publish(state));
                        }
                        other => out.push(Action::Publish(other)),
                    }
                }
            }
            Event::JobFinished { job } => {
                if matches!(self.phase, Phase::Responding { job: current, .. } if current == job) {
                    if !self.announcements.is_empty() && self.can_announce() {
                        // A finished task waits: right after this reply, before the microphone
                        // reopens (the user answers the announcement, if at all).
                        self.speak_next_announcement(out);
                    } else if self.after_reply == After::FollowUp && self.wants_follow_up() {
                        self.enter_follow_up(out);
                    } else {
                        self.go_idle(out);
                    }
                }
            }
            Event::Tick => {
                if self.phase == Phase::Idle {
                    out.push(Action::ExpireSession);
                    self.speak_next_announcement(out);
                }
            }
        }
    }
}

/// The transition function: `(state, event, now) -> (state, actions)`. Pure.
pub fn next(mut machine: Machine, event: Event, now: Instant) -> (Machine, Vec<Action>) {
    let mut actions = Vec::new();
    machine.step(event, now, &mut actions);
    (machine, actions)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(mode: HotkeyMode) -> Policy {
        Policy {
            mode,
            assistant: AssistantMode::Wake,
            follow_up: Duration::ZERO,
            end_phrases: EndPhrases::new(
                &emily_core::config::AssistantConfig::default().end_phrases,
                "hey emily",
            ),
            tap_threshold: TAP_THRESHOLD,
            min_speech_ms: 250,
            min_confidence: MIN_CONFIDENCE,
            follow_up_min_confidence: FOLLOW_UP_MIN_CONFIDENCE,
            max_follow_ups: 3,
            setup_hint: None,
            muted: false,
        }
    }

    fn didnt_catch() -> String {
        errors::say(Msg::DidntCatch)
    }

    fn mic_permission() -> String {
        errors::say(Msg::MicPermission)
    }

    /// Drives the reducer with a fake clock.
    struct Sim {
        m: Machine,
        t0: Instant,
    }

    impl Sim {
        fn new(mode: HotkeyMode) -> Self {
            Self {
                m: Machine::new(policy(mode)),
                t0: Instant::now(),
            }
        }

        fn at(&mut self, ms: u64, event: Event) -> Vec<Action> {
            let (m, actions) = next(self.m.clone(), event, self.t0 + Duration::from_millis(ms));
            self.m = m;
            actions
        }

        fn input(&mut self, ms: u64, input: Input) -> Vec<Action> {
            self.at(ms, Event::Input(input))
        }

        /// Press, open the mic, and return the actions of the press.
        fn press_and_open(&mut self, ms: u64) -> Vec<Action> {
            let a = self.input(ms, Input::HotkeyDown);
            self.at(ms, Event::CaptureStarted);
            a
        }

        /// The recording of the current job finished with `speech_ms` of speech.
        fn captured(&mut self, ms: u64, speech_ms: u32) -> Vec<Action> {
            let job = self.job();
            self.at(
                ms,
                Event::Captured {
                    job,
                    speech_ms,
                    silent_input: false,
                },
            )
        }

        fn job(&self) -> JobId {
            match self.m.phase {
                Phase::Finishing { job }
                | Phase::Transcribing { job }
                | Phase::Responding { job, .. } => job,
                ref other => panic!("no job in {other:?}"),
            }
        }
    }

    #[test]
    fn tap_classification() {
        let t = TAP_THRESHOLD;
        assert_eq!(classify_press(Duration::from_millis(0), t), PressKind::Tap);
        assert_eq!(
            classify_press(Duration::from_millis(249), t),
            PressKind::Tap
        );
        assert_eq!(
            classify_press(Duration::from_millis(250), t),
            PressKind::Hold
        );
        assert_eq!(classify_press(Duration::from_secs(3), t), PressKind::Hold);
    }

    #[test]
    fn transcript_classification() {
        assert_eq!(classify_transcript(true, 0.9, 0.25), Heard::NotCaught);
        assert_eq!(classify_transcript(false, 0.24, 0.25), Heard::NotCaught);
        assert_eq!(classify_transcript(false, 0.25, 0.25), Heard::Understood);
        assert_eq!(classify_transcript(false, f32::NAN, 0.25), Heard::NotCaught);
        assert_eq!(classify_transcript(false, 0.9, 0.25), Heard::Understood);
    }

    #[test]
    fn hold_press_listens_then_release_finishes() {
        let mut s = Sim::new(HotkeyMode::Hold);
        let a = s.input(0, Input::HotkeyDown);
        assert_eq!(
            a,
            vec![
                Action::ExpireSession,
                Action::PrewarmModels,
                Action::StartCapture { preroll_from: None }
            ]
        );
        assert!(matches!(s.m.phase, Phase::Listening { hold: true, .. }));

        let a = s.at(5, Event::CaptureStarted);
        assert_eq!(
            a,
            vec![
                Action::Cue(Cue::ListenStart),
                Action::WarmProvider,
                Action::Publish(AssistantState::Listening)
            ]
        );

        // The VAD must not end a held recording.
        assert!(s.at(900, Event::SpeechEnded).is_empty());
        assert!(matches!(s.m.phase, Phase::Listening { hold: true, .. }));

        let a = s.input(2000, Input::HotkeyUp);
        let job = s.job();
        assert_eq!(
            a,
            vec![
                Action::DisarmNoSpeechTimeout,
                Action::Cue(Cue::ListenStop),
                Action::FinishCapture { job }
            ]
        );
        assert!(matches!(s.m.phase, Phase::Finishing { .. }));
    }

    #[test]
    fn tap_becomes_hands_free_and_ends_on_speech_end() {
        let mut s = Sim::new(HotkeyMode::Hold);
        s.press_and_open(0);
        let a = s.input(120, Input::HotkeyUp);
        assert_eq!(a, vec![Action::ArmNoSpeechTimeout]);
        assert!(matches!(s.m.phase, Phase::Listening { hold: false, .. }));

        s.at(400, Event::SpeechStarted);
        let a = s.at(3000, Event::SpeechEnded);
        assert!(a.iter().any(|x| matches!(x, Action::FinishCapture { .. })));
        assert!(matches!(s.m.phase, Phase::Finishing { .. }));
    }

    #[test]
    fn tap_then_second_press_finishes() {
        let mut s = Sim::new(HotkeyMode::Hold);
        s.press_and_open(0);
        s.input(100, Input::HotkeyUp);
        s.at(300, Event::SpeechStarted);
        let a = s.input(2500, Input::HotkeyDown);
        assert!(a.iter().any(|x| matches!(x, Action::FinishCapture { .. })));
        // The matching release of the second press is ignored.
        assert!(s.input(2600, Input::HotkeyUp).is_empty());
    }

    #[test]
    fn held_exactly_at_threshold_is_a_hold() {
        let mut s = Sim::new(HotkeyMode::Hold);
        s.press_and_open(0);
        let a = s.input(250, Input::HotkeyUp);
        assert!(a.iter().any(|x| matches!(x, Action::FinishCapture { .. })));
    }

    #[test]
    fn toggle_mode_ignores_release_and_ends_on_vad() {
        let mut s = Sim::new(HotkeyMode::Toggle);
        let a = s.press_and_open(0);
        assert_eq!(
            a,
            vec![
                Action::ExpireSession,
                Action::PrewarmModels,
                Action::StartCapture { preroll_from: None },
                Action::ArmNoSpeechTimeout
            ]
        );
        assert!(s.input(1500, Input::HotkeyUp).is_empty());
        s.at(1600, Event::SpeechStarted);
        let a = s.at(4000, Event::SpeechEnded);
        assert!(a.iter().any(|x| matches!(x, Action::FinishCapture { .. })));
    }

    #[test]
    fn toggle_input_works_in_hold_mode() {
        let mut s = Sim::new(HotkeyMode::Hold);
        s.input(0, Input::Toggle);
        assert!(matches!(s.m.phase, Phase::Listening { hold: false, .. }));
        let a = s.input(5000, Input::Toggle);
        assert!(a.iter().any(|x| matches!(x, Action::FinishCapture { .. })));
    }

    #[test]
    fn max_duration_finishes_even_when_held() {
        let mut s = Sim::new(HotkeyMode::Hold);
        s.press_and_open(0);
        let a = s.at(120_000, Event::MaxDuration);
        assert!(a.iter().any(|x| matches!(x, Action::FinishCapture { .. })));
    }

    #[test]
    fn speech_start_disarms_the_watchdog_and_timeout_cancels() {
        let mut s = Sim::new(HotkeyMode::Toggle);
        s.press_and_open(0);
        let a = s.at(10_000, Event::NoSpeechTimeout);
        assert_eq!(
            a,
            vec![
                Action::DisarmNoSpeechTimeout,
                Action::CancelCapture,
                Action::Cue(Cue::Cancelled),
                Action::Publish(AssistantState::Idle)
            ]
        );
        assert_eq!(s.m.phase, Phase::Idle);

        // Once speech started, a late timeout is a no-op.
        let mut s = Sim::new(HotkeyMode::Toggle);
        s.press_and_open(0);
        s.at(500, Event::SpeechStarted);
        assert!(s.at(10_000, Event::NoSpeechTimeout).is_empty());
        assert!(matches!(s.m.phase, Phase::Listening { .. }));
    }

    #[test]
    fn accidental_tap_is_silent_apart_from_the_soft_cue() {
        let mut s = Sim::new(HotkeyMode::Hold);
        s.press_and_open(0);
        s.input(300, Input::HotkeyUp);
        let a = s.captured(301, 100);
        assert_eq!(
            a,
            vec![
                Action::Cue(Cue::Cancelled),
                Action::Publish(AssistantState::Idle)
            ]
        );
        assert_eq!(s.m.phase, Phase::Idle);
    }

    #[test]
    fn full_happy_path() {
        let mut s = Sim::new(HotkeyMode::Hold);
        s.press_and_open(0);
        s.input(1500, Input::HotkeyUp);
        let job = s.job();

        let a = s.captured(1510, 1200);
        assert_eq!(
            a,
            vec![
                Action::Publish(AssistantState::Transcribing),
                Action::Transcribe { job }
            ]
        );

        let a = s.at(
            1900,
            Event::Transcribed {
                patient: false,
                graded: false,
                keep_doubtful: false,
                job,
                empty: false,
                confidence: 0.9,
                text: "what time is it".into(),
            },
        );
        assert_eq!(
            a,
            vec![
                Action::Publish(AssistantState::Thinking { tool: None }),
                Action::StartTurn { job }
            ]
        );

        let a = s.at(
            2500,
            Event::JobProgress {
                job,
                state: AssistantState::Speaking,
            },
        );
        assert_eq!(a, vec![Action::Publish(AssistantState::Speaking)]);

        let a = s.at(6000, Event::JobFinished { job });
        assert_eq!(a, vec![Action::Publish(AssistantState::Idle)]);
        assert_eq!(s.m.phase, Phase::Idle);
    }

    #[test]
    fn empty_or_unsure_transcripts_say_sorry_without_calling_the_model() {
        for (empty, confidence) in [(true, 0.9), (false, 0.1)] {
            let mut s = Sim::new(HotkeyMode::Hold);
            s.press_and_open(0);
            s.input(1500, Input::HotkeyUp);
            let job = s.job();
            s.captured(1510, 1200);
            let a = s.at(
                1900,
                Event::Transcribed {
                    patient: false,
                    graded: false,
                    keep_doubtful: false,
                    job,
                    empty,
                    confidence,
                    text: "what time is it".into(),
                },
            );
            assert!(!a.iter().any(|x| matches!(x, Action::StartTurn { .. })));
            assert!(
                a.iter()
                    .any(|x| matches!(x, Action::Speak { text, .. } if *text == didnt_catch())),
                "{a:?}"
            );
            assert!(matches!(s.m.phase, Phase::Responding { .. }));
            // The notice is a job like any other and ends in Idle.
            let notice_job = s.job();
            s.at(2500, Event::JobFinished { job: notice_job });
            assert_eq!(s.m.phase, Phase::Idle);
        }
    }

    /// A sim that has reached `Responding` for a real turn.
    fn responding() -> (Sim, JobId) {
        let mut s = Sim::new(HotkeyMode::Hold);
        s.press_and_open(0);
        s.input(1500, Input::HotkeyUp);
        let job = s.job();
        s.captured(1510, 1200);
        s.at(
            1900,
            Event::Transcribed {
                patient: false,
                graded: false,
                keep_doubtful: false,
                job,
                empty: false,
                confidence: 0.9,
                text: "what time is it".into(),
            },
        );
        (s, job)
    }

    fn progress(job: JobId, state: AssistantState) -> Event {
        Event::JobProgress { job, state }
    }

    #[test]
    fn a_long_tool_after_the_hint_shows_thinking_again_and_speaking_returns() {
        let (mut s, job) = responding();
        let tool = AssistantState::Thinking {
            tool: Some("weather".into()),
        };
        // The tool starts: Thinking{tool}.
        assert_eq!(
            s.at(2000, progress(job, tool.clone())),
            vec![Action::Publish(tool.clone())]
        );
        // The spoken hint is queued: Speaking.
        assert_eq!(
            s.at(2100, progress(job, AssistantState::Speaking)),
            vec![Action::Publish(AssistantState::Speaking)]
        );
        assert_eq!(
            s.m.phase,
            Phase::Responding {
                job,
                speaking: true
            }
        );
        // The hint has finished playing but the tool is still running: show it (#5).
        assert_eq!(
            s.at(3500, progress(job, tool.clone())),
            vec![Action::Publish(tool)]
        );
        assert_eq!(
            s.m.phase,
            Phase::Responding {
                job,
                speaking: false
            }
        );
        // The answer arrives: Speaking again.
        assert_eq!(
            s.at(4000, progress(job, AssistantState::Speaking)),
            vec![Action::Publish(AssistantState::Speaking)]
        );
        assert_eq!(
            s.at(9000, Event::JobFinished { job }),
            vec![Action::Publish(AssistantState::Idle)]
        );
    }

    #[test]
    fn repeated_speaking_updates_are_not_republished() {
        let (mut s, job) = responding();
        assert_eq!(s.at(2000, progress(job, AssistantState::Speaking)).len(), 1);
        assert!(
            s.at(2100, progress(job, AssistantState::Speaking))
                .is_empty()
        );
    }

    #[test]
    fn stale_progress_cannot_change_the_display() {
        let (mut s, job) = responding();
        let stale = job + 100;
        assert!(
            s.at(
                2000,
                progress(
                    stale,
                    AssistantState::Thinking {
                        tool: Some("x".into())
                    }
                )
            )
            .is_empty()
        );
        assert!(
            s.at(2100, progress(stale, AssistantState::Speaking))
                .is_empty()
        );
    }

    #[test]
    fn denied_microphone_permission_is_spoken_not_swallowed() {
        for speech_ms in [0, 40, 5000] {
            let mut s = Sim::new(HotkeyMode::Hold);
            s.press_and_open(0);
            s.input(1500, Input::HotkeyUp);
            let job = s.job();
            let a = s.at(
                1510,
                Event::Captured {
                    job,
                    speech_ms,
                    silent_input: true,
                },
            );
            assert!(a.contains(&Action::Cue(Cue::Error)), "{a:?}");
            assert!(
                a.contains(&Action::Notify(errors::MIC_PERMISSION_STATUS.to_owned())),
                "{a:?}"
            );
            assert!(
                a.iter().any(|x| matches!(
                    x,
                    Action::Speak { text, .. } if *text == mic_permission()
                )),
                "{a:?}"
            );
            assert!(!a.iter().any(|x| matches!(x, Action::Transcribe { .. })));
            assert!(matches!(s.m.phase, Phase::Responding { .. }));
            // The notice is a job like any other and ends in Idle.
            let notice = s.job();
            s.at(3000, Event::JobFinished { job: notice });
            assert_eq!(s.m.phase, Phase::Idle);
        }
    }

    #[test]
    fn microphone_notice_names_the_system_settings_path() {
        assert!(mic_permission().starts_with("I can't hear the microphone."));
        assert!(mic_permission().contains(errors::MIC_SETTINGS));
    }

    #[test]
    fn stale_capture_results_are_ignored() {
        let mut s = Sim::new(HotkeyMode::Hold);
        s.press_and_open(0);
        s.input(1500, Input::HotkeyUp);
        let first = s.job();
        // The user cancels while the recording is still being finalised ...
        let a = s.input(1505, Input::Cancel);
        assert!(
            a.contains(&Action::CancelCapture)
                && a.contains(&Action::Publish(AssistantState::Idle))
        );
        assert_eq!(s.m.phase, Phase::Idle);
        // ... and starts over before the first result shows up.
        s.press_and_open(2000);
        s.input(3500, Input::HotkeyUp);
        let second = s.job();
        assert_ne!(first, second);
        let late = Event::Captured {
            job: first,
            speech_ms: 5000,
            silent_input: false,
        };
        assert!(s.at(3501, late).is_empty());
        assert!(
            s.at(
                3502,
                Event::CaptureLost {
                    job: first,
                    spoken: "x".into()
                }
            )
            .is_empty()
        );
        assert_eq!(s.m.phase, Phase::Finishing { job: second });
        let a = s.captured(3510, 900);
        assert!(a.contains(&Action::Transcribe { job: second }));
    }

    #[test]
    fn quit_stays_responsive_while_the_recording_is_finalised() {
        let mut s = Sim::new(HotkeyMode::Hold);
        s.press_and_open(0);
        s.input(1500, Input::HotkeyUp);
        assert!(matches!(s.m.phase, Phase::Finishing { .. }));
        let a = s.input(1501, Input::Shutdown);
        assert_eq!(a, vec![Action::CancelCapture, Action::Shutdown]);
        assert_eq!(s.m.phase, Phase::ShuttingDown);
    }

    #[test]
    fn barge_in_cancels_the_turn_and_listens_at_once() {
        let mut s = Sim::new(HotkeyMode::Hold);
        s.press_and_open(0);
        s.input(1500, Input::HotkeyUp);
        let job = s.job();
        s.captured(1510, 1200);
        s.at(
            1900,
            Event::Transcribed {
                patient: false,
                graded: false,
                keep_doubtful: false,
                job,
                empty: false,
                confidence: 0.9,
                text: "what time is it".into(),
            },
        );
        s.at(
            2500,
            Event::JobProgress {
                job,
                state: AssistantState::Speaking,
            },
        );

        let a = s.input(4000, Input::HotkeyDown);
        // No expire (the session is live), cancel first, then open the mic.
        assert_eq!(
            a,
            vec![
                Action::CancelJob,
                Action::PrewarmModels,
                Action::StartCapture { preroll_from: None }
            ]
        );
        assert!(matches!(s.m.phase, Phase::Listening { hold: true, .. }));

        // The cancelled turn winds down later; it must not clobber the new Listening state.
        assert!(s.at(4050, Event::JobFinished { job }).is_empty());
        assert!(
            s.at(
                4060,
                Event::JobProgress {
                    job,
                    state: AssistantState::Speaking
                }
            )
            .is_empty()
        );
        assert!(matches!(s.m.phase, Phase::Listening { .. }));
    }

    #[test]
    fn barge_in_works_during_thinking_in_toggle_mode() {
        let mut s = Sim::new(HotkeyMode::Toggle);
        s.press_and_open(0);
        s.at(500, Event::SpeechStarted);
        s.at(1500, Event::SpeechEnded);
        let job = s.job();
        s.captured(1510, 900);
        s.at(
            1800,
            Event::Transcribed {
                patient: false,
                graded: false,
                keep_doubtful: false,
                job,
                empty: false,
                confidence: 0.8,
                text: "what time is it".into(),
            },
        );
        let a = s.input(2000, Input::HotkeyDown);
        assert_eq!(
            a,
            vec![
                Action::CancelJob,
                Action::PrewarmModels,
                Action::StartCapture { preroll_from: None },
                Action::ArmNoSpeechTimeout
            ]
        );
    }

    #[test]
    fn press_while_transcribing_is_ignored() {
        let mut s = Sim::new(HotkeyMode::Hold);
        s.press_and_open(0);
        s.input(1500, Input::HotkeyUp);
        s.captured(1510, 1200);
        assert!(s.input(1600, Input::HotkeyDown).is_empty());
        assert!(matches!(s.m.phase, Phase::Transcribing { .. }));
    }

    #[test]
    fn stale_transcription_results_are_ignored() {
        let mut s = Sim::new(HotkeyMode::Hold);
        s.press_and_open(0);
        s.input(1500, Input::HotkeyUp);
        let job = s.job();
        s.captured(1510, 1200);
        s.input(1600, Input::Cancel);
        assert_eq!(s.m.phase, Phase::Idle);
        assert!(
            s.at(
                1900,
                Event::Transcribed {
                    patient: false,
                    graded: false,
                    keep_doubtful: false,
                    job,
                    empty: false,
                    confidence: 0.9,
                    text: "what time is it".into(),
                }
            )
            .is_empty()
        );
        assert_eq!(s.m.phase, Phase::Idle);
    }

    #[test]
    fn cancel_in_each_phase() {
        let mut s = Sim::new(HotkeyMode::Hold);
        assert!(s.input(0, Input::Cancel).is_empty());

        s.press_and_open(10);
        let a = s.input(20, Input::Cancel);
        assert!(a.contains(&Action::CancelCapture) && a.contains(&Action::Cue(Cue::Cancelled)));
        assert_eq!(s.m.phase, Phase::Idle);

        s.press_and_open(100);
        s.input(1500, Input::HotkeyUp);
        let job = s.job();
        s.captured(1510, 1200);
        s.at(
            1900,
            Event::Transcribed {
                patient: false,
                graded: false,
                keep_doubtful: false,
                job,
                empty: false,
                confidence: 0.9,
                text: "what time is it".into(),
            },
        );
        let a = s.input(2000, Input::Cancel);
        assert_eq!(
            a,
            vec![Action::CancelJob, Action::Publish(AssistantState::Idle)]
        );
        assert_eq!(s.m.phase, Phase::Idle);
    }

    #[test]
    fn capture_failure_speaks_the_error_and_recovers() {
        let mut s = Sim::new(HotkeyMode::Hold);
        s.input(0, Input::HotkeyDown);
        let a = s.at(
            10,
            Event::CaptureFailed {
                spoken: "I can't hear you.".into(),
            },
        );
        assert_eq!(a[0], Action::DisarmNoSpeechTimeout);
        assert!(a.contains(&Action::Cue(Cue::Error)));
        assert!(
            a.iter()
                .any(|x| matches!(x, Action::Speak { text, .. } if text == "I can't hear you."))
        );
        let job = s.job();
        s.at(900, Event::JobFinished { job });
        assert_eq!(s.m.phase, Phase::Idle);
    }

    #[test]
    fn transcription_failure_speaks_the_error() {
        let mut s = Sim::new(HotkeyMode::Hold);
        s.press_and_open(0);
        s.input(1500, Input::HotkeyUp);
        let job = s.job();
        s.captured(1510, 1200);
        let a = s.at(
            1700,
            Event::TranscribeFailed {
                job,
                spoken: "Speech recognition failed.".into(),
            },
        );
        assert!(a.contains(&Action::Cue(Cue::Error)));
        assert!(matches!(s.m.phase, Phase::Responding { .. }));
    }

    #[test]
    fn setup_hint_replaces_listening() {
        let mut p = policy(HotkeyMode::Hold);
        p.setup_hint = Some("I need an API key. Run emily setup.".into());
        let mut s = Sim {
            m: Machine::new(p),
            t0: Instant::now(),
        };
        let a = s.input(0, Input::HotkeyDown);
        assert_eq!(a[0], Action::Cue(Cue::Error));
        assert!(
            a.iter()
                .any(|x| matches!(x, Action::Speak { text, .. } if text.contains("API key")))
        );
        assert!(!a.contains(&Action::StartCapture { preroll_from: None }));
        let job = s.job();
        s.at(100, Event::JobFinished { job });
        assert_eq!(s.m.phase, Phase::Idle);
    }

    #[test]
    fn idle_tick_expires_sessions_only_when_idle() {
        let mut s = Sim::new(HotkeyMode::Hold);
        assert_eq!(s.at(0, Event::Tick), vec![Action::ExpireSession]);
        s.press_and_open(1);
        assert!(s.at(30_000, Event::Tick).is_empty());
    }

    #[test]
    fn reload_is_started_even_when_busy() {
        let mut s = Sim::new(HotkeyMode::Hold);
        assert_eq!(s.input(0, Input::ReloadConfig), vec![Action::Reload]);
        s.press_and_open(1);
        assert_eq!(s.input(2, Input::ReloadConfig), vec![Action::Reload]);
    }

    #[test]
    fn shutdown_cancels_work_and_ignores_everything_afterwards() {
        let mut s = Sim::new(HotkeyMode::Hold);
        s.press_and_open(0);
        let a = s.input(100, Input::Shutdown);
        assert_eq!(
            a,
            vec![
                Action::DisarmNoSpeechTimeout,
                Action::CancelCapture,
                Action::Shutdown
            ]
        );
        assert_eq!(s.m.phase, Phase::ShuttingDown);
        assert!(s.input(200, Input::HotkeyDown).is_empty());
        assert!(s.at(300, Event::Tick).is_empty());

        let mut s = Sim::new(HotkeyMode::Hold);
        s.press_and_open(0);
        s.input(1500, Input::HotkeyUp);
        let job = s.job();
        s.captured(1510, 1200);
        s.at(
            1900,
            Event::Transcribed {
                patient: false,
                graded: false,
                keep_doubtful: false,
                job,
                empty: false,
                confidence: 0.9,
                text: "what time is it".into(),
            },
        );
        let a = s.input(2000, Input::Shutdown);
        assert_eq!(a, vec![Action::CancelJob, Action::Shutdown]);
    }

    #[test]
    fn duplicate_keydown_while_held_is_ignored() {
        let mut s = Sim::new(HotkeyMode::Hold);
        s.press_and_open(0);
        assert!(s.input(50, Input::HotkeyDown).is_empty());
        assert!(matches!(s.m.phase, Phase::Listening { hold: true, .. }));
    }

    #[test]
    fn job_ids_are_unique_across_utterances() {
        let mut s = Sim::new(HotkeyMode::Hold);
        let mut seen = Vec::new();
        for i in 0..3u64 {
            let base = i * 10_000;
            s.press_and_open(base);
            s.input(base + 1500, Input::HotkeyUp);
            let job = s.job();
            assert!(!seen.contains(&job));
            seen.push(job);
            s.captured(base + 1510, 1000);
            s.at(
                base + 1900,
                Event::Transcribed {
                    patient: false,
                    graded: false,
                    keep_doubtful: false,
                    job,
                    empty: false,
                    confidence: 0.9,
                    text: "what time is it".into(),
                },
            );
            s.at(base + 3000, Event::JobFinished { job });
        }
    }

    // ---- Siri-style operation: wake word, follow-ups, end phrases, modes -----------------------

    impl Sim {
        /// A sim with the follow-up window on (6 s) in the given assistant mode.
        fn siri(mode: AssistantMode) -> Self {
            let mut s = Self::new(HotkeyMode::Toggle);
            s.m.policy.assistant = mode;
            s.m.policy.follow_up = Duration::from_secs(6);
            s
        }

        fn wake(&mut self, ms: u64) -> Vec<Action> {
            self.wake_with(ms, WakeKind::Wake, false)
        }

        /// A detection made at `ms` (the detector stamps it, so it is the event's time too).
        fn wake_with(&mut self, ms: u64, kind: WakeKind, own_name: bool) -> Vec<Action> {
            let at = self.t0 + Duration::from_millis(ms);
            self.at(ms, Event::Wake { kind, own_name, at })
        }

        fn t(&self, ms: u64) -> Instant {
            self.t0 + Duration::from_millis(ms)
        }

        /// Wake, open the mic, speech, end of speech and a transcript: a turn is running.
        fn heard(&mut self, ms: u64, text: &str, confidence: f32) -> Vec<Action> {
            self.at(ms, Event::SpeechStarted);
            self.at(ms + 10, Event::SpeechEnded);
            let job = self.job();
            self.at(
                ms + 20,
                Event::Captured {
                    job,
                    speech_ms: 1200,
                    silent_input: false,
                },
            );
            self.at(
                ms + 30,
                Event::Transcribed {
                    patient: false,
                    graded: false,
                    keep_doubtful: false,
                    job,
                    empty: text.is_empty(),
                    confidence,
                    text: text.into(),
                },
            )
        }

        /// From standby to a finished reply (the turn is over, the follow-up window opens).
        fn through_a_reply(&mut self) -> JobId {
            self.wake(0);
            self.at(5, Event::CaptureStarted);
            self.heard(100, "what time is it", 0.9);
            let job = self.job();
            self.at(
                1000,
                Event::JobProgress {
                    job,
                    state: AssistantState::Speaking,
                },
            );
            job
        }
    }

    const FOLLOW_UP_OPEN: [Action; 4] = [
        Action::PrewarmModels,
        Action::StartCapture { preroll_from: None },
        Action::ArmFollowUpTimeout,
        Action::ShowFollowUp,
    ];

    #[test]
    fn every_way_of_starting_a_conversation_prewarms_the_models_once() {
        let prewarms = |a: &[Action]| a.iter().filter(|x| **x == Action::PrewarmModels).count();
        // Wake word.
        let mut s = Sim::siri(AssistantMode::Wake);
        assert_eq!(prewarms(&s.wake(0)), 1);
        // Hotkey (hold and toggle) and the menu's Talk item.
        let mut s = Sim::new(HotkeyMode::Hold);
        assert_eq!(prewarms(&s.input(0, Input::HotkeyDown)), 1);
        let mut s = Sim::new(HotkeyMode::Toggle);
        assert_eq!(prewarms(&s.input(0, Input::HotkeyDown)), 1);
        let mut s = Sim::new(HotkeyMode::Hold);
        assert_eq!(prewarms(&s.input(0, Input::Toggle)), 1);
        // Interrupting a reply starts a listen and keeps the models warm.
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        assert_eq!(prewarms(&s.wake(3000)), 1);
    }

    #[test]
    fn the_follow_up_window_prewarms_the_models_before_the_user_answers() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        let a = s.at(5000, Event::JobFinished { job });
        assert!(a.contains(&Action::PrewarmModels), "{a:?}");
    }

    #[test]
    fn nothing_is_loaded_when_no_conversation_starts() {
        // Off: a press only explains itself.
        let mut s = Sim::siri(AssistantMode::Off);
        assert!(
            !s.input(0, Input::HotkeyDown)
                .contains(&Action::PrewarmModels)
        );
        // A component is missing: the hotkey speaks the hint instead of listening.
        let mut s = Sim::siri(AssistantMode::Wake);
        s.m.policy.setup_hint = Some("Setup needed.".into());
        assert!(
            !s.input(0, Input::HotkeyDown)
                .contains(&Action::PrewarmModels)
        );
        // A finished background task is announced with the cached or on-demand voice only.
        let mut s = Sim::siri(AssistantMode::Wake);
        let a = s.at(0, task_done("chess program", "I wrote chess dot py."));
        assert!(!a.contains(&Action::PrewarmModels), "{a:?}");
    }

    #[test]
    fn the_wake_word_starts_a_hands_free_conversation() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let a = s.wake(0);
        assert_eq!(
            a,
            vec![
                Action::ExpireSession,
                Action::PrewarmModels,
                Action::WakeAck,
                Action::StartCapture {
                    preroll_from: Some(s.t(0))
                },
                Action::ArmNoSpeechTimeout
            ]
        );
        assert!(matches!(
            s.m.phase,
            Phase::Listening {
                hold: false,
                speech_started: false,
                ..
            }
        ));
        // No beep over the user's first words: the orb already pulsed.
        assert_eq!(
            s.at(5, Event::CaptureStarted),
            vec![
                Action::WarmProvider,
                Action::Publish(AssistantState::Listening)
            ]
        );
    }

    #[test]
    fn a_wake_started_capture_asks_for_the_audio_since_the_detection() {
        let mut s = Sim::siri(AssistantMode::Wake);
        // The detector heard "Hey Emily" 300 ms ago; the loop is only now getting to it.
        let at = s.t(1000);
        let a = s.at(
            1300,
            Event::Wake {
                kind: WakeKind::Wake,
                own_name: false,
                at,
            },
        );
        assert!(
            a.contains(&Action::StartCapture {
                preroll_from: Some(at)
            }),
            "{a:?}"
        );
        // A click or the hotkey has nothing to catch up on, and keeps its beep.
        let mut s = Sim::siri(AssistantMode::Wake);
        let a = s.input(0, Input::Toggle);
        assert!(a.contains(&Action::StartCapture { preroll_from: None }));
        assert!(!a.contains(&Action::WakeAck));
        assert!(
            s.at(5, Event::CaptureStarted)
                .contains(&Action::Cue(Cue::ListenStart))
        );
    }

    #[test]
    fn interrupting_a_reply_with_the_wake_word_also_keeps_the_words_after_it() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        let a = s.wake(2000);
        assert!(
            a.contains(&Action::StartCapture {
                preroll_from: Some(s.t(2000))
            }),
            "{a:?}"
        );
        assert!(!a.iter().any(|x| matches!(x, Action::Cue(_))));
        assert!(
            !s.at(2010, Event::CaptureStarted)
                .contains(&Action::Cue(Cue::ListenStart))
        );
    }

    #[test]
    fn the_wake_word_is_hands_free_even_when_the_hotkey_is_hold_to_talk() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.m.policy.mode = HotkeyMode::Hold;
        s.wake(0);
        assert!(matches!(s.m.phase, Phase::Listening { hold: false, .. }));
        // Whereas the hotkey in the same configuration is a hold.
        let mut s = Sim::siri(AssistantMode::Wake);
        s.m.policy.mode = HotkeyMode::Hold;
        s.input(0, Input::HotkeyDown);
        assert!(matches!(s.m.phase, Phase::Listening { hold: true, .. }));
    }

    #[test]
    fn the_wake_word_is_ignored_unless_the_mode_is_wake() {
        for mode in [AssistantMode::Click, AssistantMode::Off] {
            let mut s = Sim::siri(mode);
            assert!(s.wake(0).is_empty(), "{mode:?}");
            assert_eq!(s.m.phase, Phase::Idle);
        }
    }

    #[test]
    fn the_wake_word_is_ignored_while_the_user_is_being_recorded() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.wake(0);
        s.at(5, Event::CaptureStarted);
        assert!(s.wake(50).is_empty());
        s.at(100, Event::SpeechStarted);
        s.at(900, Event::SpeechEnded);
        assert!(matches!(s.m.phase, Phase::Finishing { .. }));
        assert!(s.wake(910).is_empty());
        s.captured(920, 800);
        assert!(matches!(s.m.phase, Phase::Transcribing { .. }));
        assert!(s.wake(930).is_empty());
    }

    #[test]
    fn the_wake_word_interrupts_a_reply() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        assert!(matches!(
            s.m.phase,
            Phase::Responding { speaking: true, .. }
        ));
        let a = s.wake(2000);
        assert_eq!(
            a,
            vec![
                Action::CancelJob,
                Action::PrewarmModels,
                Action::WakeAck,
                Action::StartCapture {
                    preroll_from: Some(s.t(2000))
                },
                Action::ArmNoSpeechTimeout
            ],
            "stop the audio, cancel the turn, listen; no new session"
        );
        assert!(matches!(s.m.phase, Phase::Listening { hold: false, .. }));
        // The cancelled turn winding down changes nothing.
        assert!(s.at(2100, Event::JobFinished { job }).is_empty());
        assert!(matches!(s.m.phase, Phase::Listening { .. }));
    }

    #[test]
    fn talking_over_a_reply_does_what_the_wake_word_does() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        let began = s.t(1800);
        let a = s.at(2000, Event::BargeIn { at: began });
        assert_eq!(
            a,
            vec![
                Action::CancelJob,
                Action::PrewarmModels,
                Action::WakeAck,
                Action::StartCapture {
                    preroll_from: Some(began)
                },
                Action::ArmNoSpeechTimeout
            ],
            "stop the audio, cancel the turn, listen from the first word, no earcon"
        );
        assert!(matches!(s.m.phase, Phase::Listening { hold: false, .. }));
        assert!(s.at(2100, Event::JobFinished { job }).is_empty());
        assert!(matches!(s.m.phase, Phase::Listening { .. }));
    }

    #[test]
    fn talking_over_a_reply_works_in_click_mode() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let _ = s.through_a_reply();
        s.m.policy.assistant = AssistantMode::Click;
        let a = s.at(2000, Event::BargeIn { at: s.t(1800) });
        assert_eq!(a[0], Action::CancelJob);
        assert!(matches!(s.m.phase, Phase::Listening { .. }));
    }

    #[test]
    fn talking_is_ignored_outside_a_reply() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let barge = |s: &mut Sim, ms: u64| s.at(ms, Event::BargeIn { at: s.t(ms) });
        // Idle.
        let before = s.m.clone();
        assert!(barge(&mut s, 10).is_empty());
        assert_eq!(s.m, before);
        // Listening, then finishing and transcribing.
        s.wake(100);
        s.at(105, Event::CaptureStarted);
        let before = s.m.clone();
        assert!(barge(&mut s, 200).is_empty());
        assert_eq!(s.m, before);
        s.at(300, Event::SpeechStarted);
        s.at(310, Event::SpeechEnded);
        assert!(matches!(s.m.phase, Phase::Finishing { .. }));
        assert!(barge(&mut s, 320).is_empty());
        let job = s.job();
        s.at(
            330,
            Event::Captured {
                job,
                speech_ms: 1200,
                silent_input: false,
            },
        );
        assert!(matches!(s.m.phase, Phase::Transcribing { .. }));
        assert!(barge(&mut s, 340).is_empty());
        assert!(matches!(s.m.phase, Phase::Transcribing { .. }));
    }

    #[test]
    fn talking_is_ignored_in_a_follow_up_window() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        s.at(3000, Event::JobFinished { job });
        assert!(
            matches!(s.m.phase, Phase::FollowUp { .. }),
            "{:?}",
            s.m.phase
        );
        let before = s.m.clone();
        assert!(s.at(3100, Event::BargeIn { at: s.t(3000) }).is_empty());
        assert_eq!(s.m, before);
    }

    #[test]
    fn talking_is_ignored_when_emily_is_off() {
        let mut s = Sim::siri(AssistantMode::Off);
        let before = s.m.clone();
        assert!(s.at(10, Event::BargeIn { at: s.t(0) }).is_empty());
        assert_eq!(s.m, before);
    }

    #[test]
    fn the_wake_word_interrupts_thinking_too() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.wake(0);
        s.at(5, Event::CaptureStarted);
        s.heard(100, "tell me a long story", 0.9);
        assert!(matches!(
            s.m.phase,
            Phase::Responding {
                speaking: false,
                ..
            }
        ));
        let a = s.wake(500);
        assert_eq!(a[0], Action::CancelJob);
        assert!(matches!(s.m.phase, Phase::Listening { .. }));
    }

    #[test]
    fn emily_hearing_its_own_name_does_not_interrupt_itself() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let _ = s.through_a_reply();
        let before = s.m.clone();
        let a = s.wake_with(2000, WakeKind::Wake, true);
        assert!(a.is_empty());
        assert_eq!(s.m, before, "nothing changed at all");
        // The same detection from the user a moment later does interrupt.
        assert_eq!(s.wake(4000)[0], Action::CancelJob);
    }

    #[test]
    fn emily_just_after_saying_its_name_does_not_start_a_conversation_either() {
        // The reply ended in standby (a notice, the follow-ups used up): the shell still flags a
        // detection within the grace period after its last words as its own voice.
        let mut s = Sim::siri(AssistantMode::Wake);
        let before = s.m.clone();
        assert!(s.wake_with(0, WakeKind::Wake, true).is_empty());
        assert_eq!(s.m, before);
        assert!(s.wake_with(10, WakeKind::Stop, true).is_empty());
        // Without the flag the same detection starts a conversation.
        assert!(s.wake(2000).contains(&Action::WakeAck));
    }

    #[test]
    fn emily_stop_silences_a_reply_and_ends_the_conversation() {
        for speaking in [true, false] {
            let mut s = Sim::siri(AssistantMode::Wake);
            let job = s.through_a_reply();
            if !speaking {
                s.at(
                    1200,
                    Event::JobProgress {
                        job,
                        state: AssistantState::Thinking { tool: None },
                    },
                );
            }
            let a = s.wake_with(2000, WakeKind::Stop, false);
            assert_eq!(
                a,
                vec![Action::CancelJob, Action::Publish(AssistantState::Idle)],
                "speaking: {speaking}"
            );
            assert_eq!(s.m.phase, Phase::Idle);
            // The cancelled turn winding down changes nothing, and no follow-up window opens.
            assert!(s.at(2100, Event::JobFinished { job }).is_empty());
            assert_eq!(s.m.phase, Phase::Idle);
        }
    }

    #[test]
    fn emily_stop_while_thinking_cancels_as_well() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.wake(0);
        s.at(5, Event::CaptureStarted);
        s.heard(100, "tell me a long story", 0.9);
        assert!(matches!(
            s.m.phase,
            Phase::Responding {
                speaking: false,
                ..
            }
        ));
        assert_eq!(
            s.wake_with(500, WakeKind::Stop, false)[0],
            Action::CancelJob
        );
        assert_eq!(s.m.phase, Phase::Idle);
    }

    #[test]
    fn emily_stop_does_nothing_when_there_is_nothing_to_stop() {
        // Idle: it must not start a conversation.
        let mut s = Sim::siri(AssistantMode::Wake);
        assert!(s.wake_with(0, WakeKind::Stop, false).is_empty());
        assert_eq!(s.m.phase, Phase::Idle);
        // While the user is being heard it is part of their words.
        s.wake(10);
        s.at(15, Event::CaptureStarted);
        assert!(s.wake_with(50, WakeKind::Stop, false).is_empty());
        assert!(matches!(s.m.phase, Phase::Listening { .. }));
        // Mode click: no detector, nothing happens.
        let mut s = Sim::siri(AssistantMode::Click);
        assert!(s.wake_with(0, WakeKind::Stop, false).is_empty());
    }

    #[test]
    fn the_wake_word_is_ignored_during_the_follow_up_window() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        let job = s.job();
        s.at(5000, Event::JobFinished { job });
        assert!(matches!(s.m.phase, Phase::FollowUp { .. }));
        // The open microphone hears the words; the VAD takes it from there.
        assert!(s.wake(5100).is_empty());
        assert!(matches!(s.m.phase, Phase::FollowUp { .. }));
    }

    #[test]
    fn after_the_reply_the_microphone_opens_for_a_follow_up() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        let a = s.at(5000, Event::JobFinished { job });
        assert_eq!(a, FOLLOW_UP_OPEN.to_vec());
        assert_eq!(s.m.phase, Phase::FollowUp { opened: false });
        // No cue and no display change when the microphone opens.
        assert!(s.at(5050, Event::CaptureStarted).is_empty());
        assert_eq!(s.m.phase, Phase::FollowUp { opened: true });
    }

    #[test]
    fn speech_in_the_follow_up_window_continues_the_same_conversation() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        s.at(5000, Event::JobFinished { job });
        s.at(5050, Event::CaptureStarted);
        let a = s.at(6000, Event::SpeechStarted);
        assert_eq!(
            a,
            vec![
                Action::DisarmFollowUpTimeout,
                Action::WarmProvider,
                Action::Publish(AssistantState::Listening)
            ]
        );
        assert!(matches!(
            s.m.phase,
            Phase::Listening {
                hold: false,
                speech_started: true,
                ..
            }
        ));
        // The utterance ends like any other, and no new session or capture is started.
        let a = s.at(7000, Event::SpeechEnded);
        assert!(matches!(a.as_slice(), [.., Action::FinishCapture { .. }]));
        let job = s.job();
        s.at(
            7010,
            Event::Captured {
                job,
                speech_ms: 900,
                silent_input: false,
            },
        );
        let a = s.at(
            7500,
            Event::Transcribed {
                patient: false,
                graded: false,
                keep_doubtful: false,
                job,
                empty: false,
                confidence: 0.9,
                text: "and tomorrow".into(),
            },
        );
        assert_eq!(
            a,
            vec![
                Action::Publish(AssistantState::Thinking { tool: None }),
                Action::StartTurn { job }
            ]
        );
        assert!(!a.contains(&Action::ExpireSession));
    }

    /// A short clip in the follow-up window, transcribed with this confidence.
    fn follow_up_clip(graded: bool, empty: bool, confidence: f32) -> Vec<Action> {
        follow_up_clip_saying(graded, empty, confidence, "Thank you.")
    }

    /// Like `follow_up_clip`, with the transcript `said` (when not empty).
    fn follow_up_clip_saying(
        graded: bool,
        empty: bool,
        confidence: f32,
        said: &str,
    ) -> Vec<Action> {
        follow_up_clip_kept(graded, false, empty, confidence, said)
    }

    /// Like `follow_up_clip_saying`, with the plugin's `keep_doubtful` too.
    fn follow_up_clip_kept(
        graded: bool,
        keep_doubtful: bool,
        empty: bool,
        confidence: f32,
        said: &str,
    ) -> Vec<Action> {
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        s.at(5000, Event::JobFinished { job });
        s.at(5050, Event::CaptureStarted);
        s.at(6000, Event::SpeechStarted);
        s.at(6600, Event::SpeechEnded);
        let job = s.job();
        s.at(
            6610,
            Event::Captured {
                job,
                speech_ms: 600,
                silent_input: false,
            },
        );
        s.at(
            7000,
            Event::Transcribed {
                patient: false,
                graded,
                keep_doubtful,
                job,
                empty,
                confidence,
                text: if empty { String::new() } else { said.into() },
            },
        )
    }

    #[test]
    fn a_graded_low_confidence_transcript_in_a_follow_up_window_is_understood() {
        for empty in [false, true] {
            let a = follow_up_clip(true, empty, 0.34);
            assert!(
                a.iter().any(|x| matches!(x, Action::StartTurn { .. })),
                "{empty}: {a:?}"
            );
            assert!(!a.contains(&Action::ExpireSession));
        }
    }

    #[test]
    fn a_confident_graded_thank_you_is_a_turn_but_other_end_phrases_still_end() {
        let a = follow_up_clip_saying(true, false, 0.95, "Thank you.");
        assert!(
            a.iter().any(|x| matches!(x, Action::StartTurn { .. })),
            "{a:?}"
        );
        assert!(!a.contains(&Action::EndSession));
        let a = follow_up_clip_saying(true, false, 0.95, "Thanks");
        assert!(a.iter().any(|x| matches!(x, Action::StartTurn { .. })));
        // An ungraded one still ends the conversation.
        let a = follow_up_clip_saying(false, false, 0.95, "Thank you.");
        assert!(a.contains(&Action::EndSession), "{a:?}");
        // Another end phrase ends it even when graded.
        let a = follow_up_clip_saying(true, false, 0.95, "Goodbye.");
        assert!(a.contains(&Action::EndSession), "{a:?}");
    }

    fn starts_a_turn(a: &[Action]) -> bool {
        a.iter().any(|x| matches!(x, Action::StartTurn { .. }))
    }

    #[test]
    fn a_kept_doubtful_transcript_is_a_turn_but_an_empty_one_is_a_miss() {
        // Words, low confidence: passed on.
        let a = follow_up_clip_kept(false, true, false, 0.34, "Okay.");
        assert!(starts_a_turn(&a), "{a:?}");
        // Nothing recognised: a normal miss (graded would have kept it).
        let a = follow_up_clip_kept(false, true, true, 0.9, "");
        assert!(!starts_a_turn(&a), "{a:?}");
        let a = follow_up_clip_kept(true, false, true, 0.9, "");
        assert!(starts_a_turn(&a), "{a:?}");
        // Both set: graded still keeps the empty one.
        let a = follow_up_clip_kept(true, true, true, 0.9, "");
        assert!(starts_a_turn(&a), "{a:?}");
        // Without either flag a doubtful transcript is rejected as before.
        let a = follow_up_clip_kept(false, false, false, 0.34, "Okay.");
        assert!(!starts_a_turn(&a), "{a:?}");
    }

    #[test]
    fn a_kept_transcript_still_ends_on_stop_or_goodbye_and_bare_thanks_is_a_turn() {
        for said in ["Goodbye.", "Stop."] {
            for confidence in [0.34, 0.95] {
                let a = follow_up_clip_kept(false, true, false, confidence, said);
                assert!(!starts_a_turn(&a), "{said} {confidence}: {a:?}");
                assert!(
                    a.contains(&Action::EndSession)
                        || a.iter().any(|x| matches!(x, Action::Cue(_))),
                    "{said} {confidence}: {a:?}"
                );
            }
        }
        for said in ["Thank you.", "Thanks"] {
            for confidence in [0.34, 0.95] {
                let a = follow_up_clip_kept(false, true, false, confidence, said);
                assert!(starts_a_turn(&a), "{said} {confidence}: {a:?}");
                assert!(!a.contains(&Action::EndSession));
            }
        }
        // A graded doubtful turn goes straight to the plugin, as it always did.
        let a = follow_up_clip_kept(true, false, false, 0.2, "Bye.");
        assert!(starts_a_turn(&a), "{a:?}");
        // Punctuation alone is not a word for a kept-doubtful plugin: a normal miss.
        let a = follow_up_clip_kept(false, true, false, 0.2, "...");
        assert!(!starts_a_turn(&a), "{a:?}");
    }

    /// The simulation up to the follow-up window being open (the reply has finished).
    fn in_a_follow_up_window() -> Sim {
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        s.at(5000, Event::JobFinished { job });
        s.at(5050, Event::CaptureStarted);
        s
    }

    fn nudge() -> Event {
        Event::FollowUpTimeout {
            nudge: Some("Take your time.".into()),
        }
    }

    #[test]
    fn a_nudge_is_spoken_once_and_the_window_opens_again() {
        let mut s = in_a_follow_up_window();
        let a = s.at(36_000, nudge());
        let job = s.job();
        assert!(
            a.contains(&Action::Speak {
                job,
                text: "Take your time.".into()
            }),
            "{a:?}"
        );
        assert!(!a.contains(&Action::EndSession));
        assert!(a.contains(&Action::DisarmFollowUpTimeout));
        assert!(matches!(s.m.phase, Phase::Responding { .. }));
        // When she has said it, the microphone opens and the window is armed again.
        let a = s.at(37_000, Event::JobFinished { job });
        assert!(a.contains(&Action::ArmFollowUpTimeout), "{a:?}");
        assert!(a.contains(&Action::ShowFollowUp), "{a:?}");
        assert!(matches!(s.m.phase, Phase::FollowUp { .. }));
        // The next silence ends as it always did, even with a nudge on offer.
        let a = s.at(67_000, nudge());
        assert!(a.contains(&Action::Cue(Cue::ListenStop)), "{a:?}");
        assert_eq!(s.m.phase, Phase::Idle);
    }

    #[test]
    fn without_a_nudge_the_timeout_ends_as_before() {
        let mut s = in_a_follow_up_window();
        let a = s.at(36_000, Event::FollowUpTimeout { nudge: None });
        assert_eq!(s.m.phase, Phase::Idle);
        assert!(a.contains(&Action::Cue(Cue::ListenStop)));
    }

    #[test]
    fn speaking_after_a_nudge_earns_a_new_nudge_later() {
        let mut s = in_a_follow_up_window();
        s.at(36_000, nudge());
        let job = s.job();
        s.at(37_000, Event::JobFinished { job });
        // They answer: a new turn, so the next quiet window nudges again.
        s.at(38_000, Event::SpeechStarted);
        s.at(38_600, Event::SpeechEnded);
        let job = s.job();
        s.at(
            38_610,
            Event::Captured {
                job,
                speech_ms: 600,
                silent_input: false,
            },
        );
        s.at(
            39_000,
            Event::Transcribed {
                patient: false,
                graded: false,
                keep_doubtful: true,
                job,
                empty: false,
                confidence: 0.9,
                text: "Okay.".into(),
            },
        );
        s.at(40_000, Event::JobFinished { job });
        s.at(40_050, Event::CaptureStarted);
        let a = s.at(70_000, nudge());
        assert!(a.iter().any(|x| matches!(x, Action::Speak { .. })), "{a:?}");
    }

    #[test]
    fn a_nudge_does_nothing_outside_a_follow_up_window() {
        let mut s = Sim::siri(AssistantMode::Wake);
        assert!(s.at(1_000, nudge()).is_empty());
        assert_eq!(s.m.phase, Phase::Idle);
    }

    #[test]
    fn an_ungraded_low_confidence_transcript_in_a_follow_up_window_is_still_rejected() {
        let a = follow_up_clip(false, false, 0.34);
        assert!(
            !a.iter().any(|x| matches!(x, Action::StartTurn { .. })),
            "{a:?}"
        );
        let a = follow_up_clip(false, true, 0.9);
        assert!(
            !a.iter().any(|x| matches!(x, Action::StartTurn { .. })),
            "{a:?}"
        );
    }

    #[test]
    fn silence_in_the_follow_up_window_goes_back_to_standby_with_the_done_cue() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        s.at(5000, Event::JobFinished { job });
        s.at(5050, Event::CaptureStarted);
        let a = s.at(11_000, Event::FollowUpTimeout { nudge: None });
        assert_eq!(
            a,
            vec![
                Action::DisarmFollowUpTimeout,
                Action::CancelCapture,
                Action::Cue(Cue::ListenStop),
                Action::Publish(AssistantState::Idle)
            ]
        );
        assert_eq!(s.m.phase, Phase::Idle);
        // A stray timeout later changes nothing.
        assert!(
            s.at(12_000, Event::FollowUpTimeout { nudge: None })
                .is_empty()
        );
    }

    #[test]
    fn a_follow_up_that_arrives_just_after_a_timeout_starts_a_new_conversation_only_via_wake() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        s.at(5000, Event::JobFinished { job });
        s.at(11_000, Event::FollowUpTimeout { nudge: None });
        // Speech events from the discarded microphone are ignored in standby.
        assert!(s.at(11_010, Event::SpeechStarted).is_empty());
        assert!(
            s.wake(12_000)
                .iter()
                .any(|a| matches!(a, Action::StartCapture { .. }))
        );
    }

    #[test]
    fn no_follow_up_when_it_is_switched_off_or_emily_is_off_or_setup_is_missing() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.m.policy.follow_up = Duration::ZERO;
        let job = s.through_a_reply();
        assert_eq!(
            s.at(5000, Event::JobFinished { job }),
            vec![Action::Publish(AssistantState::Idle)]
        );

        // Click mode follows up as well.
        let mut s = Sim::siri(AssistantMode::Click);
        s.input(0, Input::Toggle);
        s.at(5, Event::CaptureStarted);
        s.heard(100, "hello", 0.9);
        let job = s.job();
        assert_eq!(
            s.at(900, Event::JobFinished { job }),
            FOLLOW_UP_OPEN.to_vec()
        );

        // Switching off while the reply plays: no follow-up afterwards.
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        s.input(2000, Input::SetMode(AssistantMode::Off));
        assert_eq!(s.m.phase, Phase::Idle);
        assert!(s.at(2100, Event::JobFinished { job }).is_empty());
    }

    #[test]
    fn errors_and_notices_end_the_conversation_instead_of_following_up() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.wake(0);
        s.at(5, Event::CaptureStarted);
        s.at(
            50,
            Event::CaptureFailed {
                spoken: "no mic".into(),
            },
        );
        let job = s.job();
        assert_eq!(
            s.at(900, Event::JobFinished { job }),
            vec![Action::Publish(AssistantState::Idle)]
        );
    }

    #[test]
    fn a_microphone_that_cannot_reopen_for_a_follow_up_just_stands_by() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        s.at(5000, Event::JobFinished { job });
        let a = s.at(
            5010,
            Event::CaptureFailed {
                spoken: "no mic".into(),
            },
        );
        assert_eq!(a.last(), Some(&Action::Publish(AssistantState::Idle)));
        assert!(!a.iter().any(|x| matches!(x, Action::Speak { .. })));
        assert_eq!(s.m.phase, Phase::Idle);
    }

    #[test]
    fn stop_ends_the_conversation_without_asking_the_model() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.wake(0);
        s.at(5, Event::CaptureStarted);
        let a = s.heard(100, "Stop.", 0.9);
        assert_eq!(
            a,
            vec![
                Action::EndSession,
                Action::Cue(Cue::ListenStop),
                Action::Publish(AssistantState::Idle)
            ]
        );
        assert_eq!(s.m.phase, Phase::Idle);
    }

    #[test]
    fn thanks_gets_a_youre_welcome_and_then_standby() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.wake(0);
        s.at(5, Event::CaptureStarted);
        let a = s.heard(100, "Thank you!", 0.9);
        let job = s.job();
        assert_eq!(
            a,
            vec![
                Action::EndSession,
                Action::Publish(AssistantState::Speaking),
                Action::Speak {
                    job,
                    text: errors::say(Msg::Welcome)
                }
            ]
        );
        assert!(!a.iter().any(|x| matches!(x, Action::StartTurn { .. })));
        // No follow-up window after that: it is over.
        assert_eq!(
            s.at(900, Event::JobFinished { job }),
            vec![Action::Publish(AssistantState::Idle)]
        );
    }

    #[test]
    fn only_the_whole_utterance_counts_as_an_end_phrase() {
        for text in [
            "stop the timer",
            "thanks for that, what about Paris",
            "cancel my 3pm",
        ] {
            let mut s = Sim::siri(AssistantMode::Wake);
            s.wake(0);
            s.at(5, Event::CaptureStarted);
            let a = s.heard(100, text, 0.9);
            assert!(
                a.iter().any(|x| matches!(x, Action::StartTurn { .. })),
                "{text}"
            );
            assert!(!a.contains(&Action::EndSession), "{text}");
        }
    }

    #[test]
    fn end_phrases_work_in_a_follow_up_and_with_the_assistants_name() {
        for text in ["Hey Emily, stop", "okay thanks Emily", "That's all."] {
            let mut s = Sim::siri(AssistantMode::Wake);
            let job = s.through_a_reply();
            s.at(5000, Event::JobFinished { job });
            s.at(5050, Event::CaptureStarted);
            s.at(6000, Event::SpeechStarted);
            let job = {
                s.at(6500, Event::SpeechEnded);
                s.job()
            };
            s.at(
                6510,
                Event::Captured {
                    job,
                    speech_ms: 700,
                    silent_input: false,
                },
            );
            let a = s.at(
                6900,
                Event::Transcribed {
                    patient: false,
                    graded: false,
                    keep_doubtful: false,
                    job,
                    empty: false,
                    confidence: 0.9,
                    text: text.into(),
                },
            );
            assert!(a.contains(&Action::EndSession), "{text}");
            assert!(
                !a.iter().any(|x| matches!(x, Action::StartTurn { .. })),
                "{text}"
            );
        }
    }

    #[test]
    fn a_low_confidence_end_phrase_is_not_taken_as_one() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.wake(0);
        s.at(5, Event::CaptureStarted);
        let a = s.heard(100, "stop", 0.1);
        assert!(
            a.iter()
                .any(|x| matches!(x, Action::Speak { text, .. } if *text == didnt_catch()))
        );
        assert!(!a.contains(&Action::EndSession));
    }

    #[test]
    fn a_cough_in_the_follow_up_window_is_ignored_once_then_gives_up() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        s.at(5000, Event::JobFinished { job });
        s.at(5050, Event::CaptureStarted);
        s.at(6000, Event::SpeechStarted);
        s.at(6100, Event::SpeechEnded);
        let job = s.job();
        // Too little speech to be words.
        let a = s.at(
            6110,
            Event::Captured {
                job,
                speech_ms: 100,
                silent_input: false,
            },
        );
        assert_eq!(a, FOLLOW_UP_OPEN.to_vec(), "listening again, silently");
        assert!(matches!(s.m.phase, Phase::FollowUp { .. }));

        // A second false start ends it, with the soft cue.
        s.at(6200, Event::CaptureStarted);
        s.at(7000, Event::SpeechStarted);
        s.at(7100, Event::SpeechEnded);
        let job = s.job();
        let a = s.at(
            7110,
            Event::Captured {
                job,
                speech_ms: 100,
                silent_input: false,
            },
        );
        assert_eq!(
            a,
            vec![
                Action::Cue(Cue::Cancelled),
                Action::Publish(AssistantState::Idle)
            ]
        );
        assert_eq!(s.m.phase, Phase::Idle);
    }

    #[test]
    fn not_catching_the_first_request_asks_again_and_keeps_listening() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.wake(0);
        s.at(5, Event::CaptureStarted);
        let a = s.heard(100, "", 0.0);
        let job = s.job();
        assert!(a.contains(&Action::Speak {
            job,
            text: didnt_catch()
        }));
        // After the apology the microphone opens again...
        assert_eq!(
            s.at(900, Event::JobFinished { job }),
            FOLLOW_UP_OPEN.to_vec()
        );
        // ...a second miss in a row apologises again and keeps listening...
        s.at(950, Event::CaptureStarted);
        s.heard(1000, "", 0.0);
        let job = s.job();
        assert_eq!(
            s.at(1900, Event::JobFinished { job }),
            FOLLOW_UP_OPEN.to_vec()
        );
        // ...and a third ends the conversation after its apology.
        s.at(1950, Event::CaptureStarted);
        s.heard(2000, "", 0.0);
        let job = s.job();
        assert_eq!(
            s.at(2900, Event::JobFinished { job }),
            vec![Action::Publish(AssistantState::Idle)]
        );
    }

    #[test]
    fn a_successful_turn_resets_the_miss_count() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.wake(0);
        s.at(5, Event::CaptureStarted);
        s.heard(100, "", 0.0);
        let job = s.job();
        s.at(900, Event::JobFinished { job });
        s.at(950, Event::CaptureStarted);
        s.heard(1000, "what time is it", 0.9);
        let job = s.job();
        s.at(2000, Event::JobFinished { job });
        s.at(2050, Event::CaptureStarted);
        // One miss after a good turn is forgiven again: no apology, just listening.
        let a = s.heard(3000, "", 0.0);
        assert_eq!(a, FOLLOW_UP_OPEN.to_vec());
    }

    #[test]
    fn the_hotkey_during_the_follow_up_window_records_without_reopening_the_microphone() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.m.policy.mode = HotkeyMode::Hold;
        let job = s.through_a_reply();
        s.at(5000, Event::JobFinished { job });
        s.at(5050, Event::CaptureStarted);
        let a = s.input(6000, Input::HotkeyDown);
        assert_eq!(
            a,
            vec![
                Action::DisarmFollowUpTimeout,
                Action::Cue(Cue::ListenStart),
                Action::WarmProvider,
                Action::Publish(AssistantState::Listening)
            ]
        );
        assert!(matches!(s.m.phase, Phase::Listening { hold: true, .. }));
        // Releasing after a real hold finishes it.
        let a = s.input(7500, Input::HotkeyUp);
        assert!(matches!(a.as_slice(), [.., Action::FinishCapture { .. }]));
    }

    #[test]
    fn a_press_before_the_microphone_has_opened_waits_for_it() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        s.at(5000, Event::JobFinished { job });
        let a = s.input(5010, Input::Toggle);
        assert_eq!(
            a,
            vec![Action::DisarmFollowUpTimeout, Action::ArmNoSpeechTimeout]
        );
        assert!(matches!(s.m.phase, Phase::Listening { hold: false, .. }));
        // The cue and display come when the microphone is up.
        assert_eq!(
            s.at(5060, Event::CaptureStarted),
            vec![
                Action::Cue(Cue::ListenStart),
                Action::WarmProvider,
                Action::Publish(AssistantState::Listening)
            ]
        );
    }

    #[test]
    fn clicking_during_the_follow_up_window_ends_the_conversation() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        s.at(5000, Event::JobFinished { job });
        s.at(5050, Event::CaptureStarted);
        let a = s.input(6000, Input::Cancel);
        assert_eq!(
            a,
            vec![
                Action::DisarmFollowUpTimeout,
                Action::CancelCapture,
                Action::Cue(Cue::Cancelled),
                Action::Publish(AssistantState::Idle)
            ]
        );
        assert_eq!(s.m.phase, Phase::Idle);
    }

    #[test]
    fn clicking_while_replying_stops_everything() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        let a = s.input(2000, Input::Cancel);
        assert_eq!(
            a,
            vec![Action::CancelJob, Action::Publish(AssistantState::Idle)]
        );
        assert_eq!(s.m.phase, Phase::Idle);
    }

    #[test]
    fn shutdown_and_reload_in_the_follow_up_window() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        s.at(5000, Event::JobFinished { job });
        let a = s.input(5100, Input::ReloadConfig);
        assert_eq!(a, vec![Action::Reload]);
        let a = s.input(5200, Input::Shutdown);
        assert_eq!(
            a,
            vec![
                Action::DisarmFollowUpTimeout,
                Action::CancelCapture,
                Action::Shutdown
            ]
        );
        assert_eq!(s.m.phase, Phase::ShuttingDown);
    }

    #[test]
    fn changing_the_mode_is_applied_and_remembered() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let a = s.input(0, Input::SetMode(AssistantMode::Click));
        assert_eq!(a, vec![Action::SetMode(AssistantMode::Click)]);
        assert_eq!(s.m.policy.assistant, AssistantMode::Click);
        // The wake word no longer works, the click still does.
        assert!(s.wake(10).is_empty());
        assert!(
            s.input(20, Input::Toggle)
                .contains(&Action::StartCapture { preroll_from: None })
        );
    }

    #[test]
    fn choosing_the_current_mode_does_nothing() {
        let mut s = Sim::siri(AssistantMode::Wake);
        assert!(s.input(0, Input::SetMode(AssistantMode::Wake)).is_empty());
    }

    #[test]
    fn turning_emily_off_ends_what_is_going_on_quietly() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.wake(0);
        s.at(5, Event::CaptureStarted);
        let a = s.input(50, Input::SetMode(AssistantMode::Off));
        assert_eq!(
            a,
            vec![
                Action::SetMode(AssistantMode::Off),
                Action::DisarmNoSpeechTimeout,
                Action::CancelCapture,
                Action::Publish(AssistantState::Idle)
            ],
            "no cancel blip when switching off"
        );
        assert_eq!(s.m.phase, Phase::Idle);

        // From standby it just refreshes the display.
        let mut s = Sim::siri(AssistantMode::Click);
        assert_eq!(
            s.input(0, Input::SetMode(AssistantMode::Off)),
            vec![
                Action::SetMode(AssistantMode::Off),
                Action::Publish(AssistantState::Idle)
            ]
        );

        // While replying, the audio stops.
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        let a = s.input(2000, Input::SetMode(AssistantMode::Off));
        assert!(a.contains(&Action::CancelJob));
    }

    #[test]
    fn nothing_starts_a_conversation_while_emily_is_off() {
        let mut s = Sim::siri(AssistantMode::Off);
        for input in [Input::HotkeyDown, Input::Toggle] {
            let a = s.input(0, input);
            assert!(
                matches!(a.as_slice(), [Action::Notify(m)] if m.contains("off")),
                "{a:?}"
            );
            assert_eq!(s.m.phase, Phase::Idle);
        }
        assert!(s.wake(10).is_empty());
        // The menu still brings it back.
        s.input(20, Input::SetMode(AssistantMode::Click));
        assert!(
            s.input(30, Input::Toggle)
                .contains(&Action::StartCapture { preroll_from: None })
        );
    }

    #[test]
    fn the_wake_word_detector_follows_the_phase() {
        let mut s = Sim::siri(AssistantMode::Wake);
        assert_eq!(wake_desire(&s.m), WakeDesire::Active, "standing by");
        s.wake(0);
        assert_eq!(wake_desire(&s.m), WakeDesire::Paused, "recording");
        s.at(5, Event::CaptureStarted);
        s.at(100, Event::SpeechStarted);
        s.at(200, Event::SpeechEnded);
        assert_eq!(wake_desire(&s.m), WakeDesire::Paused, "finishing");
        let job = s.job();
        s.at(
            210,
            Event::Captured {
                job,
                speech_ms: 900,
                silent_input: false,
            },
        );
        assert_eq!(wake_desire(&s.m), WakeDesire::Paused, "transcribing");
        s.at(
            300,
            Event::Transcribed {
                patient: false,
                graded: false,
                keep_doubtful: false,
                job,
                empty: false,
                confidence: 0.9,
                text: "hi".into(),
            },
        );
        assert_eq!(wake_desire(&s.m), WakeDesire::Active, "thinking");
        s.at(
            400,
            Event::JobProgress {
                job,
                state: AssistantState::Speaking,
            },
        );
        assert_eq!(wake_desire(&s.m), WakeDesire::Active, "speaking");
        s.at(5000, Event::JobFinished { job });
        assert_eq!(
            wake_desire(&s.m),
            WakeDesire::Paused,
            "follow-up: detections are ignored, so the detector does not decode"
        );
        s.at(5010, Event::SpeechStarted);
        assert_eq!(wake_desire(&s.m), WakeDesire::Paused, "recording again");
        s.input(5020, Input::Shutdown);
        assert_eq!(wake_desire(&s.m), WakeDesire::Off, "shutting down");
    }

    #[test]
    fn the_wake_word_detector_runs_only_in_wake_mode_with_setup_complete() {
        for mode in [AssistantMode::Click, AssistantMode::Off] {
            let s = Sim::siri(mode);
            assert_eq!(wake_desire(&s.m), WakeDesire::Off, "{mode:?}");
        }
        let mut s = Sim::siri(AssistantMode::Wake);
        s.m.policy.setup_hint = Some("I need an API key.".into());
        assert_eq!(wake_desire(&s.m), WakeDesire::Off);
        // Changing the mode from the menu switches it on and off.
        let mut s = Sim::siri(AssistantMode::Click);
        s.input(0, Input::SetMode(AssistantMode::Wake));
        assert_eq!(wake_desire(&s.m), WakeDesire::Active);
        s.input(10, Input::SetMode(AssistantMode::Off));
        assert_eq!(wake_desire(&s.m), WakeDesire::Off);
    }

    #[test]
    fn muting_stops_the_wake_word_but_not_the_hotkey() {
        let mut s = Sim::siri(AssistantMode::Wake);
        assert_eq!(wake_desire(&s.m), WakeDesire::Active);
        assert!(s.input(0, Input::Mute(true)).is_empty());
        assert_eq!(wake_desire(&s.m), WakeDesire::Off);
        assert!(
            !s.input(10, Input::Toggle).is_empty(),
            "a click still talks"
        );
        s.input(20, Input::Cancel);
        s.input(30, Input::Mute(false));
        assert_eq!(wake_desire(&s.m), WakeDesire::Active);
    }

    #[test]
    fn a_missing_component_is_explained_after_the_wake_word_without_listening() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.m.policy.setup_hint = Some("I need a speech model. Run emily setup.".into());
        let a = s.wake(0);
        assert!(matches!(a.last(), Some(Action::Speak { .. })));
        let job = s.job();
        // And nothing follows it.
        assert_eq!(
            s.at(900, Event::JobFinished { job }),
            vec![Action::Publish(AssistantState::Idle)]
        );
    }

    // ---- follow-up limits, confidence, training --------------------------------------

    impl Sim {
        /// The follow-up window is open (`through_a_reply` then the reply ends) at `ms`.
        fn open_follow_up(&mut self, ms: u64) {
            let job = self.job();
            self.at(ms, Event::JobFinished { job });
            self.at(ms + 5, Event::CaptureStarted);
        }

        /// The user speaks inside the open follow-up window and `text` is transcribed.
        fn follow_up_says(&mut self, ms: u64, text: &str, confidence: f32) -> Vec<Action> {
            self.at(ms, Event::SpeechStarted);
            self.at(ms + 400, Event::SpeechEnded);
            let job = self.job();
            self.at(
                ms + 410,
                Event::Captured {
                    job,
                    speech_ms: 900,
                    silent_input: false,
                },
            );
            self.at(
                ms + 800,
                Event::Transcribed {
                    patient: false,
                    graded: false,
                    keep_doubtful: false,
                    job,
                    empty: text.is_empty(),
                    confidence,
                    text: text.into(),
                },
            )
        }
    }

    #[test]
    fn follow_ups_in_a_row_are_capped_by_the_policy() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.m.policy.max_follow_ups = 3;
        s.through_a_reply();
        let mut ms = 5000;
        for turn in 1..=3 {
            s.open_follow_up(ms);
            assert!(matches!(s.m.phase, Phase::FollowUp { .. }), "window {turn}");
            let a = s.follow_up_says(ms + 500, "and what about tomorrow", 0.9);
            assert!(a.iter().any(|x| matches!(x, Action::StartTurn { .. })));
            ms += 5000;
        }
        // The third follow-up has been answered: no fourth window.
        let job = s.job();
        let a = s.at(ms, Event::JobFinished { job });
        assert_eq!(a, vec![Action::Publish(AssistantState::Idle)]);
        assert_eq!(s.m.phase, Phase::Idle);
        assert!(!a.iter().any(|x| matches!(x, Action::StartCapture { .. })));
    }

    #[test]
    fn a_new_wake_word_or_click_starts_the_follow_up_count_afresh() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.m.policy.max_follow_ups = 1;
        s.through_a_reply();
        s.open_follow_up(5000);
        s.follow_up_says(5500, "one more", 0.9);
        let job = s.job();
        assert!(
            !s.at(9000, Event::JobFinished { job })
                .iter()
                .any(|x| matches!(x, Action::StartCapture { .. })),
            "the one allowed follow-up is used up"
        );
        // A new conversation by the wake word gets its allowance back.
        s.wake(10_000);
        s.at(10_005, Event::CaptureStarted);
        s.heard(10_100, "hello again", 0.9);
        let job = s.job();
        let a = s.at(12_000, Event::JobFinished { job });
        assert!(
            a.iter().any(|x| matches!(x, Action::StartCapture { .. })),
            "{a:?}"
        );

        // Pressing the hotkey inside a window is a deliberate request, not a chain.
        let mut s = Sim::siri(AssistantMode::Wake);
        s.m.policy.max_follow_ups = 1;
        s.through_a_reply();
        s.open_follow_up(5000);
        s.input(5100, Input::Toggle);
        s.at(5200, Event::SpeechStarted);
        s.at(5600, Event::SpeechEnded);
        let job = s.job();
        s.at(
            5610,
            Event::Captured {
                job,
                speech_ms: 800,
                silent_input: false,
            },
        );
        s.at(
            5900,
            Event::Transcribed {
                patient: false,
                graded: false,
                keep_doubtful: false,
                job,
                empty: false,
                confidence: 0.9,
                text: "pressed".into(),
            },
        );
        let a = s.at(8000, Event::JobFinished { job });
        assert!(
            a.iter().any(|x| matches!(x, Action::StartCapture { .. })),
            "{a:?}"
        );
    }

    #[test]
    fn a_limit_of_zero_means_follow_ups_never_run_out() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.m.policy.max_follow_ups = 0;
        s.through_a_reply();
        let mut ms = 5000;
        for turn in 1..=10 {
            s.open_follow_up(ms);
            assert!(matches!(s.m.phase, Phase::FollowUp { .. }), "window {turn}");
            let a = s.follow_up_says(ms + 500, "and another thing", 0.9);
            assert!(a.iter().any(|x| matches!(x, Action::StartTurn { .. })));
            ms += 5000;
        }
        let job = s.job();
        let a = s.at(ms, Event::JobFinished { job });
        assert!(
            a.iter().any(|x| matches!(x, Action::StartCapture { .. })),
            "a window after the tenth follow-up too: {a:?}"
        );
    }

    #[test]
    fn no_follow_up_window_at_all_when_follow_up_secs_is_zero() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.m.policy.follow_up = Duration::ZERO;
        let job = s.through_a_reply();
        let a = s.at(5000, Event::JobFinished { job });
        assert_eq!(a, vec![Action::Publish(AssistantState::Idle)]);
    }

    #[test]
    fn follow_up_speech_needs_a_confident_transcript() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        s.open_follow_up(5000);
        // 0.5 is fine for a request that began with the wake word (min 0.25) but not here.
        let a = s.follow_up_says(5500, "background chatter", 0.4);
        assert!(
            !a.iter().any(|x| matches!(x, Action::StartTurn { .. })),
            "{a:?}"
        );
        // The first such miss is silent: the window reopens.
        assert!(
            matches!(s.m.phase, Phase::FollowUp { .. }),
            "{:?}",
            s.m.phase
        );
        assert!(a.contains(&Action::ArmFollowUpTimeout));

        // At the threshold it goes through.
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        s.open_follow_up(5000);
        let a = s.follow_up_says(5500, "what about tomorrow", FOLLOW_UP_MIN_CONFIDENCE);
        assert!(
            a.iter().any(|x| matches!(x, Action::StartTurn { .. })),
            "{a:?}"
        );
    }

    #[test]
    fn another_voice_in_a_follow_up_is_a_quiet_miss_that_counts() {
        // The voice gate threw the speech out: the capture reports no speech at all.
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        s.open_follow_up(5000);
        let mut all = Vec::new();
        for (ms, expect_misses) in [(5500, 1), (7000, 2)] {
            s.at(ms, Event::SpeechStarted);
            s.at(ms + 400, Event::SpeechEnded);
            let job = s.job();
            all.extend(s.at(
                ms + 410,
                Event::Captured {
                    job,
                    speech_ms: 0,
                    silent_input: false,
                },
            ));
            if expect_misses == 1 {
                assert_eq!(s.m.misses, 1);
                assert!(
                    matches!(s.m.phase, Phase::FollowUp { .. }),
                    "{:?}",
                    s.m.phase
                );
                s.at(ms + 600, Event::CaptureStarted);
            } else {
                // The second one ends the conversation quietly (soft cue, no apology).
                assert_eq!(s.m.phase, Phase::Idle);
            }
        }
        assert!(
            !all.iter().any(|x| matches!(x, Action::Speak { .. })),
            "Emily says nothing: {all:?}"
        );
    }

    #[test]
    fn a_follow_up_miss_counts_towards_giving_up() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        s.open_follow_up(5000);
        s.follow_up_says(5500, "tv noise", 0.4);
        s.at(6000, Event::CaptureStarted);
        // The second weak transcript says it did not catch that but keeps listening.
        let a = s.follow_up_says(6500, "more tv noise", 0.4);
        assert!(
            a.iter().any(|x| matches!(x, Action::Speak { .. })),
            "it says it did not catch that: {a:?}"
        );
        let notice = s.job();
        s.at(9000, Event::JobFinished { job: notice });
        assert!(
            matches!(s.m.phase, Phase::FollowUp { .. }),
            "two misses do not end it: {:?}",
            s.m.phase
        );
        // The third gives up.
        s.at(9500, Event::CaptureStarted);
        let a = s.follow_up_says(10_000, "even more tv noise", 0.4);
        assert!(a.iter().any(|x| matches!(x, Action::Speak { .. })), "{a:?}");
        let notice = s.job();
        s.at(12_000, Event::JobFinished { job: notice });
        // MAX_MISSES reached: standby, no new window.
        assert_eq!(s.m.phase, Phase::Idle);
    }

    #[test]
    fn the_first_request_after_the_wake_word_is_not_held_to_the_follow_up_confidence() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.wake(0);
        s.at(5, Event::CaptureStarted);
        let a = s.heard(100, "what time is it", 0.4);
        assert!(
            a.iter().any(|x| matches!(x, Action::StartTurn { .. })),
            "{a:?}"
        );
    }

    #[test]
    fn the_wake_word_is_ignored_in_the_follow_up_window_and_the_detector_is_paused() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        s.open_follow_up(5000);
        assert_eq!(wake_desire(&s.m), WakeDesire::Paused);
        let before = s.m.clone();
        for kind in [WakeKind::Wake, WakeKind::Stop] {
            assert!(s.wake_with(5100, kind, false).is_empty());
        }
        assert_eq!(s.m, before);
    }

    #[test]
    fn training_the_wake_word_takes_over_until_it_finishes() {
        let mut s = Sim::siri(AssistantMode::Wake);
        assert_eq!(s.input(0, Input::TrainWake), vec![Action::StartTraining]);
        assert_eq!(s.m.phase, Phase::Training);
        assert_eq!(
            wake_desire(&s.m),
            WakeDesire::Paused,
            "it must not hear itself"
        );
        // Nothing else starts while it runs.
        assert!(s.wake(10).is_empty());
        assert!(s.input(20, Input::Toggle).is_empty());
        assert!(s.input(30, Input::HotkeyDown).is_empty());
        assert!(matches!(
            s.input(40, Input::TrainWake).as_slice(),
            [Action::Notify(_)]
        ));
        // It ends back in standby.
        assert_eq!(
            s.at(5000, Event::TrainingFinished),
            vec![Action::Publish(AssistantState::Idle)]
        );
        assert_eq!(s.m.phase, Phase::Idle);
    }

    #[test]
    fn training_can_be_cancelled_and_does_not_outlive_shutdown() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.input(0, Input::TrainWake);
        assert_eq!(
            s.input(100, Input::Cancel),
            vec![
                Action::CancelTraining,
                Action::Publish(AssistantState::Idle)
            ]
        );
        assert_eq!(s.m.phase, Phase::Idle);
        // A late "finished" from the cancelled run is harmless.
        assert!(s.at(200, Event::TrainingFinished).is_empty());

        let mut s = Sim::siri(AssistantMode::Wake);
        s.input(0, Input::TrainWake);
        let a = s.input(10, Input::Shutdown);
        assert!(a.contains(&Action::CancelTraining) && a.contains(&Action::Shutdown));
        // Busy phases refuse to start it.
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        assert!(matches!(
            s.input(2000, Input::TrainWake).as_slice(),
            [Action::Notify(_)]
        ));
        assert!(matches!(s.m.phase, Phase::Responding { .. }));
    }

    // ---- background task announcements --------------------------------------------------------

    #[test]
    fn a_fired_timer_is_announced_in_standby_with_a_cue_and_queued_in_a_conversation() {
        let ring = |text: &str| Event::Announce {
            text: text.into(),
            attention: true,
        };
        let mut s = Sim::siri(AssistantMode::Wake);
        let a = s.at(1000, ring("Your pasta timer is done."));
        assert_eq!(speak_text(&a), Some("Your pasta timer is done."));
        assert_eq!(a[0], Action::Cue(Cue::ListenStart));
        assert!(matches!(
            s.m.phase,
            Phase::Responding { speaking: true, .. }
        ));

        // Mid-reply it waits and is said right after, still with its cue.
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        let a = s.at(1500, ring("It's 7:00 AM, your alarm."));
        assert!(a.is_empty(), "{a:?}");
        assert_eq!(s.m.queued_announcements(), 1);
        let a = s.at(5000, Event::JobFinished { job });
        assert_eq!(speak_text(&a), Some("It's 7:00 AM, your alarm."));
        assert!(a.contains(&Action::Cue(Cue::ListenStart)));
        assert_eq!(s.m.queued_announcements(), 0);

        // Off: nothing is spoken or queued.
        let mut s = Sim::siri(AssistantMode::Off);
        assert!(s.at(0, ring("Your timer is done.")).is_empty());
        assert_eq!(s.m.queued_announcements(), 0);
    }

    fn task_done(title: &str, summary: &str) -> Event {
        Event::TaskFinished {
            title: title.into(),
            outcome: JobOutcome::Done,
            summary: summary.into(),
        }
    }

    const CHESS_READY: &str = "Your chess program is ready. I wrote chess dot py.";

    fn speak_text(actions: &[Action]) -> Option<&str> {
        actions.iter().find_map(|a| match a {
            Action::Speak { text, .. } => Some(text.as_str()),
            _ => None,
        })
    }

    #[test]
    fn a_finished_task_is_announced_in_standby_and_opens_the_follow_up_window() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let a = s.at(1000, task_done("chess program", "I wrote chess dot py."));
        assert_eq!(speak_text(&a), Some(CHESS_READY));
        assert_eq!(a[0], Action::Publish(AssistantState::Speaking));
        assert!(matches!(
            s.m.phase,
            Phase::Responding { speaking: true, .. }
        ));
        assert_eq!(s.m.queued_announcements(), 0);
        // When the announcement is over the microphone opens so the user can answer.
        let job = s.job();
        let a = s.at(6000, Event::JobFinished { job });
        assert_eq!(a, FOLLOW_UP_OPEN.to_vec());
        assert_eq!(s.m.phase, Phase::FollowUp { opened: false });
    }

    #[test]
    fn unfinished_and_failed_tasks_are_announced_honestly_and_cancelled_ones_are_not() {
        let event = |outcome, summary: &str| Event::TaskFinished {
            title: "report".into(),
            outcome,
            summary: summary.into(),
        };
        let mut s = Sim::siri(AssistantMode::Wake);
        let a = s.at(
            0,
            event(
                JobOutcome::Unfinished,
                "I created a.md in your workspace folder.",
            ),
        );
        assert_eq!(
            speak_text(&a),
            Some("Your report isn't finished. I created a.md in your workspace folder.")
        );
        // A failure does not read out the error.
        let mut s = Sim::siri(AssistantMode::Wake);
        let a = s.at(0, event(JobOutcome::Failed, "http 500 {\"error\": ...}"));
        assert_eq!(
            speak_text(&a),
            Some("Sorry, I couldn't finish your report.")
        );
        // The user asked for the cancellation: nothing to announce.
        let mut s = Sim::siri(AssistantMode::Wake);
        assert!(
            s.at(0, event(JobOutcome::Cancelled, "cancelled"))
                .is_empty()
        );
        assert_eq!(s.m.phase, Phase::Idle);
        assert_eq!(s.m.queued_announcements(), 0);
    }

    #[test]
    fn a_finished_task_waits_while_emily_is_speaking_and_is_said_right_after() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        assert!(matches!(
            s.m.phase,
            Phase::Responding { speaking: true, .. }
        ));
        // Mid-reply: nothing changes, nothing is said, the reply is not interrupted.
        let a = s.at(1500, task_done("chess program", "I wrote chess dot py."));
        assert!(a.is_empty(), "{a:?}");
        assert_eq!(s.m.queued_announcements(), 1);
        assert_eq!(
            s.m.phase,
            Phase::Responding {
                job,
                speaking: true
            }
        );
        // The reply ends: the announcement follows at once, before the microphone reopens.
        let a = s.at(5000, Event::JobFinished { job });
        assert_eq!(speak_text(&a), Some(CHESS_READY));
        assert!(!a.contains(&Action::StartCapture { preroll_from: None }));
        assert_eq!(s.m.queued_announcements(), 0);
        // And only then does the follow-up window open.
        let job = s.job();
        assert_ne!(job, 0);
        let a = s.at(9000, Event::JobFinished { job });
        assert_eq!(a, FOLLOW_UP_OPEN.to_vec());
    }

    #[test]
    fn a_finished_task_waits_while_the_user_is_being_heard() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.wake(0);
        s.at(5, Event::CaptureStarted);
        assert!(matches!(s.m.phase, Phase::Listening { .. }));
        let a = s.at(50, task_done("chess program", "I wrote chess dot py."));
        assert!(a.is_empty(), "{a:?}");
        assert!(matches!(s.m.phase, Phase::Listening { .. }));
        // The user's request is handled normally...
        s.heard(100, "what time is it", 0.9);
        let job = s.job();
        s.at(
            1000,
            Event::JobProgress {
                job,
                state: AssistantState::Speaking,
            },
        );
        assert_eq!(s.m.queued_announcements(), 1);
        // ...and the announcement comes after its reply.
        let a = s.at(3000, Event::JobFinished { job });
        assert_eq!(speak_text(&a), Some(CHESS_READY));
    }

    #[test]
    fn a_finished_task_waits_during_the_follow_up_window_and_transcription() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        s.open_follow_up(5000);
        assert!(s.at(5100, task_done("chess program", "Done.")).is_empty());
        assert_eq!(s.m.phase, Phase::FollowUp { opened: true });
        // Silence ends the window: now it is said.
        let a = s.at(11_000, Event::FollowUpTimeout { nudge: None });
        assert_eq!(speak_text(&a), Some("Your chess program is ready. Done."));

        // While transcribing.
        let mut s = Sim::siri(AssistantMode::Wake);
        s.wake(0);
        s.at(5, Event::CaptureStarted);
        s.at(100, Event::SpeechStarted);
        s.at(110, Event::SpeechEnded);
        let job = s.job();
        s.at(
            120,
            Event::Captured {
                job,
                speech_ms: 1200,
                silent_input: false,
            },
        );
        assert!(matches!(s.m.phase, Phase::Transcribing { .. }));
        assert!(s.at(130, task_done("chess program", "Done.")).is_empty());
        assert_eq!(s.m.queued_announcements(), 1);
    }

    #[test]
    fn announcements_are_spoken_one_at_a_time_in_order() {
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        s.at(1500, task_done("first", "One."));
        s.at(1600, task_done("second", "Two."));
        let a = s.at(5000, Event::JobFinished { job });
        assert_eq!(speak_text(&a), Some("Your first is ready. One."));
        let job = s.job();
        let a = s.at(8000, Event::JobFinished { job });
        assert_eq!(speak_text(&a), Some("Your second is ready. Two."));
        let job = s.job();
        let a = s.at(11_000, Event::JobFinished { job });
        assert_eq!(a, FOLLOW_UP_OPEN.to_vec());
    }

    #[test]
    fn the_queue_is_bounded() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        for i in 0..MAX_QUEUED_ANNOUNCEMENTS + 3 {
            s.at(1500 + i as u64, task_done(&format!("task {i}"), "Done."));
        }
        assert_eq!(s.m.queued_announcements(), MAX_QUEUED_ANNOUNCEMENTS);
    }

    #[test]
    fn the_wake_word_does_not_cancel_the_task_and_does_not_lose_its_announcement() {
        // Standing by: "Hey Emily" starts a conversation; nothing else happens.
        let mut s = Sim::siri(AssistantMode::Wake);
        let a = s.wake(0);
        assert!(!a.contains(&Action::CancelJob));
        assert!(a.iter().all(|x| !matches!(x, Action::Speak { .. })));

        // While a reply is playing it interrupts the reply (the turn), but the finished task is
        // neither cancelled (there is no action that could) nor forgotten.
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        s.at(1500, task_done("chess program", "I wrote chess dot py."));
        let a = s.wake(2000);
        assert_eq!(a[0], Action::CancelJob);
        assert!(
            a.iter()
                .all(|x| !matches!(x, Action::Speak { .. } | Action::Shutdown))
        );
        assert!(matches!(s.m.phase, Phase::Listening { .. }));
        assert_eq!(s.m.queued_announcements(), 1);
        // The new conversation runs; the announcement comes after its reply.
        s.at(2005, Event::CaptureStarted);
        s.heard(2100, "and the weather", 0.9);
        let job = s.job();
        let a = s.at(4000, Event::JobFinished { job });
        assert_eq!(speak_text(&a), Some(CHESS_READY));
    }

    #[test]
    fn emily_stop_is_followed_by_quiet_until_the_next_idle_tick() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        s.at(1500, task_done("chess program", "I wrote chess dot py."));
        let a = s.wake_with(2000, WakeKind::Stop, false);
        assert_eq!(a[0], Action::CancelJob);
        assert!(a.iter().all(|x| !matches!(x, Action::Speak { .. })));
        assert_eq!(s.m.phase, Phase::Idle);
        // The queue is picked up by the idle housekeeping.
        let a = s.at(30_000, Event::Tick);
        assert_eq!(speak_text(&a), Some(CHESS_READY));
    }

    #[test]
    fn nothing_is_announced_when_emily_is_off_and_nothing_is_kept() {
        let mut s = Sim::siri(AssistantMode::Off);
        assert!(s.at(0, task_done("chess program", "Done.")).is_empty());
        assert_eq!(s.m.queued_announcements(), 0);
        assert_eq!(s.m.phase, Phase::Idle);
        // Switching Emily off with one waiting stops it being spoken.
        let mut s = Sim::siri(AssistantMode::Wake);
        let job = s.through_a_reply();
        s.at(1500, task_done("chess program", "Done."));
        s.input(2000, Input::SetMode(AssistantMode::Off));
        assert!(s.at(2100, Event::JobFinished { job }).is_empty());
        assert!(
            s.at(30_000, Event::Tick)
                .iter()
                .all(|a| !matches!(a, Action::Speak { .. }))
        );
    }

    #[test]
    fn announcements_work_without_follow_ups_and_stop_at_shutdown() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.m.policy.follow_up = Duration::ZERO;
        let a = s.at(0, task_done("chess program", "Done."));
        assert!(speak_text(&a).is_some());
        let job = s.job();
        assert_eq!(
            s.at(5000, Event::JobFinished { job }),
            vec![Action::Publish(AssistantState::Idle)]
        );
        // After shutdown everything is ignored.
        let mut s = Sim::siri(AssistantMode::Wake);
        s.input(0, Input::Shutdown);
        assert!(s.at(10, task_done("chess program", "Done.")).is_empty());
    }

    #[test]
    fn long_summaries_are_capped_and_flattened() {
        let long = format!("Line one.\n\n{}", "word ".repeat(400));
        let text = announcement("report", JobOutcome::Done, &long).unwrap();
        // Whole sentences only: the endless second one is left for the notification.
        assert_eq!(
            text,
            format!("Your report is ready. Line one. {MORE_IN_NOTIFICATION}")
        );
        // One endless sentence is cut at a word.
        let text = announcement("report", JobOutcome::Done, &"word ".repeat(400)).unwrap();
        assert!(text.starts_with("Your report is ready. word word"));
        assert!(text.ends_with(&format!("word. {MORE_IN_NOTIFICATION}")));
        assert!(!text.contains('\n'));
        assert!(
            text.chars().count()
                <= "Your report is ready. ".len()
                    + MAX_SPOKEN_SUMMARY_CHARS
                    + MORE_IN_NOTIFICATION.len()
                    + 2
        );
        // A short summary is spoken whole.
        assert_eq!(
            announcement("report", JobOutcome::Done, "It has 3 parts.\nAll done.").as_deref(),
            Some("Your report is ready. It has 3 parts. All done.")
        );
        // An empty summary leaves just the announcement.
        assert_eq!(
            announcement("report", JobOutcome::Done, "  ").as_deref(),
            Some("Your report is ready.")
        );
    }

    #[test]
    fn a_long_checks_line_leaves_no_stray_text() {
        let line = format!(
            "Checks: cargo test: passed (54 tests); cargo clippy: passed; {}",
            "npm run build: passed; ".repeat(9)
        );
        assert!(line.chars().count() > MAX_SPOKEN_SUMMARY_CHARS - MIN_BODY_ROOM);
        let text = announcement(
            "calc",
            JobOutcome::Done,
            &format!("I wrote a program. It is long.\n{line}"),
        )
        .unwrap();
        assert_eq!(text, format!("Your calc is ready. {}", line.trim()));
    }

    #[test]
    fn the_checks_line_is_always_spoken_whole() {
        let line = "Checks: cargo test: passed (54 tests)";
        let long = format!(
            "{}\n{line}",
            "I wrote a long program with many parts. ".repeat(20)
        );
        let text = announcement("calc", JobOutcome::Done, &long).unwrap();
        assert!(text.ends_with(line), "{text}");
        assert!(text.contains(MORE_IN_NOTIFICATION), "{text}");
        // A short summary keeps it after the model's words.
        assert_eq!(
            announcement(
                "calc",
                JobOutcome::Done,
                &format!("I wrote calc dot py.\n{line}")
            )
            .as_deref(),
            Some(&*format!("Your calc is ready. I wrote calc dot py. {line}"))
        );
        // Only the line: nothing else is said.
        assert_eq!(
            announcement("calc", JobOutcome::Unfinished, "Checks: not run").as_deref(),
            Some(&*format!(
                "{} Checks: not run",
                errors::say(Msg::TaskUnfinished("calc"))
            ))
        );
    }

    // ---- unfinished sentences ----

    fn started(s: &mut Sim) {
        s.input(0, Input::Toggle);
        s.at(5, Event::CaptureStarted);
    }

    fn has_turn(a: &[Action]) -> bool {
        a.iter().any(|x| matches!(x, Action::StartTurn { .. }))
    }

    #[test]
    fn an_unfinished_sentence_reopens_the_microphone_for_the_rest() {
        let mut s = Sim::new(HotkeyMode::Toggle);
        started(&mut s);
        let a = s.heard(100, "Can you check the weather for", 0.9);
        let Action::HoldTranscript { job: held } = a[0] else {
            panic!("expected a hold, got {a:?}");
        };
        assert_eq!(
            a,
            vec![
                Action::HoldTranscript { job: held },
                Action::Publish(AssistantState::Listening),
                Action::StartCapture { preroll_from: None },
                Action::ArmContinueTimeout,
            ]
        );
        assert!(matches!(s.m.phase, Phase::Listening { hold: false, .. }));
        // No beep when the microphone reopens.
        let a = s.at(400, Event::CaptureStarted);
        assert!(!a.contains(&Action::Cue(Cue::ListenStart)));
        let a = s.heard(500, "Paris", 0.9);
        assert_eq!(
            a.iter()
                .filter(|x| matches!(x, Action::StartTurn { .. }))
                .count(),
            1
        );
        assert!(!a.contains(&Action::Speak {
            job: 0,
            text: didnt_catch()
        }));
        assert!(matches!(s.m.phase, Phase::Responding { .. }));
    }

    #[test]
    fn silence_after_an_unfinished_sentence_answers_what_was_heard() {
        let mut s = Sim::new(HotkeyMode::Toggle);
        started(&mut s);
        s.heard(100, "I want to know about the", 0.9);
        s.at(400, Event::CaptureStarted);
        let a = s.at(4_400, Event::NoSpeechTimeout);
        assert_eq!(a[0], Action::CancelCapture);
        assert!(has_turn(&a));
        assert!(!a.iter().any(|x| matches!(x, Action::Speak { .. })));
        assert_eq!(s.m.misses, 0);
        assert!(matches!(s.m.phase, Phase::Responding { .. }));
    }

    #[test]
    fn noise_or_an_empty_result_after_the_pause_answers_what_was_heard() {
        let mut s = Sim::new(HotkeyMode::Toggle);
        started(&mut s);
        s.heard(100, "remind me to call my mom and", 0.9);
        s.at(400, Event::CaptureStarted);
        let a = s.heard(500, "", 0.0);
        assert!(has_turn(&a));
        assert!(!a.iter().any(|x| matches!(x, Action::Speak { .. })));
        assert_eq!(s.m.misses, 0);
    }

    #[test]
    fn a_patient_transcript_is_answered_not_held() {
        // The microphone already stayed open longer for this sentence: no second wait.
        let mut s = Sim::new(HotkeyMode::Toggle);
        started(&mut s);
        s.at(110, Event::SpeechStarted);
        s.at(120, Event::SpeechEnded);
        let job = s.job();
        s.at(
            130,
            Event::Captured {
                job,
                speech_ms: 1200,
                silent_input: false,
            },
        );
        let a = s.at(
            140,
            Event::Transcribed {
                patient: true,
                graded: false,
                keep_doubtful: false,
                job,
                empty: false,
                confidence: 0.9,
                text: "can you check the".into(),
            },
        );
        assert!(has_turn(&a));
        assert!(!a.iter().any(|x| matches!(x, Action::HoldTranscript { .. })));
        assert_eq!(s.m.continuations, 0);
    }

    #[test]
    fn a_held_key_is_a_deliberate_end() {
        let mut s = Sim::new(HotkeyMode::Hold);
        s.input(0, Input::HotkeyDown);
        s.at(5, Event::CaptureStarted);
        s.input(1000, Input::HotkeyUp);
        let job = s.job();
        s.at(
            1010,
            Event::Captured {
                job,
                speech_ms: 900,
                silent_input: false,
            },
        );
        let a = s.at(
            1100,
            Event::Transcribed {
                patient: false,
                graded: false,
                keep_doubtful: false,
                job,
                empty: false,
                confidence: 0.9,
                text: "what is the weather for".into(),
            },
        );
        assert!(has_turn(&a));
        assert!(!a.iter().any(|x| matches!(x, Action::HoldTranscript { .. })));
    }

    #[test]
    fn at_most_two_continuations_per_request() {
        let mut s = Sim::new(HotkeyMode::Toggle);
        started(&mut s);
        for round in 0..2u64 {
            let a = s.heard(100 + round * 1000, "and the", 0.9);
            assert!(!has_turn(&a), "round {round}");
            s.at(150 + round * 1000, Event::CaptureStarted);
        }
        let a = s.heard(3000, "and the", 0.9);
        assert!(has_turn(&a));
        assert!(!a.iter().any(|x| matches!(x, Action::HoldTranscript { .. })));
        assert_eq!(s.m.continuations, 0);
    }

    #[test]
    fn cancel_during_the_wait_drops_the_held_text() {
        let mut s = Sim::new(HotkeyMode::Toggle);
        started(&mut s);
        s.heard(100, "can you check the", 0.9);
        s.at(400, Event::CaptureStarted);
        let a = s.input(1000, Input::Cancel);
        assert_eq!(a[0], Action::DropHeld);
        assert!(a.contains(&Action::CancelCapture));
        assert_eq!(s.m.phase, Phase::Idle);
        assert!(!s.m.continuing);
        // A later request starts clean.
        started(&mut s);
        let a = s.heard(2000, "what time is it", 0.9);
        assert!(has_turn(&a));
    }

    #[test]
    fn a_finished_sentence_is_answered_exactly_as_before() {
        let mut s = Sim::new(HotkeyMode::Toggle);
        started(&mut s);
        let a = s.heard(100, "What time is it", 0.9);
        let job = s.job();
        assert_eq!(
            a,
            vec![
                Action::Publish(AssistantState::Thinking { tool: None }),
                Action::StartTurn { job },
            ]
        );
    }

    #[test]
    fn a_follow_up_split_in_two_counts_as_one_utterance() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        let job = s.job();
        s.at(2000, Event::JobFinished { job });
        // The user carries on mid-sentence in the follow-up window.
        s.at(2100, Event::SpeechStarted);
        s.at(2200, Event::SpeechEnded);
        let job = s.job();
        s.at(
            2210,
            Event::Captured {
                job,
                speech_ms: 900,
                silent_input: false,
            },
        );
        let a = s.at(
            2300,
            Event::Transcribed {
                patient: false,
                graded: false,
                keep_doubtful: false,
                job,
                empty: false,
                confidence: 0.9,
                text: "and also the".into(),
            },
        );
        assert!(a.iter().any(|x| matches!(x, Action::HoldTranscript { .. })));
        // The rest is weaker than the follow-up bar but above the normal one: it is accepted.
        s.at(2400, Event::CaptureStarted);
        let a = s.heard(2500, "weather", 0.3);
        assert!(has_turn(&a));
        assert_eq!(s.m.follow_ups, 1);
        assert_eq!(s.m.misses, 0);
    }

    // ---- false barge-ins ---------------------------------------------------------------------

    impl Sim {
        /// A reply is playing and the barge-in detector fires; the microphone opens.
        fn barge(&mut self, ms: u64) -> Vec<Action> {
            let at = self.t(ms - 200);
            let a = self.at(ms, Event::BargeIn { at });
            self.at(ms + 10, Event::CaptureStarted);
            a
        }

        /// What followed the barge-in was a recording with `speech_ms` of speech.
        fn barge_recording(&mut self, ms: u64, speech_ms: u32) -> Vec<Action> {
            self.at(ms, Event::SpeechStarted);
            self.at(ms + 400, Event::SpeechEnded);
            let job = self.job();
            self.at(
                ms + 410,
                Event::Captured {
                    job,
                    speech_ms,
                    silent_input: false,
                },
            )
        }

        fn not_caught(&mut self, ms: u64) -> Vec<Action> {
            let job = self.job();
            self.at(
                ms,
                Event::Transcribed {
                    patient: false,
                    graded: false,
                    keep_doubtful: false,
                    job,
                    empty: true,
                    confidence: 0.0,
                    text: String::new(),
                },
            )
        }

        fn a_reply(&mut self, ms: u64) {
            // A new request and its spoken reply, from a follow-up window that is open.
            self.at(ms, Event::SpeechStarted);
            self.at(ms + 400, Event::SpeechEnded);
            let job = self.job();
            self.at(
                ms + 410,
                Event::Captured {
                    job,
                    speech_ms: 900,
                    silent_input: false,
                },
            );
            self.at(
                ms + 800,
                Event::Transcribed {
                    patient: false,
                    graded: false,
                    keep_doubtful: false,
                    job,
                    empty: false,
                    confidence: 0.9,
                    text: "and tomorrow".into(),
                },
            );
            self.at(
                ms + 1000,
                Event::JobProgress {
                    job,
                    state: AssistantState::Speaking,
                },
            );
        }
    }

    fn speaks(a: &[Action]) -> bool {
        a.iter().any(|x| matches!(x, Action::Speak { .. }))
    }

    #[test]
    fn a_barge_in_continues_the_conversation() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        s.m.misses = 1;
        s.m.follow_ups = 2;
        let a = s.barge(2000);
        assert!(a.contains(&Action::CancelJob));
        assert!(matches!(s.m.phase, Phase::Listening { .. }));
        assert_eq!(s.m.misses, 1, "misses carry on");
        assert_eq!(s.m.follow_ups, 2, "follow-ups carry on");
        assert!(s.m.barge_listening);
    }

    #[test]
    fn a_wake_word_or_click_over_a_reply_still_starts_afresh() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        s.m.misses = 2;
        s.m.follow_ups = 2;
        s.m.false_barge_ins = 1;
        s.wake(2000);
        assert_eq!((s.m.misses, s.m.follow_ups, s.m.false_barge_ins), (0, 0, 0));
        assert!(!s.m.barge_listening);
    }

    #[test]
    fn no_speech_after_a_barge_in_is_a_quiet_miss() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        s.barge(2000);
        // Nothing usable (the voice gate threw it out, or it was her own voice).
        let a = s.barge_recording(2100, 0);
        assert!(!speaks(&a), "no apology: {a:?}");
        assert!(
            matches!(s.m.phase, Phase::FollowUp { .. }),
            "{:?}",
            s.m.phase
        );
        assert_eq!(s.m.misses, 1);
        assert_eq!(s.m.false_barge_ins, 1);
        assert!(!a.contains(&Action::StopBargeIn));
    }

    #[test]
    fn an_unrecognised_transcript_after_a_barge_in_is_a_quiet_miss() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        s.barge(2000);
        let a = s.barge_recording(2100, 900);
        assert!(matches!(s.m.phase, Phase::Transcribing { .. }), "{a:?}");
        let a = s.not_caught(2700);
        assert!(!speaks(&a), "no apology: {a:?}");
        assert!(
            matches!(s.m.phase, Phase::FollowUp { .. }),
            "{:?}",
            s.m.phase
        );
        assert_eq!(s.m.misses, 1);
        assert_eq!(s.m.false_barge_ins, 1);
    }

    #[test]
    fn the_second_false_barge_in_turns_barge_in_off_for_the_conversation() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        s.barge(2000);
        assert!(!s.barge_recording(2100, 0).contains(&Action::StopBargeIn));
        // The user answers; a second reply starts, and is interrupted falsely again.
        s.at(2600, Event::CaptureStarted);
        s.a_reply(3000);
        s.barge(5000);
        let a = s.barge_recording(5100, 0);
        assert_eq!(
            a.iter().filter(|x| **x == Action::StopBargeIn).count(),
            1,
            "{a:?}"
        );
        assert!(!speaks(&a));
        assert!(s.m.barge_off);

        // A third reply in the same conversation cannot be interrupted any more.
        s.at(5600, Event::CaptureStarted);
        s.a_reply(6000);
        assert!(matches!(s.m.phase, Phase::Responding { .. }));
        assert!(!s.m.barge_in_allowed());
        assert!(s.at(8000, Event::BargeIn { at: s.t(7800) }).is_empty());
        assert!(matches!(s.m.phase, Phase::Responding { .. }));
    }

    #[test]
    fn muting_closes_an_open_follow_up_window() {
        let mut s = in_a_follow_up_window();
        let a = s.at(1_000, Event::Input(Input::Mute(true)));
        assert_eq!(s.m.phase, Phase::Idle);
        assert!(a.contains(&Action::CancelCapture));
        assert!(a.contains(&Action::DisarmFollowUpTimeout));
        assert!(!a.contains(&Action::Cue(Cue::ListenStop)), "silent");
        // A mute outside a follow-up window changes no phase.
        let mut s = Sim::siri(AssistantMode::Wake);
        assert!(s.input(0, Input::Mute(true)).is_empty());
    }

    #[test]
    fn muting_also_blocks_follow_ups_and_talking_over_a_reply() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.m.policy.follow_up = Duration::from_secs(6);
        assert!(s.m.wants_follow_up());
        s.through_a_reply();
        assert!(s.m.barge_in_allowed());
        s.input(0, Input::Mute(true));
        assert!(!s.m.wants_follow_up());
        assert!(!s.m.barge_in_allowed());
        s.input(1, Input::Mute(false));
        assert!(s.m.wants_follow_up() && s.m.barge_in_allowed());
    }

    #[test]
    fn barge_in_comes_back_with_the_next_conversation() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.m.false_barge_ins = 2;
        s.m.barge_off = true;
        s.m.go_idle(&mut Vec::new());
        assert!(!s.m.barge_off);
        assert_eq!(s.m.false_barge_ins, 0);
        s.through_a_reply();
        assert!(s.m.barge_in_allowed());
    }

    #[test]
    fn false_barge_ins_count_towards_giving_up() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        s.m.misses = MAX_MISSES - 1;
        s.barge(2000);
        let a = s.barge_recording(2100, 0);
        assert_eq!(s.m.phase, Phase::Idle, "{a:?}");
        assert!(!speaks(&a));
        assert!(a.contains(&Action::Cue(Cue::Cancelled)));
    }

    #[test]
    fn silence_after_a_barge_in_keeps_the_conversation_going() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        s.barge(2000);
        let a = s.at(12_000, Event::NoSpeechTimeout);
        assert_eq!(s.m.phase, Phase::FollowUp { opened: false }, "{a:?}");
        assert!(a.contains(&Action::CancelCapture), "{a:?}");
        assert!(!a.contains(&Action::Cue(Cue::Cancelled)), "{a:?}");
        assert!(!s.m.barge_listening);
        assert_eq!(s.m.false_barge_ins, 1);
    }

    #[test]
    fn real_speech_after_a_barge_in_is_answered() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.through_a_reply();
        s.barge(2000);
        s.barge_recording(2100, 900);
        let job = s.job();
        let a = s.at(
            2800,
            Event::Transcribed {
                patient: false,
                graded: false,
                keep_doubtful: false,
                job,
                empty: false,
                confidence: 0.9,
                text: "no, the other one".into(),
            },
        );
        assert!(a.contains(&Action::StartTurn { job }), "{a:?}");
        assert!(!s.m.barge_listening);
        assert_eq!(s.m.false_barge_ins, 0);
    }

    #[test]
    fn nobody_can_talk_over_a_short_notice() {
        let mut s = Sim::siri(AssistantMode::Wake);
        s.at(0, Event::SpeechStarted); // ignored: idle
        s.wake(0);
        s.at(5, Event::CaptureStarted);
        s.at(100, Event::SpeechStarted);
        s.at(500, Event::SpeechEnded);
        s.captured(510, 900);
        let a = s.not_caught(800);
        assert!(a.contains(&Action::Speak {
            job: s.job(),
            text: didnt_catch()
        }));
        assert!(!s.m.barge_in_allowed());
        let phase = s.m.phase.clone();
        assert!(s.at(1000, Event::BargeIn { at: s.t(900) }).is_empty());
        assert_eq!(s.m.phase, phase, "the notice goes on");
    }

    // ---- fast end of turn ----

    fn phrases() -> EndPhrases {
        policy(HotkeyMode::Toggle).end_phrases
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn a_finished_confident_transcript_ends_the_recording_once_quiet_long_enough() {
        let p = phrases();
        let d =
            |text, conf, silence| fast_end_decision(text, conf, MIN_CONFIDENCE, &p, ms(silence));
        assert_eq!(d("What time is it", 0.9, 700), FastEnd::Now);
        assert_eq!(d("What time is it", 0.9, 500), FastEnd::Now);
        // Not quiet long enough yet: wait for the rest of the minimum.
        assert_eq!(d("What time is it", 0.9, 450), FastEnd::After(ms(50)));
        assert_eq!(
            d("What time is it", 0.9, 0),
            FastEnd::After(FAST_END_MIN_SILENCE)
        );
    }

    #[test]
    fn nothing_that_the_normal_path_would_doubt_ends_early() {
        let p = phrases();
        let d = |text, conf| fast_end_decision(text, conf, MIN_CONFIDENCE, &p, ms(900));
        // Unfinished: the recording waits longer instead.
        assert_eq!(d("Can you check the weather for", 0.9), FastEnd::No);
        assert_eq!(d("so,", 0.9), FastEnd::No);
        // Empty or not understood well enough.
        assert_eq!(d("", 0.9), FastEnd::No);
        assert_eq!(d("   ", 0.9), FastEnd::No);
        assert_eq!(d("What time is it", MIN_CONFIDENCE - 0.01), FastEnd::No);
        // The follow-up threshold is the caller's `min_confidence`.
        assert_eq!(
            fast_end_decision("yes", 0.3, FOLLOW_UP_MIN_CONFIDENCE, &p, ms(900)),
            FastEnd::No
        );
        // An end phrase is final even when it ends on a word that could dangle.
        assert_eq!(d("Thanks", 0.9), FastEnd::Now);
        assert_eq!(d("That's all", 0.9), FastEnd::Now);
    }

    #[test]
    fn carrying_on_merges_only_before_anything_was_said_or_done() {
        assert!(merges_after_fast_end(ms(0), false, false));
        assert!(merges_after_fast_end(FAST_END_RESUME_WINDOW, false, false));
        assert!(!merges_after_fast_end(
            FAST_END_RESUME_WINDOW + ms(1),
            false,
            false
        ));
        assert!(
            !merges_after_fast_end(ms(800), true, false),
            "she already spoke"
        );
        assert!(
            !merges_after_fast_end(ms(800), false, true),
            "a tool already started"
        );
    }

    #[test]
    fn the_fast_end_counts_its_minimum_silence_from_the_real_end_of_the_voice() {
        // A pause reports how long the voice has been quiet when it is raised.
        for quiet in [150, 190, 230] {
            assert_eq!(
                fast_end_decision(
                    "What time is it.",
                    0.9,
                    0.3,
                    &EndPhrases::default(),
                    ms(quiet)
                ),
                FastEnd::After(FAST_END_MIN_SILENCE - ms(quiet))
            );
        }
    }

    #[test]
    fn only_hands_free_recordings_can_end_early() {
        let mut s = Sim::new(HotkeyMode::Hold);
        assert_eq!(s.m.fast_end_min_confidence(), None, "idle");
        s.input(0, Input::HotkeyDown);
        s.at(5, Event::CaptureStarted);
        assert_eq!(s.m.fast_end_min_confidence(), None, "key held");
        let mut s = Sim::new(HotkeyMode::Toggle);
        started(&mut s);
        assert_eq!(s.m.fast_end_min_confidence(), Some(MIN_CONFIDENCE));
        // The take-back listens by itself, so it does not depend on barge-in.
        s.m.barge_off = true;
        assert_eq!(s.m.fast_end_min_confidence(), Some(MIN_CONFIDENCE));
    }

    /// A turn that began from a transcript, with nothing played yet.
    fn turn_running(s: &mut Sim, text: &str) -> JobId {
        started(s);
        s.heard(100, text, 0.9);
        assert!(matches!(
            s.m.phase,
            Phase::Responding {
                speaking: false,
                ..
            }
        ));
        s.job()
    }

    #[test]
    fn carrying_on_after_a_fast_end_takes_the_turn_back_and_listens_for_the_rest() {
        let mut s = Sim::new(HotkeyMode::Toggle);
        let job = turn_running(&mut s, "Remind me tomorrow");
        assert!(s.m.can_resume_after_fast_end(job));
        let a = s.at(900, Event::ResumeAfterFastEnd { job, at: s.t(850) });
        assert_eq!(
            a.iter()
                .filter(|x| matches!(
                    x,
                    Action::CancelJob | Action::RestoreFastEnd { .. } | Action::StartCapture { .. }
                ))
                .cloned()
                .collect::<Vec<_>>(),
            vec![
                Action::CancelJob,
                Action::RestoreFastEnd { job },
                Action::StartCapture {
                    preroll_from: Some(s.t(850))
                },
            ]
        );
        assert_eq!(a.last(), Some(&Action::ArmContinueTimeout));
        assert!(matches!(s.m.phase, Phase::Listening { hold: false, .. }));
        assert!(s.m.continuing);
        // The rest arrives: one turn, for the joined request (the shell merges the parts).
        s.at(950, Event::CaptureStarted);
        let a = s.heard(1000, "at five", 0.9);
        assert_eq!(
            a.iter()
                .filter(|x| matches!(x, Action::StartTurn { .. }))
                .count(),
            1
        );
        assert!(!a.iter().any(|x| matches!(x, Action::Speak { .. })));
    }

    #[test]
    fn noise_after_a_fast_end_answers_the_first_part_after_all() {
        let mut s = Sim::new(HotkeyMode::Toggle);
        let job = turn_running(&mut s, "What time is it");
        s.at(900, Event::ResumeAfterFastEnd { job, at: s.t(850) });
        s.at(950, Event::CaptureStarted);
        s.at(1000, Event::SpeechStarted);
        s.at(1100, Event::SpeechEnded);
        let a = s.captured(1110, 40);
        assert!(has_turn(&a), "{a:?}");
        assert!(!a.iter().any(|x| matches!(x, Action::Speak { .. })));
        assert_eq!(s.m.misses, 0);
    }

    #[test]
    fn a_reply_that_is_already_playing_or_a_notice_cannot_be_taken_back() {
        let mut s = Sim::new(HotkeyMode::Toggle);
        let job = turn_running(&mut s, "What time is it");
        s.at(
            600,
            Event::JobProgress {
                job,
                state: AssistantState::Speaking,
            },
        );
        assert!(!s.m.can_resume_after_fast_end(job));
        let phase = s.m.phase.clone();
        assert!(
            s.at(900, Event::ResumeAfterFastEnd { job, at: s.t(850) })
                .is_empty()
        );
        assert_eq!(s.m.phase, phase);
        // Another job's id does not match either.
        let mut s = Sim::new(HotkeyMode::Toggle);
        let job = turn_running(&mut s, "What time is it");
        assert!(!s.m.can_resume_after_fast_end(job + 1));
    }
}
