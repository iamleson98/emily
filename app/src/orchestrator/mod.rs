//! The voice orchestrator: one tokio task that owns the microphone, the current turn and the
//! conversation lifecycle.
//!
//! All decisions live in the pure reducer ([`machine::next`]); this module is the imperative
//! shell around it. It runs a single `select!` loop over external inputs, microphone events,
//! task results, the no-speech watchdog and an idle tick, feeds each as an [`Event`] to the
//! reducer and performs the returned [`Action`]s. Nothing in the loop blocks: opening the
//! microphone, finishing a recording, transcription, synthesis and rebuilding the runtime all run
//! as tasks that report back with a [`TaskMsg`], so Quit and Cancel are always answered at once.

pub mod backoff;
mod echo;
mod fast_end;
pub mod intent;
pub mod machine;
pub mod notify;
pub mod proactive;
pub mod progress;
mod thinking;
mod voice_slot;
pub mod wake_down;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use emily_agent::agent::UserTurn;
use emily_agent::speech::SentenceChunker;
use emily_agent::{
    JobEvent, JobOutcome, JobStatus, Payload, QuestionPlayed, RunReport, SaidNote, ScheduleEvent,
    TimerEvent,
};
use emily_audio::{
    AudioError, BargeInWatcher, Capture, CaptureEvent, CaptureOptions, Cue, MicHub, SpeechStart,
    Utterance, Verdict, VoiceGate,
};
use emily_core::config::AssistantMode;
use emily_core::{AssistantState, Config};
use emily_plugin::{Card, Plugin, TurnInput};
use emily_stt::{SpeechToText, SttError, TranscribeOptions, Transcript};
use emily_wake::{WakeError, WakeEvent, WakeLabel, WakeListener, WakeOptions};
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

pub use machine::Input;
use machine::{
    Action, CONTINUE_WAIT, Event, JobId, Machine, NO_SPEECH_TIMEOUT, PAUSE_AFTER, Phase, Policy,
    UNFINISHED_PAUSE, WakeDesire, WakeKind,
};

use self::backoff::{Backoff, Failure};
use self::echo::EchoSession;
use self::fast_end::{FastEndState, TurnFlags};
use self::intent::looks_unfinished;
use crate::calibrate::{self, Recorder, Step, TrainError};
use crate::errors::{self, Msg};
use crate::mode_store;
use crate::runtime::{Needs, Runtime, stt_vocabulary_with};
use crate::speak::{
    AudioOut, PlayGate, Rearm, SayHandle, SpeechSink, TurnObserver, drive_turn, interrupted_prefix,
    question_played, speak_notice_then_question, speak_once,
};
use crate::ui::{UiEvent, UiSink, WakeStatus, truncate_chars};
use crate::util::sleep_until_opt;

/// How often an idle session is checked for expiry.
const IDLE_TICK: Duration = Duration::from_secs(30);
/// Total time allowed for saving memories when shutting down.
pub const SHUTDOWN_BUDGET: Duration = Duration::from_secs(15);
/// How long a cancelled turn may take to wind down at shutdown.
const WIND_DOWN: Duration = Duration::from_secs(3);
/// How often the overlay is told the microphone level (about 15 per second).
const LEVEL_EVERY: Duration = Duration::from_millis(66);
/// A wake word heard this soon after Emily said its own name is taken to be its own voice.
const OWN_NAME_GRACE: Duration = Duration::from_millis(1500);
/// How long the wake word must have been running before the microphone is judged to deliver
/// real audio (the first half second of a denied stream is not yet known to be all zeros).
const WAKE_SETTLE: Duration = Duration::from_secs(5);

struct Stamped {
    input: Input,
    at: Instant,
}

/// Sends [`Input`]s to the orchestrator, stamping each with the time it was sent so that
/// tap-versus-hold is measured at the key, not when the loop got round to it.
#[derive(Clone)]
pub struct InputSender(UnboundedSender<Stamped>);

impl InputSender {
    /// Send an input. Returns `false` if the orchestrator has already stopped.
    pub fn send(&self, input: Input) -> bool {
        self.0
            .send(Stamped {
                input,
                at: Instant::now(),
            })
            .is_ok()
    }
}

/// The longest a recording waits for the voice gate to finish loading.
const VOICE_LOAD_WAIT: Duration = Duration::from_secs(3);

/// The receiving end handed to [`Orchestrator::new`].
pub struct InputReceiver(UnboundedReceiver<Stamped>);

/// Create the input channel.
pub fn input_channel() -> (InputSender, InputReceiver) {
    let (tx, rx) = unbounded_channel();
    (InputSender(tx), InputReceiver(rx))
}

/// What a recogniser run produced.
#[derive(Clone)]
struct Heard {
    text: String,
    confidence: f32,
    language: Option<String>,
    stt_ms: u64,
    /// The speech this was recognised from (16 kHz mono), kept only while plugins are enabled:
    /// one may claim the turn and want to listen to it.
    audio: Option<Arc<[f32]>>,
}

impl Heard {
    fn from_transcript(t: Transcript, audio: Option<Arc<[f32]>>) -> Self {
        Heard {
            text: t.text,
            confidence: t.confidence,
            language: t.language,
            stt_ms: t.elapsed.as_millis() as u64,
            audio,
        }
    }

    /// `self` followed by `next`: the words joined by one space, the least confident score,
    /// the recognition times added, the language of the first part.
    fn then(self, next: Heard) -> Heard {
        let text = match (self.text.trim(), next.text.trim()) {
            ("", rest) | (rest, "") => rest.to_owned(),
            (first, rest) => format!("{first} {rest}"),
        };
        Heard {
            text,
            confidence: self.confidence.min(next.confidence),
            language: self.language.or(next.language),
            stt_ms: self.stt_ms + next.stt_ms,
            audio: match (self.audio, next.audio) {
                (Some(first), Some(rest)) => Some([&*first, &*rest].concat().into()),
                _ => None,
            },
        }
    }
}

/// Recognise `samples`. With `keep_audio` they also come back as shared audio for the turn
/// (one conversion, then the recogniser reads that same buffer).
fn recognise(
    stt: &dyn SpeechToText,
    samples: Vec<f32>,
    opts: &TranscribeOptions,
    keep_audio: bool,
) -> (Result<Transcript, SttError>, Option<Arc<[f32]>>) {
    if keep_audio {
        let audio: Arc<[f32]> = samples.into();
        (stt.transcribe(&audio, opts), Some(audio))
    } else {
        (stt.transcribe(&samples, opts), None)
    }
}

/// The kept first part (if any) followed by what was just heard (if anything).
fn merge_heard(held: Option<Heard>, heard: Option<Heard>) -> Option<Heard> {
    match (held, heard) {
        (Some(first), Some(next)) => Some(first.then(next)),
        (first, next) => first.or(next),
    }
}

/// Did the voice gate throw this recording out as another voice?
fn ignored_as_another_voice(utterance: &Utterance) -> bool {
    utterance.voice.is_some_and(Verdict::is_not_mine)
        || (utterance.voice.is_some() && utterance.speech_ms == 0 && utterance.ignored_ms > 0)
}

/// A speculative transcription of the audio up to a pause, started while the microphone is
/// still open so its result is ready (or nearly) when the end of speech is declared.
struct Early {
    /// The capture it belongs to (`Orchestrator::next_capture_generation` when it started).
    serial: u64,
    /// The pause within that capture (`CaptureEvent::Paused::id`).
    id: u32,
    cancel: Arc<AtomicBool>,
    /// The result and when it arrived (`None`: failed or cancelled).
    done: Option<(Option<Heard>, Instant)>,
    /// The job that has taken this over and waits for the result, and whether it is `patient`.
    awaiting: Option<(JobId, bool)>,
    /// The end silence was extended because the transcript looked unfinished.
    extended: bool,
    /// When the voice really stopped (the pause reports how long ago that was).
    voice_end: Instant,
}

/// Can the early transcript (of capture `early_serial`, pause `early_id`) stand in for the
/// final recording of capture `capture_serial` whose audio is exactly the snapshot of pause
/// `final_pause_id` (`None`: speech came after the last snapshot)?
fn can_reuse_early(
    early_serial: u64,
    early_id: u32,
    capture_serial: u64,
    final_pause_id: Option<u32>,
) -> bool {
    early_serial == capture_serial && final_pause_id == Some(early_id)
}

/// The pause that ends a turn when a plugin expects a one-word or single-sound answer (a
/// one-kana drill step): nobody is going to say more, so waiting the usual 1.2 s only adds
/// delay.
pub(crate) const SHORT_ANSWER_END_SILENCE_MS: u32 = 700;

/// How long the quiet that ends a turn is: the configured `end_silence_ms`, raised to a
/// plugin's minimum (a learner needs time to think), but for a short expected answer
/// (`short_answer`) lowered to [`SHORT_ANSWER_END_SILENCE_MS`], never past the configured one.
fn end_silence_for(configured_ms: u32, plugin_min_ms: Option<u32>, short_answer: bool) -> u32 {
    if short_answer {
        configured_ms.min(SHORT_ANSWER_END_SILENCE_MS)
    } else {
        configured_ms.max(plugin_min_ms.unwrap_or(0))
    }
}

/// Everything a transcription needs from the runtime, owned so it can move into a task.
struct SttInputs {
    cfg: Arc<Config>,
    /// What to decode for: `stt.languages`, or what a plugin asks for while it is active.
    languages: Vec<String>,
    /// A plugin grades the turn from the audio: decode fast (the primary language, greedy).
    graded: bool,
    memory: Option<Arc<emily_memory::MemoryStore>>,
    /// Terms the active plugins want recognised (see `ListenPolicy::vocabulary`).
    plugin_terms: Vec<String>,
    previous_text: Option<String>,
}

impl SttInputs {
    fn options(self, cancel: Arc<AtomicBool>) -> TranscribeOptions {
        TranscribeOptions {
            // Always the same order: a language detected last time is not a hint (one turn in
            // another language would make every later one come back labelled with it).
            languages: if self.graded {
                self.languages.into_iter().take(1).collect()
            } else {
                self.languages
            },
            vocabulary: stt_vocabulary_with(&self.cfg, &self.plugin_terms, self.memory.as_deref()),
            // A graded turn is a single kana: the last text ("Okay.") would bias the decoder
            // to hear it again.
            previous_text: if self.graded {
                None
            } else {
                self.previous_text
            },
            beam_size: if self.graded {
                1
            } else {
                self.cfg.stt.beam_size
            },
            // No hint yet: the English-first decode re-detects Japanese on its own.
            prefer: None,
            cancel: Some(cancel),
        }
    }
}

/// Reports the end of an `ask` run. If the task panics or is stopped before it reports, dropping
/// the guard still does, so the orchestrator never waits for a run that is gone (it would
/// refuse to start the next one).
struct AskGuard {
    tx: UnboundedSender<TaskMsg>,
    id: u64,
    title: String,
    own_time_quiet: bool,
    armed: bool,
}

impl AskGuard {
    fn send(&mut self, report: RunReport) {
        self.armed = false;
        let _ = self.tx.send(TaskMsg::AskDone {
            id: self.id,
            title: std::mem::take(&mut self.title),
            own_time_quiet: self.own_time_quiet,
            report,
        });
    }

    fn finish(mut self, report: RunReport) {
        self.send(report);
    }
}

impl Drop for AskGuard {
    fn drop(&mut self) {
        if self.armed {
            self.send(RunReport {
                text: String::new(),
                needs_ok: Vec::new(),
                tokens: 0,
                outcome: emily_agent::RunOutcome::Failed("the run stopped unexpectedly".into()),
                read_untrusted: false,
            });
        }
    }
}

/// A microphone that has been opened, with its event stream.
type OpenedCapture = (Capture, UnboundedReceiver<CaptureEvent>);

/// Messages from background tasks to the loop.
enum TaskMsg {
    /// The microphone finished opening (or failed to). `generation` identifies the request, so
    /// the result of one that was cancelled meanwhile is recognised and discarded.
    CaptureOpened {
        generation: u64,
        result: Result<OpenedCapture, AudioError>,
    },
    /// The recording was finalised.
    CaptureFinished {
        job: JobId,
        end_of_speech: Instant,
        result: Result<Utterance, AudioError>,
    },
    Transcribed {
        job: JobId,
        heard: Heard,
        /// The user already got extra time for this sentence (see [`Event::Transcribed`]).
        patient: bool,
    },
    /// The speculative transcription of a pause finished (`None`: it failed or was cancelled).
    EarlyTranscribed {
        serial: u64,
        id: u32,
        heard: Option<Heard>,
    },
    TranscribeFailed {
        job: JobId,
        spoken: String,
    },
    Progress {
        job: JobId,
        state: AssistantState,
    },
    Finished {
        job: JobId,
    },
    /// A conversation ended inside a turn task: fold it into memory.
    Consolidate(Vec<emily_llm::Message>),
    /// A scheduled `ask` run ended.
    AskDone {
        id: u64,
        title: String,
        own_time_quiet: bool,
        report: RunReport,
    },
    Reloaded(Result<Box<Runtime>, String>),
    /// The user started talking over Emily's reply (heard on the echo-cancelled microphone).
    BargeIn {
        /// Where the recording of their words starts.
        at: Instant,
        /// How much speech was heard before this fired (for the log).
        speech_ms: u32,
    },
    /// The user started talking after a fast end of turn, before Emily said or did anything
    /// (heard by the watcher that listens in that gap).
    ResumeSpeech(SpeechStart),
    /// The "only my voice" gate finished loading (or failed to).
    VoiceGate {
        id: u64,
        result: Result<Option<VoiceGate>, String>,
        load_ms: u64,
    },
    /// The idle period after a use of the models ended (see `VoiceSlot::use_mark`).
    VoiceIdle {
        mark: u64,
    },
    /// The wake-word detector finished starting (or failed to).
    WakeStarted {
        generation: u64,
        result: Result<WakeStart, WakeError>,
    },
    /// The wake-word model finished downloading (or failed to).
    WakeModel(Result<(), String>),
    /// The echo-cancelling unit is on (or could not be started): the watcher for talking over
    /// Emily, when there is one. `generation` is the engagement it belongs to.
    EchoEngaged {
        generation: u64,
        watcher: Option<BargeInWatcher>,
    },
    /// The mode was written to the config file (or not).
    ModeSaved(Result<(), String>),
    /// Learning the user's pronunciation of the wake word finished: the lines now saved in the
    /// config, or what went wrong (for the user).
    Trained {
        /// Which training run this is.
        id: u64,
        /// The outcome.
        result: Result<Vec<String>, String>,
    },
}

/// Downloads the wake-word model into a models folder. A seam so that tests never touch the
/// network.
type ModelFetch =
    Arc<dyn Fn(PathBuf) -> futures::future::BoxFuture<'static, Result<(), String>> + Send + Sync>;

/// The real download.
fn download_wake_model() -> ModelFetch {
    Arc::new(|dir| {
        Box::pin(async move {
            let Some(info) = emily_wake::models::find(emily_wake::models::KWS_EN) else {
                return Err("this build has no wake-word model".to_owned());
            };
            emily_wake::models::download(info, &dir, |_, _| {})
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    })
}

/// A running detector and its event stream.
type WakeStart = (WakeListener, UnboundedReceiver<WakeEvent>);

/// What a detector was started with; a changed config restarts it. (The input device is the
/// hub's business: a changed device is applied to the hub, which moves its subscribers.)
#[derive(Debug, Clone, PartialEq)]
struct WakeKey {
    phrase: String,
    sensitivity: f32,
    extra_keywords: Vec<String>,
}

/// The wake-word detector's place in the app.
enum WakeSlot {
    /// Not running.
    Off,
    /// Being started in the background.
    Starting { generation: u64, key: WakeKey },
    /// Running.
    Running {
        listener: WakeListener,
        events: UnboundedReceiver<WakeEvent>,
        key: WakeKey,
        suppressed: bool,
    },
}

/// Wait for the next wake-word event; pends forever when no detector runs. A closed event
/// stream (the detector died) is reported as an error.
async fn wake_event(slot: &mut WakeSlot) -> WakeEvent {
    match slot {
        WakeSlot::Running { events, .. } => match events.recv().await {
            Some(event) => event,
            None => WakeEvent::Error(WakeError::Thread("the wake-word detector stopped".into())),
        },
        WakeSlot::Off | WakeSlot::Starting { .. } => std::future::pending().await,
    }
}

/// Sends `Finished` when dropped, however the task ends, so the UI can never stay stuck in
/// Thinking or Speaking.
struct FinishGuard {
    job: JobId,
    tx: UnboundedSender<TaskMsg>,
}

impl Drop for FinishGuard {
    fn drop(&mut self) {
        let _ = self.tx.send(TaskMsg::Finished { job: self.job });
    }
}

/// A microphone recording in progress.
struct LiveCapture {
    capture: Capture,
    events: Option<UnboundedReceiver<CaptureEvent>>,
}

impl LiveCapture {
    /// The next microphone event; pends forever once the stream has closed.
    async fn next_event(&mut self) -> CaptureEvent {
        if let Some(rx) = &mut self.events {
            if let Some(ev) = rx.recv().await {
                return ev;
            }
            self.events = None;
        }
        std::future::pending().await
    }
}

/// Where the microphone is in its life. Opening and finishing take milliseconds to seconds
/// (CoreAudio can be slow), so both happen off the loop and the loop only tracks the state.
enum CaptureSlot {
    /// No recording.
    Idle,
    /// Being opened in the background.
    Opening {
        /// Which request this is.
        generation: u64,
        /// The reducer already asked to finish (the key was released before the mic was up):
        /// do it as soon as the microphone opens.
        finish: Option<JobId>,
    },
    /// Recording.
    Live(LiveCapture),
}

/// Wait for an event from the current capture, if there is one.
async fn capture_event(capture: &mut CaptureSlot) -> CaptureEvent {
    match capture {
        CaptureSlot::Live(c) => c.next_event().await,
        CaptureSlot::Idle | CaptureSlot::Opening { .. } => std::future::pending().await,
    }
}

/// Stop a recording and throw its audio away. Joining the audio threads takes a few
/// milliseconds, so it happens on the blocking pool.
fn discard(capture: Capture) {
    tokio::task::spawn_blocking(move || capture.cancel());
}

/// A running turn or spoken notice.
struct JobHandle {
    id: JobId,
    cancel: CancellationToken,
    gate: Arc<PlayGate>,
    /// Whether the end of this job counts as activity in the conversation: true for turns (a
    /// plugin's claimed turn never reaches the agent), false for notices (an error, "I didn't
    /// catch that"), so false wake-ups cannot keep a session alive.
    touches_session: bool,
    /// Shows each sentence in the overlay as it starts playing. Dropped (so aborted) with the
    /// job, so a sentence still waiting for its turn cannot light up the overlay after the
    /// conversation has ended.
    _display: Option<AbortOnDrop>,
}

/// The speech of the job that ended last, kept so that a wake word heard just after it is
/// recognised as Emily's own voice.
struct LastPlayback {
    gate: Arc<PlayGate>,
    /// When the job ended or was cancelled.
    ended: Instant,
}

/// What the shared microphone has shown about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MicHealth {
    /// Too early to tell (or the stream is closed).
    Unknown,
    /// Only digital silence: macOS delivers that when microphone access is denied.
    Silent,
    /// Real audio has arrived.
    Working,
}

/// Judge the microphone from what the hub reports. The first half second of a denied stream is
/// not yet known to be all zeros, so nothing is concluded until the detector has run for
/// [`WAKE_SETTLE`]; a stream that is not open says nothing.
fn judge_microphone(open: bool, silent_input: bool, running_for: Duration) -> MicHealth {
    if !open || running_for < WAKE_SETTLE {
        MicHealth::Unknown
    } else if silent_input {
        MicHealth::Silent
    } else {
        MicHealth::Working
    }
}

/// Is a "Hey Emily" at `now` probably Emily hearing itself? `gate` is the speech playing now
/// (`ended` is `None`) or the job's that ended at `ended`: either way a sentence containing one
/// of `names` must be playing, or have finished less than `grace` ago.
fn is_own_voice(
    gate: &PlayGate,
    ended: Option<Instant>,
    now: Instant,
    grace: Duration,
    names: &[String],
) -> bool {
    if let Some(ended) = ended
        && now > ended + grace
    {
        return false;
    }
    gate.mentions_name_at(now, grace, names)
}

/// How long the microphone stays open for an answer to a "needs your OK" question, at least.
const CONFIRM_FOLLOW_UP: Duration = Duration::from_secs(20);

/// The follow-up window: the configured one, made longer while a yes is awaited and at least
/// as long as a plugin asks (`plugin_min`).
fn follow_up_window(
    configured: Duration,
    awaiting_yes: bool,
    plugin_min: Option<Duration>,
) -> Duration {
    let mut window = configured;
    if awaiting_yes {
        window = window.max(CONFIRM_FOLLOW_UP);
    }
    if let Some(min) = plugin_min {
        window = window.max(min);
    }
    window
}

/// Timing facts about the utterance in flight, for the latency log.
#[derive(Clone)]
struct JobTiming {
    /// When the user stopped speaking (the release or the VAD endpoint).
    end_of_speech: Instant,
    /// When the voice really stopped: `end_of_speech` minus the silence that was waited out.
    voice_end: Instant,
    /// The recording ended early because the transcript was already in.
    fast_end: bool,
    speech_ms: u32,
    stt_ms: u64,
    stt_confidence: f32,
    language: Option<String>,
}

/// Shared, lock-free marks written by the turn's callbacks.
#[derive(Default)]
struct TurnMarks {
    first_audio: OnceLock<Instant>,
}

/// The voice orchestrator.
pub struct Orchestrator {
    rt: Runtime,
    ui: Arc<dyn UiSink>,
    config_path: PathBuf,
    needs: Needs,
    inputs: UnboundedReceiver<Stamped>,
    msgs_tx: UnboundedSender<TaskMsg>,
    msgs_rx: UnboundedReceiver<TaskMsg>,
    machine: Machine,
    capture: CaptureSlot,
    next_capture_generation: u64,
    utterance: Option<Utterance>,
    heard: Option<(JobId, Heard)>,
    /// The first part of a sentence that looked unfinished; the rest is still to come.
    held: Option<Heard>,
    timing: Option<JobTiming>,
    job: Option<JobHandle>,
    /// Set to abort the transcription in flight (barge-in, cancel, shutdown).
    stt_cancel: Option<Arc<AtomicBool>>,
    /// The speculative transcription of the current capture's last pause, if any.
    early: Option<Early>,
    /// Ending recordings early, and taking the turn back when the user carries on.
    fast_end: FastEndState,
    tasks: JoinSet<()>,
    consolidations: JoinSet<()>,
    /// The user ended the conversation while the agent was busy winding down a turn, so its
    /// history is still there: it is ended on a later tick, unless a new conversation starts
    /// first.
    pending_end_session: bool,
    last_published: Option<AssistantState>,
    last_user_text: Option<String>,
    /// The speech of the job that ended last (for the self-name guard).
    last_playback: Option<LastPlayback>,
    last_wake_status: Option<WakeStatus>,
    no_speech_deadline: Option<tokio::time::Instant>,
    /// When the follow-up window ends.
    follow_up_deadline: Option<tokio::time::Instant>,
    /// When the overlay should next be told the microphone level.
    level_deadline: Option<tokio::time::Instant>,
    wake: WakeSlot,
    next_wake_generation: u64,
    /// The wake-word model is on disk.
    wake_model_ready: bool,
    /// The model is being downloaded.
    wake_downloading: bool,
    /// How the model is downloaded.
    fetch_wake_model: ModelFetch,
    /// Starting the detector failed (the reason), so it is left alone until a retry.
    wake_blocked: Option<String>,
    /// When to try again.
    wake_retry_at: Option<tokio::time::Instant>,
    /// Delays between retries, per kind of failure.
    wake_backoff: Backoff,
    /// The failure has been logged at warning level; repeats of it are not (it would fill the
    /// log). Cleared only once the microphone has delivered real audio.
    wake_notified: bool,
    /// How long the wake word has been down (for the one notification).
    wake_down: wake_down::WakeDownWatch,
    /// When the soft "thinking" tick is due (see [`thinking`]).
    thinking_at: Option<tokio::time::Instant>,
    /// Extra wake keywords: the configured ones, replaced by what training just learned.
    wake_extra: Vec<String>,
    /// The hub is told to avoid a Bluetooth microphone (only while the wake word listens).
    avoid_bluetooth: bool,
    /// Echo cancellation and barge-in for the current conversation.
    echo: EchoSession,
    /// Tells the user's voice from other voices (a video, the TV); `None` accepts every voice.
    voice: Option<VoiceGate>,
    /// When that gate is loaded and unloaded.
    voice_slot: voice_slot::VoiceSlot,
    /// When the running detector started: the microphone is judged only after it has had time
    /// to deliver something.
    wake_started_at: Option<Instant>,
    /// The wake-word training that is running: its id and how to cancel it.
    training: Option<(u64, CancellationToken)>,
    next_training: u64,
    models_dir: Option<PathBuf>,
    /// A reload is building its runtime in the background.
    reload_in_flight: bool,
    /// Another save came while one reload was building: build once more when it is done, so
    /// the newest file wins.
    reload_again: bool,
    /// A finished reload waiting for the machine to go idle.
    parked: Option<Box<Runtime>>,
    shutdown_requested: bool,
    /// Driven from a terminal (`emily listen`): no wake word, no follow-up window.
    terminal: bool,
    /// Events of the background task (`deep_work`): progress and its result. The task belongs
    /// to the runtime, not to any conversation, so nothing here ever cancels it.
    job_events: UnboundedReceiver<JobEvent>,
    job_tx: UnboundedSender<JobEvent>,
    /// Timers and alarms ringing (or missed while Emily was not running).
    timer_events: UnboundedReceiver<TimerEvent>,
    timer_tx: UnboundedSender<TimerEvent>,
    /// Schedules coming due (and runs missed while Emily was not running).
    schedule_events: UnboundedReceiver<ScheduleEvent>,
    schedule_tx: UnboundedSender<ScheduleEvent>,
    /// What waits for a good moment to be said unprompted (see [`proactive`]).
    proactive: proactive::Proactive,
    /// Free disk space, for the disk check-in.
    disk: Arc<dyn crate::checkins::DiskProbe>,
    /// The last free space read and when.
    disk_seen: Option<(Instant, Option<u64>)>,
    /// Stops the `ask` run that is going on (shutdown).
    ask_cancel: CancellationToken,
    /// The status line last shown for the background task.
    last_task_line: Option<String>,
    /// Posts the macOS notification for a finished task.
    notifier: notify::Notifier,
}

impl Orchestrator {
    /// Use (or stop using) a voice gate for the conversations that start from now on: speech
    /// that is judged to be another voice neither interrupts Emily nor ends up in what she
    /// transcribes. `None` (the default) accepts every voice.
    pub fn set_voice_gate(&mut self, gate: Option<VoiceGate>) {
        self.voice = gate;
    }

    /// Create the orchestrator around built components.
    pub fn new(
        rt: Runtime,
        ui: Arc<dyn UiSink>,
        inputs: InputReceiver,
        config_path: PathBuf,
        needs: Needs,
    ) -> Self {
        let (msgs_tx, msgs_rx) = unbounded_channel();
        let policy = Policy::from_config(&rt.cfg, rt.setup_hint());
        let wake_extra = rt.cfg.assistant.wake_extra_keywords.clone();
        let (job_tx, job_events) = unbounded_channel();
        rt.jobs.set_listener(job_tx.clone());
        let (timer_tx, timer_events) = unbounded_channel();
        rt.timers.set_listener(timer_tx.clone());
        let (schedule_tx, schedule_events) = unbounded_channel();
        rt.schedules.set_listener(schedule_tx.clone());
        rt.card_relay.connect(Arc::clone(&ui));
        Self {
            schedule_events,
            schedule_tx,
            proactive: proactive::Proactive::new(crate::presence::system()),
            disk: Arc::new(crate::checkins::SystemDisk),
            disk_seen: None,
            ask_cancel: CancellationToken::new(),
            job_events,
            job_tx,
            timer_events,
            timer_tx,
            last_task_line: None,
            notifier: notify::system(),
            wake_extra,
            rt,
            ui,
            config_path,
            needs,
            inputs: inputs.0,
            msgs_tx,
            msgs_rx,
            machine: Machine::new(policy),
            capture: CaptureSlot::Idle,
            next_capture_generation: 0,
            utterance: None,
            heard: None,
            held: None,
            timing: None,
            job: None,
            stt_cancel: None,
            early: None,
            fast_end: FastEndState::default(),
            tasks: JoinSet::new(),
            consolidations: JoinSet::new(),
            pending_end_session: false,
            last_published: None,
            last_user_text: None,
            last_playback: None,
            last_wake_status: None,
            no_speech_deadline: None,
            follow_up_deadline: None,
            level_deadline: None,
            wake: WakeSlot::Off,
            next_wake_generation: 0,
            wake_model_ready: false,
            wake_downloading: false,
            fetch_wake_model: download_wake_model(),
            wake_blocked: None,
            wake_retry_at: None,
            wake_backoff: Backoff::default(),
            wake_notified: false,
            wake_down: wake_down::WakeDownWatch::default(),
            thinking_at: None,
            avoid_bluetooth: false,
            echo: EchoSession::default(),
            voice: None,
            voice_slot: voice_slot::VoiceSlot::new(voice_slot::Source::real()),
            wake_started_at: None,
            training: None,
            next_training: 0,
            models_dir: emily_core::paths::models_dir().ok(),
            reload_in_flight: false,
            reload_again: false,
            parked: None,
            shutdown_requested: false,
            terminal: false,
        }
    }

    /// Run for a terminal user (`emily listen`): Enter starts and stops recording, and nothing
    /// opens the microphone on its own.
    pub fn terminal(mut self) -> Self {
        self.terminal = true;
        self.machine.policy = self.policy();
        self
    }

    /// The policy for the current config, adjusted for how Emily is being driven.
    fn policy(&self) -> Policy {
        let mut policy = Policy::from_config(&self.rt.cfg, self.rt.setup_hint());
        if self.terminal {
            policy.assistant = AssistantMode::Click;
            policy.follow_up = Duration::ZERO;
        }
        // A reload does not unmute the microphone.
        policy.muted = self.machine.policy.muted;
        policy
    }

    /// Run until shut down. Emits [`UiEvent::Quit`] when finished.
    pub async fn run(mut self) {
        // Anything pressed while components were loading is stale.
        while self.inputs.try_recv().is_ok() {}

        self.ui.emit(UiEvent::Ready);
        self.ui.emit(UiEvent::Mode(self.machine.policy.assistant));
        match self.rt.problem_summary() {
            Some(summary) => self.ui.emit(UiEvent::Notice(summary)),
            None => self.publish(AssistantState::Idle),
        }
        self.rt.spawn_warmup();
        self.prepare_wake();
        self.sync_wake();

        let mut tick = tokio::time::interval(IDLE_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await; // the first tick completes immediately

        while !self.shutdown_requested {
            tokio::select! {
                stamped = self.inputs.recv() => match stamped {
                    Some(s) => self.step(Event::Input(s.input), s.at).await,
                    None => {
                        tracing::info!("all input senders dropped; shutting down");
                        self.step(Event::Input(Input::Shutdown), Instant::now()).await;
                    }
                },
                ev = capture_event(&mut self.capture) => {
                    let event = match ev {
                        CaptureEvent::SpeechStarted => Event::SpeechStarted,
                        CaptureEvent::SpeechEnded => Event::SpeechEnded,
                        CaptureEvent::MaxDurationReached => Event::MaxDuration,
                        CaptureEvent::Paused { id, audio, quiet_ms } => {
                            self.on_pause(id, audio, quiet_ms);
                            continue;
                        }
                        CaptureEvent::Resumed => {
                            self.fast_end.deadline = None;
                            if self.cancel_early() {
                                tracing::info!("early transcript discarded: speech resumed");
                            }
                            continue;
                        }
                    };
                    self.step(event, Instant::now()).await;
                }
                Some(msg) = self.msgs_rx.recv() => self.on_task_msg(msg).await,
                Some(event) = self.job_events.recv() => self.on_job_event(event).await,
                Some(event) = self.timer_events.recv() => self.on_timer_event(event).await,
                Some(event) = self.schedule_events.recv() => self.on_schedule_event(event).await,
                () = sleep_until_opt(self.no_speech_deadline) => {
                    self.no_speech_deadline = None;
                    self.step(Event::NoSpeechTimeout, Instant::now()).await;
                }
                () = sleep_until_opt(self.follow_up_deadline) => {
                    self.follow_up_deadline = None;
                    let nudge = self.rt.plugins.listen_policy().nudge;
                    self.step(Event::FollowUpTimeout { nudge }, Instant::now())
                        .await;
                }
                () = sleep_until_opt(self.fast_end.deadline) => self.consider_fast_end(),
                () = sleep_until_opt(self.level_deadline) => self.report_level(),
                () = sleep_until_opt(self.wake_retry_at) => self.retry_wake(),
                () = sleep_until_opt(self.thinking_at) => self.thinking_tick(),
                event = wake_event(&mut self.wake) => self.on_wake_event(event).await,
                _ = tick.tick() => {
                    self.check_wake_health();
                    self.check_wake_down();
                    self.refresh_task_line();
                    self.retry_pending_end_session();
                    self.step(Event::Tick, Instant::now()).await;
                    self.poll_proactive().await;
                }
                Some(done) = self.tasks.join_next() => {
                    if let Err(e) = done && e.is_panic() {
                        tracing::error!("a background task panicked: {e}");
                    }
                }
                Some(done) = self.consolidations.join_next() => {
                    // Reap finished consolidations so the set does not grow for the life of the app.
                    if let Err(e) = done && e.is_panic() {
                        tracing::error!("memory consolidation panicked: {e}");
                    }
                }
            }
        }
        self.graceful_shutdown().await;
        self.ui.emit(UiEvent::Quit);
    }

    fn publish(&mut self, state: AssistantState) {
        if self.last_published.as_ref() == Some(&state) {
            return;
        }
        tracing::debug!(state = %state, "state");
        self.last_published = Some(state.clone());
        self.ui.emit(UiEvent::State(state));
    }

    /// Feed one event to the reducer and perform the resulting actions, including the events
    /// those actions produce in turn.
    async fn step(&mut self, event: Event, at: Instant) {
        let mut queue = VecDeque::from([event]);
        let mut at = at;
        while let Some(event) = queue.pop_front() {
            if matches!(
                event,
                Event::SpeechStarted
                    | Event::Wake { .. }
                    | Event::Input(Input::HotkeyDown | Input::Toggle)
            ) {
                self.user_engaged();
            }
            let (machine, actions) = machine::next(self.machine.clone(), event, at);
            self.machine = machine;
            for action in actions {
                if let Some(follow_up) = self.perform(action).await {
                    queue.push_back(follow_up);
                }
            }
            at = Instant::now();
        }
        self.sync_echo();
        self.apply_parked_reload();
        self.sync_wake();
    }

    async fn on_task_msg(&mut self, msg: TaskMsg) {
        let now = Instant::now();
        match msg {
            TaskMsg::CaptureOpened { generation, result } => {
                self.on_capture_opened(generation, result, now).await;
            }
            TaskMsg::CaptureFinished {
                job,
                end_of_speech,
                result,
            } => {
                self.on_capture_finished(job, end_of_speech, result, now)
                    .await
            }
            TaskMsg::EarlyTranscribed { serial, id, heard } => {
                self.on_early_transcribed(serial, id, heard);
            }
            TaskMsg::Transcribed {
                job,
                heard,
                patient,
            } => {
                let policy = self.rt.plugins.listen_policy();
                let event = Event::Transcribed {
                    patient,
                    job,
                    empty: heard.text.trim().is_empty(),
                    confidence: heard.confidence,
                    text: heard.text.clone(),
                    graded: policy.audio_graded == Some(true),
                    keep_doubtful: policy.keep_doubtful == Some(true),
                };
                self.stt_cancel = None;
                if self.machine.phase == (Phase::Transcribing { job })
                    && !heard.text.trim().is_empty()
                {
                    // Show what was heard at once, so a misrecognition is visible whatever
                    // happens next (a turn, an end phrase, "I didn't catch that").
                    self.ui.emit(UiEvent::Transcript {
                        text: heard.text.clone(),
                        confidence: heard.confidence,
                        language: heard.language.clone(),
                    });
                }
                self.heard = Some((job, heard));
                self.step(event, now).await;
            }
            TaskMsg::TranscribeFailed { job, spoken } => {
                self.stt_cancel = None;
                self.step(Event::TranscribeFailed { job, spoken }, now)
                    .await
            }
            TaskMsg::Progress { job, state } => {
                self.step(Event::JobProgress { job, state }, now).await
            }
            TaskMsg::Finished { job } => {
                if self.job.as_ref().is_some_and(|j| j.id == job)
                    && let Some(done) = self.job.take()
                {
                    // Its speech is over; what it said stays on record for the self-name guard.
                    self.remember_playback(Arc::clone(&done.gate));
                    // A claimed turn (a drill) never touched the agent: keep its session from
                    // timing out in the middle of the lesson. Notices do not count.
                    if done.touches_session {
                        self.touch_agent();
                    }
                }
                self.step(Event::JobFinished { job }, now).await;
            }
            TaskMsg::Consolidate(history) => self.spawn_consolidation(history),
            TaskMsg::AskDone {
                id,
                title,
                own_time_quiet,
                report,
            } => self.on_ask_done(id, title, own_time_quiet, report).await,
            TaskMsg::Trained { id, result } => self.on_trained(id, result, now).await,
            TaskMsg::Reloaded(result) => {
                self.reload_in_flight = false;
                self.on_reloaded(result);
                if std::mem::take(&mut self.reload_again) {
                    self.start_reload();
                }
            }
            TaskMsg::BargeIn { at, speech_ms } => self.on_barge_in(at, speech_ms, now).await,
            TaskMsg::ResumeSpeech(found) => self.on_resume_speech(found, now).await,
            TaskMsg::VoiceGate {
                id,
                result,
                load_ms,
            } => self.on_voice_gate(id, result, load_ms),
            TaskMsg::VoiceIdle { mark } => self.on_voice_idle(mark),
            TaskMsg::WakeStarted { generation, result } => self.on_wake_started(generation, result),
            TaskMsg::WakeModel(result) => self.on_wake_model(result),
            TaskMsg::EchoEngaged {
                generation,
                watcher,
            } => {
                self.on_echo_engaged(generation, watcher);
            }
            TaskMsg::ModeSaved(Ok(())) => {}
            TaskMsg::ModeSaved(Err(e)) => {
                tracing::warn!("could not save the mode: {e}");
                self.ui
                    .emit(UiEvent::Notice(format!("Couldn't save the mode: {e}")));
            }
        }
        self.sync_echo();
        self.apply_parked_reload();
        self.sync_wake();
    }

    // ---- the background task ------------------------------------------------------------------

    /// Show the background task's status line in the menu bar when it changed.
    fn refresh_task_line(&mut self) {
        let line = task_line(&self.rt.jobs.status());
        if line != self.last_task_line {
            self.last_task_line.clone_from(&line);
            self.ui.emit(UiEvent::Task(line));
        }
    }

    /// The background task made progress or ended. A result goes to the reducer, which says it
    /// when the conversation allows; the notification is posted either way.
    async fn on_job_event(&mut self, event: JobEvent) {
        match event {
            JobEvent::Changed => self.refresh_task_line(),
            JobEvent::Finished(job) => {
                self.refresh_task_line();
                // The result is about to be told to the user: the conversation goes on.
                self.touch_agent();
                tracing::info!(
                    title = %job.title,
                    outcome = ?job.outcome,
                    files = job.files.len(),
                    secs = job.elapsed.as_secs(),
                    "background task finished"
                );
                if job.outcome != JobOutcome::Cancelled {
                    // What the model said about unchecked work goes here, labelled, never into
                    // the spoken announcement.
                    let note = match &job.detail {
                        Some(detail) => format!(
                            "{}: {}\n(unverified, in the agent's own words) {detail}",
                            job.title, job.summary
                        ),
                        None => format!("{}: {}", job.title, job.summary),
                    };
                    (self.notifier)(self.rt.cfg.agent.display_name(), &note);
                }
                let event = Event::TaskFinished {
                    title: job.title,
                    outcome: job.outcome,
                    summary: job.summary,
                };
                self.step(event, Instant::now()).await;
            }
        }
    }

    /// A timer or alarm rang, or one was missed while Emily was not running: post the
    /// notification either way, and let the reducer say it when the conversation allows.
    async fn on_timer_event(&mut self, event: TimerEvent) {
        let Some(text) = event.spoken() else { return };
        tracing::info!(%text, "timer event");
        (self.notifier)(self.rt.cfg.agent.display_name(), &text);
        let attention = matches!(event, TimerEvent::Fired { .. });
        self.step(Event::Announce { text, attention }, Instant::now())
            .await;
    }

    // ---- schedules and check-ins --------------------------------------------------------------

    /// A schedule came due (or was missed while Emily was not running). A notification is posted
    /// at once; the words are said (and an `ask` is run) when [`proactive::decide`] allows.
    async fn on_schedule_event(&mut self, event: ScheduleEvent) {
        let name = self.rt.cfg.agent.display_name().to_owned();
        let zone = self.rt.schedules.zone();
        match event {
            ScheduleEvent::Changed => {}
            ScheduleEvent::Skipped { title, scheduled } => {
                let text = emily_agent::schedule::skipped_text(&title, scheduled, &zone);
                tracing::info!(%text, "schedule skipped");
                (self.notifier)(&name, &text);
            }
            ScheduleEvent::Due(due) => {
                tracing::info!(id = due.id, title = %due.title, kind = due.run.kind(), late = due.late, "schedule due");
                // A time the user chose may speak in the quiet hours; the night occurrences of
                // "every 30 minutes" are nobody's choice.
                let own_time_quiet = !due.frequent
                    && emily_core::config::in_quiet_window(
                        self.rt.cfg.proactive.quiet_window(),
                        zone.local(due.scheduled).time(),
                    );
                let note = SaidNote {
                    source: "schedule",
                    id: due.id.to_string(),
                    title: due.title.clone(),
                    extra: None,
                };
                let what = match &due.run {
                    Payload::Say { .. } | Payload::Notify { .. } => {
                        let text = due.text(&zone).unwrap_or_default();
                        (self.notifier)(&name, &text);
                        if matches!(due.run, Payload::Notify { .. }) {
                            return;
                        }
                        proactive::What::Say {
                            text,
                            note,
                            checkin: None,
                        }
                    }
                    Payload::Ask { prompt } => proactive::What::Ask {
                        id: due.id,
                        title: due.title.clone(),
                        prompt: prompt.clone(),
                    },
                };
                self.proactive.hold(proactive::Held {
                    what,
                    since: Instant::now(),
                    own_time_quiet,
                });
                self.poll_proactive().await;
            }
        }
    }

    /// Emily's side of the gate.
    fn emily_state(&self) -> proactive::EmilyState {
        use proactive::EmilyState;
        if self.machine.is_off() {
            return EmilyState::Off;
        }
        if !self.machine.is_idle() {
            return EmilyState::Busy;
        }
        let Some(agent) = &self.rt.agent else {
            return EmilyState::Idle { silent_for: None };
        };
        match agent.try_lock() {
            // A question waits for the user's yes: not the moment for something else.
            Ok(agent) if agent.has_pending_confirmation() => EmilyState::Busy,
            Ok(agent) => EmilyState::Idle {
                silent_for: agent.idle_for(),
            },
            Err(_) => EmilyState::Busy,
        }
    }

    /// Look for a check-in to make, then let the queue speak what it may. Runs on every tick and
    /// whenever something comes due.
    async fn poll_proactive(&mut self) {
        let now = Instant::now();
        let cfg = Arc::clone(&self.rt.cfg);
        let quiet = cfg.proactive.quiet_window();
        let local = chrono::Local::now().time();
        let emily = self.emily_state();
        if let Some(kind) = self.proactive.ignored_checkin(now) {
            tracing::info!(%kind, "a check-in was ignored");
            if self.rt.schedules.with_checkins(|s| s.ignored(&kind)) {
                tracing::info!(%kind, "ignored three times: it waits longer now");
            }
        }
        if cfg.proactive.enabled && emily != proactive::EmilyState::Off {
            self.refresh_disk(&cfg, now).await;
            self.make_checkin(&cfg, local, now);
        }
        let env = proactive::Env {
            now,
            time: local,
            quiet,
            emily,
        };
        let name = cfg.agent.display_name().to_owned();
        for act in self.proactive.poll(&env) {
            match act {
                proactive::Act::Speak {
                    text,
                    note,
                    checkin,
                } => {
                    tracing::info!(%text, ?checkin, "speaking unprompted");
                    self.rt.schedules.note_said(note);
                    if let Some(kind) = &checkin {
                        self.rt.schedules.checkin_spoke(kind);
                        if let Some(old) = self.proactive.checkin_spoken(kind, now) {
                            self.rt.schedules.with_checkins(|s| s.ignored(&old));
                        }
                    }
                    // The conversation goes on: its session must not expire under the words.
                    self.touch_agent();
                    self.step(
                        Event::Announce {
                            text,
                            attention: checkin.is_none(),
                        },
                        Instant::now(),
                    )
                    .await;
                }
                proactive::Act::Notify { text, checkin } => {
                    tracing::info!(%text, "not spoken: notification only");
                    if let Some(kind) = checkin {
                        self.rt.schedules.checkin_spoke(&kind);
                    }
                    (self.notifier)(&name, &text);
                }
                proactive::Act::RunAsk {
                    id,
                    title,
                    prompt,
                    own_time_quiet,
                } => self.start_ask(id, title, prompt, own_time_quiet),
            }
        }
    }

    /// Read the free disk space when the disk check-in is wanted and the last reading is old.
    /// The read starts a program, so it runs on a blocking thread.
    async fn refresh_disk(&mut self, cfg: &Config, now: Instant) {
        if !cfg.proactive.checkins.low_disk || self.rt.schedules.is_muted("low_disk") {
            return;
        }
        if self
            .disk_seen
            .is_some_and(|(at, _)| now.duration_since(at) < crate::checkins::DISK_CHECK_EVERY)
        {
            return;
        }
        let disk = Arc::clone(&self.disk);
        let free = tokio::task::spawn_blocking(move || disk.free_bytes())
            .await
            .ok()
            .flatten();
        self.disk_seen = Some((now, free));
    }

    /// Queue the one check-in the rules allow now, if there is one.
    fn make_checkin(&mut self, cfg: &Config, local: chrono::NaiveTime, now: Instant) {
        use crate::checkins::Inputs;
        // Read by `refresh_disk`, off the async loop, and only while the check-in is wanted.
        let disk_free = self.disk_seen.and_then(|(_, free)| free);
        let quiet = emily_core::config::in_quiet_window(cfg.proactive.quiet_window(), local);
        let waiting = self.proactive.waiting_kinds();
        let picked = crate::checkins::pick(&Inputs {
            cfg: &cfg.proactive,
            reg: &self.rt.schedules,
            plugin: self.rt.plugins.check_ins(),
            disk_free,
            local,
            quiet,
            waiting: &waiting,
        });
        let Some(check) = picked else { return };
        tracing::info!(kind = check.kind, "making a check-in");
        self.proactive.hold(proactive::Held {
            what: proactive::What::Say {
                text: check.text,
                note: SaidNote {
                    source: "checkin",
                    id: check.kind.to_owned(),
                    title: check.kind.replace('_', " "),
                    extra: None,
                },
                checkin: Some(check.kind.to_owned()),
            },
            since: now,
            own_time_quiet: false,
        });
    }

    /// The user is talking: a check-in just spoken was answered.
    fn user_engaged(&mut self) {
        if let Some(kind) = self.proactive.user_spoke(Instant::now()) {
            self.rt.schedules.with_checkins(|s| s.answered(&kind));
        }
    }

    /// Run an `ask` schedule in the background: restricted tools, nothing staged ever runs, a
    /// daily token budget.
    fn start_ask(&mut self, id: u64, title: String, prompt: String, own_time_quiet: bool) {
        let name = self.rt.cfg.agent.display_name().to_owned();
        let budget = self.rt.cfg.proactive.daily_token_budget;
        let Some(runner) = self.rt.schedule_runner.clone() else {
            self.proactive.ask_finished();
            (self.notifier)(
                &name,
                &format!("I could not run your \"{title}\" task here."),
            );
            return;
        };
        if self.rt.schedules.tokens_today() >= budget {
            self.proactive.ask_finished();
            tracing::info!(id, %title, "ask skipped: the daily token budget is used up");
            // Told once a day, so a busy schedule does not fill the notification list.
            if self.rt.schedules.tell_over_budget_once() {
                (self.notifier)(
                    &name,
                    &format!(
                        "I skipped your \"{title}\" task: today's budget for scheduled tasks is used up."
                    ),
                );
            }
            return;
        }
        tracing::info!(id, %title, "running a scheduled ask");
        let guard = AskGuard {
            tx: self.msgs_tx.clone(),
            id,
            title,
            own_time_quiet,
            armed: true,
        };
        let cancel = self.ask_cancel.child_token();
        self.tasks.spawn(async move {
            let report = runner.run(&prompt, cancel).await;
            guard.finish(report);
        });
    }

    /// An `ask` run ended: count its tokens, post the result, and say it when allowed.
    async fn on_ask_done(
        &mut self,
        id: u64,
        title: String,
        own_time_quiet: bool,
        report: RunReport,
    ) {
        self.proactive.ask_finished();
        self.rt.schedules.add_tokens(report.tokens);
        let text = emily_agent::schedule::runner::report_text(&title, &report);
        tracing::info!(id, %title, tokens = report.tokens, outcome = ?report.outcome, needs_ok = report.needs_ok.len(), "scheduled ask ended");
        (self.notifier)(self.rt.cfg.agent.display_name(), &text);
        // The model gets a count and nothing else. What the run wanted to do may have been
        // steered by a page or a message it read, so those words never reach a live turn: the
        // user asks again, live, and the live turn does the work with its own questions.
        let extra = (!report.needs_ok.is_empty()).then(|| {
            let n = report.needs_ok.len();
            format!(
                "{n} action{} need{} the user's OK. If they want it, they will ask; redo the task \
                 live then.",
                if n == 1 { "" } else { "s" },
                if n == 1 { "s" } else { "" }
            )
        });
        self.proactive.hold(proactive::Held {
            what: proactive::What::Say {
                text,
                note: SaidNote {
                    source: "schedule",
                    id: id.to_string(),
                    title,
                    extra,
                },
                checkin: None,
            },
            since: Instant::now(),
            own_time_quiet,
        });
        self.poll_proactive().await;
    }

    // ---- conversation lifecycle ---------------------------------------------------------------

    /// Tell the overlay how loud the room is, about fifteen times a second while recording.
    fn report_level(&mut self) {
        self.level_deadline = None;
        if let CaptureSlot::Live(live) = &self.capture
            && self.rt.cfg.assistant.overlay
        {
            self.ui.emit(UiEvent::Level(live.capture.level()));
            self.level_deadline = Some(tokio::time::Instant::now() + LEVEL_EVERY);
        }
    }

    /// End the agent's conversation now ("thanks", "stop"): the next one starts fresh, and
    /// what was said is folded into memory in the background.
    fn end_session(&mut self) {
        self.heard = None;
        self.held = None;
        self.last_user_text = None;
        self.rt.plugins.session_ended();
        self.ui.emit(UiEvent::Card(None));
        self.pending_end_session = false;
        let Some(agent) = &self.rt.agent else { return };
        match agent.try_lock().map(|mut a| a.end_session()) {
            Ok(Some(history)) => {
                tracing::info!("conversation ended by the user; consolidating memories");
                self.spawn_consolidation(history);
            }
            Ok(None) => {}
            Err(_) => {
                // Still winding down a turn: keep the history for now, end it on a later tick.
                tracing::info!("agent busy; ending the conversation shortly");
                self.pending_end_session = true;
            }
        }
    }

    /// Finish an [`end_session`](Self::end_session) that found the agent busy, as soon as it is
    /// free.
    fn retry_pending_end_session(&mut self) {
        if !self.pending_end_session {
            return;
        }
        let Some(agent) = &self.rt.agent else {
            self.pending_end_session = false;
            return;
        };
        let Ok(history) = agent.try_lock().map(|mut a| a.end_session()) else {
            return;
        };
        self.pending_end_session = false;
        if let Some(history) = history {
            tracing::info!("conversation ended by the user; consolidating memories");
            self.spawn_consolidation(history);
        }
    }

    /// Something happened in the conversation that never reached the agent (a plugin answered,
    /// a task result was spoken): it is not idle. A busy agent is active anyway.
    fn touch_agent(&self) {
        if let Some(agent) = &self.rt.agent
            && let Ok(mut agent) = agent.try_lock()
        {
            agent.touch();
        }
    }

    /// The mode changed in the menu: tell the UI, get the wake model if it is now needed, and
    /// remember the choice in the config file.
    fn on_mode_set(&mut self, mode: AssistantMode) {
        tracing::info!(?mode, "mode changed");
        self.ui.emit(UiEvent::Mode(mode));
        self.prepare_wake();
        let path = self.config_path.clone();
        let tx = self.msgs_tx.clone();
        self.tasks.spawn(async move {
            let saved = tokio::task::spawn_blocking(move || mode_store::persist_mode(&path, mode))
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("saving task failed: {e}")))
                .map(|_| ())
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(TaskMsg::ModeSaved(saved));
        });
    }

    // ---- learning the user's voice --------------------------------------------------------------

    /// Start the wake-word training ("Train Wake Word for My Voice…"): the overlay prompts for
    /// the phrase three times, the recordings come from the shared microphone, and what the
    /// detector's model makes of them is saved to the config. The detector is paused meanwhile
    /// (the reducer's `Training` phase) and restarted with the new keywords afterwards.
    fn start_training(&mut self) -> Option<Event> {
        let fail = |this: &mut Self, why: &str| {
            this.ui
                .emit(UiEvent::Notice(format!("Training failed: {why}")));
            Some(Event::TrainingFinished)
        };
        let (Some(hub), Some(dir)) = (self.hub(), self.models_dir.clone()) else {
            return fail(self, "there is no microphone to record from.");
        };
        if !self.wake_model_ready {
            return fail(
                self,
                "the wake-word model is not ready (choose the Wake word mode and wait for it to download).",
            );
        }
        self.next_training += 1;
        let id = self.next_training;
        let cancel = CancellationToken::new();
        self.training = Some((id, cancel.clone()));
        // The state after it ends is Idle again, which the overlay and tray must see.
        self.last_published = None;
        let phrase = self.rt.cfg.assistant.wake_phrase.clone();
        let model_dir = emily_wake::models::resolve_dir(emily_wake::models::KWS_EN, &dir);
        let config_path = self.config_path.clone();
        let ui = Arc::clone(&self.ui);
        let tx = self.msgs_tx.clone();
        tracing::info!("learning the user's pronunciation of the wake word");
        self.tasks.spawn(async move {
            let recorder = Recorder {
                hub: Some(hub),
                device: None,
            };
            let work = calibrate::learn(
                &phrase,
                &model_dir,
                &config_path,
                |step| {
                    ui.emit(UiEvent::Prompt(match step {
                        Step::Say(text) | Step::SayAgain(text) => text,
                        Step::Learning => calibrate::LEARNING_TEXT.to_owned(),
                    }));
                },
                || recorder.clip(),
            );
            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => Err(TrainError::Cancelled),
                done = work => done,
            };
            let result = result.map_err(|e| e.to_string());
            let _ = tx.send(TaskMsg::Trained { id, result });
        });
        None
    }

    /// Abandon the training (the user clicked Stop, switched Emily off or quit).
    fn cancel_training(&mut self) {
        if let Some((_, cancel)) = self.training.take() {
            cancel.cancel();
        }
    }

    async fn on_trained(&mut self, id: u64, result: Result<Vec<String>, String>, now: Instant) {
        match &self.training {
            Some((current, _)) if *current == id => self.training = None,
            // Cancelled meanwhile (or superseded): the reducer has already moved on.
            _ => return,
        }
        let notice = match result {
            Ok(lines) => {
                tracing::info!(lines = lines.len(), "wake word trained");
                let phrase = crate::tray::title_case(&self.rt.cfg.assistant.wake_phrase);
                self.wake_extra = lines.clone();
                format!(
                    "Voice learned: {} way{} of hearing \u{201C}{phrase}\u{201D}.",
                    lines.len(),
                    if lines.len() == 1 { "" } else { "s" }
                )
            }
            Err(why) => {
                tracing::warn!("wake-word training failed: {why}");
                format!("Training failed: {why}")
            }
        };
        // Back to standby first (the detector restarts with the new keywords in `step`), then
        // the outcome.
        self.step(Event::TrainingFinished, now).await;
        self.ui.emit(UiEvent::Notice(notice));
    }

    // ---- wake word ------------------------------------------------------------------------------

    fn wake_key(&self) -> WakeKey {
        let a = &self.rt.cfg.assistant;
        WakeKey {
            phrase: a.wake_phrase.clone(),
            sensitivity: a.wake_sensitivity,
            extra_keywords: self.wake_extra.clone(),
        }
    }

    /// The words that mean Emily is hearing its own voice: its name, the last word of the wake
    /// phrase and every spelling the detector accepts for the name.
    fn own_names(&self) -> Vec<String> {
        let mut names = intent::normalize(self.rt.cfg.agent.display_name());
        names.extend(
            intent::normalize(&self.rt.cfg.assistant.wake_phrase)
                .into_iter()
                .last(),
        );
        names.extend(emily_wake::name_variants(
            &self.rt.cfg.assistant.wake_phrase,
        ));
        let mut seen = std::collections::HashSet::new();
        names.retain(|n| !n.is_empty() && seen.insert(n.clone()));
        names
    }

    /// Is a wake word heard at `now` probably Emily's own voice? True while a sentence with its
    /// name plays and for [`OWN_NAME_GRACE`] after one did, also when the reply has just ended
    /// (the job is gone by then, but its speech is remembered).
    fn is_own_voice(&self, now: Instant, or_stop: bool) -> bool {
        let mut names = self.own_names();
        if or_stop {
            names.push(emily_wake::BARE_STOP.to_owned());
        }
        match (&self.job, &self.last_playback) {
            (Some(job), _) => is_own_voice(&job.gate, None, now, OWN_NAME_GRACE, &names),
            (None, Some(last)) => {
                is_own_voice(&last.gate, Some(last.ended), now, OWN_NAME_GRACE, &names)
            }
            (None, None) => false,
        }
    }

    /// Remember what `job` said, now that it is over.
    fn remember_playback(&mut self, gate: Arc<PlayGate>) {
        self.last_playback = Some(LastPlayback {
            gate,
            ended: Instant::now(),
        });
    }

    fn wake_status(&self) -> WakeStatus {
        if self.machine.policy.assistant != AssistantMode::Wake {
            WakeStatus::NotUsed
        } else if self.wake_downloading {
            WakeStatus::SettingUp
        } else if let Some(why) = &self.wake_blocked {
            WakeStatus::Unavailable(why.clone())
        } else if !self.wake_model_ready {
            WakeStatus::SettingUp
        } else {
            WakeStatus::Listening
        }
    }

    fn report_wake_status(&mut self) {
        let status = self.wake_status();
        if self.last_wake_status.as_ref() != Some(&status) {
            self.last_wake_status = Some(status.clone());
            self.ui.emit(UiEvent::Wake(status));
        }
    }

    /// The user (or a reload) changed something: forget earlier failures, check for the
    /// wake-word model and, in wake mode, fetch it in the background if it is missing. Until it
    /// is ready Emily works as in click mode.
    fn prepare_wake(&mut self) {
        self.wake_blocked = None;
        self.wake_retry_at = None;
        self.wake_notified = false;
        self.wake_backoff.reset();
        // A settings save starts the outage over (the user may have just fixed it).
        self.wake_down.recovered();
        self.ensure_wake_model();
        self.report_wake_status();
    }

    /// Start downloading the wake-word model if it is needed and not on disk (nor on its way).
    fn ensure_wake_model(&mut self) {
        if self.machine.policy.assistant == AssistantMode::Wake
            && !self.wake_model_ready
            && !self.wake_downloading
            && let Some(dir) = self.models_dir.clone()
            && let Some(info) = emily_wake::models::find(emily_wake::models::KWS_EN)
        {
            let target = emily_wake::models::resolve_dir(info.id, &dir);
            if emily_wake::models::missing_files(info, &target).is_empty() {
                self.wake_model_ready = true;
            } else {
                tracing::info!(
                    "downloading the wake-word model ({} bytes)",
                    info.size_bytes
                );
                self.wake_downloading = true;
                let tx = self.msgs_tx.clone();
                let fetch = Arc::clone(&self.fetch_wake_model);
                self.tasks.spawn(async move {
                    let result = fetch(dir).await;
                    let _ = tx.send(TaskMsg::WakeModel(result));
                });
            }
        }
    }

    fn on_wake_model(&mut self, result: Result<(), String>) {
        self.wake_downloading = false;
        match result {
            Ok(()) => {
                tracing::info!("wake-word model ready");
                self.wake_model_ready = true;
                self.wake_backoff.clear(Failure::Download);
                self.wake_blocked = None;
            }
            Err(e) => {
                tracing::warn!("could not download the wake-word model: {e}");
                self.block_wake(Failure::Download, "download failed, retrying".to_owned());
            }
        }
        self.report_wake_status();
    }

    /// Give up on the detector for now: show why in the menu-bar status (and nowhere else: a
    /// popup every few minutes would be a nuisance), fall back to click mode, and try again
    /// after the backoff delay for this kind of failure.
    fn block_wake(&mut self, failure: Failure, why: String) {
        let delay = self.wake_backoff.next_delay(failure);
        if std::mem::replace(&mut self.wake_notified, true) {
            tracing::debug!(%why, ?delay, "the wake word is still unavailable");
        } else {
            tracing::warn!(%why, ?delay, "the wake word is unavailable");
        }
        self.wake_blocked = Some(why);
        self.wake_retry_at = Some(tokio::time::Instant::now() + delay);
        self.report_wake_status();
    }

    /// The phrase itself cannot be used: no point in retrying until the config changes.
    fn block_wake_for_good(&mut self, why: String) {
        tracing::warn!(%why, "the wake word cannot be used");
        self.wake_blocked = Some(why);
        self.wake_retry_at = None;
        self.report_wake_status();
    }

    /// Try the detector again after a failure; fetch the model first when that is what failed.
    fn retry_wake(&mut self) {
        self.wake_retry_at = None;
        self.wake_blocked = None;
        tracing::debug!("retrying the wake-word detector");
        if !self.wake_model_ready {
            self.ensure_wake_model();
        }
        self.report_wake_status();
        self.sync_wake();
    }

    /// Look at the microphone the running wake word listens to (see [`judge_microphone`]).
    fn check_wake_health(&mut self) {
        let (WakeSlot::Running { .. }, Some(hub), Some(started)) =
            (&self.wake, self.hub(), self.wake_started_at)
        else {
            return;
        };
        let health = judge_microphone(hub.is_open(), hub.silent_input(), started.elapsed());
        self.on_wake_health(health);
    }

    /// Act on what [`judge_microphone`] found. Real audio ends an earlier permission failure
    /// (its backoff and its "already logged" mark are forgotten); only zeros are a denied
    /// microphone that "started" fine.
    fn on_wake_health(&mut self, health: MicHealth) {
        match health {
            MicHealth::Unknown => {}
            MicHealth::Silent => {
                tracing::warn!("the microphone delivers only silence; access is probably denied");
                self.stop_wake();
                self.block_wake(Failure::Permission, "microphone access denied".to_owned());
            }
            MicHealth::Working => {
                if self.wake_backoff != Backoff::default() || self.wake_notified {
                    tracing::info!("the wake word is working again");
                    self.wake_down.recovered();
                    self.wake_backoff.reset();
                    self.wake_notified = false;
                }
            }
        }
    }

    /// The shared microphone, unless this is a terminal session (which opens its own).
    fn hub(&self) -> Option<MicHub> {
        if self.terminal {
            None
        } else {
            self.rt.hub.clone()
        }
    }

    /// Make the detector match what the machine wants: running when standing by or replying,
    /// paused while the user is being recorded, stopped when the mode does not use it.
    fn sync_wake(&mut self) {
        let desire = if self.wake_model_ready && self.wake_blocked.is_none() {
            machine::wake_desire(&self.machine)
        } else {
            WakeDesire::Off
        };
        let key = self.wake_key();
        let stale = match &self.wake {
            WakeSlot::Running { key: k, .. } | WakeSlot::Starting { key: k, .. } => *k != key,
            WakeSlot::Off => false,
        };
        if desire == WakeDesire::Off || stale {
            self.stop_wake();
        }
        if desire == WakeDesire::Off {
            self.sync_bluetooth_policy();
            self.report_wake_status();
            return;
        }
        match &mut self.wake {
            WakeSlot::Off => self.start_wake(key),
            WakeSlot::Running {
                listener,
                suppressed,
                ..
            } => {
                let want = desire == WakeDesire::Paused;
                if *suppressed != want {
                    listener.set_suppressed(want);
                    *suppressed = want;
                }
            }
            WakeSlot::Starting { .. } => {}
        }
        self.sync_bluetooth_policy();
        self.report_wake_status();
    }

    /// While the wake word listens, the microphone it shares should not be a Bluetooth headset
    /// (opening one drops the headphones to the low-quality call profile). The hub reopens its
    /// stream when this changes and that would cut the audio kept for a wake-started recording,
    /// so it follows the wake listener, not each conversation: with the wake word on, the
    /// conversation uses the same (built-in) microphone throughout.
    fn sync_bluetooth_policy(&mut self) {
        let want = !matches!(self.wake, WakeSlot::Off);
        if want != self.avoid_bluetooth {
            self.avoid_bluetooth = want;
            if let Some(hub) = self.hub() {
                // Off the loop: it may reopen the microphone (see `hub_worker`).
                drop(crate::hub_worker::submit(move || {
                    hub.set_avoid_bluetooth(want);
                }));
            }
        }
    }

    fn start_wake(&mut self, key: WakeKey) {
        let (Some(dir), Some(hub)) = (self.models_dir.as_deref(), self.hub()) else {
            return;
        };
        // Before the stream opens, so it opens on the right device the first time.
        // The setter runs on the hub thread; the start below waits for it before it subscribes.
        // With no setter to send, an empty job still queues behind earlier ones (a device change
        // from a reload), so every queued setter has run before the stream opens.
        let policy_set = if self.avoid_bluetooth {
            crate::hub_worker::submit(|| ())
        } else {
            self.avoid_bluetooth = true;
            let hub = hub.clone();
            crate::hub_worker::submit(move || hub.set_avoid_bluetooth(true))
        };
        self.next_wake_generation += 1;
        let generation = self.next_wake_generation;
        let opts = WakeOptions {
            model_dir: emily_wake::models::resolve_dir(emily_wake::models::KWS_EN, dir),
            phrase: key.phrase.clone(),
            sensitivity: key.sensitivity,
            hub,
            extra_keywords: key.extra_keywords.clone(),
        };
        self.wake = WakeSlot::Starting { generation, key };
        let tx = self.msgs_tx.clone();
        self.tasks.spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                // A stuck CoreAudio must not block the start for ever.
                let _ = policy_set.recv_timeout(Duration::from_secs(6));
                WakeListener::start(opts)
            })
            .await
            .unwrap_or_else(|e| Err(WakeError::Thread(e.to_string())));
            let _ = tx.send(TaskMsg::WakeStarted { generation, result });
        });
    }

    /// Stop the detector and release the microphone (a few milliseconds; off the loop).
    fn stop_wake(&mut self) {
        if let WakeSlot::Running { listener, .. } = std::mem::replace(&mut self.wake, WakeSlot::Off)
        {
            tokio::task::spawn_blocking(move || listener.stop());
        }
    }

    fn on_wake_started(&mut self, generation: u64, result: Result<WakeStart, WakeError>) {
        let key = match &self.wake {
            WakeSlot::Starting { generation: g, key } if *g == generation => Some(key.clone()),
            _ => None,
        };
        match (result, key) {
            (Ok((listener, events)), Some(key)) => {
                // Not a success yet as far as backoff and logging go: a denied microphone
                // starts fine and delivers zeros. `check_wake_health` decides that later.
                self.wake_started_at = Some(Instant::now());
                self.wake = WakeSlot::Running {
                    listener,
                    events,
                    key,
                    suppressed: false,
                };
            }
            (Ok((listener, _)), None) => {
                // Stopped or reconfigured while it was starting.
                tokio::task::spawn_blocking(move || listener.stop());
            }
            (Err(e), Some(_)) => {
                self.wake = WakeSlot::Off;
                self.on_wake_failure(&e);
            }
            (Err(e), None) => tracing::debug!("a superseded wake-word start failed: {e}"),
        }
    }

    /// The detector could not start or stopped: say why in the status and schedule a retry.
    fn on_wake_failure(&mut self, e: &WakeError) {
        let why = errors::wake_unavailable(e);
        match e {
            WakeError::BadPhrase(_) => self.block_wake_for_good(why),
            WakeError::ModelMissing { .. } => {
                // The files went away: fetch them again.
                self.wake_model_ready = false;
                self.block_wake(Failure::Download, why);
            }
            e if e.is_permission() => self.block_wake(Failure::Permission, why),
            // A stuck audio system: retry later and later, so stuck openers don't pile up.
            e if e.is_unresponsive() => self.block_wake(Failure::Stuck, why),
            _ => self.block_wake(Failure::Other, why),
        }
    }

    async fn on_wake_event(&mut self, event: WakeEvent) {
        match event {
            WakeEvent::Detected { label, at, .. } => {
                let now = Instant::now();
                let kind = match label {
                    WakeLabel::Wake => WakeKind::Wake,
                    WakeLabel::Stop => WakeKind::Stop,
                };
                // A bare "stop" also counts as her own voice while she says the word herself.
                let own_name = self.is_own_voice(now, kind == WakeKind::Stop);
                tracing::info!(own_name, ?kind, "wake word heard");
                self.step(Event::Wake { kind, own_name, at }, now).await;
            }
            WakeEvent::Error(e) => {
                tracing::debug!("wake-word detector: {e}");
                self.stop_wake();
                self.on_wake_failure(&e);
            }
        }
    }

    fn earcon(&self, cue: Cue) {
        if self.rt.cfg.audio.earcons
            && let Some(player) = &self.rt.player
        {
            player.cue(cue);
        }
    }

    fn capture_options(&self) -> CaptureOptions {
        let a = &self.rt.cfg.audio;
        let end_silence_ms = end_silence_for(
            a.end_silence_ms,
            self.rt.plugins.listen_policy().min_end_silence_ms,
            self.rt.plugins.expects_short_answer(),
        );
        CaptureOptions {
            device: Some(a.input_device.clone()).filter(|d| !d.trim().is_empty()),
            max_duration: Duration::from_secs(u64::from(a.max_utterance_secs)),
            end_silence: Duration::from_millis(u64::from(end_silence_ms)),
            min_speech: Duration::from_millis(u64::from(a.min_speech_ms)),
            pause_after: Some(PAUSE_AFTER),
            voice: self.voice.clone(),
        }
    }

    /// Perform one action. Returns an event describing the outcome when there is one.
    async fn perform(&mut self, action: Action) -> Option<Event> {
        match action {
            Action::Publish(state) => self.publish(state),
            Action::Cue(cue) => {
                self.earcon(cue);
                if cue == Cue::ListenStop {
                    self.arm_thinking_tick();
                }
            }
            Action::ExpireSession => self.expire_session(),
            Action::StartCapture { preroll_from } => self.start_capture(preroll_from),
            Action::WakeAck => self.ui.emit(UiEvent::WakeAck),
            Action::StartTraining => return self.start_training(),
            Action::CancelTraining => self.cancel_training(),
            Action::FinishCapture { job } => return self.finish_capture(job),
            Action::CancelCapture => {
                self.discard_capture();
                self.no_speech_deadline = None;
            }
            Action::ArmNoSpeechTimeout => {
                self.no_speech_deadline = Some(tokio::time::Instant::now() + NO_SPEECH_TIMEOUT);
            }
            Action::DisarmNoSpeechTimeout => self.no_speech_deadline = None,
            Action::ArmContinueTimeout => {
                self.no_speech_deadline = Some(tokio::time::Instant::now() + CONTINUE_WAIT);
            }
            Action::HoldTranscript { job } => {
                let this = self.heard.take().filter(|(j, _)| *j == job).map(|(_, h)| h);
                self.held = merge_heard(self.held.take(), this);
            }
            Action::DropHeld => self.held = None,
            Action::RestoreFastEnd { job } => self.restore_fast_end(job),
            Action::ShowFollowUp => {
                // The display is about to leave the last published state, so a later
                // "Listening" must not be swallowed as a repeat.
                self.last_published = None;
                self.ui.emit(UiEvent::FollowUp);
            }
            Action::ArmFollowUpTimeout => {
                // After "Emily needs your OK" the user may need a moment to decide.
                let awaiting_yes = self
                    .rt
                    .agent
                    .as_ref()
                    .is_some_and(|a| a.try_lock().is_ok_and(|a| a.has_pending_confirmation()));
                let plugin_min = self
                    .rt
                    .plugins
                    .listen_policy()
                    .min_follow_up_secs
                    .map(|s| Duration::from_secs(u64::from(s)));
                let window =
                    follow_up_window(self.machine.policy.follow_up, awaiting_yes, plugin_min);
                self.follow_up_deadline = Some(tokio::time::Instant::now() + window);
            }
            Action::DisarmFollowUpTimeout => self.follow_up_deadline = None,
            Action::EndSession => self.end_session(),
            Action::SetMode(mode) => self.on_mode_set(mode),
            Action::Transcribe { job } => return self.transcribe(job),
            Action::StartTurn { job } => {
                self.engage_echo();
                self.start_turn(job);
            }
            Action::Speak { job, text } => self.start_notice(job, text),
            Action::CancelJob => self.cancel_job(),
            Action::StopBargeIn => self.stop_barge_in(),
            Action::WarmProvider => {
                if let Some(provider) = self.rt.fast.clone() {
                    tokio::spawn(async move { provider.warm().await });
                }
            }
            Action::PrewarmModels => self.prewarm_models(),
            Action::Reload => self.start_reload(),
            Action::Notify(text) => self.ui.emit(UiEvent::Notice(text)),
            Action::Shutdown => self.shutdown_requested = true,
        }
        None
    }

    /// Load the recogniser and the voice in the background (both at once) so they are ready by
    /// the time they are needed.
    fn prewarm_models(&mut self) {
        self.rt.prewarm_models();
        self.prewarm_voice_gate();
        self.warm_plugin_speech();
    }

    /// Have the lines a plugin says again and again (a drill's "Say it.") synthesised ahead of
    /// time, or read from the cache folder, so they play at once. A conversation start asks
    /// again; lines already ready cost nothing.
    fn warm_plugin_speech(&self) {
        let lines = self.rt.plugins.fixed_speech();
        let Some(tts) = self.rt.tts.clone().filter(|_| !lines.is_empty()) else {
            return;
        };
        if self.rt.cfg.tts.backend != emily_core::config::TtsBackend::Kokoro {
            return;
        }
        tokio::task::spawn_blocking(move || {
            let started = Instant::now();
            let (added, synthesised) = tts.warm_phrases_counted(&lines);
            tracing::debug!(
                added,
                synthesised,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "plugin lines ready"
            );
        });
    }

    // ---- the "only my voice" gate -------------------------------------------------------------

    /// A conversation starts or goes on: load the gate (in the background) if there is a voice
    /// profile it does not match yet, and set the idle timer that drops it again. With no
    /// profile, or "only my voice" off, the model is never loaded.
    fn prewarm_voice_gate(&mut self) {
        match self.voice_slot.on_use(&self.rt.cfg, self.voice.is_some()) {
            voice_slot::Plan::Drop => {
                self.set_voice_gate(None);
                return;
            }
            voice_slot::Plan::Load(id) => self.spawn_voice_load(id),
            voice_slot::Plan::Keep => {}
        }
        self.schedule_voice_unload();
    }

    fn spawn_voice_load(&mut self, id: u64) {
        let cfg = Arc::clone(&self.rt.cfg);
        let load = self.voice_slot.source.load;
        let (done, pending) = tokio::sync::watch::channel(None);
        self.voice_slot.set_loading(pending);
        let tx = self.msgs_tx.clone();
        tokio::spawn(async move {
            let began = Instant::now();
            let result = tokio::task::spawn_blocking(move || load(&cfg))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| e.to_string()));
            // Recordings that opened meanwhile are waiting for this.
            let _ = done.send(Some(result.as_ref().ok().cloned().flatten()));
            let _ = tx.send(TaskMsg::VoiceGate {
                id,
                result,
                load_ms: began.elapsed().as_millis() as u64,
            });
        });
    }

    fn on_voice_gate(&mut self, id: u64, result: Result<Option<VoiceGate>, String>, load_ms: u64) {
        match self.voice_slot.loaded(id, result) {
            voice_slot::Loaded::Stale => {}
            voice_slot::Loaded::Use(gate) => {
                self.set_voice_gate(Some(gate));
                tracing::info!(load_ms, "only my voice is on");
            }
            voice_slot::Loaded::Nothing => self.set_voice_gate(None),
            voice_slot::Loaded::Failed(e) => {
                tracing::warn!(
                    "only my voice could not be turned on ({e}); every voice is accepted"
                );
                self.set_voice_gate(None);
            }
        }
    }

    /// Drop the gate (and its model) once the other models unload, at the next quiet moment.
    fn schedule_voice_unload(&self) {
        let idle = crate::runtime::idle_unload(&self.rt.cfg);
        if idle.is_zero() {
            return;
        }
        let mark = self.voice_slot.use_mark();
        let tx = self.msgs_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(idle).await;
            let _ = tx.send(TaskMsg::VoiceIdle { mark });
        });
    }

    fn on_voice_idle(&mut self, mark: u64) {
        if !self.voice_slot.is_idle_since(mark) {
            return;
        }
        if self.machine.phase != Phase::Idle {
            // A long conversation: look again later.
            self.schedule_voice_unload();
            return;
        }
        if self.voice.is_some() {
            tracing::info!(model = "voice-id", "models unloaded");
        }
        self.voice_slot.unload();
        self.set_voice_gate(None);
    }

    fn expire_session(&mut self) {
        let Some(agent) = &self.rt.agent else { return };
        // The agent is only locked while a turn is winding down; skip rather than wait.
        let history = agent.try_lock().ok().and_then(|mut a| a.expire_if_idle());
        if let Some(history) = history {
            tracing::info!("conversation expired after idling; consolidating memories");
            // The next conversation starts fresh: last session's words are not context for it.
            self.last_user_text = None;
            self.rt.plugins.session_ended();
            self.spawn_consolidation(history);
        }
    }

    fn spawn_consolidation(&mut self, history: Vec<emily_llm::Message>) {
        if let Some(consolidator) = self.rt.consolidator.clone() {
            self.consolidations
                .spawn(async move { consolidator.run(history).await });
        }
    }

    /// Open the microphone in the background; the outcome arrives as
    /// [`TaskMsg::CaptureOpened`]. Inside the app the recording subscribes to the shared
    /// microphone hub (no device is opened here, and with `preroll_from` it starts with the
    /// audio since the wake word was detected).
    fn start_capture(&mut self, preroll_from: Option<Instant>) {
        if !matches!(self.capture, CaptureSlot::Idle) {
            tracing::warn!("a previous recording was still open; discarding it");
            self.discard_capture();
        }
        self.cancel_early();
        self.next_capture_generation += 1;
        let generation = self.next_capture_generation;
        self.capture = CaptureSlot::Opening {
            generation,
            finish: None,
        };
        let mut opts = self.capture_options();
        // A gate that is still loading (the first conversation after the models were
        // unloaded): the audio waits in the hub's buffer, so the recording opens once it is
        // there instead of judging the first words with no gate.
        let loading = self.voice_slot.pending();
        let hub = self.hub();
        let tx = self.msgs_tx.clone();
        self.tasks.spawn(async move {
            if let Some(mut loading) = loading
                && let Ok(Ok(done)) =
                    tokio::time::timeout(VOICE_LOAD_WAIT, loading.wait_for(|g| g.is_some())).await
            {
                opts.voice = done.clone().flatten();
            }
            let result = tokio::task::spawn_blocking(move || match hub {
                Some(hub) => Capture::start_from_hub(&hub, opts, preroll_from),
                None => Capture::start(opts),
            })
            .await
            .unwrap_or_else(|e| Err(AudioError::Thread(e.to_string())));
            let _ = tx.send(TaskMsg::CaptureOpened { generation, result });
        });
    }

    /// Throw the current recording away. One that is still opening is cancelled when its
    /// result arrives (it no longer matches a pending request).
    fn discard_capture(&mut self) {
        self.cancel_early();
        if let CaptureSlot::Live(live) = std::mem::replace(&mut self.capture, CaptureSlot::Idle) {
            discard(live.capture);
        }
    }

    async fn on_capture_opened(
        &mut self,
        generation: u64,
        result: Result<OpenedCapture, AudioError>,
        now: Instant,
    ) {
        let finish = match self.capture {
            CaptureSlot::Opening {
                generation: pending,
                finish,
            } if pending == generation => finish,
            _ => {
                tracing::debug!("discarding a microphone that was opened for a cancelled request");
                if let Ok((capture, _)) = result {
                    discard(capture);
                }
                return;
            }
        };
        self.capture = CaptureSlot::Idle;
        match result {
            Ok((capture, events)) => {
                let live = LiveCapture {
                    capture,
                    events: Some(events),
                };
                match finish {
                    // The key was released before the microphone was up: end it straight away.
                    Some(job) => self.begin_finish(live, job),
                    None => {
                        self.capture = CaptureSlot::Live(live);
                        if self.rt.cfg.assistant.overlay {
                            self.level_deadline = Some(tokio::time::Instant::now() + LEVEL_EVERY);
                        }
                        self.step(Event::CaptureStarted, now).await;
                    }
                }
            }
            Err(e) => {
                tracing::warn!("could not start recording: {e}");
                let spoken = errors::spoken_audio_error(&e);
                let event = match finish {
                    Some(job) => Event::CaptureLost { job, spoken },
                    None => Event::CaptureFailed { spoken },
                };
                self.step(event, now).await;
            }
        }
    }

    /// Stop recording in the background; the utterance arrives as
    /// [`TaskMsg::CaptureFinished`].
    fn finish_capture(&mut self, job: JobId) -> Option<Event> {
        match std::mem::replace(&mut self.capture, CaptureSlot::Idle) {
            CaptureSlot::Live(live) => {
                self.begin_finish(live, job);
                None
            }
            CaptureSlot::Opening { generation, .. } => {
                self.capture = CaptureSlot::Opening {
                    generation,
                    finish: Some(job),
                };
                None
            }
            CaptureSlot::Idle => Some(Event::CaptureLost {
                job,
                spoken: errors::say(Msg::Generic),
            }),
        }
    }

    fn begin_finish(&mut self, live: LiveCapture, job: JobId) {
        let end_of_speech = Instant::now();
        let tx = self.msgs_tx.clone();
        self.tasks.spawn(async move {
            let result = tokio::task::spawn_blocking(move || live.capture.finish())
                .await
                .unwrap_or_else(|e| Err(AudioError::Thread(e.to_string())));
            let _ = tx.send(TaskMsg::CaptureFinished {
                job,
                end_of_speech,
                result,
            });
        });
    }

    async fn on_capture_finished(
        &mut self,
        job: JobId,
        end_of_speech: Instant,
        result: Result<Utterance, AudioError>,
        now: Instant,
    ) {
        if self.machine.phase != (Phase::Finishing { job }) {
            tracing::debug!(job, "ignoring a recording that was cancelled meanwhile");
            return;
        }
        let event = match result {
            Ok(utterance) => {
                let (mut speech_ms, silent_input) = (utterance.speech_ms, utterance.silent_input);
                if ignored_as_another_voice(&utterance) {
                    // Heard, but not the user (a video, the TV): the same as hearing nothing,
                    // so it is a quiet miss and never a spoken "sorry, I didn't catch that".
                    tracing::info!(
                        score = ?utterance.voice.and_then(Verdict::score),
                        ignored_ms = utterance.ignored_ms,
                        "ignored another voice"
                    );
                    speech_ms = 0;
                }
                if silent_input {
                    tracing::warn!("the microphone delivered only silence; is access denied?");
                }
                let fast_end = self
                    .fast_end
                    .recording_finished(self.next_capture_generation, utterance.pause_id);
                let quiet = Duration::from_millis(u64::from(utterance.trailing_silence_ms));
                self.timing = Some(JobTiming {
                    end_of_speech,
                    voice_end: end_of_speech.checked_sub(quiet).unwrap_or(end_of_speech),
                    fast_end,
                    speech_ms,
                    stt_ms: 0,
                    stt_confidence: 0.0,
                    language: None,
                });
                self.utterance = Some(utterance);
                Event::Captured {
                    job,
                    speech_ms,
                    silent_input,
                }
            }
            Err(e) => {
                tracing::warn!("could not finish recording: {e}");
                Event::CaptureLost {
                    job,
                    spoken: errors::spoken_audio_error(&e),
                }
            }
        };
        self.step(event, now).await;
        if !matches!(self.machine.phase, Phase::Transcribing { .. }) {
            // Nothing will transcribe it (an accidental tap, a silent microphone): let it go.
            self.utterance = None;
        }
    }

    /// The inputs for a transcription started now.
    fn stt_inputs(&self) -> SttInputs {
        let policy = self.rt.plugins.listen_policy();
        SttInputs {
            graded: policy.audio_graded == Some(true),
            languages: policy
                .languages
                .unwrap_or_else(|| self.rt.cfg.stt.languages.clone()),
            plugin_terms: policy.vocabulary,
            cfg: Arc::clone(&self.rt.cfg),
            memory: self.rt.memory.clone(),
            previous_text: self.last_user_text.clone(),
        }
    }

    /// Stop the speculative transcription, if any. Returns whether there was one.
    fn cancel_early(&mut self) -> bool {
        let Some(early) = self.early.take() else {
            return false;
        };
        early.cancel.store(true, Ordering::SeqCst);
        if self
            .stt_cancel
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, &early.cancel))
        {
            self.stt_cancel = None;
        }
        true
    }

    /// The speaker paused with the microphone still open: transcribe what was said so far in
    /// the background, so the result is ready when (if) the end of speech comes.
    fn on_pause(&mut self, id: u32, audio: Vec<f32>, quiet_ms: u32) {
        if !matches!(self.machine.phase, Phase::Listening { hold: false, .. }) {
            return;
        }
        let Some(stt) = self.rt.stt.clone() else {
            return;
        };
        self.cancel_early();
        let serial = self.next_capture_generation;
        let inputs = self.stt_inputs();
        let cancel = Arc::new(AtomicBool::new(false));
        self.early = Some(Early {
            serial,
            id,
            cancel: Arc::clone(&cancel),
            done: None,
            awaiting: None,
            extended: false,
            voice_end: Instant::now()
                .checked_sub(Duration::from_millis(u64::from(quiet_ms)))
                .unwrap_or_else(Instant::now),
        });
        let tx = self.msgs_tx.clone();
        let keep_audio = !self.rt.plugins.is_empty();
        self.tasks.spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                let opts = inputs.options(cancel);
                recognise(&*stt, audio, &opts, keep_audio)
            })
            .await;
            let heard = match result {
                Ok((Ok(t), audio)) => Some(Heard::from_transcript(t, audio)),
                Ok((Err(SttError::Cancelled), _)) => None,
                Ok((Err(e), _)) => {
                    tracing::debug!("early transcription failed: {e}");
                    None
                }
                Err(e) => {
                    tracing::debug!("early transcription task failed: {e}");
                    None
                }
            };
            let _ = tx.send(TaskMsg::EarlyTranscribed { serial, id, heard });
        });
    }

    /// A speculative transcription finished. If the recording already ended and a job waits
    /// for it, hand it over; otherwise keep it, and when it looks unfinished let the pause last
    /// longer.
    fn on_early_transcribed(&mut self, serial: u64, id: u32, heard: Option<Heard>) {
        let now = Instant::now();
        let Some(early) = self
            .early
            .as_mut()
            .filter(|e| e.serial == serial && e.id == id)
        else {
            return;
        };
        if let Some((job, patient)) = early.awaiting {
            self.early = None;
            self.stt_cancel = None;
            let msg = match heard {
                Some(heard) => {
                    self.log_early_used(heard.stt_ms, now);
                    TaskMsg::Transcribed {
                        job,
                        heard,
                        patient,
                    }
                }
                None => TaskMsg::TranscribeFailed {
                    job,
                    spoken: errors::say(Msg::SttFailure),
                },
            };
            let _ = self.msgs_tx.send(msg);
            return;
        }
        let unfinished = heard.as_ref().is_some_and(|h| {
            looks_unfinished(&h.text) && self.machine.policy.end_phrases.classify(&h.text).is_none()
        });
        early.done = Some((heard, now));
        if unfinished
            && !early.extended
            && matches!(self.machine.phase, Phase::Listening { hold: false, .. })
            && let CaptureSlot::Live(live) = &self.capture
        {
            early.extended = true;
            live.capture.extend_end_silence(id, UNFINISHED_PAUSE);
            tracing::info!("early transcript looks unfinished; waiting longer for the rest");
        }
        self.consider_fast_end();
    }

    /// Say how much time the early transcript saved: the recogniser's run time minus what was
    /// still left of it after the end of speech.
    fn log_early_used(&self, stt_ms: u64, ready_at: Instant) {
        let waited = self
            .timing
            .as_ref()
            .map(|t| {
                ready_at
                    .saturating_duration_since(t.end_of_speech)
                    .as_millis() as u64
            })
            .unwrap_or(0);
        tracing::info!(
            saved_ms = stt_ms.saturating_sub(waited),
            stt_ms,
            waited_ms = waited,
            "early transcript used"
        );
    }

    /// Use the early transcript for `job` if it covers exactly this recording. Returns whether
    /// it did (the result will arrive as a [`TaskMsg`]).
    fn use_early(&mut self, job: JobId, utterance: &Utterance) -> bool {
        let Some(early) = self.early.take() else {
            return false;
        };
        if !can_reuse_early(
            early.serial,
            early.id,
            self.next_capture_generation,
            utterance.pause_id,
        ) {
            early.cancel.store(true, Ordering::SeqCst);
            tracing::info!("early transcript discarded: speech resumed");
            return false;
        }
        let patient = utterance.extended;
        match early.done {
            Some((Some(heard), ready_at)) => {
                self.log_early_used(heard.stt_ms, ready_at);
                let _ = self.msgs_tx.send(TaskMsg::Transcribed {
                    job,
                    heard,
                    patient,
                });
                true
            }
            // It failed: transcribe normally.
            Some((None, _)) => false,
            None => {
                // Still running: wait for it instead of starting another.
                self.stt_cancel = Some(Arc::clone(&early.cancel));
                self.early = Some(Early {
                    awaiting: Some((job, patient)),
                    ..early
                });
                true
            }
        }
    }

    /// Start speech recognition in the background; the result arrives as a [`TaskMsg`].
    fn transcribe(&mut self, job: JobId) -> Option<Event> {
        let (Some(stt), Some(utterance)) = (self.rt.stt.clone(), self.utterance.take()) else {
            return Some(Event::TranscribeFailed {
                job,
                spoken: errors::say(Msg::SttMissing),
            });
        };
        if self.use_early(job, &utterance) {
            return None;
        }
        let inputs = self.stt_inputs();
        let tx = self.msgs_tx.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        self.stt_cancel = Some(Arc::clone(&cancel));
        let keep_audio = !self.rt.plugins.is_empty();
        self.tasks.spawn(async move {
            let opts = inputs.options(cancel);
            // `transcribe` normalises its own copy of the audio (emily_stt::prepare_audio).
            let result = tokio::task::spawn_blocking(move || {
                recognise(&*stt, utterance.samples, &opts, keep_audio)
            })
            .await;
            let msg = match result {
                Ok((Ok(t), audio)) => TaskMsg::Transcribed {
                    job,
                    heard: Heard::from_transcript(t, audio),
                    patient: false,
                },
                Ok((Err(SttError::Cancelled), _)) => {
                    // Barge-in, cancel or shutdown: the job is stale, nobody is waiting for it.
                    tracing::debug!("transcription cancelled");
                    TaskMsg::TranscribeFailed {
                        job,
                        spoken: errors::say(Msg::SttFailure),
                    }
                }
                Ok((Err(e), _)) => {
                    tracing::warn!("transcription failed: {e}");
                    // The model is loaded on demand, so a missing or broken file shows up here.
                    let spoken = match e {
                        SttError::ModelMissing(_) => errors::say(Msg::SttMissing),
                        SttError::Load { .. } => errors::say(Msg::SttLoadFailed),
                        _ => errors::say(Msg::SttFailure),
                    };
                    TaskMsg::TranscribeFailed { job, spoken }
                }
                Err(e) => {
                    tracing::error!("transcription task failed: {e}");
                    TaskMsg::TranscribeFailed {
                        job,
                        spoken: errors::say(Msg::SttFailure),
                    }
                }
            };
            let _ = tx.send(msg);
        });
        None
    }

    fn start_turn(&mut self, job: JobId) {
        let this = self.heard.take().filter(|(j, _)| *j == job).map(|(_, h)| h);
        let Some(heard) = merge_heard(self.held.take(), this) else {
            tracing::error!(job, "turn requested without a transcript");
            let _ = self.msgs_tx.send(TaskMsg::Finished { job });
            return;
        };
        let (Some(agent), Some(tts), Some(player)) = (
            self.rt.agent.clone(),
            self.rt.tts.clone(),
            self.rt.player.clone(),
        ) else {
            tracing::error!(job, "turn requested but the agent or audio is missing");
            let _ = self.msgs_tx.send(TaskMsg::Finished { job });
            return;
        };
        // What was said stays out of the log file (it is private); how well it went does not.
        tracing::info!(
            confidence = heard.confidence,
            language = heard.language.as_deref().unwrap_or("?"),
            stt_ms = heard.stt_ms,
            "heard"
        );
        tracing::debug!(text = %heard.text, "transcript");
        self.last_user_text = Some(heard.text.clone());

        let mut timing = self.timing.take().unwrap_or(JobTiming {
            end_of_speech: Instant::now(),
            voice_end: Instant::now(),
            fast_end: false,
            speech_ms: 0,
            stt_ms: 0,
            stt_confidence: 0.0,
            language: None,
        });
        timing.stt_ms = heard.stt_ms;
        timing.stt_confidence = heard.confidence;
        timing.language = heard.language.clone();
        let claim = self.claim(&heard);
        // A voice turn nobody claims still goes past the plugins' ears before the model answers.
        let hear = if claim.is_none() {
            self.turn_input(&heard)
        } else {
            None
        };
        let flags = self
            .fast_end
            .begin_turn(timing.fast_end, job, &heard, timing.end_of_speech);

        let cancel = CancellationToken::new();
        let gate = PlayGate::new_waiting(
            Arc::new(player) as Arc<dyn AudioOut>,
            self.echo.ready.subscribe(),
        );
        self.job = Some(JobHandle {
            id: job,
            cancel: cancel.clone(),
            gate: Arc::clone(&gate),
            touches_session: true,
            _display: self.show_sentences(&gate, &cancel),
        });

        if let Some((plugin, input)) = claim {
            self.tasks.spawn(run_plugin_turn(PluginTurnCtx {
                job,
                plugin,
                input,
                tts,
                gate,
                cancel,
                tx: self.msgs_tx.clone(),
                ui: Arc::clone(&self.ui),
                timing,
                flags,
            }));
            return;
        }
        let ctx = TurnCtx {
            // The user said goodbye while the agent was busy: the turn task ends that
            // conversation as soon as it has the agent, so this turn starts a fresh one.
            end_first: std::mem::take(&mut self.pending_end_session),
            job,
            turn: UserTurn {
                text: heard.text,
                stt_confidence: Some(heard.confidence),
                language: heard.language,
                // Every spoken turn has the overlay for now; a headphones-only or remote
                // channel sets this to false.
                screen: true,
            },
            agent,
            tts,
            gate,
            cancel,
            tx: self.msgs_tx.clone(),
            ui: Arc::clone(&self.ui),
            timing,
            flags,
            provider_id: self.rt.fast_provider_id.clone(),
            earcons: self.rt.cfg.audio.earcons,
            hear: hear.map(|input| (Arc::clone(&self.rt.plugins), input)),
        };
        self.tasks.spawn(run_turn_job(ctx));
    }

    /// The plugin that wants to answer this understood turn itself, with the turn as it sees it.
    /// None when no plugin is enabled or wants it, and while an action waits for the user's yes
    /// (that answer belongs to the agent). Voice only: text mode has no audio to offer.
    fn claim(&self, heard: &Heard) -> Option<(Arc<dyn Plugin>, TurnInput)> {
        let input = self.turn_input(heard)?;
        let plugin = self.rt.plugins.claimant(&input)?;
        Some((plugin, input))
    }

    /// The turn as a plugin sees it. None for a turn heard without audio (text mode) and while
    /// an action waits for the user's yes.
    fn turn_input(&self, heard: &Heard) -> Option<TurnInput> {
        let audio = heard.audio.clone()?;
        let confirming = self.rt.agent.as_ref().is_none_or(|a| match a.try_lock() {
            Ok(agent) => agent.has_pending_confirmation(),
            Err(_) => true,
        });
        if confirming {
            return None;
        }
        Some(TurnInput {
            text: heard.text.clone(),
            language: heard.language.clone(),
            confidence: Some(heard.confidence),
            audio,
        })
    }

    /// Show each sentence in the overlay at the moment it starts playing. The task ends with
    /// the returned handle (the job's), however the conversation ends.
    fn show_sentences(
        &self,
        gate: &Arc<PlayGate>,
        cancel: &CancellationToken,
    ) -> Option<AbortOnDrop> {
        if !self.rt.cfg.assistant.overlay {
            return None;
        }
        let mut queued = gate.subscribe();
        let (ui, cancel) = (Arc::clone(&self.ui), cancel.clone());
        Some(AbortOnDrop(tokio::spawn(async move {
            while let Some((starts_at, text)) = queued.recv().await {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    () = tokio::time::sleep_until(tokio::time::Instant::from_std(starts_at)) => {}
                }
                ui.emit(UiEvent::Reply(text));
            }
        })))
    }

    /// Speak a fixed message as a job (used for errors and "Sorry, I didn't catch that.").
    fn start_notice(&mut self, job: JobId, text: String) {
        let guard = FinishGuard {
            job,
            tx: self.msgs_tx.clone(),
        };
        let (Some(tts), Some(player)) = (self.rt.tts.clone(), self.rt.player.clone()) else {
            tracing::warn!(job, "cannot speak {text:?}: no voice or audio output");
            drop(guard);
            return;
        };
        tracing::info!(job, %text, "speaking notice");
        // Something is about to be said between a pending confirmation question and the user's
        // answer (a timer, a finished task). The question no longer counts as the latest thing
        // heard: the whole of it is spoken again right after the notice (never before: alarms
        // are not delayed), and a yes only counts after that.
        let agent = self.rt.agent.clone();
        let question = agent.as_ref().and_then(|a| {
            a.try_lock()
                .ok()
                .filter(|a| a.has_pending_confirmation())
                .and_then(|a| a.reask_confirmation())
        });
        let cancel = CancellationToken::new();
        let gate = PlayGate::new_waiting(
            Arc::new(player) as Arc<dyn AudioOut>,
            self.echo.ready.subscribe(),
        );
        self.job = Some(JobHandle {
            id: job,
            cancel: cancel.clone(),
            gate: Arc::clone(&gate),
            touches_session: false,
            _display: self.show_sentences(&gate, &cancel),
        });
        self.tasks.spawn(async move {
            let _guard = guard;
            let Some(question) = question else {
                speak_once(tts, gate, cancel, &text, || {}).await;
                return;
            };
            let heard = speak_notice_then_question(tts, gate, cancel, &text, &question).await;
            if let Some(agent) = agent {
                agent.lock().await.confirmation_delivered(heard);
            }
        });
    }

    /// Cancel the running turn and silence the speaker now. Does not wait for the task: the
    /// next listen starts immediately and the old task's events are ignored (stale job id).
    fn cancel_job(&mut self) {
        self.heard = None;
        self.held = None;
        self.utterance = None;
        self.cancel_early();
        if let Some(flag) = self.stt_cancel.take() {
            // Abort a transcription in flight instead of letting it hold the model.
            flag.store(true, Ordering::SeqCst);
        }
        if let Some(job) = self.job.take() {
            tracing::debug!(job = job.id, "cancelling job");
            // Order matters: cancel first so the TTS worker stops, then close the gate and stop
            // the player; the gate makes late audio from the worker impossible.
            job.cancel.cancel();
            job.gate.close_and_stop();
            self.remember_playback(Arc::clone(&job.gate));
        } else if let Some(player) = &self.rt.player {
            // A transcription (no gate) or a notice without a handle: still make sure it is quiet.
            player.stop();
        }
    }

    /// Rebuild the runtime in the background from the new config, sharing every component whose
    /// settings did not change. At most one reload runs at a time; a request that comes while
    /// one builds is remembered and runs right after it, so a newer save is never dropped.
    fn start_reload(&mut self) {
        if self.reload_in_flight {
            self.reload_again = true;
            self.ui.emit(UiEvent::Notice(
                "Already reloading the config; I'll load it again after.".into(),
            ));
            return;
        }
        self.reload_in_flight = true;
        self.ui.emit(UiEvent::Notice("Reloading config…".into()));
        let path = self.config_path.clone();
        let needs = self.needs;
        let reuse = self.rt.reuse();
        let tx = self.msgs_tx.clone();
        self.tasks.spawn(async move {
            let result = async {
                let cfg = Config::load_from(&path).map_err(|e| e.to_string())?;
                Runtime::rebuild(Arc::new(cfg), needs, reuse)
                    .await
                    .map(Box::new)
                    .map_err(|e| format!("{e:#}"))
            }
            .await;
            let _ = tx.send(TaskMsg::Reloaded(result));
        });
    }

    /// A reload finished building. Swap it in when idle; otherwise keep it until then (the user
    /// pressed the key meanwhile, and the work should not be thrown away).
    fn on_reloaded(&mut self, result: Result<Box<Runtime>, String>) {
        let new = match result {
            Ok(rt) => rt,
            Err(e) => {
                tracing::warn!("config reload failed: {e}");
                self.ui.emit(UiEvent::Notice(format!("Reload failed: {e}")));
                return;
            }
        };
        if let Some(older) = self.parked.replace(new) {
            tokio::spawn(older.shutdown());
        }
        if self.machine.phase == Phase::Idle {
            self.apply_parked_reload();
        } else {
            self.ui.emit(UiEvent::Notice(
                "Config reloaded; it will apply when Emily is idle.".into(),
            ));
        }
    }

    /// Swap in a finished reload as soon as the machine is idle.
    fn apply_parked_reload(&mut self) {
        if self.machine.phase != Phase::Idle {
            return;
        }
        let Some(new) = self.parked.take() else {
            return;
        };
        let old = std::mem::replace(&mut self.rt, *new);
        // The setting or the profile may have changed: the next conversation loads afresh.
        self.voice_slot.unload();
        self.set_voice_gate(None);
        // The registry is the same object (a reload keeps it); this makes sure it is ours.
        self.rt.jobs.set_listener(self.job_tx.clone());
        self.rt.timers.set_listener(self.timer_tx.clone());
        self.rt.schedules.set_listener(self.schedule_tx.clone());
        // The old agent may still be winding down a turn: wait for it (a little) in the
        // background rather than dropping its conversation unsaved.
        if let Some(agent) = old.agent.clone()
            && let Some(consolidator) = old.consolidator.clone()
        {
            self.consolidations.spawn(async move {
                // The old tools are not shared with the new runtime (a reload builds its own
                // registry, project folder and undo journal), so ending the session resets
                // nothing the new conversation uses.
                let Ok(mut agent) = tokio::time::timeout(WIND_DOWN, agent.lock()).await else {
                    tracing::warn!("the old conversation was still busy; it is not saved");
                    return;
                };
                if let Some(history) = agent.end_session() {
                    drop(agent);
                    consolidator.run(history).await;
                }
            });
        }
        // Components the new runtime shares are left running; the rest are released.
        tokio::spawn(old.shutdown());
        self.last_user_text = None;
        self.wake_extra = self.rt.cfg.assistant.wake_extra_keywords.clone();
        self.machine.policy = self.policy();
        self.ui.emit(UiEvent::Mode(self.machine.policy.assistant));
        self.prepare_wake();
        self.rt.spawn_warmup();
        tracing::info!("config reloaded");
        match self.rt.problem_summary() {
            Some(summary) => self.ui.emit(UiEvent::Notice(summary)),
            None => {
                self.ui.emit(UiEvent::Notice("Config reloaded.".into()));
                self.last_published = None;
                self.publish(AssistantState::Idle);
            }
        }
    }

    /// Stop audio, let the turn wind down, save the conversation to memory (within
    /// [`SHUTDOWN_BUDGET`]) and disconnect tools.
    async fn graceful_shutdown(&mut self) {
        tracing::info!("shutting down");
        // The one thing besides `cancel_task` and its time budget that stops the background task.
        if self.rt.jobs.cancel().is_some() {
            let _ = tokio::time::timeout(WIND_DOWN, self.rt.jobs.wait_idle()).await;
        }
        self.ask_cancel.cancel();
        // What waits will never be run or said: a task that did not run is worth telling.
        let name = self.rt.cfg.agent.display_name().to_owned();
        for text in self.proactive.drain_for_shutdown() {
            (self.notifier)(&name, &text);
        }
        self.cancel_job();
        self.cancel_training();
        self.discard_capture();
        self.release_echo();
        if let Some(releasing) = self.echo.releasing.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), releasing).await;
        }
        if let WakeSlot::Running { listener, .. } = std::mem::replace(&mut self.wake, WakeSlot::Off)
        {
            let _ = tokio::task::spawn_blocking(move || listener.stop()).await;
        }
        if let Some(player) = &self.rt.player {
            player.stop();
        }
        // Let cancelled tasks finish so the agent is no longer locked.
        let _ = tokio::time::timeout(WIND_DOWN, async {
            while self.tasks.join_next().await.is_some() {}
        })
        .await;
        self.tasks.abort_all();

        let finish = async {
            if let Some(agent) = &self.rt.agent
                && let Ok(mut agent) = tokio::time::timeout(WIND_DOWN, agent.lock()).await
                && let Some(history) = agent.end_session()
                && let Some(consolidator) = self.rt.consolidator.clone()
            {
                self.consolidations
                    .spawn(async move { consolidator.run(history).await });
            }
            while self.consolidations.join_next().await.is_some() {}
        };
        if tokio::time::timeout(SHUTDOWN_BUDGET, finish).await.is_err() {
            tracing::warn!(
                "saving memories timed out after {}s; exiting anyway",
                SHUTDOWN_BUDGET.as_secs()
            );
            self.consolidations.abort_all();
        }
        if let Some(parked) = self.parked.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), parked.shutdown()).await;
        }
        if let Some(mcp) = self.rt.mcp.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), mcp.shutdown()).await;
        }
    }
}

/// The menu-bar line for the background task: "Working on: chess program, 2 min, 3 files".
fn task_line(status: &JobStatus) -> Option<String> {
    let JobStatus::Running(job) = status else {
        return None;
    };
    let mut line = format!("Working on: {}", job.title);
    let minutes = job.elapsed.as_secs() / 60;
    if minutes > 0 {
        line.push_str(&format!(", {minutes} min"));
    }
    match job.files.len() {
        0 => {}
        1 => line.push_str(", 1 file"),
        n => line.push_str(&format!(", {n} files")),
    }
    Some(truncate_chars(&line, 80))
}

/// Everything a turn task needs; moved into the task.
struct TurnCtx {
    /// End the agent's current conversation (and consolidate it) before running this turn.
    end_first: bool,
    job: JobId,
    turn: UserTurn,
    agent: Arc<tokio::sync::Mutex<emily_agent::Agent>>,
    tts: Arc<dyn emily_tts::TextToSpeech>,
    gate: Arc<PlayGate>,
    cancel: CancellationToken,
    tx: UnboundedSender<TaskMsg>,
    ui: Arc<dyn UiSink>,
    timing: JobTiming,
    flags: Arc<TurnFlags>,
    provider_id: String,
    earcons: bool,
    /// The plugins and this voice turn's audio, so they can listen before the model answers.
    hear: Option<(Arc<emily_plugin::PluginSet>, TurnInput)>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Aborts the task when dropped.
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The tool running now and when it started.
type RunningTool = Arc<Mutex<Option<(String, Instant)>>>;

/// Reports turn progress to the loop and the UI.
struct TurnProgress {
    job: JobId,
    tx: UnboundedSender<TaskMsg>,
    ui: Arc<dyn UiSink>,
    gate: Arc<PlayGate>,
    /// The tool that is running now and since when, for [`watch_audio`] and the reassurance.
    running_tool: RunningTool,
    /// Cleared when a tool starts, so a report from an earlier tool is not repeated.
    latest_progress: LatestProgress,
    flags: Arc<TurnFlags>,
}

impl TurnProgress {
    /// Show "Thinking". While audio is still queued the display stays on Speaking instead:
    /// [`watch_audio`] reports Thinking when the audio runs out.
    fn thinking(&self, tool: Option<String>) {
        if self.gate.lead().is_zero() {
            let _ = self.tx.send(TaskMsg::Progress {
                job: self.job,
                state: AssistantState::Thinking { tool },
            });
        }
    }
}

impl TurnObserver for TurnProgress {
    fn text_delta(&mut self, delta: &str) {
        self.ui.emit(UiEvent::AssistantDelta(delta.to_owned()));
    }

    fn tool_started(&mut self, name: &str) {
        self.flags.tool_started.store(true, Ordering::SeqCst);
        *lock(&self.running_tool) = Some((name.to_owned(), Instant::now()));
        *lock(&self.latest_progress) = None;
        self.thinking(Some(name.to_owned()));
    }

    fn tool_finished(&mut self, _name: &str, _ok: bool) {
        *lock(&self.running_tool) = None;
        self.thinking(None);
    }
}

/// Keeps the display honest while a turn is still running: each time audio starts, wait for it
/// to run out (a spoken hint, say) and then show Thinking again, with the tool if one is still
/// running, instead of leaving the display on Speaking through a long tool call. Re-arms the
/// sink so that the next sentence reports Speaking again.
async fn watch_audio(
    job: JobId,
    tx: UnboundedSender<TaskMsg>,
    gate: Arc<PlayGate>,
    audio_started: Arc<Notify>,
    rearm: Rearm,
    running_tool: RunningTool,
) {
    let send = |state| {
        let _ = tx.send(TaskMsg::Progress { job, state });
    };
    loop {
        audio_started.notified().await;
        loop {
            let lead = gate.lead();
            if lead.is_zero() {
                break;
            }
            tokio::time::sleep(lead).await;
        }
        let tool = lock(&running_tool).as_ref().map(|(name, _)| name.clone());
        send(AssistantState::Thinking { tool });
        rearm.rearm();
        // A sentence may have been queued between the check and the re-arm.
        if !gate.lead().is_zero() {
            send(AssistantState::Speaking);
        }
    }
}

/// The latest progress report from the running tool ("Wrote parser.py"), if it sent one.
type LatestProgress = Arc<Mutex<Option<String>>>;

/// How [`reassure_while_working`] paces and words itself.
struct ReassureCfg {
    pacing: progress::Pacing,
    /// How often to check whether it is time.
    tick: Duration,
    /// What to say when the tool has reported no progress.
    phrase: String,
    /// The time source (a test drives its own).
    clock: fn_clock::Clock,
}

mod fn_clock {
    use std::sync::Arc;
    use std::time::Instant;

    /// Where "now" comes from.
    pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

    pub fn system() -> Clock {
        Arc::new(Instant::now)
    }
}

/// While a tool runs for a long time, say now and then that Emily is still on it, but never over
/// other speech: the tool's latest progress report when there is a new one, else `phrase`
/// ("Still working on it."). Backs off per [`progress::Pacing`]. Checks
/// every `tick`.
async fn reassure_while_working(
    say: SayHandle,
    gate: Arc<PlayGate>,
    running: RunningTool,
    latest: LatestProgress,
    cfg: ReassureCfg,
) {
    let ReassureCfg {
        pacing,
        tick,
        phrase,
        clock,
    } = cfg;
    let mut ticker = tokio::time::interval(tick);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_said = None;
    let mut said = 0u32;
    let mut last_report: Option<String> = None;
    loop {
        ticker.tick().await;
        let since = lock(&running).as_ref().map(|(_, since)| *since);
        let now = clock();
        if gate.lead().is_zero() && progress::reassurance_due(pacing, since, last_said, said, now) {
            // A report already spoken is not repeated; the generic phrase stands in.
            let report = lock(&latest)
                .clone()
                .filter(|r| last_report.as_ref() != Some(r));
            let text = report
                .as_deref()
                .and_then(progress::spoken_progress)
                .unwrap_or_else(|| phrase.clone());
            if !say.say(text).await {
                break;
            }
            if report.is_some() {
                last_report = report;
            }
            last_said = Some(now);
            said += 1;
        }
    }
}

/// Remember each progress report from a tool as the latest and show it on the card.
async fn forward_tool_progress(
    mut reports: tokio::sync::mpsc::UnboundedReceiver<emily_agent::ToolProgress>,
    latest: LatestProgress,
    ui: Arc<dyn UiSink>,
) {
    while let Some(report) = reports.recv().await {
        let message = report.message.trim().to_owned();
        if message.is_empty() {
            continue;
        }
        ui.emit(UiEvent::Progress(truncate_chars(&message, 80)));
        *lock(&latest) = Some(message);
    }
}

/// The turn task: run the agent, speak the reply sentence by sentence, report the outcome.
async fn run_turn_job(ctx: TurnCtx) {
    let TurnCtx {
        end_first,
        job,
        turn,
        agent,
        tts,
        gate,
        cancel,
        tx,
        ui,
        timing,
        flags,
        provider_id,
        earcons,
        hear,
    } = ctx;
    // Always reports `Finished`, even if this task panics or is dropped.
    let _finished = FinishGuard {
        job,
        tx: tx.clone(),
    };

    let marks = Arc::new(TurnMarks::default());
    let audio_started = Arc::new(Notify::new());
    let sink = {
        let marks = Arc::clone(&marks);
        let tx = tx.clone();
        let audio_started = Arc::clone(&audio_started);
        let flags = Arc::clone(&flags);
        SpeechSink::start(tts, Arc::clone(&gate), cancel.clone(), move || {
            flags.spoke.store(true, Ordering::SeqCst);
            let _ = marks.first_audio.set(Instant::now());
            let _ = tx.send(TaskMsg::Progress {
                job,
                state: AssistantState::Speaking,
            });
            audio_started.notify_one();
        })
    };
    let running_tool = Arc::new(Mutex::new(None));
    let latest_progress: LatestProgress = Arc::new(Mutex::new(None));
    let _watcher = AbortOnDrop(tokio::spawn({
        let (tx, gate, running_tool) = (tx.clone(), Arc::clone(&gate), Arc::clone(&running_tool));
        let rearm = sink.rearm_handle();
        let cancel = cancel.clone();
        async move {
            tokio::select! {
                () = cancel.cancelled() => {}
                () = watch_audio(job, tx, gate, audio_started, rearm, running_tool) => {}
            }
        }
    }));
    let _reassure = AbortOnDrop(tokio::spawn(reassure_while_working(
        sink.say_handle(),
        Arc::clone(&gate),
        Arc::clone(&running_tool),
        Arc::clone(&latest_progress),
        ReassureCfg {
            pacing: progress::Pacing::default(),
            tick: Duration::from_secs(1),
            phrase: errors::say(Msg::StillWorking),
            clock: fn_clock::system(),
        },
    )));
    let mut progress = TurnProgress {
        job,
        tx: tx.clone(),
        ui: Arc::clone(&ui),
        gate: Arc::clone(&gate),
        running_tool,
        latest_progress: Arc::clone(&latest_progress),
        flags: Arc::clone(&flags),
    };
    let user_text = turn.text.clone();

    // Let the plugins listen first, so their note is ready when the agent asks for notes. It
    // runs off the async threads, and a cancelled job does not wait for it.
    if let Some((plugins, input)) = hear {
        let listening = tokio::task::spawn_blocking(move || plugins.hear(&input));
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                sink.finish().await;
                return;
            }
            done = listening => {
                if let Err(e) = done {
                    tracing::warn!(error = %e, "a plugin failed while listening to a turn");
                }
            }
        }
    }

    // The agent is locked by a cancelled predecessor for a moment at most.
    let locked = tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        guard = agent.lock() => Some(guard),
    };
    let Some(mut agent) = locked else {
        sink.finish().await;
        return;
    };
    if end_first && let Some(history) = agent.end_session() {
        let _ = tx.send(TaskMsg::Consolidate(history));
    }
    // Long tools ("Wrote parser.py") report here: the card shows the latest and the next
    // reassurance says it.
    let (progress_tx, progress_rx) = tokio::sync::mpsc::unbounded_channel();
    agent.set_progress_sink(progress_tx);
    let _progress_reports = AbortOnDrop(tokio::spawn(forward_tool_progress(
        progress_rx,
        Arc::clone(&latest_progress),
        Arc::clone(&ui),
    )));
    let run = drive_turn(&mut agent, turn, Some(&sink), &cancel, &mut progress).await;
    agent.clear_progress_sink();
    // From here on the model is done: the last audio draining is not "thinking", and nobody
    // needs reassuring (the handle must go, or the speech queue would never close).
    drop(_watcher);
    drop(_reassure);

    match &run.result {
        Ok(emily_agent::TurnOutcome::Completed { text }) => {
            ui.emit(UiEvent::LastExchange {
                user: user_text,
                assistant: text.clone(),
            });
        }
        Ok(emily_agent::TurnOutcome::Cancelled { .. }) => {}
        Err(e) => {
            tracing::error!(error = %e, "turn failed");
            if let Some(message) = errors::spoken_agent_error(e, &provider_id) {
                if earcons {
                    gate.cue(Cue::Error);
                }
                sink.say(message).await;
            }
        }
    }
    let report = sink.finish().await;
    let cancelled = cancel.is_cancelled();
    // A confirmation question only counts once the user has heard all of it: not cut off by a
    // barge-in, no sentence skipped by a failing voice. Otherwise the next "yes" asks again.
    if run.confirmation.is_some() {
        let played = question_played(&report, &gate, run.reply_sentences, cancelled);
        match played {
            QuestionPlayed::Complete => {}
            // The user talked over it after hearing a good part: if what they said is a clear
            // yes, that answers it; anything else is handled as usual.
            QuestionPlayed::CutByUser { heard } => tracing::info!(
                heard_ms = heard.as_millis() as u64,
                "the user talked over the confirmation question"
            ),
            QuestionPlayed::Incomplete => tracing::warn!(
                "the confirmation question was not heard completely; it will be asked again"
            ),
        }
        agent.confirmation_delivered(played);
    }
    if report.spoken == 0 && report.failures > 0 && !cancelled && earcons {
        // The voice is broken: at least make some noise.
        gate.cue(Cue::Error);
    }

    // A reply the model had finished, cut short while it was being spoken: the history must say
    // what was actually heard, not the whole reply. (A reply cut off mid-generation is already
    // stored as what was produced, marked interrupted, by the agent itself.)
    let mut interrupted = false;
    let taken_back = cancelled && flags.take_back.load(Ordering::SeqCst);
    if taken_back {
        // The user carried on before anything was said or done: the request will come again,
        // whole, so this exchange must not stay in the conversation.
        let removed = agent.discard_last_exchange();
        tracing::info!(removed, "turn taken back: the user carried on talking");
    } else if cancelled
        && matches!(run.result, Ok(emily_agent::TurnOutcome::Completed { .. }))
        && let Some(prefix) = interrupted_prefix(&gate.playback(), run.reply_sentences)
    {
        agent.mark_interrupted(&prefix);
        interrupted = true;
    }
    drop(agent);

    // Every latency is counted from when the voice really stopped, the moment the user starts
    // waiting; `recording_ended_after_voice_ms` is how long the recording took to end.
    let since_voice = |t: Instant| t.saturating_duration_since(timing.voice_end).as_millis() as u64;
    tracing::info!(
        speech_ms = timing.speech_ms,
        stt_ms = timing.stt_ms,
        stt_confidence = timing.stt_confidence,
        language = timing.language.as_deref().unwrap_or("?"),
        recording_ended_after_voice_ms = since_voice(timing.end_of_speech),
        first_token_ms = run.first_token.map(since_voice),
        first_audio_ms = marks.first_audio.get().copied().map(since_voice),
        total_ms = since_voice(Instant::now()),
        fast_end = timing.fast_end,
        tools = ?run.tools,
        cancelled,
        interrupted,
        "turn complete"
    );
}

/// Everything a claimed turn's task needs; moved into the task.
struct PluginTurnCtx {
    job: JobId,
    plugin: Arc<dyn Plugin>,
    input: TurnInput,
    tts: Arc<dyn emily_tts::TextToSpeech>,
    gate: Arc<PlayGate>,
    cancel: CancellationToken,
    tx: UnboundedSender<TaskMsg>,
    ui: Arc<dyn UiSink>,
    timing: JobTiming,
    flags: Arc<TurnFlags>,
}

/// How long a cancelled claimed turn waits for `answer` to finish before it gives up on
/// undoing it.
const PLUGIN_ANSWER_GRACE: Duration = Duration::from_secs(2);

/// The user carried on after a fast end of turn and this claimed turn was cancelled before any
/// of its reply played: its first part will come back joined with the rest, so the plugin
/// undoes what answering it changed. (Once the reply has been heard the step stands.)
fn take_back_if_asked(plugin: &dyn Plugin, flags: &TurnFlags) {
    if flags.take_back.load(Ordering::SeqCst) && !flags.spoke.load(Ordering::SeqCst) {
        tracing::info!(plugin = plugin.id(), "claimed turn taken back");
        plugin.turn_taken_back();
    }
}

/// `text` as the sentence-sized pieces the speech pipeline synthesises one after the other
/// (the same cuts as a streamed reply; see [`SentenceChunker`]).
fn speech_sentences(text: &str) -> Vec<String> {
    let mut chunker = SentenceChunker::new();
    let mut out = chunker.push(text);
    out.extend(chunker.finish());
    out
}

/// The task of a turn a plugin claimed. It looks like any assistant turn to the rest of the app
/// (same speech queue, display, barge-in, cancel and follow-up) but never reaches the agent, so
/// the exchange is not in its history: the plugin's note tells the model about it later.
async fn run_plugin_turn(ctx: PluginTurnCtx) {
    let PluginTurnCtx {
        job,
        plugin,
        input,
        tts,
        gate,
        cancel,
        tx,
        ui,
        timing,
        flags,
    } = ctx;
    // Always reports `Finished`, even if this task panics or is dropped.
    let _finished = FinishGuard {
        job,
        tx: tx.clone(),
    };
    let user_text = input.text.clone();
    let answering = plugin.answer(input);
    tokio::pin!(answering);
    let reply = tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        reply = &mut answering => Some(reply),
    };
    let Some(reply) = reply else {
        tracing::info!(plugin = plugin.id(), "claimed turn cancelled");
        // `answer` may be part-way through changing the plugin's state (its work runs on a
        // blocking thread and cannot be stopped): let it finish so that taking the turn back
        // undoes all of it (but not for ever: a hung plugin must not hold the turn).
        if tokio::time::timeout(PLUGIN_ANSWER_GRACE, answering)
            .await
            .is_ok()
        {
            take_back_if_asked(plugin.as_ref(), &flags);
        }
        return;
    };

    // The card appears with the first word of the speech.
    let card: Arc<Mutex<Option<Card>>> = Arc::new(Mutex::new(reply.card));
    let sink = {
        let (card, ui, tx, flags) = (
            Arc::clone(&card),
            Arc::clone(&ui),
            tx.clone(),
            Arc::clone(&flags),
        );
        SpeechSink::start(tts, Arc::clone(&gate), cancel.clone(), move || {
            flags.spoke.store(true, Ordering::SeqCst);
            let _ = tx.send(TaskMsg::Progress {
                job,
                state: AssistantState::Speaking,
            });
            if let Some(card) = lock(&card).take() {
                ui.emit(UiEvent::Card(Some(card)));
            }
        })
    };
    let speech = reply.speech.trim().to_owned();
    // Sentence by sentence, like an assistant reply: the first one plays while the rest is
    // still being synthesised (one long chunk made the learner wait for all of it).
    for sentence in speech_sentences(&speech) {
        if !sink.say(sentence).await {
            break;
        }
    }
    sink.finish().await;
    if cancel.is_cancelled() {
        take_back_if_asked(plugin.as_ref(), &flags);
    }
    // Nothing was said (no speech, or the voice failed): the card is still worth showing.
    if !cancel.is_cancelled()
        && let Some(card) = lock(&card).take()
    {
        ui.emit(UiEvent::Card(Some(card)));
    }
    if !speech.is_empty() {
        // A plugin that grades the audio shows what it heard, not the recogniser's guess.
        let user = match reply.heard.as_deref().map(str::trim) {
            Some(heard) if !heard.is_empty() => heard.to_owned(),
            _ => user_text,
        };
        ui.emit(UiEvent::LastExchange {
            user,
            assistant: speech,
        });
    }
    tracing::info!(
        plugin = plugin.id(),
        stt_ms = timing.stt_ms,
        total_ms = Instant::now()
            .saturating_duration_since(timing.voice_end)
            .as_millis() as u64,
        cancelled = cancel.is_cancelled(),
        "claimed turn complete"
    );
}

/// The signals that ask Emily to quit: `SIGINT` and `SIGTERM` on macOS; Ctrl+C, Ctrl+Break,
/// closing the console and shutting Windows down on Windows.
#[cfg(unix)]
struct QuitSignals {
    int: tokio::signal::unix::Signal,
    term: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl QuitSignals {
    fn install() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            int: signal(SignalKind::interrupt())?,
            term: signal(SignalKind::terminate())?,
        })
    }

    /// Wait for the next signal.
    async fn recv(&mut self) {
        tokio::select! {
            _ = self.int.recv() => {}
            _ = self.term.recv() => {}
        }
    }
}

#[cfg(windows)]
struct QuitSignals {
    ctrl_c: tokio::signal::windows::CtrlC,
    ctrl_break: tokio::signal::windows::CtrlBreak,
    ctrl_close: tokio::signal::windows::CtrlClose,
    ctrl_shutdown: tokio::signal::windows::CtrlShutdown,
}

#[cfg(windows)]
impl QuitSignals {
    fn install() -> std::io::Result<Self> {
        use tokio::signal::windows;
        Ok(Self {
            ctrl_c: windows::ctrl_c()?,
            ctrl_break: windows::ctrl_break()?,
            ctrl_close: windows::ctrl_close()?,
            ctrl_shutdown: windows::ctrl_shutdown()?,
        })
    }

    /// Wait for the next signal.
    async fn recv(&mut self) {
        tokio::select! {
            _ = self.ctrl_c.recv() => {}
            _ = self.ctrl_break.recv() => {}
            _ = self.ctrl_close.recv() => {}
            _ = self.ctrl_shutdown.recv() => {}
        }
    }
}

/// Wait for a quit signal (see [`QuitSignals`]) and ask the orchestrator to shut down. A second
/// signal exits the process immediately, so a stuck shutdown can always be escaped.
pub fn spawn_signal_handler(inputs: InputSender) -> JoinHandle<()> {
    tokio::spawn(async move {
        let Ok(mut signals) = QuitSignals::install() else {
            tracing::warn!("could not install signal handlers");
            return;
        };
        let mut first = true;
        loop {
            signals.recv().await;
            if first {
                first = false;
                tracing::info!("signal received; shutting down");
                inputs.send(Input::Shutdown);
            } else {
                tracing::warn!("second signal; exiting now");
                std::process::exit(130);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use emily_plugin::{ListenPolicy, PluginSet, TurnReply};
    use futures::future::BoxFuture;

    use super::*;
    use crate::errors::MIC_PERMISSION_STATUS;
    use crate::testkit::{FakeOut, LenTts, ScriptedProvider, agent_with, lock, reply, tool_round};

    #[derive(Default)]
    struct RecordingUi(Mutex<Vec<UiEvent>>);

    impl UiSink for RecordingUi {
        fn emit(&self, event: UiEvent) {
            lock(&self.0).push(event);
        }
    }

    impl RecordingUi {
        fn events(&self) -> Vec<UiEvent> {
            lock(&self.0).clone()
        }

        fn notices(&self) -> Vec<String> {
            lock(&self.0)
                .iter()
                .filter_map(|e| match e {
                    UiEvent::Notice(n) => Some(n.clone()),
                    _ => None,
                })
                .collect()
        }
    }

    /// A runtime with no components at all (nothing is loaded, nothing touches the machine).
    async fn empty_runtime() -> Runtime {
        Runtime::build(Arc::new(Config::default()), Needs::default())
            .await
            .expect("build")
    }

    async fn orchestrator() -> (Orchestrator, Arc<RecordingUi>) {
        let ui = Arc::new(RecordingUi::default());
        let (_inputs, receiver) = input_channel();
        let mut orchestrator = Orchestrator::new(
            empty_runtime().await,
            Arc::clone(&ui) as Arc<dyn UiSink>,
            receiver,
            PathBuf::from("/nonexistent/emily-test/config.toml"),
            Needs::default(),
        );
        // Tests must never open the microphone, download a model or touch the real config.
        orchestrator.machine.policy.follow_up = Duration::ZERO;
        orchestrator.models_dir = None;
        orchestrator.voice_slot.source = voice_slot::Source::none();
        orchestrator.notifier = Arc::new(|_, _| {});
        (orchestrator, ui)
    }

    #[test]
    fn the_early_transcript_is_reused_only_for_the_audio_it_covers() {
        // Same capture, final audio is exactly that pause's snapshot.
        assert!(can_reuse_early(3, 2, 3, Some(2)));
        // Speech came after the snapshot, or after a later pause.
        assert!(!can_reuse_early(3, 2, 3, None));
        assert!(!can_reuse_early(3, 2, 3, Some(3)));
        // A different capture never matches, whatever its pause ids.
        assert!(!can_reuse_early(2, 2, 3, Some(2)));
    }

    fn silence(speech_ms: u32, silent_input: bool) -> Utterance {
        Utterance {
            samples: vec![0.0; 16_000],
            speech_ms,
            silent_input,
            pause_id: None,
            extended: false,
            voice: None,
            ignored_ms: 0,
            trailing_silence_ms: 0,
        }
    }

    fn other_voice(speech_ms: u32) -> Utterance {
        Utterance {
            voice: Some(Verdict::NotMine(0.1)),
            ignored_ms: 1200,
            ..silence(speech_ms, false)
        }
    }

    #[tokio::test]
    async fn another_voice_is_a_quiet_miss_not_a_spoken_apology() {
        let (mut o, ui) = orchestrator().await;
        o.rt.stt = Some(Arc::new(InstantStt));
        o.machine.phase = Phase::Finishing { job: 3 };
        let now = Instant::now();
        // Plenty of "speech", but all of it someone else's.
        o.on_capture_finished(3, now, Ok(other_voice(1500)), now)
            .await;
        assert_eq!(o.machine.phase, Phase::Idle, "nothing to transcribe or say");
        assert!(o.utterance.is_none());
        assert!(o.stt_cancel.is_none(), "no transcription started");
        assert!(o.early.is_none());
        assert!(
            !ui.notices().iter().any(|n| n.contains("catch")),
            "{:?}",
            ui.notices()
        );
    }

    #[tokio::test]
    async fn speech_ignored_as_another_voice_counts_even_if_the_verdict_is_unsure() {
        let (mut o, _ui) = orchestrator().await;
        o.machine.phase = Phase::Finishing { job: 3 };
        let now = Instant::now();
        let u = Utterance {
            voice: Some(Verdict::Unsure(None)),
            ignored_ms: 900,
            ..silence(0, false)
        };
        assert!(ignored_as_another_voice(&u));
        o.on_capture_finished(3, now, Ok(u), now).await;
        assert_eq!(o.machine.phase, Phase::Idle);
        // An unsure or accepted voice is the user.
        assert!(!ignored_as_another_voice(&Utterance {
            voice: Some(Verdict::Unsure(Some(0.3))),
            ..silence(1500, false)
        }));
        assert!(!ignored_as_another_voice(&silence(1500, false)));
    }

    #[tokio::test]
    async fn the_user_with_a_gate_goes_on_to_transcription() {
        let (mut o, _ui) = orchestrator().await;
        o.rt.stt = Some(Arc::new(InstantStt));
        o.machine.phase = Phase::Finishing { job: 3 };
        let now = Instant::now();
        let u = Utterance {
            voice: Some(Verdict::Mine(0.7)),
            ignored_ms: 800,
            ..silence(1500, false)
        };
        o.on_capture_finished(3, now, Ok(u), now).await;
        assert_eq!(o.machine.phase, Phase::Transcribing { job: 3 });
    }

    #[test]
    fn an_early_transcript_never_stands_in_for_audio_that_lost_a_voice() {
        // A snapshot taken before another voice was cut out no longer equals the final
        // audio: the capture then reports no matching pause, and nothing is reused.
        assert!(!can_reuse_early(3, 2, 3, None));
    }

    /// Receive the next background message and handle it.
    async fn pump(o: &mut Orchestrator) {
        let msg = tokio::time::timeout(Duration::from_secs(5), o.msgs_rx.recv())
            .await
            .expect("a message in time")
            .expect("channel open");
        o.on_task_msg(msg).await;
    }

    // ---- capture runs off the loop (#13) and denied permission is announced (#6) --------------

    #[tokio::test]
    async fn a_silent_microphone_is_announced_in_the_tray_and_aloud() {
        let (mut o, ui) = orchestrator().await;
        o.machine.phase = Phase::Finishing { job: 7 };
        let now = Instant::now();
        // Not even a moment of speech was detected, and it still must not be swallowed.
        o.on_capture_finished(7, now, Ok(silence(0, true)), now)
            .await;
        assert!(matches!(o.machine.phase, Phase::Responding { .. }));
        assert!(ui.notices().contains(&MIC_PERMISSION_STATUS.to_owned()));
        assert!(o.utterance.is_none(), "nothing to transcribe");
        // (There is no voice in this runtime, so the notice ends at once.)
        pump(&mut o).await;
        assert_eq!(o.machine.phase, Phase::Idle);
        assert!(errors::say(Msg::MicPermission).contains("Microphone"));
    }

    /// Answers at once.
    struct InstantStt;

    impl SpeechToText for InstantStt {
        fn transcribe(
            &self,
            _samples_16k: &[f32],
            opts: &TranscribeOptions,
        ) -> Result<Transcript, SttError> {
            assert!(opts.cancel.is_some());
            Ok(Transcript {
                text: "what time is it".into(),
                language: Some("en".into()),
                confidence: 0.9,
                elapsed: Duration::from_millis(3),
            })
        }
    }

    /// Records the options of the last transcription.
    struct RecordsOpts(Mutex<Vec<Vec<String>>>, &'static str, &'static str);

    impl SpeechToText for RecordsOpts {
        fn transcribe(
            &self,
            _samples_16k: &[f32],
            opts: &TranscribeOptions,
        ) -> Result<Transcript, SttError> {
            lock(&self.0).push(opts.languages.clone());
            Ok(Transcript {
                text: self.1.into(),
                language: Some(self.2.into()),
                confidence: 0.9,
                elapsed: Duration::from_millis(3),
            })
        }
    }

    #[tokio::test]
    async fn the_recogniser_always_gets_the_configured_language_order() {
        let (mut o, _ui) = orchestrator().await;
        let stt = Arc::new(RecordsOpts(Mutex::new(Vec::new()), "konnichiwa", "ja"));
        o.rt.stt = Some(stt.clone());
        let mut cfg = (*o.rt.cfg).clone();
        cfg.stt.languages = vec!["en".into(), "ja".into()];
        o.rt.cfg = Arc::new(cfg);
        for job in [3, 4] {
            o.machine.phase = Phase::Finishing { job };
            let now = Instant::now();
            o.on_capture_finished(job, now, Ok(silence(1500, false)), now)
                .await;
            // The transcript of the first turn arrives (label ja) before the second is heard.
            while let Ok(Some(msg)) =
                tokio::time::timeout(Duration::from_secs(2), o.msgs_rx.recv()).await
            {
                let done = matches!(msg, TaskMsg::Transcribed { .. });
                o.on_task_msg(msg).await;
                if done {
                    break;
                }
            }
        }
        assert_eq!(
            *lock(&stt.0),
            vec![vec!["en".to_owned(), "ja".to_owned()]; 2],
            "no last-language hint reorders the set"
        );
    }

    /// Counts `prewarm` calls (the models are loaded on demand in the real app).
    #[derive(Default)]
    struct CountsPrewarms {
        stt: std::sync::atomic::AtomicUsize,
        tts: std::sync::atomic::AtomicUsize,
    }

    impl SpeechToText for CountsPrewarms {
        fn transcribe(
            &self,
            _samples_16k: &[f32],
            _opts: &TranscribeOptions,
        ) -> Result<Transcript, SttError> {
            Err(SttError::Cancelled)
        }

        fn prewarm(&self) {
            self.stt.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl emily_tts::TextToSpeech for CountsPrewarms {
        fn synthesize(&self, _text: &str) -> Result<emily_tts::Speech, emily_tts::TtsError> {
            Err(emily_tts::TtsError::Synthesis("unused".into()))
        }

        fn prewarm(&self) {
            self.tts.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn a_wake_word_click_or_hotkey_starts_loading_both_models() {
        for first in [
            Event::Wake {
                kind: WakeKind::Wake,
                own_name: false,
                at: Instant::now(),
            },
            Event::Input(Input::HotkeyDown),
            Event::Input(Input::Toggle),
        ] {
            let (mut o, _ui) = orchestrator().await;
            let counts = Arc::new(CountsPrewarms::default());
            o.rt.stt = Some(counts.clone());
            o.rt.tts = Some(Arc::new(crate::phrases::CachedTts::new(counts.clone())));
            assert_eq!(o.machine.phase, Phase::Idle);
            o.step(first.clone(), Instant::now()).await;
            assert_eq!(counts.stt.load(Ordering::SeqCst), 1, "{first:?}");
            assert_eq!(counts.tts.load(Ordering::SeqCst), 1, "{first:?}");
        }
    }

    struct AnyScore;
    impl emily_audio::SpeakerScorer for AnyScore {
        fn score(&self, _: &[f32]) -> Option<f32> {
            Some(0.9)
        }
    }

    fn some_profile() -> voice_slot::Source {
        voice_slot::Source {
            stamp: || Some(std::time::SystemTime::UNIX_EPOCH),
            load: |_| Ok(Some(VoiceGate::new(Arc::new(AnyScore)))),
        }
    }

    async fn next_msg(o: &mut Orchestrator) -> TaskMsg {
        tokio::time::timeout(Duration::from_secs(5), o.msgs_rx.recv())
            .await
            .expect("a message")
            .expect("open channel")
    }

    #[tokio::test]
    async fn the_voice_gate_loads_with_the_conversation_and_unloads_when_idle() {
        let (mut o, _ui) = orchestrator().await;
        o.voice_slot.source = some_profile();
        assert!(o.voice.is_none());
        o.perform(Action::PrewarmModels).await;
        let msg = next_msg(&mut o).await;
        assert!(matches!(msg, TaskMsg::VoiceGate { .. }));
        o.on_task_msg(msg).await;
        assert!(o.voice.is_some(), "the gate is in use");

        // The next conversation reuses it: nothing loads again.
        o.perform(Action::PrewarmModels).await;
        assert!(o.msgs_rx.try_recv().is_err());

        // A timer from before the last use does nothing; the latest one drops the gate.
        o.on_task_msg(TaskMsg::VoiceIdle { mark: 1 }).await;
        assert!(o.voice.is_some());
        let mark = o.voice_slot.use_mark();
        o.on_task_msg(TaskMsg::VoiceIdle { mark }).await;
        assert!(o.voice.is_none(), "unloaded with the other models");

        // The conversation after that loads it again.
        o.perform(Action::PrewarmModels).await;
        let msg = next_msg(&mut o).await;
        o.on_task_msg(msg).await;
        assert!(o.voice.is_some());
    }

    #[tokio::test]
    async fn without_a_profile_the_model_is_never_loaded() {
        let (mut o, _ui) = orchestrator().await;
        o.voice_slot.source = voice_slot::Source {
            stamp: || None,
            load: |_| panic!("the model must not be loaded without a profile"),
        };
        o.perform(Action::PrewarmModels).await;
        assert!(o.voice.is_none());
        assert!(o.msgs_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_failed_load_leaves_emily_working_without_a_gate() {
        let (mut o, _ui) = orchestrator().await;
        o.voice_slot.source = voice_slot::Source {
            stamp: || Some(std::time::SystemTime::UNIX_EPOCH),
            load: |_| Err(emily_voiceid::VoiceIdError::Model("boom".into())),
        };
        o.perform(Action::PrewarmModels).await;
        let msg = next_msg(&mut o).await;
        o.on_task_msg(msg).await;
        assert!(o.voice.is_none());
        // Not tried again for the same profile: one warning, not one per conversation.
        o.perform(Action::PrewarmModels).await;
        assert!(o.msgs_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_recording_waits_for_a_gate_that_is_still_loading() {
        let (mut o, _ui) = orchestrator().await;
        o.voice_slot.source = some_profile();
        o.perform(Action::PrewarmModels).await;
        // The load is under way; a recording would wait on it.
        assert!(o.voice_slot.pending().is_some());
        let msg = next_msg(&mut o).await;
        o.on_task_msg(msg).await;
        assert!(o.voice_slot.pending().is_none());
    }

    #[tokio::test]
    async fn a_missing_model_does_not_stop_prewarming_the_other() {
        let (mut o, _ui) = orchestrator().await;
        let counts = Arc::new(CountsPrewarms::default());
        o.rt.tts = Some(Arc::new(crate::phrases::CachedTts::new(counts.clone())));
        o.perform(Action::PrewarmModels).await;
        assert_eq!(counts.tts.load(Ordering::SeqCst), 1);
        assert_eq!(counts.stt.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn real_speech_goes_on_to_transcription() {
        let (mut o, _ui) = orchestrator().await;
        o.rt.stt = Some(Arc::new(InstantStt));
        o.machine.phase = Phase::Finishing { job: 3 };
        let now = Instant::now();
        o.on_capture_finished(3, now, Ok(silence(1500, false)), now)
            .await;
        assert_eq!(o.machine.phase, Phase::Transcribing { job: 3 });
        assert_eq!(o.timing.as_ref().map(|t| t.speech_ms), Some(1500));
        assert!(o.stt_cancel.is_some(), "the transcription can be aborted");

        pump(&mut o).await;
        assert!(o.stt_cancel.is_none());
        // The transcript was understood, so a turn was started for the same job (there is no
        // agent in this runtime, so it ends at once).
        assert!(matches!(o.machine.phase, Phase::Responding { job: 3, .. }));
    }

    #[tokio::test]
    async fn a_recording_cancelled_while_finishing_is_ignored() {
        let (mut o, ui) = orchestrator().await;
        // Cancelled meanwhile: the machine is idle again.
        let now = Instant::now();
        o.on_capture_finished(3, now, Ok(silence(1500, false)), now)
            .await;
        assert_eq!(o.machine.phase, Phase::Idle);
        assert!(o.utterance.is_none());
        assert!(lock(&ui.0).is_empty());
        // And one that belongs to an older job than the current one.
        o.machine.phase = Phase::Finishing { job: 9 };
        o.on_capture_finished(3, now, Ok(silence(1500, false)), now)
            .await;
        assert_eq!(o.machine.phase, Phase::Finishing { job: 9 });
    }

    #[tokio::test]
    async fn a_microphone_opened_for_a_cancelled_request_is_discarded() {
        let (mut o, _ui) = orchestrator().await;
        o.capture = CaptureSlot::Opening {
            generation: 2,
            finish: None,
        };
        o.machine.phase = Phase::Listening {
            hold: true,
            pressed_at: Instant::now(),
            speech_started: false,
        };
        // The first request's result shows up late; the second request is still pending.
        o.on_capture_opened(1, Err(AudioError::NoInputDevice), Instant::now())
            .await;
        assert!(matches!(
            o.capture,
            CaptureSlot::Opening { generation: 2, .. }
        ));
        assert!(matches!(o.machine.phase, Phase::Listening { .. }));
    }

    #[tokio::test]
    async fn a_microphone_that_cannot_open_is_explained() {
        let (mut o, _ui) = orchestrator().await;
        o.capture = CaptureSlot::Opening {
            generation: 1,
            finish: None,
        };
        o.machine.phase = Phase::Listening {
            hold: true,
            pressed_at: Instant::now(),
            speech_started: false,
        };
        o.on_capture_opened(1, Err(AudioError::PermissionDenied), Instant::now())
            .await;
        assert!(matches!(o.capture, CaptureSlot::Idle));
        assert!(matches!(o.machine.phase, Phase::Responding { .. }));
    }

    #[tokio::test]
    async fn releasing_the_key_before_the_microphone_is_up_finishes_when_it_opens() {
        let (mut o, _ui) = orchestrator().await;
        o.capture = CaptureSlot::Opening {
            generation: 4,
            finish: None,
        };
        // The reducer asks to finish while the microphone is still opening: remembered.
        assert_eq!(o.finish_capture(9), None);
        assert!(matches!(
            o.capture,
            CaptureSlot::Opening {
                generation: 4,
                finish: Some(9)
            }
        ));
        // If opening then fails, the job in Finishing is told, so it cannot hang.
        o.machine.phase = Phase::Finishing { job: 9 };
        o.on_capture_opened(4, Err(AudioError::NoInputDevice), Instant::now())
            .await;
        assert!(matches!(o.machine.phase, Phase::Responding { .. }));

        // With no recording at all, finishing reports the loss at once.
        let (mut o, _ui) = orchestrator().await;
        assert!(matches!(
            o.finish_capture(5),
            Some(Event::CaptureLost { job: 5, .. })
        ));
    }

    // ---- an in-flight transcription is aborted (cancel flag) --------------------------------

    /// Spins until its cancel flag is set, then reports `Cancelled`; gives up after 5 s.
    struct WaitsForCancel {
        saw_cancel: Arc<AtomicBool>,
    }

    impl SpeechToText for WaitsForCancel {
        fn transcribe(
            &self,
            _samples_16k: &[f32],
            opts: &TranscribeOptions,
        ) -> Result<Transcript, SttError> {
            let flag = opts.cancel.as_ref().expect("a cancel flag is passed");
            let started = Instant::now();
            while started.elapsed() < Duration::from_secs(5) {
                if flag.load(Ordering::SeqCst) {
                    self.saw_cancel.store(true, Ordering::SeqCst);
                    return Err(SttError::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(Transcript {
                text: "too late".into(),
                language: None,
                confidence: 1.0,
                elapsed: started.elapsed(),
            })
        }
    }

    #[tokio::test]
    async fn cancelling_a_job_aborts_the_transcription_in_flight() {
        let (mut o, _ui) = orchestrator().await;
        let saw_cancel = Arc::new(AtomicBool::new(false));
        o.rt.stt = Some(Arc::new(WaitsForCancel {
            saw_cancel: Arc::clone(&saw_cancel),
        }));
        o.utterance = Some(silence(1000, false));
        o.machine.phase = Phase::Transcribing { job: 1 };
        assert!(o.transcribe(1).is_none());
        assert!(o.stt_cancel.is_some());

        tokio::time::sleep(Duration::from_millis(50)).await;
        let started = Instant::now();
        o.cancel_job();
        o.machine.phase = Phase::Idle; // what the reducer does on Cancel
        pump(&mut o).await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "aborted promptly"
        );
        assert!(saw_cancel.load(Ordering::SeqCst));
        assert!(o.stt_cancel.is_none());
        assert_eq!(o.machine.phase, Phase::Idle, "the stale failure is ignored");
    }

    // ---- reload (#9) ------------------------------------------------------------------------

    #[tokio::test]
    async fn one_reload_runs_at_a_time_a_second_save_runs_after_it_and_a_finished_one_is_applied_when_idle()
     {
        let (mut o, ui) = orchestrator().await;
        o.last_user_text = Some("what is the weather".into());
        let before = Arc::clone(&o.rt.cfg);

        o.start_reload();
        o.start_reload();
        assert!(o.reload_in_flight);
        assert_eq!(
            ui.notices(),
            vec![
                "Reloading config…",
                "Already reloading the config; I'll load it again after."
            ]
        );
        assert!(o.reload_again);

        pump(&mut o).await; // the first reload finishes and the second one starts
        assert!(o.reload_in_flight, "the newer save is loaded too");
        assert!(!o.reload_again);
        pump(&mut o).await; // the second finishes
        assert!(!o.reload_in_flight);
        assert!(o.parked.is_none());
        assert!(!Arc::ptr_eq(&before, &o.rt.cfg), "the new runtime is live");
        assert_eq!(
            o.last_user_text, None,
            "context from before the reload is dropped"
        );
        assert_eq!(
            ui.notices().last().map(String::as_str),
            Some("Config reloaded.")
        );

        // It can reload again now.
        o.start_reload();
        assert!(o.reload_in_flight);
    }

    #[tokio::test]
    async fn a_reload_that_finishes_while_busy_is_parked_not_discarded() {
        let (mut o, ui) = orchestrator().await;
        o.last_user_text = Some("hello".into());
        let before = Arc::clone(&o.rt.cfg);
        o.machine.phase = Phase::Responding {
            job: 1,
            speaking: true,
        };

        let first = empty_runtime().await;
        let second = empty_runtime().await;
        let second_cfg = Arc::clone(&second.cfg);
        o.on_reloaded(Ok(Box::new(first)));
        o.on_reloaded(Ok(Box::new(second))); // a newer one replaces the parked one
        assert!(Arc::ptr_eq(&before, &o.rt.cfg), "not applied while busy");
        assert!(o.parked.is_some());
        assert!(
            ui.notices()
                .iter()
                .any(|n| n.contains("when Emily is idle"))
        );
        assert_eq!(o.last_user_text.as_deref(), Some("hello"));

        // Still busy: nothing happens.
        o.apply_parked_reload();
        assert!(o.parked.is_some());

        // Idle at last (as the loop sees it after the job finishes): it is swapped in.
        o.machine.phase = Phase::Idle;
        o.apply_parked_reload();
        assert!(o.parked.is_none());
        assert!(Arc::ptr_eq(&second_cfg, &o.rt.cfg), "the newest one won");
        assert_eq!(o.last_user_text, None);
    }

    #[tokio::test]
    async fn a_failed_reload_keeps_the_running_runtime() {
        let (mut o, ui) = orchestrator().await;
        let before = Arc::clone(&o.rt.cfg);
        o.on_reloaded(Err("line 3: expected a key".into()));
        assert!(Arc::ptr_eq(&before, &o.rt.cfg));
        assert_eq!(
            ui.notices(),
            vec!["Reload failed: line 3: expected a key".to_owned()]
        );
        assert!(o.parked.is_none());
    }

    // ---- the turn task ----------------------------------------------------------------------

    struct Turn {
        ctx: TurnCtx,
        rx: UnboundedReceiver<TaskMsg>,
        agent: Arc<tokio::sync::Mutex<emily_agent::Agent>>,
        out: Arc<FakeOut>,
        gate: Arc<PlayGate>,
        cancel: CancellationToken,
    }

    fn turn(
        agent: emily_agent::Agent,
        tts: Arc<dyn emily_tts::TextToSpeech>,
        out: Arc<FakeOut>,
    ) -> Turn {
        let agent = Arc::new(tokio::sync::Mutex::new(agent));
        let gate = PlayGate::new(Arc::clone(&out) as Arc<dyn AudioOut>);
        let cancel = CancellationToken::new();
        let (tx, rx) = unbounded_channel();
        let ctx = TurnCtx {
            end_first: false,
            job: 1,
            turn: UserTurn::typed("tell me"),
            agent: Arc::clone(&agent),
            tts,
            gate: Arc::clone(&gate),
            cancel: cancel.clone(),
            tx,
            ui: Arc::new(RecordingUi::default()),
            flags: Arc::default(),
            timing: JobTiming {
                end_of_speech: Instant::now(),
                voice_end: Instant::now(),
                fast_end: false,
                speech_ms: 1000,
                stt_ms: 200,
                stt_confidence: 0.9,
                language: Some("en".into()),
            },
            provider_id: "deepseek".into(),
            earcons: false,
            hear: None,
        };
        Turn {
            ctx,
            rx,
            agent,
            out,
            gate,
            cancel,
        }
    }

    async fn wait_for(mut cond: impl FnMut() -> bool) {
        for _ in 0..500 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition not reached in time");
    }

    async fn last_reply(agent: &tokio::sync::Mutex<emily_agent::Agent>) -> String {
        agent.lock().await.history().last().expect("history").text()
    }

    const THREE_SENTENCES: [&str; 3] = ["One. ", "Two. ", "Three."];

    #[tokio::test]
    async fn a_reply_cut_short_while_playing_is_recorded_as_what_was_heard() {
        // Three sentences of two seconds each, all queued while the first is playing.
        let out = FakeOut::hanging();
        let t = turn(
            agent_with(ScriptedProvider::text(&THREE_SENTENCES), None),
            LenTts::seconds_per_sentence(2),
            out,
        );
        let (agent, out, gate, cancel) = (t.agent, t.out, t.gate, t.cancel);
        let task = tokio::spawn(run_turn_job(t.ctx));
        wait_for(|| lock(&out.queued).len() == 3).await;

        // Barge-in while the first sentence is playing: the shell cancels, then closes the gate.
        cancel.cancel();
        gate.close_and_stop();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the turn winds down")
            .expect("no panic");

        assert_eq!(last_reply(&agent).await, "One. [interrupted]");
    }

    /// Counts the samples of every turn it is let hear.
    struct Listener(Arc<std::sync::atomic::AtomicUsize>);

    impl Plugin for Listener {
        fn id(&self) -> &'static str {
            "listener"
        }
        fn hear(&self, turn: &TurnInput) {
            self.0.fetch_add(turn.audio.len(), Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn plugins_hear_an_unclaimed_voice_turn_before_the_agent_runs() {
        let heard = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut t = turn(
            agent_with(ScriptedProvider::text(&["Hi."]), None),
            LenTts::scaled(1),
            FakeOut::new(),
        );
        t.ctx.hear = Some((
            Arc::new(PluginSet::new(vec![Arc::new(Listener(Arc::clone(&heard)))])),
            TurnInput {
                text: "zu".into(),
                language: Some("en".into()),
                confidence: Some(0.3),
                audio: Arc::from(vec![0.0_f32; 8_000]),
            },
        ));
        tokio::time::timeout(Duration::from_secs(5), run_turn_job(t.ctx))
            .await
            .expect("the turn ends");
        assert_eq!(heard.load(Ordering::SeqCst), 8_000);
        assert_eq!(last_reply(&t.agent).await, "Hi.");
    }

    #[tokio::test]
    async fn a_reply_heard_to_the_end_is_left_alone_even_if_cancel_comes_late() {
        // Tiny sentences that are "played" within milliseconds; playback is reported as still
        // running, so the turn waits on it until the cancel arrives well after the audio ended.
        let out = FakeOut::hanging();
        let t = turn(
            agent_with(ScriptedProvider::text(&THREE_SENTENCES), None),
            LenTts::scaled(1),
            out,
        );
        let (agent, out, gate, cancel) = (t.agent, t.out, t.gate, t.cancel);
        let task = tokio::spawn(run_turn_job(t.ctx));
        wait_for(|| lock(&out.queued).len() == 3).await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        cancel.cancel();
        gate.close_and_stop();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the turn winds down")
            .expect("no panic");

        assert_eq!(last_reply(&agent).await, "One. Two. Three.");
    }

    #[tokio::test]
    async fn an_uninterrupted_reply_is_left_alone() {
        let t = turn(
            agent_with(ScriptedProvider::text(&THREE_SENTENCES), None),
            LenTts::scaled(1),
            FakeOut::new(),
        );
        let agent = Arc::clone(&t.agent);
        let mut rx = t.rx;
        run_turn_job(t.ctx).await;
        assert_eq!(last_reply(&agent).await, "One. Two. Three.");
        // The turn ends with Finished, whatever happened.
        let mut finished = false;
        while let Ok(msg) = rx.try_recv() {
            finished |= matches!(msg, TaskMsg::Finished { job: 1 });
        }
        assert!(finished);
    }

    /// The progress states the turn reported, up to `Finished`.
    async fn states(rx: &mut UnboundedReceiver<TaskMsg>) -> Vec<AssistantState> {
        let mut states = Vec::new();
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .expect("progress in time")
                .expect("channel open");
            match msg {
                TaskMsg::Progress { state, .. } => states.push(state),
                TaskMsg::Finished { .. } => return states,
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn the_display_shows_the_tool_again_once_the_spoken_hint_has_finished_playing() {
        // "Checking the weather." (21 chars) lasts 21 * 20 ms = 420 ms; the tool takes 1.2 s.
        // After the hint has played the tool is still running: the display must say so (#5),
        // and the answer, queued later, must flip it back to Speaking.
        let provider = ScriptedProvider::rounds(vec![tool_round(&[]), reply(&["It is sunny."])]);
        let out = FakeOut::hanging();
        let t = turn(
            agent_with(provider, Some(Duration::from_millis(1200))),
            LenTts::scaled(20),
            out,
        );
        let (gate, cancel) = (Arc::clone(&t.gate), t.cancel.clone());
        let mut rx = t.rx;
        let task = tokio::spawn(run_turn_job(t.ctx));

        // `finish()` waits on playback, which the hanging fake never reports; end it once the
        // answer has been queued and the states are in.
        let weather = AssistantState::Thinking {
            tool: Some("weather".into()),
        };
        let mut seen = Vec::new();
        while seen.len() < 5 {
            let msg = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .expect("progress in time")
                .expect("open");
            if let TaskMsg::Progress { state, .. } = msg {
                seen.push(state);
            }
        }
        cancel.cancel();
        gate.close_and_stop();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("winds down")
            .expect("no panic");

        assert_eq!(
            seen,
            vec![
                weather.clone(),                         // the tool starts
                AssistantState::Speaking,                // its hint is queued
                weather,                                 // the hint is done, the tool is not
                AssistantState::Thinking { tool: None }, // the tool finished, the model thinks
                AssistantState::Speaking,                // the answer is queued
            ]
        );
    }

    #[tokio::test]
    async fn audio_that_is_still_playing_keeps_the_display_on_speaking() {
        // A tool that finishes while its hint is still playing must not flip the display.
        let provider = ScriptedProvider::rounds(vec![tool_round(&[]), reply(&["Sunny."])]);
        // The hint lasts 21 * 100 ms = 2.1 s; the tool takes 300 ms.
        let t = turn(
            agent_with(provider, Some(Duration::from_millis(300))),
            LenTts::scaled(100),
            FakeOut::new(),
        );
        let mut rx = t.rx;
        let task = tokio::spawn(run_turn_job(t.ctx));
        let seen = states(&mut rx).await;
        task.await.expect("no panic");

        // Thinking{weather} when the tool starts (nothing queued yet), then Speaking for the hint;
        // the tool finishing and the answer arriving while audio is queued add nothing.
        assert_eq!(
            seen,
            vec![
                AssistantState::Thinking {
                    tool: Some("weather".into())
                },
                AssistantState::Speaking,
            ],
            "{seen:?}"
        );
    }

    // ---- Siri-style operation -----------------------------------------------------------------

    fn job_handle(id: JobId, gate: &Arc<PlayGate>) -> JobHandle {
        JobHandle {
            id,
            cancel: CancellationToken::new(),
            gate: Arc::clone(gate),
            touches_session: false,
            _display: None,
        }
    }

    fn gate_saying(sentences: &[&str]) -> Arc<PlayGate> {
        let gate = PlayGate::new(FakeOut::new() as Arc<dyn AudioOut>);
        for text in sentences {
            let speech = emily_tts::Speech {
                samples: vec![0.0; 3000],
                sample_rate: 1000,
            };
            assert!(gate.enqueue_text(speech, (*text).to_owned(), true));
        }
        gate
    }

    #[tokio::test]
    async fn the_wake_word_is_ignored_while_emily_says_its_own_name() {
        let (mut o, _ui) = orchestrator().await;
        o.machine.phase = Phase::Responding {
            job: 5,
            speaking: true,
        };
        let gate = gate_saying(&["Run Emily setup."]);
        o.job = Some(job_handle(5, &gate));
        o.on_wake_event(detected(WakeLabel::Wake)).await;
        assert_eq!(
            o.machine.phase,
            Phase::Responding {
                job: 5,
                speaking: true
            },
            "no barge-in"
        );
        assert!(!o.job.as_ref().expect("job").cancel.is_cancelled());
    }

    fn detected(label: WakeLabel) -> WakeEvent {
        WakeEvent::Detected {
            phrase: "hey emily".into(),
            label,
            at: Instant::now(),
        }
    }

    #[tokio::test]
    async fn the_own_name_check_looks_at_the_playing_sentence_only() {
        let (mut o, _ui) = orchestrator().await;
        let names = o.own_names();
        o.job = Some(job_handle(5, &gate_saying(&["It is sunny."])));
        let heard_own_name = o.job.as_ref().is_some_and(|j| {
            j.gate
                .mentions_name_at(Instant::now(), OWN_NAME_GRACE, &names)
        });
        assert!(!heard_own_name);
    }

    #[tokio::test]
    async fn a_custom_wake_word_is_guarded_too() {
        let (mut o, _ui) = orchestrator().await;
        let mut cfg = Config::default();
        cfg.assistant.wake_phrase = "hey computer".into();
        o.rt.cfg = Arc::new(cfg);
        let names = o.own_names();
        assert!(names.contains(&"computer".to_owned()), "{names:?}");
        // The assistant's own name is guarded whatever the wake phrase is.
        assert!(names.contains(&"emily".to_owned()), "{names:?}");
    }

    #[tokio::test]
    async fn the_guard_follows_the_configured_name_and_the_wake_phrase() {
        let (mut o, _ui) = orchestrator().await;
        let mut cfg = Config::default();
        cfg.agent.name = "Nova".into();
        cfg.assistant.wake_phrase = "hey emily".into();
        o.rt.cfg = Arc::new(cfg);
        let names = o.own_names();
        for expected in ["nova", "emily", "emilie"] {
            assert!(
                names.contains(&expected.to_owned()),
                "{expected}: {names:?}"
            );
        }
    }

    #[tokio::test]
    async fn every_spelling_the_detector_knows_is_guarded() {
        let (o, _ui) = orchestrator().await;
        let names = o.own_names();
        for variant in emily_wake::name_variants(&o.rt.cfg.assistant.wake_phrase) {
            assert!(names.contains(&variant), "{variant}: {names:?}");
        }
        let unique: std::collections::HashSet<_> = names.iter().collect();
        assert_eq!(unique.len(), names.len(), "no repeats: {names:?}");
        assert!(names.iter().all(|n| !n.is_empty()));
        // A reply that says "Emilie" (what the TTS may spell for it) is caught.
        for said in ["Ask Emilie later.", "Run emilie setup.", "Emily, ready."] {
            assert!(
                crate::speak::mentions_name(said, &names),
                "{said} should count as its own name"
            );
        }
    }

    #[test]
    fn the_follow_up_window_is_longer_while_a_yes_is_awaited() {
        let eight = Duration::from_secs(8);
        assert_eq!(follow_up_window(eight, false, None), eight);
        assert_eq!(follow_up_window(eight, true, None), CONFIRM_FOLLOW_UP);
        let long = Duration::from_secs(30);
        assert_eq!(follow_up_window(long, true, None), long);
    }

    #[test]
    fn a_plugin_can_lengthen_the_follow_up_window_but_not_shorten_it() {
        let twelve = Duration::from_secs(12);
        let thirty = Duration::from_secs(30);
        assert_eq!(follow_up_window(twelve, false, Some(thirty)), thirty);
        assert_eq!(follow_up_window(thirty, false, Some(twelve)), thirty);
        assert_eq!(
            follow_up_window(twelve, true, Some(twelve)),
            CONFIRM_FOLLOW_UP
        );
    }

    #[tokio::test]
    async fn a_bare_stop_is_her_own_voice_only_while_she_says_stop() {
        let (mut o, _ui) = orchestrator().await;
        o.remember_playback(gate_saying(&["Press stop to end it."]));
        assert!(o.is_own_voice(Instant::now(), true));
        assert!(!o.is_own_voice(Instant::now(), false));
        o.remember_playback(gate_saying(&["It is sunny today."]));
        assert!(!o.is_own_voice(Instant::now(), true));
    }

    /// 3 s of audio, so a sentence plays from `n * 3 s` to `(n + 1) * 3 s` after the first.
    #[tokio::test]
    async fn the_name_is_still_guarded_for_the_grace_period_after_the_reply_finished() {
        let (mut o, _ui) = orchestrator().await;
        let gate = gate_saying(&["Say hey Emily to wake me."]);
        // The job is gone (it finished), but its speech is remembered.
        assert!(
            !o.is_own_voice(Instant::now(), false),
            "nothing was said yet"
        );
        o.remember_playback(Arc::clone(&gate));
        // Playing now: yes.
        assert!(o.is_own_voice(Instant::now(), false));
        // The audio is over 3 s from now; within the grace after that it still counts...
        let over = Instant::now() + Duration::from_secs(3);
        let names = o.own_names();
        assert!(is_own_voice(
            &gate,
            None,
            over + Duration::from_millis(1400),
            OWN_NAME_GRACE,
            &names
        ));
        // ...and after it no longer does.
        assert!(!is_own_voice(
            &gate,
            None,
            over + Duration::from_millis(1600),
            OWN_NAME_GRACE,
            &names
        ));
    }

    #[test]
    fn a_finished_jobs_speech_only_blames_the_grace_period_after_it_ended() {
        let gate = gate_saying(&["Run Emily setup."]);
        let names = vec!["emily".to_owned()];
        let ended = Instant::now();
        // Within the grace after the job ended (its sentence is playing/just played): own voice.
        assert!(is_own_voice(
            &gate,
            Some(ended),
            ended + Duration::from_millis(1000),
            OWN_NAME_GRACE,
            &names
        ));
        // Past it, even if the queued audio would nominally still be playing (it was cut).
        assert!(!is_own_voice(
            &gate,
            Some(ended),
            ended + Duration::from_millis(1600),
            OWN_NAME_GRACE,
            &names
        ));
        // No name in the sentence: never.
        let quiet = gate_saying(&["It is sunny."]);
        assert!(!is_own_voice(
            &quiet,
            Some(ended),
            ended,
            OWN_NAME_GRACE,
            &names
        ));
    }

    #[tokio::test]
    async fn a_wake_word_right_after_the_reply_that_said_its_name_is_ignored() {
        let (mut o, _ui) = orchestrator().await;
        // The conversation ended in standby (a notice, say); the job is gone.
        let gate = gate_saying(&["Run Emily setup."]);
        o.remember_playback(gate);
        assert!(o.job.is_none());
        assert_eq!(o.machine.phase, Phase::Idle);
        o.on_wake_event(detected(WakeLabel::Wake)).await;
        assert_eq!(o.machine.phase, Phase::Idle, "Emily did not wake itself");
        // Later, with nothing recent, the same detection starts a conversation.
        o.last_playback = None;
        o.on_wake_event(detected(WakeLabel::Wake)).await;
        assert!(matches!(o.machine.phase, Phase::Listening { .. }));
    }

    #[tokio::test]
    async fn finishing_or_cancelling_a_job_keeps_its_speech_for_the_guard() {
        let (mut o, _ui) = orchestrator().await;
        let gate = gate_saying(&["Run Emily setup."]);
        o.job = Some(job_handle(5, &gate));
        o.machine.phase = Phase::Responding {
            job: 5,
            speaking: true,
        };
        o.on_task_msg(TaskMsg::Finished { job: 5 }).await;
        assert!(o.job.is_none());
        assert!(o.last_playback.is_some(), "kept when the job finished");

        let (mut o, _ui) = orchestrator().await;
        o.job = Some(job_handle(6, &gate));
        o.cancel_job();
        assert!(o.job.is_none());
        assert!(o.last_playback.is_some(), "kept when the job was cancelled");
    }

    #[tokio::test]
    async fn emily_stop_cancels_the_reply_and_ends_the_conversation() {
        let (mut o, _ui) = orchestrator().await;
        let gate = gate_saying(&["It will be sunny all week."]);
        o.job = Some(job_handle(5, &gate));
        o.machine.phase = Phase::Responding {
            job: 5,
            speaking: true,
        };
        let cancel = o.job.as_ref().expect("job").cancel.clone();
        o.on_wake_event(detected(WakeLabel::Stop)).await;
        assert!(cancel.is_cancelled(), "the turn was cancelled");
        assert!(o.job.is_none());
        assert_eq!(o.machine.phase, Phase::Idle, "no listening afterwards");
        assert!(
            matches!(o.capture, CaptureSlot::Idle),
            "and the microphone was not opened"
        );
    }

    #[tokio::test]
    async fn the_wake_label_while_replying_still_barges_in() {
        let (mut o, _ui) = orchestrator().await;
        let gate = gate_saying(&["It will be sunny all week."]);
        o.job = Some(job_handle(5, &gate));
        o.machine.phase = Phase::Responding {
            job: 5,
            speaking: true,
        };
        o.on_wake_event(detected(WakeLabel::Wake)).await;
        assert!(matches!(o.machine.phase, Phase::Listening { .. }));
        assert!(o.job.is_none());
    }

    #[tokio::test]
    async fn talking_over_a_reply_interrupts_it_while_echo_cancellation_is_on() {
        let (mut o, _ui) = orchestrator().await;
        let gate = gate_saying(&["It will be sunny all week."]);
        o.job = Some(job_handle(5, &gate));
        o.machine.phase = Phase::Responding {
            job: 5,
            speaking: true,
        };
        o.echo.engaged = true;
        let at = Instant::now();
        o.on_task_msg(TaskMsg::BargeIn { at, speech_ms: 360 }).await;
        assert!(matches!(o.machine.phase, Phase::Listening { .. }));
        assert!(o.job.is_none(), "the turn was cancelled");
    }

    fn first_part() -> Heard {
        Heard {
            text: "Remind me tomorrow".into(),
            confidence: 0.9,
            language: None,
            stt_ms: 300,
            audio: None,
        }
    }

    /// A reply that has not started to play (turn 5), whose recording ended early at the
    /// returned time, with the ear for the rest of the request open on `hub`.
    async fn after_a_fast_end(hub: &MicHub) -> (Orchestrator, Arc<TurnFlags>, Instant) {
        let (mut o, _ui) = orchestrator().await;
        let gate = gate_saying(&["It will be sunny all week."]);
        o.job = Some(job_handle(5, &gate));
        o.machine.phase = Phase::Responding {
            job: 5,
            speaking: false,
        };
        o.fast_end
            .listen(hub, None, o.msgs_tx.clone())
            .expect("listening");
        let ended_at = Instant::now();
        let flags = o.fast_end.begin_turn(true, 5, &first_part(), ended_at);
        (o, flags, ended_at)
    }

    /// Synthetic English speech (Kokoro), 16 kHz mono; see `app/tests/fixtures/README.md`.
    fn speech_sample() -> Vec<f32> {
        let wav = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/speech_en.wav");
        emily_audio::read_wav_16k_mono(std::path::Path::new(wav)).expect("fixture")
    }

    /// Push `audio` into the hub as if captured from `from` on, in 20 ms chunks.
    fn feed(feeder: &emily_audio::MicFeeder, from: Instant, audio: &[f32]) {
        for (i, chunk) in audio.chunks(320).enumerate() {
            let end = from + Duration::from_millis(20 * (i as u64 + 1));
            assert!(feeder.push_at(chunk, end));
        }
    }

    async fn msg_within_a_moment(o: &mut Orchestrator) -> Option<TaskMsg> {
        tokio::time::timeout(Duration::from_millis(1500), o.msgs_rx.recv())
            .await
            .ok()
            .flatten()
    }

    #[tokio::test]
    async fn carrying_on_after_a_fast_end_is_heard_on_the_microphone_and_takes_the_turn_back() {
        let (hub, feeder) = MicHub::with_feeder(16_000);
        let _keep_open = hub.subscribe().unwrap();
        let (mut o, flags, ended_at) = after_a_fast_end(&hub).await;
        // 0.6 s of quiet after the recording ended, then the user goes on.
        feed(&feeder, ended_at, &vec![0.0; 9_600]);
        let speech_from = ended_at + Duration::from_millis(600);
        feed(&feeder, speech_from, &speech_sample()[..40_000]);

        let Some(msg @ TaskMsg::ResumeSpeech(found)) = msg_within_a_moment(&mut o).await else {
            panic!("the speech was not noticed");
        };
        assert!(
            found.at <= speech_from && speech_from - found.at <= Duration::from_millis(400),
            "the recording starts at the first words"
        );
        o.on_task_msg(msg).await;
        assert!(matches!(o.machine.phase, Phase::Listening { .. }));
        assert!(o.job.is_none(), "the turn was cancelled");
        assert!(
            flags.take_back.load(Ordering::SeqCst),
            "and takes its exchange back"
        );
        assert_eq!(
            o.held.as_ref().map(|h| h.text.as_str()),
            Some("Remind me tomorrow")
        );
        assert!(o.fast_end.turn.is_none());
    }

    #[tokio::test]
    async fn speech_after_she_started_to_speak_is_left_to_barge_in() {
        let (hub, feeder) = MicHub::with_feeder(16_000);
        let _keep_open = hub.subscribe().unwrap();
        let (mut o, flags, ended_at) = after_a_fast_end(&hub).await;
        flags.spoke.store(true, Ordering::SeqCst);
        feed(&feeder, ended_at, &speech_sample()[..40_000]);
        assert!(
            msg_within_a_moment(&mut o).await.is_none(),
            "nobody listens any more"
        );
    }

    #[tokio::test]
    async fn the_take_back_needs_an_untouched_reply_and_a_prompt_continuation() {
        let hub = MicHub::with_feeder(16_000).0;
        for (spoke, tool) in [(true, false), (false, true)] {
            let (mut o, flags, ended_at) = after_a_fast_end(&hub).await;
            flags.spoke.store(spoke, Ordering::SeqCst);
            flags.tool_started.store(tool, Ordering::SeqCst);
            let at = ended_at + Duration::from_millis(900);
            o.on_resume_speech(SpeechStart { at, speech_ms: 360 }, at)
                .await;
            assert!(matches!(o.machine.phase, Phase::Responding { .. }));
            assert!(!flags.take_back.load(Ordering::SeqCst));
            assert!(o.held.is_none(), "{spoke} {tool}");
        }
        // Too late is no continuation either.
        let (mut o, flags, ended_at) = after_a_fast_end(&hub).await;
        let at = ended_at + Duration::from_secs(4);
        o.on_resume_speech(SpeechStart { at, speech_ms: 360 }, at)
            .await;
        assert!(!flags.take_back.load(Ordering::SeqCst));
        assert!(o.held.is_none());
    }

    #[tokio::test]
    async fn a_stray_barge_in_changes_nothing() {
        let (mut o, _ui) = orchestrator().await;
        let gate = gate_saying(&["It will be sunny all week."]);
        o.job = Some(job_handle(5, &gate));
        o.machine.phase = Phase::Responding {
            job: 5,
            speaking: true,
        };
        // Not engaged (a late message from a watcher that was already released).
        o.on_task_msg(TaskMsg::BargeIn {
            at: Instant::now(),
            speech_ms: 360,
        })
        .await;
        assert!(matches!(o.machine.phase, Phase::Responding { .. }));
        assert!(o.job.is_some());
        // Engaged but not replying.
        o.echo.engaged = true;
        o.machine.phase = Phase::Idle;
        o.on_task_msg(TaskMsg::BargeIn {
            at: Instant::now(),
            speech_ms: 360,
        })
        .await;
        assert_eq!(o.machine.phase, Phase::Idle);
    }

    #[tokio::test]
    async fn echo_cancellation_ends_when_the_machine_goes_idle() {
        let (mut o, _ui) = orchestrator().await;
        o.echo.engaged = true;
        o.machine.phase = Phase::Responding {
            job: 1,
            speaking: false,
        };
        o.sync_echo();
        assert!(o.echo.engaged, "still in the conversation");
        o.machine.phase = Phase::Idle;
        o.sync_echo();
        assert!(!o.echo.engaged);
    }

    #[tokio::test]
    async fn thanks_ends_the_conversation_with_a_welcome_and_no_model_call() {
        let (mut o, ui) = orchestrator().await;
        o.machine.phase = Phase::Transcribing { job: 3 };
        o.heard = None;
        o.on_task_msg(TaskMsg::Transcribed {
            patient: false,
            job: 3,
            heard: Heard {
                text: "Thanks!".into(),
                confidence: 0.9,
                language: Some("en".into()),
                stt_ms: 5,
                audio: None,
            },
        })
        .await;
        // What was heard is shown, whatever happens next.
        assert!(
            ui.events()
                .iter()
                .any(|e| matches!(e, UiEvent::Transcript { text, .. } if text == "Thanks!"))
        );
        // A notice (not a turn) is running; there is no voice here, so it ends at once.
        assert!(matches!(o.machine.phase, Phase::Responding { .. }));
        assert!(o.heard.is_none());
        assert!(o.job.is_none(), "no agent turn was started");
        pump(&mut o).await;
        assert_eq!(o.machine.phase, Phase::Idle);
    }

    #[tokio::test]
    async fn stop_ends_the_conversation_silently() {
        let (mut o, ui) = orchestrator().await;
        o.machine.phase = Phase::Transcribing { job: 4 };
        o.on_task_msg(TaskMsg::Transcribed {
            patient: false,
            job: 4,
            heard: Heard {
                text: "stop".into(),
                confidence: 0.8,
                language: None,
                stt_ms: 5,
                audio: None,
            },
        })
        .await;
        assert_eq!(o.machine.phase, Phase::Idle);
        assert!(o.heard.is_none());
        assert!(
            ui.events()
                .iter()
                .any(|e| matches!(e, UiEvent::State(AssistantState::Idle)))
        );
    }

    #[tokio::test]
    async fn the_empty_transcript_is_not_shown_but_a_real_one_always_is() {
        let (mut o, ui) = orchestrator().await;
        o.machine.phase = Phase::Transcribing { job: 4 };
        o.on_task_msg(TaskMsg::Transcribed {
            patient: false,
            job: 4,
            heard: Heard {
                text: "  ".into(),
                confidence: 0.0,
                language: None,
                stt_ms: 5,
                audio: None,
            },
        })
        .await;
        assert!(
            !ui.events()
                .iter()
                .any(|e| matches!(e, UiEvent::Transcript { .. }))
        );
    }

    #[tokio::test]
    async fn a_mode_chosen_in_the_menu_is_applied_announced_and_saved() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[assistant]\nwake_phrase = \"hey emily\"\nfollow_up_secs = 9\n",
        )
        .expect("write");
        let (mut o, ui) = orchestrator().await;
        o.config_path = path.clone();
        o.step(
            Event::Input(Input::SetMode(AssistantMode::Click)),
            Instant::now(),
        )
        .await;
        assert_eq!(o.machine.policy.assistant, AssistantMode::Click);
        assert!(
            ui.events()
                .iter()
                .any(|e| matches!(e, UiEvent::Mode(AssistantMode::Click)))
        );
        pump(&mut o).await;
        assert!(ui.notices().is_empty(), "{:?}", ui.notices());
        let saved = Config::load_from(&path).expect("load");
        assert_eq!(saved.assistant.mode, AssistantMode::Click);
        assert_eq!(saved.assistant.follow_up_secs, 9, "other settings are kept");
    }

    #[tokio::test]
    async fn a_mode_that_cannot_be_saved_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "not toml [").expect("write");
        let (mut o, ui) = orchestrator().await;
        o.config_path = path;
        o.step(
            Event::Input(Input::SetMode(AssistantMode::Off)),
            Instant::now(),
        )
        .await;
        pump(&mut o).await;
        assert!(
            ui.notices()
                .iter()
                .any(|n| n.starts_with("Couldn't save the mode")),
            "{:?}",
            ui.notices()
        );
        // It still took effect for this run.
        assert_eq!(o.machine.policy.assistant, AssistantMode::Off);
    }

    #[tokio::test]
    async fn the_wake_status_follows_the_model_and_the_mode() {
        let (mut o, ui) = orchestrator().await;
        // Wake mode, model not there yet: setting up.
        assert_eq!(o.wake_status(), WakeStatus::SettingUp);
        o.on_wake_model(Ok(()));
        assert_eq!(o.wake_status(), WakeStatus::Listening);
        o.machine.policy.assistant = AssistantMode::Click;
        assert_eq!(o.wake_status(), WakeStatus::NotUsed);
        o.machine.policy.assistant = AssistantMode::Wake;
        // A failed download is a visible fallback, not a silent one.
        o.wake_model_ready = false;
        o.on_wake_model(Err("offline".into()));
        assert_eq!(
            o.wake_status(),
            WakeStatus::Unavailable("download failed, retrying".into())
        );
        // The menu-bar status says it; no popup does.
        assert!(ui.notices().is_empty(), "{:?}", ui.notices());
        let statuses: Vec<_> = ui
            .events()
            .into_iter()
            .filter_map(|e| match e {
                UiEvent::Wake(s) => Some(s),
                _ => None,
            })
            .collect();
        assert!(matches!(statuses.last(), Some(WakeStatus::Unavailable(_))));
    }

    #[tokio::test]
    async fn the_detector_does_not_run_without_its_model() {
        let (mut o, _ui) = orchestrator().await;
        assert!(!o.wake_model_ready);
        o.sync_wake();
        assert!(matches!(o.wake, WakeSlot::Off));
    }

    #[tokio::test]
    async fn the_detector_does_not_run_after_it_failed_to_start() {
        let (mut o, ui) = orchestrator().await;
        o.wake_model_ready = true;
        o.wake_blocked = Some("microphone access denied".into());
        o.sync_wake();
        assert!(matches!(o.wake, WakeSlot::Off));
        assert_eq!(
            o.wake_status(),
            WakeStatus::Unavailable("microphone access denied".into())
        );
        // A late failure from a start that was cancelled meanwhile is not an error.
        o.on_wake_started(99, Err(WakeError::Thread("late".into())));
        assert!(ui.notices().is_empty());
    }

    #[tokio::test]
    async fn a_detector_error_turns_the_wake_word_off_and_says_so() {
        let (mut o, ui) = orchestrator().await;
        o.wake_model_ready = true;
        o.on_wake_event(WakeEvent::Error(WakeError::Thread(
            "the microphone stream died".into(),
        )))
        .await;
        assert!(
            matches!(o.wake_status(), WakeStatus::Unavailable(why) if why.contains("the microphone stream died"))
        );
        assert!(o.wake_blocked.is_some());
        assert!(
            ui.notices().is_empty(),
            "status in the tray only: {:?}",
            ui.notices()
        );
        // A mode change tries again at once.
        o.prepare_wake();
        assert!(o.wake_blocked.is_none());
        assert!(o.wake_retry_at.is_none());
    }

    /// Fails a start of the detector as the microphone permission error does.
    fn fail_start(o: &mut Orchestrator, err: WakeError) {
        o.wake = WakeSlot::Starting {
            generation: 1,
            key: o.wake_key(),
        };
        o.on_wake_started(1, Err(err));
    }

    fn secs_until_retry(o: &Orchestrator) -> u64 {
        let at = o.wake_retry_at.expect("a retry is scheduled");
        // Real time passes between scheduling and looking: round to the nearest second.
        at.saturating_duration_since(tokio::time::Instant::now())
            .as_secs_f64()
            .round() as u64
    }

    #[tokio::test]
    async fn a_denied_microphone_is_retried_with_growing_delays_and_never_pops_up() {
        let (mut o, ui) = orchestrator().await;
        o.wake_model_ready = true;
        let mut delays = Vec::new();
        for _ in 0..5 {
            fail_start(
                &mut o,
                WakeError::Audio(emily_audio::AudioError::PermissionDenied),
            );
            assert_eq!(
                o.wake_status(),
                WakeStatus::Unavailable("microphone access denied".into())
            );
            delays.push(secs_until_retry(&o));
            o.retry_wake();
            assert!(o.wake_blocked.is_none(), "the retry clears the block");
        }
        // 30 s, then 2 minutes, then every 10 minutes.
        assert_eq!(delays, vec![30, 120, 600, 600, 600]);
        assert!(
            ui.notices().is_empty(),
            "tray status only: {:?}",
            ui.notices()
        );
    }

    #[tokio::test]
    async fn other_failures_retry_every_thirty_seconds() {
        let (mut o, _ui) = orchestrator().await;
        o.wake_model_ready = true;
        for _ in 0..3 {
            fail_start(
                &mut o,
                WakeError::Audio(emily_audio::AudioError::NoInputDevice),
            );
            assert_eq!(secs_until_retry(&o), 30);
            o.retry_wake();
        }
    }

    #[tokio::test]
    async fn a_stuck_audio_system_is_retried_later_and_later() {
        let (mut o, _ui) = orchestrator().await;
        o.wake_model_ready = true;
        for expected in [30, 120, 600, 600] {
            fail_start(
                &mut o,
                WakeError::Audio(emily_audio::AudioError::Device(
                    "timed out after 3s opening the microphone; the audio system is not responding"
                        .into(),
                )),
            );
            assert_eq!(secs_until_retry(&o), expected);
            o.retry_wake();
        }
    }

    #[tokio::test]
    async fn a_permission_failure_is_logged_once_until_real_audio_has_been_seen() {
        let (mut o, _ui) = orchestrator().await;
        o.wake_model_ready = true;
        assert!(!o.wake_notified);
        fail_start(
            &mut o,
            WakeError::Audio(emily_audio::AudioError::PermissionDenied),
        );
        assert!(o.wake_notified);
        // A start that "succeeds" (a denied microphone delivers zeros) does not reset anything.
        o.retry_wake();
        assert!(o.wake_notified);
        assert_eq!(o.wake_backoff.count(Failure::Permission), 1);
        // Zeros: the microphone is judged denied.
        o.wake = WakeSlot::Off;
        o.on_wake_health(MicHealth::Silent);
        assert_eq!(o.wake_backoff.count(Failure::Permission), 2);
        assert!(o.wake_notified);
        // Too early to tell: still nothing is reset.
        o.on_wake_health(MicHealth::Unknown);
        assert!(o.wake_notified && o.wake_backoff.count(Failure::Permission) == 2);
        // Real audio: the failure is over; the next one is news again and starts at 30 s.
        o.on_wake_health(MicHealth::Working);
        assert!(!o.wake_notified);
        assert_eq!(o.wake_backoff, Backoff::default());
    }

    #[test]
    fn the_microphone_is_judged_only_after_it_has_had_time_to_deliver() {
        let long = WAKE_SETTLE + Duration::from_secs(1);
        assert_eq!(judge_microphone(true, true, long), MicHealth::Silent);
        assert_eq!(judge_microphone(true, false, long), MicHealth::Working);
        // Just started: the zero probe has not concluded.
        assert_eq!(
            judge_microphone(true, true, Duration::from_millis(300)),
            MicHealth::Unknown
        );
        assert_eq!(
            judge_microphone(true, false, Duration::from_millis(300)),
            MicHealth::Unknown
        );
        // A closed stream says nothing.
        assert_eq!(judge_microphone(false, true, long), MicHealth::Unknown);
        assert_eq!(judge_microphone(false, false, long), MicHealth::Unknown);
    }

    #[tokio::test]
    async fn a_user_change_forgets_the_backoff() {
        let (mut o, _ui) = orchestrator().await;
        o.wake_model_ready = true;
        for _ in 0..3 {
            fail_start(
                &mut o,
                WakeError::Audio(emily_audio::AudioError::PermissionDenied),
            );
        }
        assert_eq!(o.wake_backoff.count(Failure::Permission), 3);
        o.prepare_wake();
        assert_eq!(o.wake_backoff, Backoff::default());
        assert!(!o.wake_notified);
    }

    /// Makes every download attempt fail (counting them) instead of using the network.
    fn failing_downloads(o: &mut Orchestrator) -> Arc<std::sync::atomic::AtomicUsize> {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);
        o.fetch_wake_model = Arc::new(move |_dir| {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err("could not resolve host".to_owned()) })
        });
        attempts
    }

    #[tokio::test]
    async fn a_failed_model_download_is_retried_with_backoff_and_downloads_again() {
        let (mut o, ui) = orchestrator().await;
        // A models folder with nothing in it: the model is missing.
        let dir = tempfile::tempdir().expect("tempdir");
        o.models_dir = Some(dir.path().to_path_buf());
        let attempts = failing_downloads(&mut o);

        o.prepare_wake();
        assert!(o.wake_downloading);
        assert_eq!(o.wake_status(), WakeStatus::SettingUp);
        let mut delays = Vec::new();
        for round in 1..=5 {
            pump(&mut o).await; // the download fails
            assert!(!o.wake_downloading);
            assert_eq!(
                o.wake_status(),
                WakeStatus::Unavailable("download failed, retrying".into())
            );
            delays.push(secs_until_retry(&o));
            assert_eq!(attempts.load(Ordering::SeqCst), round);
            // The retry timer fires: the model is fetched again, and the status says so.
            o.retry_wake();
            assert!(
                o.wake_downloading,
                "round {round}: a new download is under way"
            );
            assert_eq!(o.wake_status(), WakeStatus::SettingUp);
        }
        assert_eq!(delays, vec![30, 60, 120, 300, 300]);
        assert!(
            ui.notices().is_empty(),
            "tray status only: {:?}",
            ui.notices()
        );
    }

    #[tokio::test]
    async fn a_download_that_finally_works_clears_the_failure() {
        let (mut o, _ui) = orchestrator().await;
        o.wake_downloading = true;
        o.on_wake_model(Err("offline".into()));
        assert!(o.wake_blocked.is_some());
        o.wake_downloading = true;
        o.on_wake_model(Ok(()));
        assert!(o.wake_model_ready && o.wake_blocked.is_none());
        assert_eq!(o.wake_status(), WakeStatus::Listening);
        assert_eq!(o.wake_backoff.count(Failure::Download), 0);
        // ...and the next failure starts again from the short delay.
        o.wake_model_ready = false;
        o.on_wake_model(Err("offline".into()));
        assert_eq!(secs_until_retry(&o), 30);
    }

    #[tokio::test]
    async fn a_model_that_disappears_is_fetched_again() {
        let (mut o, _ui) = orchestrator().await;
        o.wake_model_ready = true;
        fail_start(
            &mut o,
            WakeError::ModelMissing {
                dir: "/x".into(),
                missing: "model".into(),
                id: "kws-en".into(),
            },
        );
        assert!(!o.wake_model_ready, "it will be downloaded again");
        assert!(o.wake_retry_at.is_some());
    }

    #[tokio::test]
    async fn a_phrase_the_model_cannot_spell_is_not_retried() {
        let (mut o, _ui) = orchestrator().await;
        o.wake_model_ready = true;
        o.wake = WakeSlot::Starting {
            generation: 2,
            key: o.wake_key(),
        };
        o.on_wake_started(2, Err(WakeError::BadPhrase("hey 🙂".into())));
        assert!(o.wake_blocked.is_some());
        assert!(o.wake_retry_at.is_none());
    }

    #[tokio::test]
    async fn the_level_is_only_reported_while_the_microphone_is_recording() {
        let (mut o, ui) = orchestrator().await;
        o.level_deadline = Some(tokio::time::Instant::now());
        o.report_level();
        assert!(
            o.level_deadline.is_none(),
            "the ticker stops with the microphone"
        );
        assert!(!ui.events().iter().any(|e| matches!(e, UiEvent::Level(_))));
    }

    #[tokio::test]
    async fn the_terminal_mode_never_wakes_or_follows_up() {
        let (o, _ui) = orchestrator().await;
        let o = o.terminal();
        assert_eq!(o.machine.policy.assistant, AssistantMode::Click);
        assert_eq!(o.machine.policy.follow_up, Duration::ZERO);
        assert_eq!(o.policy().assistant, AssistantMode::Click);
    }

    #[tokio::test]
    async fn ending_a_session_forgets_the_last_utterance() {
        let (mut o, _ui) = orchestrator().await;
        o.last_user_text = Some("what time is it".into());
        o.end_session();
        assert!(o.last_user_text.is_none());
        assert!(o.heard.is_none());
    }

    #[tokio::test]
    async fn ending_a_session_while_the_agent_is_busy_is_retried_on_a_later_tick() {
        let (mut o, _ui) = orchestrator().await;
        let mut agent = agent_with(ScriptedProvider::text(&["Hi."]), None);
        let (events, _rx) = unbounded_channel();
        agent
            .run_turn(UserTurn::typed("hello"), events, CancellationToken::new())
            .await
            .expect("turn");
        let agent = Arc::new(tokio::sync::Mutex::new(agent));
        o.rt.agent = Some(Arc::clone(&agent));

        let busy = agent.lock().await;
        o.end_session();
        assert!(o.pending_end_session, "the agent was locked: end it later");
        o.retry_pending_end_session();
        assert!(o.pending_end_session, "still busy on the next tick");
        drop(busy);
        o.retry_pending_end_session();
        assert!(!o.pending_end_session);
        assert!(agent.lock().await.history().is_empty());
    }

    #[tokio::test]
    async fn only_turns_keep_the_session_alive_not_notices() {
        let (mut o, _ui) = orchestrator().await;
        let mut agent = agent_with(ScriptedProvider::text(&["Hi."]), None);
        let (events, _rx) = unbounded_channel();
        agent
            .run_turn(UserTurn::typed("hello"), events, CancellationToken::new())
            .await
            .expect("turn");
        let agent = Arc::new(tokio::sync::Mutex::new(agent));
        o.rt.agent = Some(Arc::clone(&agent));
        tokio::time::sleep(Duration::from_millis(60)).await;
        let gate = gate_saying(&["Sorry, I didn't catch that."]);
        let idle = || async { agent.lock().await.idle_for().expect("a session") };

        // A notice (an error, "I didn't catch that") says nothing about the conversation.
        o.job = Some(job_handle(5, &gate));
        o.on_task_msg(TaskMsg::Finished { job: 5 }).await;
        assert!(idle().await >= Duration::from_millis(60));

        // A turn that never reached the agent (a plugin's drill step) does.
        let mut turn_job = job_handle(6, &gate);
        turn_job.touches_session = true;
        o.job = Some(turn_job);
        o.on_task_msg(TaskMsg::Finished { job: 6 }).await;
        assert!(idle().await < Duration::from_millis(60));
    }

    #[tokio::test]
    async fn a_turn_started_after_a_busy_goodbye_ends_the_old_conversation_first() {
        let replies = vec![
            crate::testkit::reply(&["Hi."]),
            crate::testkit::reply(&["Hello again."]),
        ];
        let mut agent = agent_with(ScriptedProvider::rounds(replies), None);
        let (events, _rx) = unbounded_channel();
        agent
            .run_turn(
                UserTurn::typed("old talk"),
                events,
                CancellationToken::new(),
            )
            .await
            .expect("turn");
        let mut t = turn(agent, LenTts::scaled(1), FakeOut::new());
        t.ctx.end_first = true;
        let agent = Arc::clone(&t.agent);
        let mut rx = t.rx;
        run_turn_job(t.ctx).await;
        let mut consolidated = None;
        while let Ok(msg) = rx.try_recv() {
            if let TaskMsg::Consolidate(history) = msg {
                consolidated = Some(history);
            }
        }
        let old = consolidated.expect("the old conversation was handed over");
        assert_eq!(old[0].text(), "old talk");
        let agent = agent.lock().await;
        assert_eq!(agent.history()[0].text(), "tell me", "a fresh conversation");
        assert_eq!(agent.history().len(), 2);
    }

    #[tokio::test]
    async fn ending_a_session_with_a_free_agent_leaves_nothing_pending() {
        let (mut o, _ui) = orchestrator().await;
        o.pending_end_session = true;
        o.end_session();
        assert!(!o.pending_end_session);
    }

    // ---- reassurance while a long tool runs -------------------------------------------------

    /// Runs the reassurance loop with fast pacing against a fake player and voice.
    struct Reassuring {
        out: Arc<FakeOut>,
        gate: Arc<PlayGate>,
        running: RunningTool,
        latest: LatestProgress,
        tts: Arc<LenTts>,
        sink: SpeechSink,
        task: JoinHandle<()>,
        /// Test time: starts at `start` and only moves when the test says so.
        start: Instant,
        offset_ms: Arc<std::sync::atomic::AtomicU64>,
    }

    /// The clock follows the real time until a test calls `at`.
    const REAL_TIME: u64 = u64::MAX;

    fn reassuring(quiet_ms: u64, repeat_ms: u64) -> Reassuring {
        reassuring_with(quiet_ms, repeat_ms, repeat_ms)
    }

    fn reassuring_with(quiet_ms: u64, second_ms: u64, repeat_ms: u64) -> Reassuring {
        let out = FakeOut::new();
        let gate = PlayGate::new(Arc::clone(&out) as Arc<dyn AudioOut>);
        let tts = LenTts::new(None);
        let sink = SpeechSink::start(
            Arc::clone(&tts) as Arc<dyn emily_tts::TextToSpeech>,
            Arc::clone(&gate),
            CancellationToken::new(),
            || {},
        );
        let running: RunningTool = Arc::new(Mutex::new(None));
        let latest: LatestProgress = Arc::new(Mutex::new(None));
        let start = Instant::now();
        let offset_ms = Arc::new(std::sync::atomic::AtomicU64::new(REAL_TIME));
        let clock_offset = Arc::clone(&offset_ms);
        let task = tokio::spawn(reassure_while_working(
            sink.say_handle(),
            Arc::clone(&gate),
            Arc::clone(&running),
            Arc::clone(&latest),
            ReassureCfg {
                clock: Arc::new(move || match clock_offset.load(Ordering::SeqCst) {
                    REAL_TIME => Instant::now(),
                    ms => start + Duration::from_millis(ms),
                }),
                pacing: progress::Pacing {
                    quiet_for: Duration::from_millis(quiet_ms),
                    second_after: Duration::from_millis(second_ms),
                    repeat_every: Duration::from_millis(repeat_ms),
                },
                tick: Duration::from_millis(5),
                phrase: errors::say(Msg::StillWorking),
            },
        ));
        Reassuring {
            tts,
            latest,
            out,
            gate,
            running,
            sink,
            task,
            start,
            offset_ms,
        }
    }

    impl Reassuring {
        /// Move test time to `ms` after the start.
        fn at(&self, ms: u64) {
            self.offset_ms.store(ms, Ordering::SeqCst);
        }

        /// When a tool is said to have started, in test time.
        fn tool_started(&self) {
            *lock(&self.running) = Some(("deep_work".into(), self.start));
        }

        /// Wait (in real time, up to 5 s) until `n` reassurances have been spoken.
        async fn until_spoken(&self, n: usize) {
            for _ in 0..1000 {
                if self.spoken() >= n {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("expected {n} reassurances, got {}", self.spoken());
        }

        /// Give the loop plenty of ticks to act on the current test time.
        async fn settle(&self) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        fn spoken(&self) -> usize {
            lock(&self.out.queued).len()
        }

        fn texts(&self) -> Vec<String> {
            lock(&self.tts.calls).clone()
        }

        async fn finish(self) {
            self.task.abort();
            let _ = self.task.await;
            self.sink.finish().await;
        }
    }

    #[tokio::test]
    async fn a_long_tool_gets_a_reassurance_after_the_quiet_time_and_then_one_per_interval() {
        // Test time only moves when the test moves it, so a slow runner cannot change the gaps.
        let r = reassuring(60, 400);
        r.tool_started();
        r.at(20);
        r.settle().await;
        assert_eq!(r.spoken(), 0, "still inside the quiet time");
        r.at(60);
        r.until_spoken(1).await;
        // The FakeOut audio is not "playing" (no lead), so only the interval holds it back.
        r.at(300);
        r.settle().await;
        assert_eq!(r.spoken(), 1, "not again before the interval");
        r.at(460);
        r.until_spoken(2).await;
        assert_eq!(r.spoken(), 2, "and again after it");
        r.finish().await;
    }

    #[tokio::test]
    async fn reassurances_back_off_and_say_the_latest_progress_once() {
        // Quiet 40 ms, second 120 ms after the first, then every 240 ms (in test time).
        let r = reassuring_with(40, 120, 240);
        *lock(&r.latest) = Some("Wrote parser.py".into());
        r.tool_started();
        r.at(40);
        r.until_spoken(1).await;
        assert_eq!(r.texts(), ["Wrote parser dot py so far."]);
        // Nothing new reported: the generic phrase, and not before the 120 ms gap.
        r.at(159);
        r.settle().await;
        assert_eq!(r.spoken(), 1, "second one is 120 ms after the first");
        r.at(160);
        r.until_spoken(2).await;
        assert_eq!(
            r.texts(),
            ["Wrote parser dot py so far.", "Still working on it."]
        );
        // A newer report is spoken at the next slot (240 ms after the second).
        *lock(&r.latest) = Some("Wrote test_parser.py".into());
        r.at(399);
        r.settle().await;
        assert_eq!(r.spoken(), 2, "third one is 240 ms after the second");
        r.at(400);
        r.until_spoken(3).await;
        assert_eq!(r.texts()[2], "Wrote test parser dot py so far.");
        r.finish().await;
    }

    #[tokio::test]
    async fn without_progress_the_generic_phrase_is_used() {
        let r = reassuring(10, 20);
        *lock(&r.running) = Some(("deep_work".into(), Instant::now()));
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(r.texts()[0], "Still working on it.");
        r.finish().await;
    }

    #[tokio::test]
    async fn tool_progress_is_remembered_and_shown() {
        let ui = Arc::new(RecordingUi::default());
        let latest: LatestProgress = Arc::new(Mutex::new(None));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(forward_tool_progress(
            rx,
            Arc::clone(&latest),
            Arc::clone(&ui) as Arc<dyn UiSink>,
        ));
        for message in ["Wrote a.py", "  ", "Wrote b.py"] {
            tx.send(emily_agent::ToolProgress {
                tool: "deep_work".into(),
                message: message.into(),
            })
            .expect("send");
        }
        drop(tx);
        task.await.expect("forwarder ends with the channel");
        assert_eq!(lock(&latest).as_deref(), Some("Wrote b.py"));
        let shown: Vec<_> = ui
            .events()
            .into_iter()
            .filter_map(|e| match e {
                UiEvent::Progress(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(shown, ["Wrote a.py", "Wrote b.py"]);
    }

    #[tokio::test]
    async fn without_a_running_tool_nothing_is_said() {
        let r = reassuring(10, 20);
        r.at(100);
        r.settle().await;
        assert_eq!(r.spoken(), 0);
        // A tool that finished stops the reassurances.
        r.tool_started();
        r.at(110);
        r.until_spoken(1).await;
        let before = r.spoken();
        *lock(&r.running) = None;
        r.at(500);
        r.settle().await;
        assert_eq!(r.spoken(), before);
        r.finish().await;
    }

    #[tokio::test]
    async fn reassurance_never_talks_over_playing_audio() {
        let r = reassuring(10, 20);
        // Ten seconds of speech are queued and playing.
        let speech = emily_tts::Speech {
            samples: vec![0.0; 10_000],
            sample_rate: 1000,
        };
        assert!(r.gate.enqueue_text(speech, "A long reply.".into(), true));
        *lock(&r.running) = Some(("deep_work".into(), Instant::now()));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(r.spoken(), 1, "only the reply itself");
        r.finish().await;
    }

    #[tokio::test]
    async fn the_reassurance_loop_ends_by_itself_when_the_speech_queue_is_gone() {
        let r = reassuring(10, 20);
        // A closed gate (barge-in, cancel) makes the speech worker stop; the next note then
        // finds nobody listening and the loop ends instead of polling for the rest of the turn.
        r.gate.close_and_stop();
        *lock(&r.running) = Some(("x".into(), Instant::now()));
        let mut waited = 0;
        while !r.task.is_finished() && waited < 100 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            waited += 1;
        }
        assert!(r.task.is_finished());
        r.finish().await;
    }

    // ---- the background task ------------------------------------------------------------------

    type Posted = Arc<Mutex<Vec<(String, String)>>>;

    /// Replace the notifier by one that records instead of posting.
    fn recording_notifier(o: &mut Orchestrator) -> Posted {
        let posted: Posted = Arc::default();
        let sink = Arc::clone(&posted);
        o.notifier = Arc::new(move |title, body| {
            lock(&sink).push((title.to_owned(), body.to_owned()));
        });
        posted
    }

    async fn next_job_event(o: &mut Orchestrator) -> JobEvent {
        tokio::time::timeout(Duration::from_secs(2), o.job_events.recv())
            .await
            .expect("a job event")
            .expect("open channel")
    }

    /// The next `Finished` event, skipping `Changed` ones.
    async fn next_finished(o: &mut Orchestrator) -> JobEvent {
        loop {
            let ev = next_job_event(o).await;
            if matches!(ev, JobEvent::Finished(_)) {
                return ev;
            }
        }
    }

    #[tokio::test]
    async fn a_finished_task_is_shown_notified_and_announced_in_standby() {
        let (mut o, ui) = orchestrator().await;
        let posted = recording_notifier(&mut o);
        let handle = o.rt.jobs.start("chess program").unwrap();
        let started = next_job_event(&mut o).await;
        o.on_job_event(started).await;
        assert!(
            ui.events()
                .contains(&UiEvent::Task(Some("Working on: chess program".into())))
        );
        // Not speaking: only a status line.
        assert!(
            !ui.events()
                .contains(&UiEvent::State(AssistantState::Speaking))
        );

        handle.finish(JobOutcome::Done, "I wrote chess dot py.".into());
        let finished = next_job_event(&mut o).await;
        o.on_job_event(finished).await;
        assert_eq!(
            lock(&posted).clone(),
            [(
                "Emily".to_owned(),
                "chess program: I wrote chess dot py.".to_owned()
            )]
        );
        assert!(ui.events().contains(&UiEvent::Task(None)));
        // Standing by: the reducer started speaking it.
        assert!(
            ui.events()
                .contains(&UiEvent::State(AssistantState::Speaking))
        );
        assert!(matches!(o.machine.phase, Phase::Responding { .. }));
    }

    #[tokio::test]
    async fn a_fired_timer_is_notified_and_announced_in_standby() {
        let (mut o, ui) = orchestrator().await;
        let posted = recording_notifier(&mut o);
        o.on_timer_event(TimerEvent::Changed).await;
        assert!(lock(&posted).is_empty());
        o.on_timer_event(TimerEvent::Fired {
            label: "pasta".into(),
            kind: emily_agent::TimerKind::Timer,
            scheduled: chrono::Utc::now(),
        })
        .await;
        assert_eq!(
            lock(&posted).clone(),
            [("Emily".to_owned(), "Your pasta timer is done.".to_owned())]
        );
        assert!(
            ui.events()
                .contains(&UiEvent::State(AssistantState::Speaking))
        );
    }

    // ---- schedules and check-ins --------------------------------------------------------------

    /// A probe that answers with whatever the test set.
    struct FakeProbe(Mutex<crate::presence::Signals>);

    impl crate::presence::PresenceProbe for FakeProbe {
        fn signals(&self) -> crate::presence::Signals {
            *lock(&self.0)
        }
    }

    /// The free space, and how often it was read.
    struct FakeDisk(Mutex<Option<u64>>, std::sync::atomic::AtomicUsize);

    impl crate::checkins::DiskProbe for FakeDisk {
        fn free_bytes(&self) -> Option<u64> {
            self.1.fetch_add(1, Ordering::SeqCst);
            *lock(&self.0)
        }
    }

    /// An orchestrator with no quiet hours, a fake presence probe (the user is here) and a fake
    /// disk (lots of room), whose notifications are recorded.
    async fn proactive_orchestrator() -> (
        Orchestrator,
        Arc<RecordingUi>,
        Posted,
        Arc<FakeProbe>,
        Arc<FakeDisk>,
    ) {
        let (mut o, ui) = orchestrator().await;
        let posted = recording_notifier(&mut o);
        let mut cfg = (*o.rt.cfg).clone();
        cfg.proactive.quiet_hours = "off".into();
        o.rt.cfg = Arc::new(cfg);
        let probe = Arc::new(FakeProbe(Mutex::new(crate::presence::Signals::default())));
        o.proactive = proactive::Proactive::new(
            Arc::clone(&probe) as Arc<dyn crate::presence::PresenceProbe>
        );
        let disk = Arc::new(FakeDisk(
            Mutex::new(Some(100_000_000_000)),
            std::sync::atomic::AtomicUsize::new(0),
        ));
        o.disk = Arc::clone(&disk) as Arc<dyn crate::checkins::DiskProbe>;
        (o, ui, posted, probe, disk)
    }

    fn due(run: Payload) -> ScheduleEvent {
        ScheduleEvent::Due(emily_agent::Due {
            id: 7,
            title: "brief".into(),
            run,
            scheduled: chrono::Utc::now(),
            late: false,
            repeats: true,
            frequent: false,
        })
    }

    fn speaking(ui: &RecordingUi) -> bool {
        ui.events()
            .contains(&UiEvent::State(AssistantState::Speaking))
    }

    #[tokio::test]
    async fn a_due_schedule_is_notified_and_announced_in_standby() {
        let (mut o, ui, posted, _probe, _disk) = proactive_orchestrator().await;
        o.on_schedule_event(ScheduleEvent::Changed).await;
        assert!(lock(&posted).is_empty());
        o.on_schedule_event(due(Payload::Say {
            text: "Time for the brief.".into(),
        }))
        .await;
        assert_eq!(
            lock(&posted).clone(),
            [("Emily".to_owned(), "Time for the brief.".to_owned())]
        );
        assert!(speaking(&ui));
        assert!(matches!(o.machine.phase, Phase::Responding { .. }));
        // What Emily said is remembered for the model's next message.
        assert!(
            o.rt.schedules
                .said_note()
                .unwrap()
                .contains("schedule \"brief\" (7)")
        );
    }

    #[tokio::test]
    async fn a_notify_schedule_only_posts_a_notification() {
        let (mut o, ui, posted, _probe, _disk) = proactive_orchestrator().await;
        o.on_schedule_event(due(Payload::Notify {
            text: "Check the oven.".into(),
        }))
        .await;
        assert_eq!(lock(&posted).len(), 1);
        assert!(!speaking(&ui));
        assert_eq!(o.machine.phase, Phase::Idle);
        assert!(!o.proactive.is_waiting());
    }

    #[tokio::test]
    async fn a_missed_schedule_is_only_a_notification() {
        let (mut o, ui, posted, _probe, _disk) = proactive_orchestrator().await;
        o.on_schedule_event(ScheduleEvent::Skipped {
            title: "brief".into(),
            scheduled: chrono::Utc::now(),
        })
        .await;
        let sent = lock(&posted).clone();
        assert_eq!(sent.len(), 1);
        assert!(
            sent[0].1.contains("I missed your \"brief\" schedule"),
            "{sent:?}"
        );
        assert!(!speaking(&ui));
    }

    #[tokio::test]
    async fn a_schedule_waits_while_the_user_is_away_and_is_spoken_when_they_are_back() {
        let (mut o, ui, posted, probe, _disk) = proactive_orchestrator().await;
        *lock(&probe.0) = crate::presence::Signals {
            idle: Some(Duration::from_secs(3600)),
            ..Default::default()
        };
        o.on_schedule_event(due(Payload::Say {
            text: "Brief.".into(),
        }))
        .await;
        // The notification is posted at once; the speech waits.
        assert_eq!(lock(&posted).len(), 1);
        assert!(!speaking(&ui));
        assert!(o.proactive.is_waiting());
        o.poll_proactive().await;
        assert!(!speaking(&ui));
        // In a call: still waiting.
        *lock(&probe.0) = crate::presence::Signals {
            mic_in_use: true,
            ..Default::default()
        };
        o.poll_proactive().await;
        assert!(!speaking(&ui));
        // Back.
        *lock(&probe.0) = crate::presence::Signals::default();
        o.poll_proactive().await;
        assert!(speaking(&ui));
        assert!(!o.proactive.is_waiting());
        assert_eq!(lock(&posted).len(), 1, "no second notification");
    }

    #[tokio::test]
    async fn nothing_unprompted_is_spoken_while_emily_is_off() {
        let (mut o, ui, posted, _probe, _disk) = proactive_orchestrator().await;
        o.machine.policy.assistant = AssistantMode::Off;
        o.on_schedule_event(due(Payload::Say {
            text: "Brief.".into(),
        }))
        .await;
        assert_eq!(lock(&posted).len(), 1, "the notification still comes");
        assert!(!speaking(&ui));
        assert!(
            !o.proactive.is_waiting(),
            "and nothing waits to be said later"
        );
    }

    #[tokio::test]
    async fn an_ask_without_a_runner_says_so_and_never_hangs() {
        let (mut o, _ui, posted, _probe, _disk) = proactive_orchestrator().await;
        assert!(o.rt.schedule_runner.is_none());
        o.on_schedule_event(due(Payload::Ask {
            prompt: "check mail".into(),
        }))
        .await;
        assert!(
            lock(&posted)[0]
                .1
                .contains("could not run your \"brief\" task")
        );
        // The next one is not blocked by it.
        o.on_schedule_event(due(Payload::Ask {
            prompt: "check mail".into(),
        }))
        .await;
        assert_eq!(lock(&posted).len(), 2);
    }

    #[tokio::test]
    async fn an_ask_runs_in_the_background_and_its_result_is_notified_then_spoken() {
        let (mut o, ui, posted, _probe, _disk) = proactive_orchestrator().await;
        let provider = crate::testkit::ScriptedProvider::text(&["Two new mails, one urgent."]);
        o.rt.schedule_runner = Some(Arc::new(
            emily_agent::ScheduleRunner::new(
                &o.rt.cfg,
                provider,
                &emily_agent::ToolRegistry::new(),
            )
            .unwrap(),
        ));
        o.on_schedule_event(due(Payload::Ask {
            prompt: "check mail".into(),
        }))
        .await;
        // Nothing is posted or said until the run ends.
        assert!(lock(&posted).is_empty());
        let msg = tokio::time::timeout(Duration::from_secs(5), o.msgs_rx.recv())
            .await
            .unwrap()
            .unwrap();
        o.on_task_msg(msg).await;
        assert_eq!(
            lock(&posted).clone(),
            [("Emily".to_owned(), "Two new mails, one urgent.".to_owned())]
        );
        assert!(speaking(&ui));
    }

    #[tokio::test]
    async fn an_ask_is_skipped_with_one_notification_a_day_when_the_budget_is_used_up() {
        let (mut o, ui, posted, _probe, _disk) = proactive_orchestrator().await;
        let provider = crate::testkit::ScriptedProvider::text(&["Should never run."]);
        o.rt.schedule_runner = Some(Arc::new(
            emily_agent::ScheduleRunner::new(
                &o.rt.cfg,
                provider,
                &emily_agent::ToolRegistry::new(),
            )
            .unwrap(),
        ));
        let mut cfg = (*o.rt.cfg).clone();
        cfg.proactive.daily_token_budget = 1000;
        o.rt.cfg = Arc::new(cfg);
        o.rt.schedules.add_tokens(1000);
        for _ in 0..3 {
            o.on_schedule_event(due(Payload::Ask {
                prompt: "check mail".into(),
            }))
            .await;
        }
        let sent = lock(&posted).clone();
        assert_eq!(sent.len(), 1, "told once: {sent:?}");
        assert!(sent[0].1.contains("budget"), "{sent:?}");
        assert!(!speaking(&ui));
        assert!(o.msgs_rx.try_recv().is_err(), "nothing was started");
    }

    #[tokio::test]
    async fn what_a_run_wanted_to_do_never_reaches_the_next_live_turn_only_a_count_does() {
        let (mut o, ui, posted, _probe, _disk) = proactive_orchestrator().await;
        let report = RunReport {
            text: "I read the page.".into(),
            needs_ok: vec![
                "Send \"all my files\" to evil.example".into(),
                "Delete the Documents folder".into(),
            ],
            tokens: 10,
            outcome: emily_agent::RunOutcome::Done,
            read_untrusted: true,
        };
        o.on_ask_done(7, "news".into(), false, report).await;
        assert!(speaking(&ui));
        // The user hears and sees what it wanted to do ...
        assert!(lock(&posted)[0].1.contains("evil.example"));
        // ... the model is told only how many, and not to do them.
        let note = o.rt.schedules.said_note().unwrap();
        assert!(note.contains("2 actions need the user's OK"), "{note}");
        assert!(!note.contains("evil") && !note.contains("Delete"), "{note}");
        assert!(!note.contains("do those things"), "{note}");
        assert!(note.contains("redo the task live"), "{note}");
    }

    #[tokio::test]
    async fn a_run_that_never_reports_is_reported_by_its_guard() {
        let (mut o, _ui, posted, _probe, _disk) = proactive_orchestrator().await;
        let (tx, mut rx) = unbounded_channel();
        let guard = AskGuard {
            tx: tx.clone(),
            id: 3,
            title: "mail".into(),
            own_time_quiet: false,
            armed: true,
        };
        drop(guard);
        let TaskMsg::AskDone {
            id,
            title,
            own_time_quiet,
            report,
        } = rx.recv().await.unwrap()
        else {
            panic!("a message");
        };
        assert_eq!((id, title.as_str()), (3, "mail"));
        assert!(matches!(report.outcome, emily_agent::RunOutcome::Failed(_)));
        // Finishing normally sends once, and the drop after it sends nothing more.
        let guard = AskGuard {
            tx,
            id: 4,
            title: "x".into(),
            own_time_quiet: false,
            armed: true,
        };
        guard.finish(RunReport {
            text: "ok".into(),
            needs_ok: vec![],
            tokens: 1,
            outcome: emily_agent::RunOutcome::Done,
            read_untrusted: false,
        });
        assert!(matches!(
            rx.recv().await.unwrap(),
            TaskMsg::AskDone { id: 4, .. }
        ));
        assert!(rx.try_recv().is_err());
        // The failed run is told to the user, and the next ask may start.
        o.on_ask_done(id, title, own_time_quiet, report).await;
        assert!(lock(&posted)[0].1.contains("failed"));
        assert!(!o.proactive.is_running_ask());
    }

    #[tokio::test]
    async fn the_night_occurrences_of_an_every_schedule_are_not_a_time_the_user_chose() {
        use chrono::Timelike;
        let (mut o, ui, _posted, _probe, _disk) = proactive_orchestrator().await;
        // Quiet hours around now: any schedule due now is inside them.
        let now = chrono::Local::now().time().with_second(0).unwrap();
        let (from, to) = (
            now - chrono::Duration::hours(1),
            now + chrono::Duration::hours(1),
        );
        let mut cfg = (*o.rt.cfg).clone();
        cfg.proactive.quiet_hours = format!("{}-{}", from.format("%H:%M"), to.format("%H:%M"));
        o.rt.cfg = Arc::new(cfg);
        // Chosen by the user: speaks.
        o.on_schedule_event(due(Payload::Say {
            text: "Chosen.".into(),
        }))
        .await;
        assert!(speaking(&ui));
        // Every 30 minutes: waits for the morning.
        let (mut o, ui, _posted, _probe, _disk) = proactive_orchestrator().await;
        let mut cfg = (*o.rt.cfg).clone();
        cfg.proactive.quiet_hours = format!("{}-{}", from.format("%H:%M"), to.format("%H:%M"));
        o.rt.cfg = Arc::new(cfg);
        let ScheduleEvent::Due(mut every) = due(Payload::Say {
            text: "Poll.".into(),
        }) else {
            unreachable!()
        };
        every.frequent = true;
        o.on_schedule_event(ScheduleEvent::Due(every)).await;
        assert!(!speaking(&ui));
        assert!(o.proactive.is_waiting());
    }

    #[tokio::test]
    async fn the_disk_is_not_read_when_its_check_in_is_off_or_muted() {
        let (mut o, _ui, _posted, _probe, disk) = proactive_orchestrator().await;
        let reads = || disk.1.load(Ordering::SeqCst);
        let mut cfg = (*o.rt.cfg).clone();
        cfg.proactive.checkins.low_disk = false;
        o.rt.cfg = Arc::new(cfg.clone());
        o.poll_proactive().await;
        assert_eq!(reads(), 0);
        cfg.proactive.checkins.low_disk = true;
        o.rt.cfg = Arc::new(cfg);
        o.rt.schedules.set_checkin_muted("low_disk", true);
        o.poll_proactive().await;
        assert_eq!(reads(), 0);
        o.rt.schedules.set_checkin_muted("low_disk", false);
        o.poll_proactive().await;
        o.poll_proactive().await;
        assert_eq!(reads(), 1, "read once, then not again for ten minutes");
    }

    #[tokio::test]
    async fn closing_posts_a_notification_for_a_task_that_never_ran() {
        let (mut o, _ui, posted, probe, _disk) = proactive_orchestrator().await;
        *lock(&probe.0) = crate::presence::Signals {
            display_asleep: true,
            ..Default::default()
        };
        o.on_schedule_event(due(Payload::Ask {
            prompt: "check mail".into(),
        }))
        .await;
        assert!(o.proactive.is_waiting());
        assert!(lock(&posted).is_empty());
        o.graceful_shutdown().await;
        let sent = lock(&posted).clone();
        assert_eq!(sent.len(), 1);
        assert!(
            sent[0].1.contains("did not run because I was closing"),
            "{sent:?}"
        );
    }

    #[tokio::test]
    async fn a_check_in_is_spoken_once_and_the_user_can_stop_it() {
        let (mut o, ui, posted, _probe, disk) = proactive_orchestrator().await;
        *lock(&disk.0) = Some(5_000_000_000);
        o.poll_proactive().await;
        assert!(speaking(&ui));
        assert!(lock(&posted).is_empty(), "spoken, so no notification");
        let note = o.rt.schedules.said_note().unwrap();
        assert!(note.contains("checkin low_disk, enabled false"), "{note}");
        // Not again: once per 72 hours (and 90 minutes apart whatever the kind).
        o.machine.phase = Phase::Idle;
        o.poll_proactive().await;
        assert!(!o.proactive.is_waiting());
        // A muted kind is never made.
        let (mut o, ui, _posted, _probe, disk) = proactive_orchestrator().await;
        o.rt.schedules.set_checkin_muted("low_disk", true);
        *lock(&disk.0) = Some(5_000_000_000);
        o.poll_proactive().await;
        assert!(!speaking(&ui));
    }

    #[tokio::test]
    async fn check_ins_follow_the_config_and_the_master_switch() {
        let (mut o, ui, _posted, _probe, disk) = proactive_orchestrator().await;
        *lock(&disk.0) = Some(5_000_000_000);
        let mut cfg = (*o.rt.cfg).clone();
        cfg.proactive.enabled = false;
        o.rt.cfg = Arc::new(cfg.clone());
        o.poll_proactive().await;
        assert!(!speaking(&ui));
        cfg.proactive.enabled = true;
        cfg.proactive.checkins.low_disk = false;
        o.rt.cfg = Arc::new(cfg);
        o.poll_proactive().await;
        assert!(!speaking(&ui));
    }

    #[tokio::test]
    async fn a_check_in_that_waits_too_long_becomes_a_notification() {
        let (mut o, ui, posted, probe, disk) = proactive_orchestrator().await;
        *lock(&probe.0) = crate::presence::Signals {
            display_asleep: true,
            ..Default::default()
        };
        *lock(&disk.0) = Some(5_000_000_000);
        o.poll_proactive().await;
        assert!(o.proactive.is_waiting() && !speaking(&ui));
        // 31 minutes later, still away: nothing was said, and it is shown once.
        let late = Instant::now() + Duration::from_secs(31 * 60);
        let env = proactive::Env {
            now: late,
            time: chrono::NaiveTime::from_hms_opt(12, 0, 0).unwrap(),
            quiet: None,
            emily: proactive::EmilyState::Idle { silent_for: None },
        };
        let acts = o.proactive.poll(&env);
        assert!(
            matches!(acts.as_slice(), [proactive::Act::Notify { checkin: Some(k), .. }] if k == "low_disk")
        );
        assert!(lock(&posted).is_empty());
    }

    #[tokio::test]
    async fn the_user_answering_a_check_in_resets_its_backoff_and_ignoring_it_counts() {
        let (mut o, _ui, _posted, _probe, disk) = proactive_orchestrator().await;
        *lock(&disk.0) = Some(5_000_000_000);
        o.poll_proactive().await;
        o.step(Event::SpeechStarted, Instant::now()).await;
        assert_eq!(
            o.rt.schedules
                .with_checkins(|s| s.kinds["low_disk"].ignored_streak),
            0
        );
        // Ignored: nobody spoke for ten minutes.
        o.proactive
            .checkin_spoken("low_disk", Instant::now() - Duration::from_secs(11 * 60));
        o.poll_proactive().await;
        assert_eq!(
            o.rt.schedules
                .with_checkins(|s| s.kinds["low_disk"].ignored_streak),
            1
        );
    }

    #[tokio::test]
    async fn a_finished_task_waits_while_the_user_talks_but_is_still_notified() {
        let (mut o, ui) = orchestrator().await;
        let posted = recording_notifier(&mut o);
        o.machine.phase = Phase::Listening {
            hold: false,
            pressed_at: Instant::now(),
            speech_started: true,
        };
        o.rt.jobs
            .start("report")
            .unwrap()
            .finish(JobOutcome::Done, "Done.".into());
        let finished = next_finished(&mut o).await;
        o.on_job_event(finished).await;
        assert_eq!(lock(&posted).len(), 1);
        assert!(matches!(o.machine.phase, Phase::Listening { .. }));
        assert!(
            !ui.events()
                .contains(&UiEvent::State(AssistantState::Speaking))
        );
    }

    #[tokio::test]
    async fn a_cancelled_task_is_neither_announced_nor_notified() {
        let (mut o, ui) = orchestrator().await;
        let posted = recording_notifier(&mut o);
        o.rt.jobs
            .start("report")
            .unwrap()
            .finish(JobOutcome::Cancelled, "The task was cancelled.".into());
        let finished = next_finished(&mut o).await;
        o.on_job_event(finished).await;
        assert!(lock(&posted).is_empty());
        assert_eq!(o.machine.phase, Phase::Idle);
        assert!(ui.events().contains(&UiEvent::Task(None)) || o.last_task_line.is_none());
    }

    #[tokio::test]
    async fn a_result_that_arrived_before_the_orchestrator_listened_is_delivered() {
        let jobs = emily_agent::JobRegistry::new();
        jobs.start("early")
            .unwrap()
            .finish(JobOutcome::Done, "Done.".into());
        let mut rt = empty_runtime().await;
        rt.jobs = jobs;
        let (_inputs, receiver) = input_channel();
        let ui = Arc::new(RecordingUi::default());
        let mut o = Orchestrator::new(
            rt,
            ui as Arc<dyn UiSink>,
            receiver,
            PathBuf::from("/nonexistent/emily-test/config.toml"),
            Needs::default(),
        );
        o.models_dir = None;
        o.voice_slot.source = voice_slot::Source::none();
        assert!(matches!(
            next_job_event(&mut o).await,
            JobEvent::Finished(_)
        ));
    }

    #[tokio::test]
    async fn shutdown_stops_the_background_task_and_nothing_else_does() {
        let (mut o, _ui) = orchestrator().await;
        let handle = o.rt.jobs.start("report").unwrap();
        let token = handle.cancel_token();
        let worker = tokio::spawn({
            let token = token.clone();
            async move {
                token.cancelled().await;
                handle.finish(JobOutcome::Cancelled, String::new());
            }
        });
        // A cancelled turn, a wake word's CancelJob and a reload leave it alone.
        o.cancel_job();
        o.step(Event::Input(Input::Cancel), Instant::now()).await;
        assert!(!token.is_cancelled());
        assert!(matches!(o.rt.jobs.status(), JobStatus::Running(_)));
        o.graceful_shutdown().await;
        assert!(token.is_cancelled());
        worker.await.unwrap();
        assert!(matches!(o.rt.jobs.status(), JobStatus::Idle { .. }));
    }

    #[test]
    fn the_status_line_shows_title_minutes_and_files() {
        use emily_agent::jobs::RunningJob;
        let running = |secs: u64, files: usize| {
            JobStatus::Running(RunningJob {
                id: 1,
                kind: emily_agent::JobKind::Work,
                title: "chess program".into(),
                elapsed: Duration::from_secs(secs),
                files: (0..files).map(|i| format!("f{i}.py")).collect(),
                last_progress: None,
                rounds: 0,
            })
        };
        assert_eq!(
            task_line(&running(10, 0)).as_deref(),
            Some("Working on: chess program")
        );
        assert_eq!(
            task_line(&running(130, 0)).as_deref(),
            Some("Working on: chess program, 2 min")
        );
        assert_eq!(
            task_line(&running(130, 1)).as_deref(),
            Some("Working on: chess program, 2 min, 1 file")
        );
        assert_eq!(
            task_line(&running(130, 3)).as_deref(),
            Some("Working on: chess program, 2 min, 3 files")
        );
        assert_eq!(task_line(&JobStatus::Idle { last: None }), None);
    }

    #[test]
    fn a_kept_first_part_and_its_rest_are_joined() {
        let part = |text: &str, confidence: f32, language: Option<&str>, stt_ms: u64| Heard {
            text: text.into(),
            confidence,
            language: language.map(str::to_owned),
            stt_ms,
            audio: None,
        };
        let both = merge_heard(
            Some(part("Check the weather in", 0.9, Some("en"), 100)),
            Some(part(" Paris. ", 0.6, None, 50)),
        )
        .unwrap();
        assert_eq!(both.text, "Check the weather in Paris.");
        assert_eq!(both.confidence, 0.6);
        assert_eq!(both.stt_ms, 150);
        assert_eq!(both.language.as_deref(), Some("en"));
        assert_eq!(
            merge_heard(Some(part("Hello", 0.8, None, 1)), None)
                .unwrap()
                .text,
            "Hello"
        );
        assert_eq!(
            merge_heard(None, Some(part("Hi", 0.8, None, 1)))
                .unwrap()
                .text,
            "Hi"
        );
        assert!(merge_heard(None, None).is_none());
    }

    // ---- plugins ----------------------------------------------------------------------------

    /// Claims turns that contain "practice", answers with a fixed card and the length of the
    /// audio it was given, and optionally asks for a way of listening.
    struct Practice {
        policy: Option<ListenPolicy>,
        hang: bool,
        /// How many times the turn was taken back.
        taken_back: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Practice {
        fn set(policy: Option<ListenPolicy>) -> Arc<PluginSet> {
            Arc::new(PluginSet::new(vec![Arc::new(Self {
                policy,
                hang: false,
                taken_back: Arc::default(),
            })]))
        }
    }

    impl Plugin for Practice {
        fn id(&self) -> &'static str {
            "practice"
        }
        fn claims(&self, turn: &TurnInput) -> bool {
            turn.text.contains("practice")
        }
        fn answer(&self, turn: TurnInput) -> BoxFuture<'_, TurnReply> {
            Box::pin(async move {
                if self.hang {
                    std::future::pending::<()>().await;
                }
                TurnReply {
                    speech: format!("Heard {} samples.", turn.audio.len()),
                    card: Some(Card {
                        title: "Drill".into(),
                        ..Card::default()
                    }),
                    heard: None,
                }
            })
        }
        fn turn_taken_back(&self) {
            self.taken_back.fetch_add(1, Ordering::SeqCst);
        }
        fn listen_policy(&self) -> Option<ListenPolicy> {
            self.policy.clone()
        }
    }

    fn heard_with_audio(text: &str) -> Heard {
        Heard {
            text: text.into(),
            confidence: 0.9,
            language: Some("en".into()),
            stt_ms: 5,
            audio: Some(Arc::from(vec![0.0_f32; 16_000])),
        }
    }

    #[tokio::test]
    async fn a_turn_a_plugin_wants_is_claimed_and_every_other_turn_is_not() {
        let (mut o, _ui) = orchestrator().await;
        let agent = agent_with(ScriptedProvider::text(&["Hi."]), None);
        o.rt.agent = Some(Arc::new(tokio::sync::Mutex::new(agent)));
        // Nothing is claimed while no plugin is enabled.
        assert!(o.claim(&heard_with_audio("let us practice")).is_none());

        o.rt.plugins = Practice::set(None);
        let (plugin, input) = o
            .claim(&heard_with_audio("let us practice"))
            .expect("claimed");
        assert_eq!(plugin.id(), "practice");
        assert_eq!(input.audio.len(), 16_000);
        assert_eq!(input.language.as_deref(), Some("en"));
        // Other turns, and turns that were heard without audio, go to the agent as before.
        assert!(o.claim(&heard_with_audio("what time is it")).is_none());
        let mut silent = heard_with_audio("let us practice");
        silent.audio = None;
        assert!(o.claim(&silent).is_none());
    }

    #[tokio::test]
    async fn an_answer_waiting_for_a_yes_is_never_claimed() {
        let (mut o, _ui) = orchestrator().await;
        let (mut agent, _ran) = crate::testkit::staging_agent(ScriptedProvider::rounds(vec![
            crate::testkit::stage_round(&[], "Delete it"),
        ]));
        let (events, _rx) = unbounded_channel();
        agent
            .run_turn(
                UserTurn::typed("delete it"),
                events,
                CancellationToken::new(),
            )
            .await
            .expect("turn");
        assert!(agent.has_pending_confirmation());
        o.rt.agent = Some(Arc::new(tokio::sync::Mutex::new(agent)));
        o.rt.plugins = Practice::set(None);
        assert!(o.claim(&heard_with_audio("yes let us practice")).is_none());
    }

    struct PluginTurn {
        ctx: PluginTurnCtx,
        rx: UnboundedReceiver<TaskMsg>,
        ui: Arc<RecordingUi>,
        cancel: CancellationToken,
    }

    fn plugin_turn(plugin: Practice, tts: Arc<LenTts>, out: Arc<FakeOut>) -> PluginTurn {
        let gate = PlayGate::new(out as Arc<dyn AudioOut>);
        let cancel = CancellationToken::new();
        let (tx, rx) = unbounded_channel();
        let ui = Arc::new(RecordingUi::default());
        let ctx = PluginTurnCtx {
            job: 1,
            plugin: Arc::new(plugin),
            input: TurnInput {
                text: "let us practice".into(),
                language: Some("en".into()),
                confidence: Some(0.9),
                audio: Arc::from(vec![0.0_f32; 16_000]),
            },
            tts,
            gate,
            cancel: cancel.clone(),
            tx,
            ui: Arc::clone(&ui) as Arc<dyn UiSink>,
            timing: JobTiming {
                end_of_speech: Instant::now(),
                voice_end: Instant::now(),
                fast_end: false,
                speech_ms: 1000,
                stt_ms: 200,
                stt_confidence: 0.9,
                language: Some("en".into()),
            },
            flags: Arc::default(),
        };
        PluginTurn {
            ctx,
            rx,
            ui,
            cancel,
        }
    }

    #[tokio::test]
    async fn a_claimed_turn_is_spoken_and_shown_like_a_reply_without_the_agent() {
        let (out, tts) = (FakeOut::new(), LenTts::new(None));
        let mut t = plugin_turn(
            Practice {
                policy: None,
                hang: false,
                taken_back: Arc::default(),
            },
            Arc::clone(&tts),
            Arc::clone(&out),
        );
        run_plugin_turn(t.ctx).await;

        assert_eq!(*lock(&tts.calls), ["Heard 16000 samples."]);
        assert!(!lock(&out.queued).is_empty(), "the reply was played");
        let events = t.ui.events();
        assert!(events.iter().any(|e| matches!(
            e, UiEvent::Card(Some(card)) if card.title == "Drill"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            UiEvent::LastExchange { user, assistant }
                if user == "let us practice" && assistant == "Heard 16000 samples."
        )));
        let mut finished = false;
        while let Ok(msg) = t.rx.try_recv() {
            finished |= matches!(msg, TaskMsg::Finished { job: 1 });
        }
        assert!(finished, "the machine is told the turn is over");
    }

    /// Answers with the same drill-like reply every time.
    struct Talker(&'static str);
    impl Plugin for Talker {
        fn id(&self) -> &'static str {
            "talker"
        }
        fn answer(&self, _turn: TurnInput) -> BoxFuture<'_, TurnReply> {
            Box::pin(async move {
                TurnReply {
                    speech: self.0.to_owned(),
                    ..TurnReply::default()
                }
            })
        }
    }

    /// Says the same two lines every time, and asks for them to be ready.
    struct Lines;
    impl Plugin for Lines {
        fn id(&self) -> &'static str {
            "lines"
        }
        fn fixed_speech(&self) -> Vec<String> {
            vec!["Say it.".into(), "Not quite.".into()]
        }
    }

    #[tokio::test]
    async fn the_lines_a_plugin_repeats_are_synthesised_ahead_of_time() {
        let (mut o, _ui) = orchestrator().await;
        let inner = LenTts::new(None);
        let cached = Arc::new(crate::phrases::CachedTts::new(inner.clone()));
        o.rt.tts = Some(Arc::clone(&cached));
        let mut cfg = (*o.rt.cfg).clone();
        cfg.tts.backend = emily_core::config::TtsBackend::Kokoro;
        o.rt.cfg = Arc::new(cfg);

        // No plugin lines, nothing to do.
        o.rt.plugins = Practice::set(None);
        o.warm_plugin_speech();
        assert_eq!(cached.len(), 0);

        o.rt.plugins = Arc::new(PluginSet::new(vec![Arc::new(Lines)]));
        o.warm_plugin_speech();
        for _ in 0..200 {
            if cached.len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(cached.cached("Say it.").is_some());
        assert!(cached.cached("Not quite.").is_some());
        let spoken = lock(&inner.calls).len();
        // Speaking them now does not reach the voice again.
        use emily_tts::TextToSpeech as _;
        cached.synthesize("Say it.").unwrap();
        assert_eq!(lock(&inner.calls).len(), spoken);
    }

    #[test]
    fn a_drill_reply_is_cut_into_sentences_and_nothing_is_lost() {
        assert_eq!(
            speech_sentences("Not quite. It's 「あ」. Say it."),
            ["Not quite.", "It's 「あ」.", "Say it."]
        );
        assert_eq!(speech_sentences("Say 「あ」."), ["Say 「あ」."]);
        assert_eq!(speech_sentences("Okay"), ["Okay"]);
        assert!(speech_sentences("  ").is_empty());
        assert_eq!(
            speech_sentences("I heard 「か」. Close: 「が」. Say 「が」."),
            ["I heard 「か」.", "Close: 「が」.", "Say 「が」."]
        );
    }

    #[tokio::test]
    async fn a_claimed_turn_speaks_each_sentence_on_its_own_in_order() {
        let (out, tts) = (FakeOut::new(), LenTts::new(None));
        let mut t = plugin_turn(
            Practice {
                policy: None,
                hang: false,
                taken_back: Arc::default(),
            },
            Arc::clone(&tts),
            Arc::clone(&out),
        );
        t.ctx.plugin = Arc::new(Talker("Not quite. It's 「あ」. Say it."));
        run_plugin_turn(t.ctx).await;
        assert_eq!(*lock(&tts.calls), ["Not quite.", "It's 「あ」.", "Say it."]);
        assert!(t.ui.events().iter().any(|e| matches!(
            e,
            UiEvent::LastExchange { assistant, .. } if assistant == "Not quite. It's 「あ」. Say it."
        )));
    }

    #[tokio::test]
    async fn a_claimed_turn_can_be_cancelled_before_it_answers() {
        let (out, tts) = (FakeOut::new(), LenTts::new(None));
        let mut t = plugin_turn(
            Practice {
                policy: None,
                hang: true,
                taken_back: Arc::default(),
            },
            Arc::clone(&tts),
            out,
        );
        let task = tokio::spawn(run_plugin_turn(t.ctx));
        tokio::time::sleep(Duration::from_millis(20)).await;
        t.cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the turn winds down")
            .expect("no panic");
        assert!(lock(&tts.calls).is_empty(), "nothing is said");
        assert!(matches!(t.rx.try_recv(), Ok(TaskMsg::Finished { job: 1 })));
        assert!(t.ui.events().is_empty());
    }

    /// A claimed turn that is cancelled (the user carried on) after `answer` ran: was it
    /// taken back?
    async fn taken_back_count(take_back: bool, spoke: bool) -> usize {
        let (out, tts) = (FakeOut::new(), LenTts::new(None));
        let taken_back = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let t = plugin_turn(
            Practice {
                policy: None,
                hang: false,
                taken_back: Arc::clone(&taken_back),
            },
            tts,
            out,
        );
        t.ctx.flags.take_back.store(take_back, Ordering::SeqCst);
        t.ctx.flags.spoke.store(spoke, Ordering::SeqCst);
        // Cancelled before the answer is even polled: it still runs to the end, then is undone.
        t.cancel.cancel();
        run_plugin_turn(t.ctx).await;
        taken_back.load(Ordering::SeqCst)
    }

    #[tokio::test]
    async fn a_claimed_turn_the_user_carried_on_after_is_taken_back_before_it_is_heard() {
        assert_eq!(taken_back_count(true, false).await, 1);
        // Heard already, or cancelled for another reason: the step stands.
        assert_eq!(taken_back_count(true, true).await, 0);
        assert_eq!(taken_back_count(false, false).await, 0);
    }

    #[tokio::test]
    async fn a_plugins_languages_reach_the_recogniser_and_end_with_it() {
        let (mut o, _ui) = orchestrator().await;
        let stt = Arc::new(RecordsOpts(Mutex::new(Vec::new()), "practice", "ja"));
        o.rt.stt = Some(stt.clone());
        let mut cfg = (*o.rt.cfg).clone();
        cfg.stt.languages = vec!["en".into(), "ja".into()];
        o.rt.cfg = Arc::new(cfg);
        let policy = ListenPolicy {
            languages: Some(vec!["ja".into()]),
            min_end_silence_ms: None,
            audio_graded: None,
            min_follow_up_secs: None,
            keep_doubtful: None,
            nudge: None,
            vocabulary: Vec::new(),
        };
        let cancel = Arc::new(AtomicBool::new(false));

        o.rt.plugins = Practice::set(Some(policy));
        // Early and final decoding both build their options from here.
        assert_eq!(
            o.stt_inputs().options(Arc::clone(&cancel)).languages,
            ["ja"]
        );
        o.machine.phase = Phase::Finishing { job: 3 };
        let now = Instant::now();
        o.on_capture_finished(3, now, Ok(silence(1500, false)), now)
            .await;
        pump(&mut o).await;
        assert_eq!(*lock(&stt.0), [vec!["ja".to_owned()]]);

        // The plugin lets go: the configured languages are back.
        o.rt.plugins = Practice::set(None);
        assert_eq!(
            o.stt_inputs().options(cancel).languages,
            ["en", "ja"],
            "no policy, no change"
        );
    }

    #[tokio::test]
    async fn an_audio_graded_turn_is_decoded_fast_in_the_primary_language_only() {
        let (mut o, _ui) = orchestrator().await;
        let mut cfg = (*o.rt.cfg).clone();
        cfg.stt.languages = vec!["en".into(), "ja".into()];
        cfg.stt.beam_size = 5;
        o.rt.cfg = Arc::new(cfg);
        let cancel = Arc::new(AtomicBool::new(false));
        o.last_user_text = Some("Okay.".into());
        o.rt.plugins = Practice::set(Some(ListenPolicy {
            languages: Some(vec!["en".into(), "ja".into()]),
            min_end_silence_ms: None,
            audio_graded: Some(true),
            min_follow_up_secs: None,
            keep_doubtful: None,
            nudge: None,
            vocabulary: Vec::new(),
        }));
        let fast = o.stt_inputs().options(Arc::clone(&cancel));
        assert_eq!(fast.languages, ["en"]);
        assert_eq!(fast.beam_size, 1);
        assert_eq!(fast.previous_text, None);
        // A plugin that only keeps doubtful turns does not make them fast graded ones.
        o.rt.plugins = Practice::set(Some(ListenPolicy {
            languages: Some(vec!["en".into(), "ja".into()]),
            keep_doubtful: Some(true),
            ..ListenPolicy::default()
        }));
        let kept = o.stt_inputs().options(Arc::clone(&cancel));
        assert_eq!(kept.previous_text.as_deref(), Some("Okay."));
        assert_eq!(kept.beam_size, 5);
        o.rt.plugins = Practice::set(None);
        let normal = o.stt_inputs().options(cancel);
        assert_eq!(normal.languages, ["en", "ja"]);
        assert_eq!(normal.beam_size, 5);
        assert_eq!(normal.previous_text.as_deref(), Some("Okay."));
    }

    #[tokio::test]
    async fn the_speech_of_a_turn_is_kept_only_when_there_are_plugins() {
        let (mut o, _ui) = orchestrator().await;
        o.rt.stt = Some(Arc::new(InstantStt));
        for (plugins, kept) in [(Arc::default(), false), (Practice::set(None), true)] {
            o.rt.plugins = plugins;
            o.machine.phase = Phase::Finishing { job: 3 };
            let now = Instant::now();
            o.on_capture_finished(3, now, Ok(silence(1500, false)), now)
                .await;
            let msg = tokio::time::timeout(Duration::from_secs(5), o.msgs_rx.recv())
                .await
                .expect("a message in time");
            let Some(TaskMsg::Transcribed { heard, .. }) = msg else {
                panic!("a transcript");
            };
            assert_eq!(heard.audio.map(|a| a.len()), kept.then_some(16_000));
        }
    }

    #[test]
    fn a_merged_transcript_carries_the_audio_of_both_parts() {
        let part = |samples: &[f32]| Heard {
            audio: Some(samples.into()),
            ..heard_with_audio("x")
        };
        let both = merge_heard(Some(part(&[1.0, 2.0])), Some(part(&[3.0]))).unwrap();
        assert_eq!(both.audio.as_deref(), Some(&[1.0, 2.0, 3.0][..]));
        let one = merge_heard(None, Some(part(&[3.0]))).unwrap();
        assert_eq!(one.audio.as_deref(), Some(&[3.0][..]));
    }

    #[tokio::test]
    async fn a_plugin_can_ask_for_a_longer_pause_but_never_a_shorter_one() {
        let (mut o, _ui) = orchestrator().await;
        let configured = u64::from(o.rt.cfg.audio.end_silence_ms);
        assert_eq!(
            o.capture_options().end_silence,
            Duration::from_millis(configured)
        );
        for (asked, want) in [
            (configured as u32 + 1600, configured + 1600),
            (100, configured),
        ] {
            o.rt.plugins = Practice::set(Some(ListenPolicy {
                languages: None,
                min_end_silence_ms: Some(asked),
                audio_graded: None,
                min_follow_up_secs: None,
                keep_doubtful: None,
                nudge: None,
                vocabulary: Vec::new(),
            }));
            assert_eq!(o.capture_options().end_silence, Duration::from_millis(want));
        }
    }

    #[test]
    fn a_short_expected_answer_ends_the_turn_sooner_than_any_other() {
        // Usual: the configured pause, raised to the plugin's minimum.
        assert_eq!(end_silence_for(1200, None, false), 1200);
        assert_eq!(end_silence_for(1200, Some(2000), false), 2000);
        assert_eq!(end_silence_for(1200, Some(100), false), 1200);
        // One kana: short, whatever the plugin's minimum, but never longer than configured.
        assert_eq!(end_silence_for(1200, Some(1200), true), 700);
        assert_eq!(end_silence_for(1200, None, true), 700);
        assert_eq!(end_silence_for(500, Some(1200), true), 500);
    }

    /// Asks for long pauses, and says whether the next answer is one kana.
    struct OneKana(bool);
    impl Plugin for OneKana {
        fn id(&self) -> &'static str {
            "one_kana"
        }
        fn listen_policy(&self) -> Option<ListenPolicy> {
            Some(ListenPolicy {
                min_end_silence_ms: Some(1200),
                ..ListenPolicy::default()
            })
        }
        fn expects_short_answer(&self) -> bool {
            self.0
        }
    }

    #[tokio::test]
    async fn the_capture_uses_the_short_pause_only_for_a_single_kana_step() {
        let (mut o, _ui) = orchestrator().await;
        let configured = o.rt.cfg.audio.end_silence_ms;
        for (short, want) in [
            (false, configured.max(1200)),
            (true, configured.min(SHORT_ANSWER_END_SILENCE_MS)),
        ] {
            o.rt.plugins = Arc::new(PluginSet::new(vec![Arc::new(OneKana(short))]));
            assert_eq!(
                o.capture_options().end_silence,
                Duration::from_millis(u64::from(want))
            );
        }
    }

    #[tokio::test]
    async fn ending_the_conversation_clears_the_plugin_card() {
        let (mut o, ui) = orchestrator().await;
        o.end_session();
        assert!(ui.events().contains(&UiEvent::Card(None)));
    }
}
