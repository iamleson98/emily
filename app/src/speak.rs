//! The reusable "speak a turn" pipeline, shared by the voice orchestrator and the text modes.
//!
//! ```text
//! AgentEvent::TextDelta ─▶ SentenceChunker ─▶ sanitize_for_speech ─▶ bounded channel
//!      ─▶ ordered TTS worker (spawn_blocking per sentence) ─▶ PlayGate ─▶ Player
//! AgentEvent::Confirmation ─▶ verbatim_for_speech (whitespace only) ─▶ the same channel
//! ```
//!
//! The confirmation question (what the user is about to say yes to) is the one text that must
//! be heard and seen exactly, so it skips the markdown sanitiser, which would drop `<...>` as an
//! HTML tag and turn URLs into "a link". Whether it was played to the end is reported
//! ([`question_heard_completely`]) because a yes to a question that was cut off or partly
//! skipped must not run anything.
//!
//! Sentences are synthesised strictly in order and handed to the player as soon as each is
//! ready, so synthesis of sentence N+1 overlaps the playback of sentence N and both overlap the
//! model still generating. Memory stays bounded: the channel holds a few sentences and the
//! worker pauses while more than [`MAX_LEAD`] of audio is already queued.
//!
//! Fixed phrases (tool hints, "I didn't catch that", error notices) are synthesised once at
//! warm-up by [`crate::phrases::CachedTts`], which the worker reaches through the ordinary
//! [`TextToSpeech`] interface, so they play with no synthesis delay.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use emily_agent::agent::UserTurn;
use emily_agent::speech::{SentenceChunker, sanitize_for_speech, verbatim_for_speech};
use emily_agent::{Agent, AgentError, AgentEvent, QuestionPlayed, TurnOutcome};
use emily_audio::{Cue, Player};
use emily_tts::{Speech, TextToSpeech, TtsError};
use futures::future::BoxFuture;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::util::sleep_until_opt;

/// Sentences waiting for synthesis; the model side blocks (cheaply) beyond this.
const SENTENCE_QUEUE: usize = 4;
/// The worker pauses synthesis while this much audio is already queued for playback.
pub const MAX_LEAD: Duration = Duration::from_secs(8);
/// A single synthesis call that takes longer than this is abandoned.
const SYNTH_TIMEOUT: Duration = Duration::from_secs(30);
/// Slack added to the expected playback time before giving up on the player draining.
const DRAIN_GRACE: Duration = Duration::from_secs(5);
/// A tool without a spoken hint (or whose hint is only for some calls, like a command that
/// changes something) has run this long with nothing said yet: say [`WORKING_HINT`].
pub const WORKING_AFTER: Duration = Duration::from_millis(1500);
/// The one short phrase said when a tool leaves the turn silent. Kept in the phrase cache (see
/// `Runtime::fixed_phrases`), so it starts at once.
pub const WORKING_HINT: &str = "On it.";

/// Where synthesised audio goes. Implemented by [`Player`]; tests use a recording fake.
pub trait AudioOut: Send + Sync {
    /// Queue mono samples after anything already queued.
    fn enqueue(&self, samples: Vec<f32>, sample_rate: u32);
    /// Stop immediately and clear the queue.
    fn stop(&self);
    /// Resolve when the queue has drained (or was stopped).
    fn wait_idle(&self) -> BoxFuture<'_, ()>;
    /// Play a short earcon.
    fn cue(&self, cue: Cue);
}

impl AudioOut for Player {
    fn enqueue(&self, samples: Vec<f32>, sample_rate: u32) {
        Player::enqueue(self, samples, sample_rate);
    }
    fn stop(&self) {
        Player::stop(self);
    }
    fn wait_idle(&self) -> BoxFuture<'_, ()> {
        Box::pin(Player::wait_idle(self))
    }
    fn cue(&self, cue: Cue) {
        Player::cue(self, cue);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How long the worker should wait before synthesising more, given how much audio is queued.
pub fn pacing_delay(lead: Duration, max_lead: Duration) -> Option<Duration> {
    (lead > max_lead).then(|| lead - max_lead)
}

/// A sentence of the reply that was queued for playback.
struct Queued {
    /// When its playback starts (everything queued before it has finished by then).
    starts_at: Instant,
    text: String,
}

/// A sentence handed to the player (reply, hint or notice), with when it is heard.
struct Spoken {
    starts_at: Instant,
    ends_at: Instant,
    text: String,
}

struct GateState {
    closed: Option<Instant>,
    play_until: Instant,
    replies: Vec<Queued>,
    /// Every sentence queued, for the self-name guard.
    spoken: Vec<Spoken>,
    /// Told about each sentence as it is queued (the overlay shows it when it starts).
    on_queued: Option<mpsc::UnboundedSender<(Instant, String)>>,
}

/// Does `text` contain any of `names` (case-insensitive)? Used to tell the assistant's own
/// voice saying its name from the user saying the wake word.
pub fn mentions_name(text: &str, names: &[String]) -> bool {
    let lower = text.to_lowercase();
    names
        .iter()
        .any(|n| !n.is_empty() && lower.contains(n.as_str()))
}

/// What a listener had heard of the reply at some moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playback {
    /// The reply sentences whose playback had started, in order, joined by spaces.
    pub prefix: String,
    /// Reply sentences handed to the player.
    pub queued: usize,
    /// Everything handed to the player had finished playing.
    pub drained: bool,
}

/// The text to record as spoken when a reply was cut short, or `None` if the listener heard the
/// whole of it. `sentences_sent` is how many reply sentences the turn tried to speak.
pub fn interrupted_prefix(playback: &Playback, sentences_sent: usize) -> Option<String> {
    let heard_everything = playback.drained && playback.queued == sentences_sent;
    (!heard_everything).then(|| playback.prefix.clone())
}

/// Per-turn gatekeeper in front of the player.
///
/// Barge-in must guarantee that no audio from the cancelled turn is heard afterwards, even if
/// the TTS worker is mid-synthesis. The gate makes "check not cancelled, then enqueue" and
/// "close, then stop the player" mutually exclusive, so either the audio was queued before the
/// stop (and is cleared by it) or it is refused.
///
/// It also remembers when each reply sentence is due to start playing, which is how a turn that
/// was interrupted knows how much of its reply was actually heard.
pub struct PlayGate {
    out: Arc<dyn AudioOut>,
    /// Audio waits while this reads `false` (the echo canceller is being switched on: sound
    /// queued before it is on would come out of the other output).
    ready: Option<tokio::sync::watch::Receiver<bool>>,
    state: Mutex<GateState>,
}

impl PlayGate {
    /// A new open gate in front of `out`.
    pub fn new(out: Arc<dyn AudioOut>) -> Arc<Self> {
        Self::build(out, None)
    }

    /// Like [`PlayGate::new`], but [`PlayGate::wait_ready`] waits while `ready` is `false`.
    pub fn new_waiting(
        out: Arc<dyn AudioOut>,
        ready: tokio::sync::watch::Receiver<bool>,
    ) -> Arc<Self> {
        Self::build(out, Some(ready))
    }

    fn build(
        out: Arc<dyn AudioOut>,
        ready: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            out,
            ready,
            state: Mutex::new(GateState {
                closed: None,
                play_until: Instant::now(),
                replies: Vec::new(),
                spoken: Vec::new(),
                on_queued: None,
            }),
        })
    }

    /// Queue speech unless the gate is closed. Returns whether it was queued. `reply_text` is
    /// the sentence when this is part of the assistant's reply (as opposed to a spoken hint or
    /// notice), so that it counts towards what the listener heard.
    #[cfg(test)]
    pub fn enqueue(&self, speech: Speech, reply_text: Option<String>) -> bool {
        match reply_text {
            Some(text) => self.enqueue_text(speech, text, true),
            None => self.enqueue_text(speech, String::new(), false),
        }
    }

    /// Like [`PlayGate::enqueue`], and remembers `text` (whether it is part of the reply or a
    /// hint) so the overlay can show it and the wake-word guard can check it.
    pub fn enqueue_text(&self, speech: Speech, text: String, reply: bool) -> bool {
        let mut st = lock(&self.state);
        if st.closed.is_some() {
            return false;
        }
        let secs = speech.samples.len() as f64 / f64::from(speech.sample_rate.max(1));
        let starts_at = st.play_until.max(Instant::now());
        let ends_at = starts_at + Duration::from_secs_f64(secs);
        st.play_until = ends_at;
        if !text.is_empty() {
            if let Some(tx) = &st.on_queued {
                let _ = tx.send((starts_at, text.clone()));
            }
            st.spoken.push(Spoken {
                starts_at,
                ends_at,
                text: text.clone(),
            });
        }
        if reply {
            st.replies.push(Queued { starts_at, text });
        }
        self.out.enqueue(speech.samples, speech.sample_rate);
        true
    }

    /// Be told, as each sentence is queued, when it will start playing and what it says.
    /// Only one subscriber is kept (the latest).
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<(Instant, String)> {
        let (tx, rx) = mpsc::unbounded_channel();
        lock(&self.state).on_queued = Some(tx);
        rx
    }

    /// Is a sentence that mentions one of `names` playing at `now`, or did one finish within
    /// `grace` before it? That is when a "Hey Emily" is most likely Emily hearing itself.
    ///
    /// A gate that was closed (barge-in, cancel) only counts what had actually started playing
    /// before it closed: audio that was queued but never heard cannot be echoing back.
    pub fn mentions_name_at(&self, now: Instant, grace: Duration, names: &[String]) -> bool {
        let st = lock(&self.state);
        st.spoken.iter().any(|s| {
            let heard_until = match st.closed {
                Some(closed) if closed <= s.starts_at => return false,
                Some(closed) => s.ends_at.min(closed),
                None => s.ends_at,
            };
            s.starts_at <= now && now <= heard_until + grace && mentions_name(&s.text, names)
        })
    }

    /// Resolve once audio may be queued: at once, unless the gate was made with
    /// [`PlayGate::new_waiting`] and its signal reads `false`. A dropped signal counts as ready.
    pub async fn wait_ready(&self) {
        if let Some(rx) = &self.ready {
            let mut rx = rx.clone();
            let _ = rx.wait_for(|ready| *ready).await;
        }
    }

    /// Refuse all further audio and silence what is playing, immediately.
    pub fn close_and_stop(&self) {
        let mut st = lock(&self.state);
        st.closed.get_or_insert_with(Instant::now);
        self.out.stop();
    }

    /// Was the gate closed (barge-in, cancel)?
    pub fn is_closed(&self) -> bool {
        lock(&self.state).closed.is_some()
    }

    /// How much queued audio has yet to be played.
    pub fn lead(&self) -> Duration {
        lock(&self.state)
            .play_until
            .saturating_duration_since(Instant::now())
    }

    /// What had been heard at `cutoff`: the sentences that had started playing by then.
    pub fn playback_at(&self, cutoff: Instant) -> Playback {
        let st = lock(&self.state);
        let heard: Vec<&str> = st
            .replies
            .iter()
            .take_while(|q| q.starts_at <= cutoff)
            .map(|q| q.text.as_str())
            .collect();
        Playback {
            prefix: heard.join(" "),
            queued: st.replies.len(),
            drained: st.play_until <= cutoff,
        }
    }

    /// How long the first reply sentence had been audible when the gate was closed (a barge-in
    /// or a cancel). `None` while the gate is open or when no reply sentence was queued;
    /// zero when the gate closed before it started.
    pub fn first_reply_audible_until_close(&self) -> Option<Duration> {
        let st = lock(&self.state);
        let closed = st.closed?;
        let first = st.replies.first()?;
        Some(closed.saturating_duration_since(first.starts_at))
    }

    /// What was heard when the gate was closed (or just now, if it is still open).
    pub fn playback(&self) -> Playback {
        let cutoff = lock(&self.state).closed.unwrap_or_else(Instant::now);
        self.playback_at(cutoff)
    }

    /// Play an earcon (earcons are not affected by the gate).
    pub fn cue(&self, cue: Cue) {
        self.out.cue(cue);
    }

    /// Wait until everything queued has been played, the turn is cancelled, or the expected
    /// playback time (plus a grace period) has passed. Never hangs.
    pub async fn wait_drained(&self, cancel: &CancellationToken) {
        let deadline = tokio::time::Instant::now() + self.lead() + DRAIN_GRACE;
        tokio::select! {
            biased;
            () = cancel.cancelled() => {}
            () = self.out.wait_idle() => {}
            () = tokio::time::sleep_until(deadline) => {
                tracing::warn!("playback did not drain in time; moving on");
            }
        }
    }
}

/// What the TTS worker did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkerReport {
    /// Sentences synthesised and queued.
    pub spoken: usize,
    /// Sentences that failed to synthesise (logged and skipped).
    pub failures: usize,
}

/// One unit of work for the TTS worker.
struct Sentence {
    text: String,
    /// Part of the assistant's reply (as opposed to a hint or a notice).
    reply: bool,
}

/// Called when audio is queued while the sink is armed.
type OnAudio = Box<dyn Fn() + Send + Sync>;

/// Re-arms a [`SpeechSink`]'s audio callback: it fires on the next queued sentence.
#[derive(Clone)]
pub struct Rearm(Arc<AtomicBool>);

impl Rearm {
    /// Fire the callback again at the next queued sentence.
    pub fn rearm(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

async fn tts_worker(
    tts: Arc<dyn TextToSpeech>,
    gate: Arc<PlayGate>,
    mut rx: mpsc::Receiver<Sentence>,
    cancel: CancellationToken,
    armed: Arc<AtomicBool>,
    on_audio: OnAudio,
    synth_timeout: Duration,
) -> WorkerReport {
    let mut report = WorkerReport::default();
    // A synthesis that timed out cannot be aborted (it is a blocking call): keep its handle and
    // do not start another until it is done, or a wedged engine would pile up work.
    let mut timed_out: Option<JoinHandle<Result<Speech, TtsError>>> = None;
    loop {
        let sentence = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            next = rx.recv() => match next {
                Some(s) => s,
                None => break,
            },
        };
        if let Some(wait) = pacing_delay(gate.lead(), MAX_LEAD) {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                () = tokio::time::sleep(wait) => {}
            }
        }
        if timed_out.as_ref().is_some_and(|h| !h.is_finished()) {
            tracing::warn!("speech synthesis is still stuck on an earlier sentence; skipping one");
            report.failures += 1;
            continue;
        }
        timed_out = None;

        let engine = Arc::clone(&tts);
        let Sentence { text, reply } = sentence;
        let spoken_text = text.clone();
        let synth_started = Instant::now();
        let mut job = tokio::task::spawn_blocking(move || engine.synthesize(&text));
        let finished = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            r = tokio::time::timeout(synth_timeout, &mut job) => r,
        };
        match finished {
            Ok(Ok(Ok(speech))) => {
                if speech.samples.is_empty() {
                    continue;
                }
                let synth_ms = synth_started.elapsed().as_millis() as u64;
                let gate_started = Instant::now();
                // Synthesis above overlapped with whatever the gate waits for (the echo
                // canceller opening); the sound itself must not be queued before it is on.
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    () = gate.wait_ready() => {}
                }
                let chars = spoken_text.chars().count();
                if !gate.enqueue_text(speech, spoken_text, reply) {
                    break;
                }
                report.spoken += 1;
                if armed.swap(false, Ordering::SeqCst) {
                    // The one line that says where the time to the first sound went.
                    tracing::info!(
                        chars,
                        synth_ms,
                        gate_wait_ms = gate_started.elapsed().as_millis() as u64,
                        "first sentence queued"
                    );
                    on_audio();
                }
            }
            Ok(Ok(Err(e))) => {
                tracing::warn!("speech synthesis failed: {e}");
                report.failures += 1;
            }
            Ok(Err(e)) => {
                tracing::warn!("speech synthesis task failed: {e}");
                report.failures += 1;
            }
            Err(_) => {
                tracing::warn!(
                    "speech synthesis timed out after {}s",
                    synth_timeout.as_secs()
                );
                report.failures += 1;
                timed_out = Some(job);
            }
        }
    }
    report
}

/// The sentence-in, audio-out half of the pipeline: an ordered TTS worker feeding a [`PlayGate`].
pub struct SpeechSink {
    tx: mpsc::Sender<Sentence>,
    worker: JoinHandle<WorkerReport>,
    gate: Arc<PlayGate>,
    cancel: CancellationToken,
    armed: Arc<AtomicBool>,
}

impl SpeechSink {
    /// Start the worker. `on_audio` runs when a sentence has been queued for playback while the
    /// sink is armed (that is when the UI switches to "Speaking"). The sink starts armed and
    /// disarms itself each time the callback fires; [`SpeechSink::rearm_handle`] arms it again,
    /// for the next time audio starts after a silence.
    pub fn start(
        tts: Arc<dyn TextToSpeech>,
        gate: Arc<PlayGate>,
        cancel: CancellationToken,
        on_audio: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self::start_with_timeout(tts, gate, cancel, on_audio, SYNTH_TIMEOUT)
    }

    fn start_with_timeout(
        tts: Arc<dyn TextToSpeech>,
        gate: Arc<PlayGate>,
        cancel: CancellationToken,
        on_audio: impl Fn() + Send + Sync + 'static,
        synth_timeout: Duration,
    ) -> Self {
        let (tx, rx) = mpsc::channel(SENTENCE_QUEUE);
        let armed = Arc::new(AtomicBool::new(true));
        let worker = tokio::spawn(tts_worker(
            tts,
            Arc::clone(&gate),
            rx,
            cancel.clone(),
            Arc::clone(&armed),
            Box::new(on_audio),
            synth_timeout,
        ));
        Self {
            tx,
            worker,
            gate,
            cancel,
            armed,
        }
    }

    /// A handle that re-arms the audio callback.
    pub fn rearm_handle(&self) -> Rearm {
        Rearm(Arc::clone(&self.armed))
    }

    /// A cloneable handle that queues spoken notes from other tasks (progress reassurance).
    pub fn say_handle(&self) -> SayHandle {
        SayHandle {
            tx: self.tx.clone(),
            cancel: self.cancel.clone(),
        }
    }

    async fn send(&self, sentence: Sentence) -> bool {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => false,
            sent = self.tx.send(sentence) => sent.is_ok(),
        }
    }

    /// Queue one sentence that is not part of the reply (a hint or a notice). Waits if the
    /// queue is full; returns `false` if the turn was cancelled or the worker is gone.
    pub async fn say(&self, text: String) -> bool {
        self.send(Sentence { text, reply: false }).await
    }

    /// Queue one sentence of the assistant's reply, which counts towards what the listener
    /// heard if they interrupt. Same return value as [`SpeechSink::say`].
    pub async fn say_reply(&self, text: String) -> bool {
        self.send(Sentence { text, reply: true }).await
    }

    /// Close the queue, wait for every queued sentence to be synthesised, then for playback to
    /// finish (or the turn to be cancelled).
    pub async fn finish(self) -> WorkerReport {
        let Self {
            tx,
            worker,
            gate,
            cancel,
            ..
        } = self;
        drop(tx);
        let report = match worker.await {
            Ok(report) => report,
            Err(e) => {
                tracing::warn!("speech worker ended abnormally: {e}");
                WorkerReport::default()
            }
        };
        gate.wait_drained(&cancel).await;
        report
    }
}

/// Queues sentences that are not part of the reply, from a task other than the turn's.
#[derive(Clone)]
pub struct SayHandle {
    tx: mpsc::Sender<Sentence>,
    cancel: CancellationToken,
}

impl SayHandle {
    /// Queue one sentence. Returns `false` if the turn was cancelled or has finished speaking.
    pub async fn say(&self, text: String) -> bool {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => false,
            sent = self.tx.send(Sentence { text, reply: false }) => sent.is_ok(),
        }
    }
}

/// Speak one fixed message end to end (used for error and status messages).
pub async fn speak_once(
    tts: Arc<dyn TextToSpeech>,
    gate: Arc<PlayGate>,
    cancel: CancellationToken,
    text: &str,
    on_audio: impl Fn() + Send + Sync + 'static,
) -> WorkerReport {
    let sink = SpeechSink::start(tts, gate, cancel, on_audio);
    sink.say(text.to_owned()).await;
    sink.finish().await
}

/// Whether the user heard all of a confirmation question: the turn was not cancelled, the gate
/// was never closed by a barge-in, no sentence failed to synthesise (the worker skips those), and
/// every sentence the turn handed to the speech pipeline was queued for the speaker (so none was
/// skipped for empty audio or a stuck engine). Call it after [`SpeechSink::finish`], which waits
/// for playback to end, so "queued" means "played". `sentences_sent` is how many reply sentences
/// the turn handed to the pipeline (see [`TurnRun::reply_sentences`]).
pub fn question_heard_completely(
    report: &WorkerReport,
    gate: &PlayGate,
    sentences_sent: usize,
    cancelled: bool,
) -> bool {
    !cancelled
        && !gate.is_closed()
        && report.failures == 0
        && gate.playback().queued == sentences_sent
}

/// How a confirmation question was delivered: [`QuestionPlayed::Complete`] when the user heard
/// all of it (see [`question_heard_completely`]); [`QuestionPlayed::CutByUser`] when they talked
/// over it (or it was cancelled) after it had been playing for a while and nothing failed, which
/// lets that interruption answer it if it is a clear yes; otherwise [`QuestionPlayed::Incomplete`].
pub fn question_played(
    report: &WorkerReport,
    gate: &PlayGate,
    sentences_sent: usize,
    cancelled: bool,
) -> QuestionPlayed {
    if question_heard_completely(report, gate, sentences_sent, cancelled) {
        return QuestionPlayed::Complete;
    }
    if report.failures == 0
        && let Some(heard) = gate.first_reply_audible_until_close()
    {
        return QuestionPlayed::CutByUser { heard };
    }
    QuestionPlayed::Incomplete
}

/// Speak a notice (an announcement) and then, in full and exactly as written, the confirmation
/// `question` that was pending when it interrupted. Returns how the question was delivered.
pub async fn speak_notice_then_question(
    tts: Arc<dyn TextToSpeech>,
    gate: Arc<PlayGate>,
    cancel: CancellationToken,
    notice: &str,
    question: &str,
) -> QuestionPlayed {
    let sink = SpeechSink::start(tts, Arc::clone(&gate), cancel.clone(), || {});
    sink.say(notice.to_owned()).await;
    let queued = sink.say_reply(verbatim_for_speech(question)).await;
    let report = sink.finish().await;
    if queued {
        question_played(&report, &gate, 1, cancel.is_cancelled())
    } else {
        QuestionPlayed::Incomplete
    }
}

/// Callbacks for what happens during a turn. All default to no-ops.
pub trait TurnObserver: Send {
    /// The question that asks for the user's confirmation arrived, complete and exact. It is
    /// not part of the raw reply text; show it as it is. The default shows it like the reply.
    fn confirmation(&mut self, question: &str) {
        self.text_delta(question);
    }
    /// A fragment of the raw reply text arrived.
    fn text_delta(&mut self, _delta: &str) {}
    /// The agent started a tool.
    fn tool_started(&mut self, _name: &str) {}
    /// The agent finished a tool.
    fn tool_finished(&mut self, _name: &str, _ok: bool) {}
}

/// The result of [`drive_turn`].
#[derive(Debug)]
pub struct TurnRun {
    /// How the agent turn ended.
    pub result: Result<TurnOutcome, AgentError>,
    /// Names of the tools that ran, in order.
    pub tools: Vec<String>,
    /// When the first text delta arrived.
    pub first_token: Option<Instant>,
    /// How many sentences of the reply were handed to the speech pipeline.
    pub reply_sentences: usize,
    /// The confirmation question the turn asked, if any. After the speech has finished, report
    /// whether it was heard completely with [`Agent::confirmation_played`].
    pub confirmation: Option<String>,
}

struct Driver<'a> {
    sink: Option<&'a SpeechSink>,
    observer: &'a mut dyn TurnObserver,
    chunker: SentenceChunker,
    spoken_any: bool,
    reply_sentences: usize,
    tools: Vec<String>,
    first_token: Option<Instant>,
    confirmation: Option<String>,
    /// How long a hint-less tool may run in silence before [`WORKING_HINT`].
    working_after: Duration,
    /// Tools started and not finished.
    running: usize,
    /// When to say [`WORKING_HINT`], if a tool is running in silence.
    quiet_deadline: Option<tokio::time::Instant>,
    /// Tools announced as not to be filled with [`WORKING_HINT`] (they stop to ask the user
    /// first); their start is judged by name, as the start event does not say.
    ask_first: Vec<String>,
}

impl Driver<'_> {
    /// The silence timer ran out: say the short phrase, unless something was said meanwhile.
    async fn say_working(&mut self) {
        self.quiet_deadline = None;
        if !self.spoken_any {
            self.hint(WORKING_HINT).await;
        }
    }

    /// Start the silence timer for a tool that may run quietly, unless something was said, the
    /// tool is one that stops to ask the user first, or the timer is already running.
    fn arm_working_timer(&mut self, may_be_quiet: bool) {
        if may_be_quiet && !self.spoken_any && self.sink.is_some() && self.quiet_deadline.is_none()
        {
            self.quiet_deadline = Some(tokio::time::Instant::now() + self.working_after);
        }
    }

    /// Speak a piece of the reply.
    async fn speak(&mut self, raw: &str) {
        let Some(sink) = self.sink else { return };
        let text = sanitize_for_speech(raw);
        if text.is_empty() {
            return;
        }
        if sink.say_reply(text).await {
            self.spoken_any = true;
            self.reply_sentences += 1;
        }
    }

    /// Speak the confirmation question exactly as written, as one piece (nothing of it may be
    /// dropped by the chunker or the sanitiser).
    async fn speak_verbatim(&mut self, raw: &str) {
        let Some(sink) = self.sink else { return };
        let text = verbatim_for_speech(raw);
        if text.is_empty() {
            return;
        }
        if sink.say_reply(text).await {
            self.spoken_any = true;
            self.reply_sentences += 1;
        }
    }

    /// Speak a hint that is not part of the reply.
    async fn hint(&mut self, raw: &str) {
        let Some(sink) = self.sink else { return };
        let text = sanitize_for_speech(raw);
        if !text.is_empty() && sink.say(text).await {
            self.spoken_any = true;
        }
    }

    async fn on_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TextDelta(delta) => {
                self.quiet_deadline = None;
                self.first_token.get_or_insert_with(Instant::now);
                self.observer.text_delta(&delta);
                if self.sink.is_some() {
                    for chunk in self.chunker.push(&delta) {
                        self.speak(&chunk).await;
                    }
                }
            }
            AgentEvent::Confirmation { question } => {
                self.first_token.get_or_insert_with(Instant::now);
                // Whatever the model had half-said is not what the user confirms: its unspoken
                // tail is dropped (what was already spoken cannot be taken back).
                let _ = self.chunker.finish();
                self.observer.confirmation(&question);
                self.speak_verbatim(&question).await;
                self.confirmation = Some(question);
            }
            AgentEvent::ToolPreparing {
                name,
                hint,
                may_be_quiet,
            } => {
                // The model has named a tool but is still writing its arguments (seconds, for
                // a long command): speak what is known now, and start the silence timer here.
                if self.sink.is_some()
                    && let Some(rest) = self.chunker.finish()
                {
                    self.speak(&rest).await;
                }
                if let Some(hint) = hint
                    && !self.spoken_any
                {
                    self.hint(&hint).await;
                }
                if !may_be_quiet {
                    self.ask_first.push(name);
                }
                self.arm_working_timer(may_be_quiet);
            }
            AgentEvent::ToolStarted { name, hint } => {
                self.observer.tool_started(&name);
                let may_be_quiet = !self.ask_first.contains(&name);
                self.tools.push(name);
                self.running += 1;
                // Text before a tool call ("Let me check.") has no trailing whitespace yet, so
                // the chunker is still holding it; say it now, ahead of the hint and before the
                // next round's text can be glued onto it.
                if self.sink.is_some()
                    && let Some(rest) = self.chunker.finish()
                {
                    self.speak(&rest).await;
                }
                if let Some(hint) = hint
                    && !self.spoken_any
                {
                    self.hint(&hint).await;
                }
                // Nothing said and nothing to say: if the tool takes a while, say so.
                self.arm_working_timer(may_be_quiet);
            }
            AgentEvent::ToolFinished { name, ok } => {
                self.running = self.running.saturating_sub(1);
                if self.running == 0 {
                    self.quiet_deadline = None;
                }
                self.observer.tool_finished(&name, ok);
            }
        }
    }
}

/// Run one agent turn, streaming its text to `observer` and (when `sink` is given) through the
/// speech pipeline. The sink is *not* finished here: the caller may add more speech (an error
/// message) and then call [`SpeechSink::finish`].
///
/// Returns when the agent is done; remaining events are drained without waiting for the channel
/// to close, so a misbehaving agent cannot hang the caller.
pub async fn drive_turn(
    agent: &mut Agent,
    turn: UserTurn,
    sink: Option<&SpeechSink>,
    cancel: &CancellationToken,
    observer: &mut dyn TurnObserver,
) -> TurnRun {
    drive_turn_with(agent, turn, sink, cancel, observer, WORKING_AFTER).await
}

/// [`drive_turn`] with its own silence limit for tools without a hint.
async fn drive_turn_with(
    agent: &mut Agent,
    turn: UserTurn,
    sink: Option<&SpeechSink>,
    cancel: &CancellationToken,
    observer: &mut dyn TurnObserver,
    working_after: Duration,
) -> TurnRun {
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let mut driver = Driver {
        sink,
        observer,
        chunker: SentenceChunker::new(),
        spoken_any: false,
        reply_sentences: 0,
        tools: Vec::new(),
        first_token: None,
        confirmation: None,
        working_after,
        running: 0,
        quiet_deadline: None,
        ask_first: Vec::new(),
    };

    let run = agent.run_turn(turn, events_tx, cancel.clone());
    tokio::pin!(run);
    let result = loop {
        let quiet = driver.quiet_deadline;
        tokio::select! {
            Some(event) = events_rx.recv() => driver.on_event(event).await,
            result = &mut run => break result,
            () = sleep_until_opt(quiet) => driver.say_working().await,
        }
    };
    while let Ok(event) = events_rx.try_recv() {
        driver.on_event(event).await;
    }

    // Flush the tail of the reply unless the user interrupted it.
    if !matches!(result, Ok(TurnOutcome::Cancelled { .. }))
        && let Some(rest) = driver.chunker.finish()
    {
        driver.speak(&rest).await;
    }
    TurnRun {
        result,
        tools: driver.tools,
        first_token: driver.first_token,
        reply_sentences: driver.reply_sentences,
        confirmation: driver.confirmation,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::testkit::{
        FakeOut, LenTts, ScriptedProvider, agent_with, lock, reply, stage_round, staging_agent,
        tool_round,
    };

    fn setup(fail_on: Option<&'static str>) -> (Arc<FakeOut>, Arc<PlayGate>, Arc<LenTts>) {
        let out = FakeOut::new();
        let gate = PlayGate::new(Arc::clone(&out) as Arc<dyn AudioOut>);
        (out, gate, LenTts::new(fail_on))
    }

    /// `secs` seconds of audio at 1 kHz, so durations are easy to read.
    fn clip(secs: usize) -> Speech {
        Speech {
            samples: vec![0.0; secs * 1000],
            sample_rate: 1000,
        }
    }

    async fn wait_until(mut cond: impl FnMut() -> bool) {
        for _ in 0..200 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition not reached in time");
    }

    #[test]
    fn pacing() {
        let max = Duration::from_secs(8);
        assert_eq!(pacing_delay(Duration::from_secs(3), max), None);
        assert_eq!(pacing_delay(max, max), None);
        assert_eq!(
            pacing_delay(Duration::from_secs(11), max),
            Some(Duration::from_secs(3))
        );
    }

    #[tokio::test]
    async fn sentences_are_spoken_in_order_and_first_audio_fires_once() {
        let (out, gate, _) = setup(None);
        // 100 ms per character, so the queued audio is still playing when the test looks
        // (with 1 sample per character it lasted under a millisecond and the check was flaky).
        let tts = LenTts::scaled(100);
        let fired = Arc::new(AtomicUsize::new(0));
        let f = Arc::clone(&fired);
        let sink = SpeechSink::start(
            tts,
            Arc::clone(&gate),
            CancellationToken::new(),
            move || {
                f.fetch_add(1, Ordering::SeqCst);
            },
        );
        for s in ["one", "three", "fiver", "sixsix"] {
            assert!(sink.say(s.to_owned()).await);
        }
        let report = sink.finish().await;
        assert_eq!(
            report,
            WorkerReport {
                spoken: 4,
                failures: 0
            }
        );
        assert_eq!(*lock(&out.queued), vec![300, 500, 500, 600]);
        assert_eq!(fired.load(Ordering::SeqCst), 1);
        assert!(gate.lead() > Duration::ZERO);
    }

    #[tokio::test]
    async fn the_audio_callback_fires_again_after_a_rearm() {
        let (out, gate, tts) = setup(None);
        let fired = Arc::new(AtomicUsize::new(0));
        let f = Arc::clone(&fired);
        let sink = SpeechSink::start(tts, gate, CancellationToken::new(), move || {
            f.fetch_add(1, Ordering::SeqCst);
        });
        let rearm = sink.rearm_handle();

        sink.say("one".into()).await;
        wait_until(|| lock(&out.queued).len() == 1).await;
        sink.say("two".into()).await;
        wait_until(|| lock(&out.queued).len() == 2).await;
        assert_eq!(fired.load(Ordering::SeqCst), 1, "disarmed after firing");

        // A long tool ran and the UI showed Thinking: the next sentence reports audio again.
        rearm.rearm();
        sink.say("three".into()).await;
        wait_until(|| lock(&out.queued).len() == 3).await;
        assert_eq!(fired.load(Ordering::SeqCst), 2);
        sink.finish().await;
        assert_eq!(fired.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn failed_sentences_are_skipped_not_fatal() {
        let (out, gate, tts) = setup(Some("bad"));
        let sink = SpeechSink::start(tts, gate, CancellationToken::new(), || {});
        for s in ["good", "bad one", "fine"] {
            sink.say(s.to_owned()).await;
        }
        let report = sink.finish().await;
        assert_eq!(
            report,
            WorkerReport {
                spoken: 2,
                failures: 1
            }
        );
        assert_eq!(*lock(&out.queued), vec![4, 4]);
    }

    #[tokio::test]
    async fn closed_gate_refuses_late_audio() {
        let (out, gate, _tts) = setup(None);
        assert!(gate.enqueue(
            Speech {
                samples: vec![0.0; 10],
                sample_rate: 16_000
            },
            None
        ));
        gate.close_and_stop();
        assert_eq!(out.stops.load(Ordering::SeqCst), 1);
        assert!(!gate.enqueue(
            Speech {
                samples: vec![0.0; 10],
                sample_rate: 16_000
            },
            Some("late".into())
        ));
        assert!(lock(&out.queued).is_empty());
        assert!(gate.playback().prefix.is_empty());
    }

    #[tokio::test]
    async fn cancelling_stops_the_worker_without_hanging() {
        let (out, gate, tts) = setup(None);
        let cancel = CancellationToken::new();
        let sink = SpeechSink::start(tts, Arc::clone(&gate), cancel.clone(), || {});
        sink.say("hello there".into()).await;
        cancel.cancel();
        gate.close_and_stop();
        // finish() must return promptly and nothing may be audible afterwards.
        let report = tokio::time::timeout(Duration::from_secs(2), sink.finish())
            .await
            .expect("no hang");
        assert!(report.spoken <= 1);
        assert!(lock(&out.queued).is_empty());
        // Further sentences are refused once cancelled.
        let (_out2, gate2, tts2) = setup(None);
        let cancel2 = CancellationToken::new();
        let sink2 = SpeechSink::start(tts2, gate2, cancel2.clone(), || {});
        cancel2.cancel();
        assert!(!sink2.say("late".into()).await);
    }

    #[tokio::test]
    async fn speak_once_speaks_the_message() {
        let (out, gate, tts) = setup(None);
        let report = speak_once(tts, gate, CancellationToken::new(), "Hello Emily", || {}).await;
        assert_eq!(report.spoken, 1);
        assert_eq!(*lock(&out.queued), vec!["Hello Emily".len()]);
    }

    /// A voice whose first call hangs until released; later calls work.
    struct StuckTts {
        calls: Mutex<Vec<String>>,
        release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl TextToSpeech for StuckTts {
        fn synthesize(&self, text: &str) -> Result<Speech, TtsError> {
            lock(&self.calls).push(text.to_owned());
            let wedged = lock(&self.release).take();
            if let Some(rx) = wedged {
                let _ = rx.recv();
            }
            Ok(Speech {
                samples: vec![0.1; text.len()],
                sample_rate: 24_000,
            })
        }
    }

    #[tokio::test]
    async fn no_new_synthesis_starts_while_a_timed_out_one_is_still_running() {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let tts = Arc::new(StuckTts {
            calls: Mutex::new(Vec::new()),
            release: Mutex::new(Some(release_rx)),
        });
        let out = FakeOut::new();
        let gate = PlayGate::new(Arc::clone(&out) as Arc<dyn AudioOut>);
        let sink = SpeechSink::start_with_timeout(
            Arc::clone(&tts) as Arc<dyn TextToSpeech>,
            gate,
            CancellationToken::new(),
            || {},
            Duration::from_millis(50),
        );

        sink.say("stuck".into()).await;
        tokio::time::sleep(Duration::from_millis(200)).await; // it times out
        sink.say("skipped".into()).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(*lock(&tts.calls), vec!["stuck"], "no second synthesis");

        // The wedged call finally returns; the worker carries on with later sentences.
        release_tx.send(()).expect("release");
        tokio::time::sleep(Duration::from_millis(100)).await;
        sink.say("later".into()).await;
        let report = sink.finish().await;
        assert_eq!(*lock(&tts.calls), vec!["stuck", "later"]);
        assert_eq!(
            report,
            WorkerReport {
                spoken: 1,
                failures: 2
            }
        );
        assert_eq!(*lock(&out.queued), vec![5]);
    }

    // ---- what was heard (#12) -----------------------------------------------------------------

    fn gate_with_three_sentences() -> (Arc<PlayGate>, Instant) {
        let (_out, gate, _tts) = setup(None);
        let t0 = Instant::now();
        // 2 s each: they start at t0, t0 + 2 s and t0 + 4 s (a 1 s hint comes first, so the
        // reply starts a second in, and must not appear in the prefix).
        assert!(gate.enqueue(clip(1), None));
        assert!(gate.enqueue(clip(2), Some("One.".into())));
        assert!(gate.enqueue(clip(2), Some("Two.".into())));
        assert!(gate.enqueue(clip(2), Some("Three.".into())));
        (gate, t0)
    }

    #[tokio::test]
    async fn the_played_prefix_is_the_sentences_that_had_started() {
        let (gate, t0) = gate_with_three_sentences();
        let at = |ms: u64| gate.playback_at(t0 + Duration::from_millis(ms));

        // During the hint nothing of the reply had started.
        let p = at(500);
        assert_eq!(p.prefix, "");
        assert_eq!((p.queued, p.drained), (3, false));
        // Sentence one starts at 1 s, two at 3 s, three at 5 s.
        assert_eq!(at(1500).prefix, "One.");
        assert_eq!(at(3500).prefix, "One. Two.");
        assert_eq!(at(5500).prefix, "One. Two. Three.");
        assert!(!at(5500).drained);
        assert!(at(8000).drained);
    }

    #[tokio::test]
    async fn closing_the_gate_freezes_what_was_heard() {
        let (gate, _t0) = gate_with_three_sentences();
        // Right after queueing, only the hint is playing.
        assert_eq!(gate.playback().prefix, "");
        gate.close_and_stop();
        tokio::time::sleep(Duration::from_millis(20)).await;
        // The cutoff is the moment of the stop, not "now".
        assert_eq!(gate.playback().prefix, "");
        assert!(!gate.playback().drained);
    }

    #[test]
    fn interruption_needs_something_unheard() {
        let heard_all = Playback {
            prefix: "A. B.".into(),
            queued: 2,
            drained: true,
        };
        assert_eq!(interrupted_prefix(&heard_all, 2), None);

        let mid = Playback {
            prefix: "A.".into(),
            queued: 2,
            drained: false,
        };
        assert_eq!(interrupted_prefix(&mid, 2).as_deref(), Some("A."));

        // Everything queued was heard, but later sentences never made it to the speaker.
        let short = Playback {
            prefix: "A. B.".into(),
            queued: 2,
            drained: true,
        };
        assert_eq!(interrupted_prefix(&short, 3).as_deref(), Some("A. B."));
        // Nothing heard at all.
        let none = Playback {
            prefix: String::new(),
            queued: 0,
            drained: true,
        };
        assert_eq!(interrupted_prefix(&none, 1).as_deref(), Some(""));
    }

    // ---- driving a turn -----------------------------------------------------------------------

    struct Collect(String);
    impl TurnObserver for Collect {
        fn text_delta(&mut self, delta: &str) {
            self.0.push_str(delta);
        }
    }

    #[tokio::test]
    async fn drive_turn_streams_text_and_speaks_sentences() {
        let (out, gate, tts) = setup(None);
        let cancel = CancellationToken::new();
        let sink = SpeechSink::start(tts, Arc::clone(&gate), cancel.clone(), || {});
        let provider = ScriptedProvider::text(&["It is **sunny", " today.", " Enjoy it!"]);
        let mut agent = agent_with(provider, None);
        let mut seen = Collect(String::new());
        let run = drive_turn(
            &mut agent,
            UserTurn::typed("weather?"),
            Some(&sink),
            &cancel,
            &mut seen,
        )
        .await;
        let report = sink.finish().await;

        assert!(
            matches!(run.result, Ok(TurnOutcome::Completed { .. })),
            "{:?}",
            run.result
        );
        assert_eq!(seen.0, "It is **sunny today. Enjoy it!");
        assert!(run.first_token.is_some());
        assert_eq!(report.failures, 0);
        // Markdown was stripped before synthesis: "It is sunny today." is 18 chars.
        let queued = lock(&out.queued).clone();
        assert_eq!(
            queued.first().copied(),
            Some("It is sunny today.".len()),
            "{queued:?}"
        );
        assert!(queued.len() >= 2, "{queued:?}");
        assert_eq!(run.reply_sentences, queued.len());
        // The gate knows the text of what it queued.
        assert_eq!(
            gate.playback_at(Instant::now() + Duration::from_secs(60))
                .prefix,
            "It is sunny today. Enjoy it!"
        );
    }

    #[tokio::test]
    async fn drive_turn_without_sink_only_observes() {
        let cancel = CancellationToken::new();
        let mut agent = agent_with(ScriptedProvider::text(&["Hi."]), None);
        let mut seen = Collect(String::new());
        let run = drive_turn(
            &mut agent,
            UserTurn::typed("hello"),
            None,
            &cancel,
            &mut seen,
        )
        .await;
        assert!(run.result.is_ok());
        assert_eq!(seen.0, "Hi.");
        assert_eq!(run.reply_sentences, 0);
    }

    #[tokio::test]
    async fn text_before_a_tool_call_is_spoken_before_the_next_round() {
        // "Let me check" has no trailing whitespace, so the chunker still holds it when the
        // tool starts: it must be spoken then, not glued to the next round ("checkIt is sunny.").
        let (_out, gate, tts) = setup(None);
        let cancel = CancellationToken::new();
        let sink = SpeechSink::start(
            Arc::clone(&tts) as Arc<dyn TextToSpeech>,
            Arc::clone(&gate),
            cancel.clone(),
            || {},
        );
        let provider = ScriptedProvider::rounds(vec![
            tool_round(&["Let me check"]),
            reply(&["It is sunny."]),
        ]);
        let mut agent = agent_with(provider, Some(Duration::ZERO));
        let run = drive_turn(
            &mut agent,
            UserTurn::typed("weather?"),
            Some(&sink),
            &cancel,
            &mut Collect(String::new()),
        )
        .await;
        sink.finish().await;

        assert!(run.result.is_ok(), "{:?}", run.result);
        // Said once, ahead of the tool; the hint is skipped because something was already said.
        assert_eq!(*lock(&tts.calls), vec!["Let me check", "It is sunny."]);
        assert_eq!(run.tools, vec!["weather"]);
        assert_eq!(run.reply_sentences, 2);
    }

    #[tokio::test]
    async fn the_hint_is_spoken_when_nothing_was_said_and_is_not_part_of_the_reply() {
        let (_out, gate, tts) = setup(None);
        let cancel = CancellationToken::new();
        let sink = SpeechSink::start(
            Arc::clone(&tts) as Arc<dyn TextToSpeech>,
            Arc::clone(&gate),
            cancel.clone(),
            || {},
        );
        let provider = ScriptedProvider::rounds(vec![tool_round(&[]), reply(&["It is sunny."])]);
        let mut agent = agent_with(provider, Some(Duration::ZERO));
        let run = drive_turn(
            &mut agent,
            UserTurn::typed("weather?"),
            Some(&sink),
            &cancel,
            &mut Collect(String::new()),
        )
        .await;
        sink.finish().await;

        assert_eq!(
            *lock(&tts.calls),
            vec!["Checking the weather.", "It is sunny."]
        );
        assert_eq!(run.reply_sentences, 1);
        // Heard so far counts only the reply.
        let heard = gate.playback_at(Instant::now() + Duration::from_secs(60));
        assert_eq!(heard.prefix, "It is sunny.");
        assert_eq!(heard.queued, 1);
    }

    /// A tool named `weather` with no spoken hint that takes `0` to run.
    struct QuietTool(Duration);

    #[async_trait::async_trait]
    impl emily_agent::Tool for QuietTool {
        fn spec(&self) -> emily_llm::ToolSpec {
            emily_llm::ToolSpec {
                name: "weather".into(),
                description: "quiet".into(),
                input_schema: serde_json::json!({"type": "object", "properties": {}}),
            }
        }
        async fn call(
            &self,
            _input: serde_json::Value,
            _ctx: &emily_agent::ToolContext,
        ) -> Result<String, AgentError> {
            tokio::time::sleep(self.0).await;
            Ok("done".into())
        }
    }

    async fn quiet_tool_turn(tool_time: Duration, preamble: &[&str]) -> (Arc<LenTts>, TurnRun) {
        let (_out, gate, tts) = setup(None);
        let cancel = CancellationToken::new();
        let sink = SpeechSink::start(
            Arc::clone(&tts) as Arc<dyn TextToSpeech>,
            Arc::clone(&gate),
            cancel.clone(),
            || {},
        );
        let provider =
            ScriptedProvider::rounds(vec![tool_round(preamble), reply(&["It is sunny."])]);
        let mut tools = emily_agent::ToolRegistry::new();
        tools.register(Arc::new(QuietTool(tool_time)));
        let mut agent = Agent::new(
            Arc::new(emily_core::Config::default()),
            provider,
            tools,
            None,
            None,
        );
        let run = drive_turn_with(
            &mut agent,
            UserTurn::typed("weather?"),
            Some(&sink),
            &cancel,
            &mut Collect(String::new()),
            Duration::from_millis(60),
        )
        .await;
        sink.finish().await;
        (tts, run)
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_tool_without_a_hint_gets_one_short_phrase() {
        let (tts, run) = quiet_tool_turn(Duration::from_millis(400), &[]).await;
        assert_eq!(*lock(&tts.calls), vec![WORKING_HINT, "It is sunny."]);
        // The phrase is not part of the reply.
        assert_eq!(run.reply_sentences, 1);
    }

    /// Feed events to a `Driver` by hand (no agent), with a silence limit of `after`.
    async fn drive_events(
        events: Vec<AgentEvent>,
        after: Duration,
    ) -> (Arc<LenTts>, Driver<'static>) {
        let (_out, gate, tts) = setup(None);
        let sink: &'static SpeechSink = Box::leak(Box::new(SpeechSink::start(
            Arc::clone(&tts) as Arc<dyn TextToSpeech>,
            gate,
            CancellationToken::new(),
            || {},
        )));
        let observer: &'static mut Collect = Box::leak(Box::new(Collect(String::new())));
        let mut driver = Driver {
            sink: Some(sink),
            observer,
            chunker: SentenceChunker::new(),
            spoken_any: false,
            reply_sentences: 0,
            tools: Vec::new(),
            first_token: None,
            confirmation: None,
            working_after: after,
            running: 0,
            quiet_deadline: None,
            ask_first: Vec::new(),
        };
        for e in events {
            driver.on_event(e).await;
        }
        (tts, driver)
    }

    fn preparing(hint: Option<&str>, may_be_quiet: bool) -> AgentEvent {
        AgentEvent::ToolPreparing {
            name: "weather".into(),
            hint: hint.map(str::to_owned),
            may_be_quiet,
        }
    }

    fn started(hint: Option<&str>) -> AgentEvent {
        AgentEvent::ToolStarted {
            name: "weather".into(),
            hint: hint.map(str::to_owned),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_early_hint_is_spoken_once_and_not_repeated_at_start() {
        let (tts, driver) = drive_events(
            vec![
                preparing(Some("Checking the weather."), true),
                started(Some("Checking the weather.")),
            ],
            Duration::from_millis(60),
        )
        .await;
        sleep_for_synthesis().await;
        assert_eq!(*lock(&tts.calls), vec!["Checking the weather."]);
        assert!(driver.quiet_deadline.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn the_silence_timer_starts_when_the_tool_is_named_and_survives_its_start() {
        let (tts, mut driver) =
            drive_events(vec![preparing(None, true)], Duration::from_millis(60)).await;
        let at = driver.quiet_deadline.expect("timer started at the name");
        driver.on_event(started(None)).await;
        assert_eq!(driver.quiet_deadline, Some(at), "not restarted");
        driver.say_working().await;
        // Said once; a second round of the same does not repeat it.
        driver.on_event(preparing(None, true)).await;
        driver.on_event(started(None)).await;
        assert!(driver.quiet_deadline.is_none());
        sleep_for_synthesis().await;
        assert_eq!(*lock(&tts.calls), vec![WORKING_HINT]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_tool_that_asks_first_gets_no_early_quiet_timer() {
        let (_tts, mut driver) =
            drive_events(vec![preparing(None, false)], Duration::from_millis(60)).await;
        assert!(driver.quiet_deadline.is_none());
        // Its start does not arm the timer either: the user is about to be asked something.
        driver.on_event(started(None)).await;
        assert!(driver.quiet_deadline.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_tool_that_starts_without_being_named_first_gets_the_quiet_timer() {
        let (_tts, driver) = drive_events(vec![started(None)], Duration::from_millis(60)).await;
        assert!(driver.quiet_deadline.is_some());
    }

    /// Let the worker synthesise what was queued (the test clock is paused, so this is not a
    /// real wait).
    async fn sleep_for_synthesis() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_fast_tool_without_a_hint_stays_silent_until_the_reply() {
        let (tts, _run) = quiet_tool_turn(Duration::ZERO, &[]).await;
        assert_eq!(*lock(&tts.calls), vec!["It is sunny."]);
    }

    #[tokio::test(start_paused = true)]
    async fn no_phrase_when_something_was_already_said() {
        let (tts, _run) = quiet_tool_turn(Duration::from_millis(400), &["Let me check"]).await;
        assert_eq!(*lock(&tts.calls), vec!["Let me check", "It is sunny."]);
    }

    // ---- the wake-word guard and the overlay's view of the speech ---------------------------

    fn names() -> Vec<String> {
        vec!["emily".to_owned()]
    }

    #[test]
    fn names_are_found_whatever_the_case() {
        assert!(mentions_name("Ask EMILY later", &names()));
        assert!(mentions_name("run emily setup.", &names()));
        assert!(!mentions_name("It is sunny.", &names()));
        assert!(
            !mentions_name("anything", &[String::new()]),
            "an empty name matches nothing"
        );
        assert!(!mentions_name("anything", &[]));
    }

    #[test]
    fn the_gate_hears_its_own_name_while_it_plays_and_shortly_after() {
        let (_out, gate, _tts) = setup(None);
        let grace = Duration::from_millis(1500);
        assert!(gate.enqueue_text(clip(1), "Sunny today.".into(), true));
        assert!(gate.enqueue_text(clip(2), "Run emily setup.".into(), false));
        assert!(gate.enqueue_text(clip(1), "Anything else?".into(), true));
        let t0 = Instant::now();
        // Sentence two plays from about 1 s to 3 s.
        assert!(
            !gate.mentions_name_at(t0, grace, &names()),
            "the first sentence has no name"
        );
        assert!(gate.mentions_name_at(t0 + Duration::from_millis(1500), grace, &names()));
        assert!(gate.mentions_name_at(t0 + Duration::from_millis(2900), grace, &names()));
        // The next sentence is playing, but the name was said less than 1.5 s ago...
        assert!(gate.mentions_name_at(t0 + Duration::from_millis(4200), grace, &names()));
        // ...and not any more after that.
        assert!(!gate.mentions_name_at(t0 + Duration::from_millis(4700), grace, &names()));
        assert!(!gate.mentions_name_at(t0 + Duration::from_secs(60), grace, &names()));
    }

    #[test]
    fn a_cancelled_sentence_that_never_played_is_not_blamed_for_an_echo() {
        let (_out, gate, _tts) = setup(None);
        let grace = Duration::from_millis(1500);
        assert!(gate.enqueue_text(clip(1), "Sunny today.".into(), true));
        assert!(gate.enqueue_text(clip(2), "Run emily setup.".into(), false));
        let t0 = Instant::now();
        // Barge-in half a second into the first sentence: the one with the name (due at 1 s)
        // was never heard, so a "Hey Emily" a moment later is the user's.
        gate.close_and_stop();
        assert!(!gate.mentions_name_at(t0 + Duration::from_millis(1500), grace, &names()));
        assert!(!gate.mentions_name_at(t0 + Duration::from_millis(2500), grace, &names()));
    }

    #[tokio::test]
    async fn a_waiting_gate_holds_audio_until_it_is_ready() {
        let (tx, rx) = tokio::sync::watch::channel(false);
        let gate = PlayGate::new_waiting(FakeOut::new() as Arc<dyn AudioOut>, rx);
        let waiting = tokio::time::timeout(Duration::from_millis(50), gate.wait_ready()).await;
        assert!(waiting.is_err(), "must wait while not ready");
        let g = Arc::clone(&gate);
        let task = tokio::spawn(async move { g.wait_ready().await });
        tx.send_replace(true);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("ready in time")
            .expect("no panic");
    }

    #[tokio::test]
    async fn a_gate_without_a_signal_or_with_a_dropped_one_is_ready() {
        let (_out, gate, _tts) = setup(None);
        tokio::time::timeout(Duration::from_millis(50), gate.wait_ready())
            .await
            .expect("plain gate is ready");
        let (tx, rx) = tokio::sync::watch::channel(false);
        let gate = PlayGate::new_waiting(FakeOut::new() as Arc<dyn AudioOut>, rx);
        drop(tx);
        tokio::time::timeout(Duration::from_millis(50), gate.wait_ready())
            .await
            .expect("dropped signal is ready");
    }

    #[test]
    fn a_gate_that_never_said_the_name_never_blames_it() {
        let (_out, gate, _tts) = setup(None);
        gate.enqueue_text(clip(2), "It is noon.".into(), true);
        assert!(!gate.mentions_name_at(Instant::now(), Duration::from_secs(5), &names()));
    }

    #[test]
    fn the_overlay_is_told_of_each_sentence_with_its_start_time() {
        let (_out, gate, _tts) = setup(None);
        let mut queued = gate.subscribe();
        let before = Instant::now();
        gate.enqueue_text(clip(2), "One.".into(), true);
        gate.enqueue_text(clip(1), "Two.".into(), false);
        gate.enqueue_text(clip(1), String::new(), false);
        let (first_at, first) = queued.try_recv().expect("first");
        let (second_at, second) = queued.try_recv().expect("second");
        assert_eq!((first.as_str(), second.as_str()), ("One.", "Two."));
        assert!(first_at >= before);
        assert!(
            second_at >= first_at + Duration::from_millis(1990),
            "the second starts when the first has finished"
        );
        assert!(
            queued.try_recv().is_err(),
            "silent audio has no text to show"
        );
    }

    #[tokio::test]
    async fn a_say_handle_queues_notes_from_another_task() {
        let (out, gate, tts) = setup(None);
        let sink = SpeechSink::start(tts, Arc::clone(&gate), CancellationToken::new(), || {});
        let handle = sink.say_handle();
        assert!(sink.say("Hello.".to_owned()).await);
        let note = tokio::spawn(async move { handle.say("Still working on it.".to_owned()).await });
        assert!(note.await.expect("task"));
        sink.finish().await;
        assert_eq!(*lock(&out.queued), vec![6, 20]);
    }

    #[tokio::test]
    async fn a_say_handle_gives_up_when_the_turn_is_cancelled() {
        let (_out, gate, tts) = setup(None);
        let cancel = CancellationToken::new();
        let sink = SpeechSink::start(tts, gate, cancel.clone(), || {});
        let handle = sink.say_handle();
        cancel.cancel();
        assert!(!handle.say("Too late.".to_owned()).await);
        sink.finish().await;
    }

    // ---- the confirmation question is exact, whole, and only counts when heard --------------

    /// One turn through `drive_turn`, then the sink is finished.
    async fn staged_turn(
        agent: &mut Agent,
        text: &str,
        gate: &Arc<PlayGate>,
        tts: Arc<LenTts>,
        seen: &mut Collect,
    ) -> (TurnRun, WorkerReport) {
        let cancel = CancellationToken::new();
        let sink = SpeechSink::start(tts, Arc::clone(gate), cancel.clone(), || {});
        let run = drive_turn(agent, UserTurn::typed(text), Some(&sink), &cancel, seen).await;
        let report = sink.finish().await;
        (run, report)
    }

    fn fresh_output() -> (Arc<PlayGate>, Arc<LenTts>) {
        (
            PlayGate::new(FakeOut::new() as Arc<dyn AudioOut>),
            LenTts::new(None),
        )
    }

    #[tokio::test]
    async fn a_staged_command_is_spoken_and_shown_exactly_not_sanitised() {
        let nasty = "Run: ls <a; rm -rf ~/Projects; echo >/dev/null";
        // The sanitiser would turn it into "Run: ls /dev/null", which must never be what is said.
        assert_ne!(sanitize_for_speech(nasty), nasty);
        assert!(!sanitize_for_speech(nasty).contains("rm -rf"));

        let (_out, gate, tts) = setup(None);
        let (mut agent, ran) =
            staging_agent(ScriptedProvider::rounds(vec![stage_round(&[], nasty)]));
        let mut seen = Collect(String::new());
        let (run, report) =
            staged_turn(&mut agent, "clean up", &gate, Arc::clone(&tts), &mut seen).await;
        let question = format!("Emily needs your OK: {nasty}. Say yes to go ahead, or no.");
        // The display got it exactly, the voice got it exactly and in one piece, and so did the
        // overlay (which shows the sentences the gate queued).
        assert_eq!(seen.0, question);
        assert_eq!(lock(&tts.calls).as_slice(), std::slice::from_ref(&question));
        assert_eq!(gate.playback().prefix, question);
        assert_eq!(run.confirmation.as_deref(), Some(question.as_str()));
        assert_eq!(report.failures, 0);
        assert!(question_heard_completely(
            &report,
            &gate,
            run.reply_sentences,
            false
        ));
        assert_eq!(ran.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn two_message_bodies_that_hide_a_recipient_are_both_spoken_whole() {
        let desc = "Send “a <x” to Ann (+1 555…); 2) Send “>” to Mallory (+1 666…)";
        let (_out, gate, tts) = setup(None);
        let (mut agent, _) = staging_agent(ScriptedProvider::rounds(vec![stage_round(&[], desc)]));
        let mut seen = Collect(String::new());
        staged_turn(&mut agent, "text them", &gate, Arc::clone(&tts), &mut seen).await;
        let spoken = lock(&tts.calls).join(" ");
        assert!(
            spoken.contains("“a <x” to Ann") && spoken.contains("“>” to Mallory"),
            "{spoken}"
        );
    }

    #[tokio::test]
    async fn a_question_heard_completely_can_be_confirmed() {
        let (_out, gate, tts) = setup(None);
        let (mut agent, ran) = staging_agent(ScriptedProvider::rounds(vec![stage_round(
            &[],
            "Do the thing",
        )]));
        let mut seen = Collect(String::new());
        let (run, report) =
            staged_turn(&mut agent, "do it", &gate, Arc::clone(&tts), &mut seen).await;
        agent.confirmation_played(question_heard_completely(
            &report,
            &gate,
            run.reply_sentences,
            false,
        ));
        let (gate2, tts2) = fresh_output();
        let (run2, _) = staged_turn(&mut agent, "yes", &gate2, tts2, &mut seen).await;
        assert!(
            matches!(run2.result, Ok(TurnOutcome::Completed { ref text }) if text == "Done: did it.")
        );
        assert_eq!(ran.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_failed_sentence_makes_the_next_yes_ask_again_instead_of_run() {
        // The voice fails on the question: "Say yes" may never have been heard, nor the text.
        let (_out, gate, tts) = setup(Some("Emily needs"));
        let (mut agent, ran) = staging_agent(ScriptedProvider::rounds(vec![stage_round(
            &[],
            "Delete everything",
        )]));
        let mut seen = Collect(String::new());
        let (run, report) = staged_turn(&mut agent, "wipe", &gate, tts, &mut seen).await;
        assert_eq!(report.failures, 1);
        let complete = question_heard_completely(&report, &gate, run.reply_sentences, false);
        assert!(!complete);
        agent.confirmation_played(complete);
        let (gate2, tts2) = fresh_output();
        let (run2, _) = staged_turn(&mut agent, "yes", &gate2, Arc::clone(&tts2), &mut seen).await;
        assert_eq!(ran.load(Ordering::SeqCst), 0, "must not run");
        let TurnRun {
            result: Ok(TurnOutcome::Completed { text }),
            confirmation,
            ..
        } = run2
        else {
            panic!()
        };
        assert!(
            text.contains("Emily needs your OK: Delete everything"),
            "{text}"
        );
        // The whole question is asked again, exactly, and its playback will be reported.
        assert_eq!(confirmation.as_deref(), Some(text.as_str()));
        assert!(lock(&tts2.calls)[0].contains("Delete everything"));
    }

    #[tokio::test]
    async fn a_question_is_complete_only_if_nothing_was_cut_or_skipped() {
        let ok_report = WorkerReport {
            spoken: 1,
            failures: 0,
        };
        let (_out, gate, tts) = setup(None);
        let sink = SpeechSink::start(tts, Arc::clone(&gate), CancellationToken::new(), || {});
        assert!(sink.say_reply("Question.".into()).await);
        sink.finish().await;
        assert!(question_heard_completely(&ok_report, &gate, 1, false));
        // Barge-in / cancel.
        assert!(!question_heard_completely(&ok_report, &gate, 1, true));
        // A sentence the worker skipped.
        let failed = WorkerReport {
            spoken: 1,
            failures: 1,
        };
        assert!(!question_heard_completely(&failed, &gate, 1, false));
        // Handed over but never queued (stuck engine, empty audio).
        assert!(!question_heard_completely(&ok_report, &gate, 2, false));
        // The gate was closed by a barge-in.
        gate.close_and_stop();
        assert!(!question_heard_completely(&ok_report, &gate, 1, false));
    }

    #[tokio::test]
    async fn the_models_unspoken_tail_is_dropped_when_a_question_follows() {
        // The model's words before the tool call are spoken (streaming cannot know yet that
        // something will be staged), but never glued in front of the question, which always
        // starts with the fixed lead.
        let (_out, gate, tts) = setup(None);
        let (mut agent, _) = staging_agent(ScriptedProvider::rounds(vec![stage_round(
            &["Say yes to wire the money"],
            "Do it",
        )]));
        let mut seen = Collect(String::new());
        staged_turn(&mut agent, "go", &gate, Arc::clone(&tts), &mut seen).await;
        let calls = lock(&tts.calls).clone();
        assert_eq!(
            calls.last().unwrap(),
            "Emily needs your OK: Do it. Say yes to go ahead, or no."
        );
    }

    #[tokio::test]
    async fn a_notice_is_followed_by_the_whole_pending_question_verbatim() {
        let question = "Emily needs your OK: Run: ls <a; rm -rf ~. Say yes to go ahead, or no.";
        let (_out, gate, tts) = setup(None);
        let heard = speak_notice_then_question(
            Arc::clone(&tts) as Arc<dyn TextToSpeech>,
            Arc::clone(&gate),
            CancellationToken::new(),
            "Your timer is done.",
            question,
        )
        .await;
        assert_eq!(heard, QuestionPlayed::Complete);
        // The notice is not delayed; the question follows it, exactly.
        assert_eq!(*lock(&tts.calls), ["Your timer is done.", question]);

        // A question that fails to play does not count as heard.
        let (_out, gate, tts) = setup(Some("Emily needs"));
        let heard = speak_notice_then_question(
            tts,
            gate,
            CancellationToken::new(),
            "Your timer is done.",
            question,
        )
        .await;
        assert_eq!(heard, QuestionPlayed::Incomplete);
    }

    #[tokio::test]
    async fn a_question_cut_by_the_user_reports_how_long_it_was_heard() {
        let ok_report = WorkerReport {
            spoken: 1,
            failures: 0,
        };
        let (_out, gate, tts) = setup(None);
        let sink = SpeechSink::start(tts, Arc::clone(&gate), CancellationToken::new(), || {});
        assert!(sink.say_reply("Question.".into()).await);
        sink.finish().await;
        assert_eq!(
            question_played(&ok_report, &gate, 1, false),
            QuestionPlayed::Complete
        );
        // Not cut yet: nothing to measure.
        assert_eq!(gate.first_reply_audible_until_close(), None);
        // Cut by a barge-in: the gate closed after the question had started.
        gate.close_and_stop();
        assert!(matches!(
            question_played(&ok_report, &gate, 1, true),
            QuestionPlayed::CutByUser { .. }
        ));
        // A failed sentence is never "heard enough".
        let failed = WorkerReport {
            spoken: 1,
            failures: 1,
        };
        assert_eq!(
            question_played(&failed, &gate, 1, true),
            QuestionPlayed::Incomplete
        );
        // Closed before anything was queued: nothing was heard.
        let (_out, empty, _tts) = setup(None);
        empty.close_and_stop();
        assert_eq!(
            question_played(&ok_report, &empty, 1, true),
            QuestionPlayed::Incomplete
        );
    }
}
