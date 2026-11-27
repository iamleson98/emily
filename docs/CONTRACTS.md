# Module contracts

The public API each crate must expose. Implementers may add private helpers and extra public
items, but must not change these signatures without updating this file. Already-written files
(`javis-core/*`, `javis-llm/src/{lib,types,error}.rs`) are the source of truth for their types.

Workspace-wide: Rust 2021 edition, `#![warn(missing_docs)]`, `thiserror` in libraries,
no `unwrap`/`expect` on runtime paths, `tracing` for logs (never log API keys or full audio).
Build with `CARGO_TARGET_DIR` set to the shared target dir given in your brief.

---

## javis-audio

```rust
/// Sample rate everything downstream of capture uses.
pub const STT_SAMPLE_RATE: u32 = 16_000;

pub struct CaptureOptions {
    pub device: Option<String>,      // None = default input
    pub max_duration: Duration,
    pub end_silence: Duration,       // trailing silence that triggers CaptureEvent::SpeechEnded
    pub min_speech: Duration,
}

pub enum CaptureEvent { SpeechStarted, SpeechEnded, MaxDurationReached }

/// A live microphone recording. `Send + Sync`. The cpal stream lives on its own thread.
pub struct Capture { /* … */ }
impl Capture {
    /// Open the device and start recording immediately. Fails fast (with a clear message)
    /// if mic permission is denied or the device is missing.
    pub fn start(opts: CaptureOptions) -> Result<(Capture, tokio::sync::mpsc::UnboundedReceiver<CaptureEvent>), AudioError>;
    /// Stop recording and return the utterance: mono f32 @ 16 kHz with leading/trailing
    /// silence trimmed (keep ~200 ms padding). Returns `Utterance { samples, speech_ms }`.
    pub fn finish(self) -> Result<Utterance, AudioError>;
    /// Stop and discard.
    pub fn cancel(self);
    /// Current input level 0.0–1.0 (RMS, smoothed) for UI meters.
    pub fn level(&self) -> f32;
}
pub struct Utterance { pub samples: Vec<f32>, pub speech_ms: u32 }

/// Ordered audio playback queue. `Clone + Send + Sync`; rodio objects live on their own thread.
pub struct Player { /* … */ }
impl Player {
    pub fn new(device: Option<String>) -> Result<Player, AudioError>;
    /// Queue mono f32 samples at `sample_rate`; plays after anything already queued.
    pub fn enqueue(&self, samples: Vec<f32>, sample_rate: u32);
    /// Stop immediately and clear the queue (used for barge-in).
    pub fn stop(&self);
    /// True while anything is queued or playing.
    pub fn is_busy(&self) -> bool;
    /// Resolve when the queue has drained (or `stop` was called).
    pub async fn wait_idle(&self);
    /// Play a short synthesized cue (does not clear the queue).
    pub fn cue(&self, cue: Cue);
}
pub enum Cue { ListenStart, ListenStop, Error, Cancelled }

pub fn list_input_devices() -> Result<Vec<String>, AudioError>;
pub fn list_output_devices() -> Result<Vec<String>, AudioError>;
/// Read a WAV file (any rate/channels) into mono f32 @ 16 kHz. Used by `javis transcribe`.
pub fn read_wav_16k_mono(path: &Path) -> Result<Vec<f32>, AudioError>;
/// Write mono f32 to a 16-bit WAV (debug dumps).
pub fn write_wav(path: &Path, samples: &[f32], sample_rate: u32) -> Result<(), AudioError>;
```

## javis-stt

```rust
pub struct TranscribeOptions {
    /// [] = unrestricted auto-detect; [x] = force x; [a, b, ..] = detect but only among these.
    pub languages: Vec<String>,
    /// Glossary terms (config vocabulary + names from memory), deduped, prompt capped ~200 chars.
    pub vocabulary: Vec<String>,
    /// The user's previous utterance, appended to the initial prompt for continuity.
    pub previous_text: Option<String>,
    /// 1 = greedy, else beam search width.
    pub beam_size: u32,
}
pub struct Transcript {
    pub text: String,
    pub language: Option<String>,
    /// 0–1, from mean token probability and no-speech probability across segments.
    pub confidence: f32,
    pub elapsed: Duration,
}
/// Preprocess before recognition: DC removal, ~80 Hz high-pass, peak-normalize quiet speech
/// to about -3 dBFS (gain capped at +20 dB so silence isn't amplified into noise).
pub fn prepare_audio(samples_16k: &mut [f32]);

/// Blocking; call from `spawn_blocking`. Implementations are `Send + Sync`.
pub trait SpeechToText: Send + Sync {
    fn transcribe(&self, samples_16k: &[f32], opts: &TranscribeOptions) -> Result<Transcript, SttError>;
}

pub struct WhisperStt;  // impl SpeechToText
impl WhisperStt {
    pub fn load(model_path: &Path, threads: u32 /*0=auto*/, gpu: bool) -> Result<Self, SttError>;
}

/// Cleans whisper output: trims, collapses whitespace, drops non-speech markers like
/// "[BLANK_AUDIO]", "(music)", and well-known silence hallucinations ("Thank you.",
/// "Thanks for watching!") when the audio was short. Returns "" if nothing is left.
pub fn clean_transcript(raw: &str) -> String;

pub mod models {
    pub struct ModelInfo { pub id: &'static str, pub file: &'static str, pub url: &'static str, pub size_bytes: u64, pub description: &'static str }
    pub fn catalog() -> &'static [ModelInfo];
    pub fn find(id: &str) -> Option<&'static ModelInfo>;
    /// Resolve config `stt.model` (catalog id or absolute path) to a file path under `models_dir`.
    pub fn resolve_path(model: &str, models_dir: &Path) -> PathBuf;
    /// Download to `models_dir` atomically (".part" then rename), verifying size; calls
    /// `progress(downloaded, total)`. Skips if the file already exists with the right size.
    pub async fn download(info: &ModelInfo, models_dir: &Path, progress: impl FnMut(u64, u64)) -> Result<PathBuf, SttError>;
}
```

## javis-tts

```rust
pub struct Speech { pub samples: Vec<f32>, pub sample_rate: u32 }

/// Blocking; call from `spawn_blocking`. `Send + Sync`.
pub trait TextToSpeech: Send + Sync {
    fn synthesize(&self, text: &str) -> Result<Speech, TtsError>;
}

pub struct KokoroTts;  impl KokoroTts { pub fn load(model_dir: &Path, voice: &str, speed: f32, threads: u32) -> Result<Self, TtsError>; }
pub struct SystemTts;  impl SystemTts { pub fn new(voice: Option<String>, speed: f32) -> Self; }   // macOS `say`
pub struct OpenAiTts;  impl OpenAiTts { pub fn new(api_key: String, model: String, voice: String, speed: f32) -> Self; }

/// Build the configured backend (resolving model dir / API key).
pub fn from_config(cfg: &javis_core::config::TtsConfig, models_dir: &Path) -> Result<Box<dyn TextToSpeech>, TtsError>;

pub mod models { /* same shape as javis-stt::models; Kokoro bundles are tar.bz2 → extract */ }
```

## javis-llm

`LlmProvider::warm(&self) -> BoxFuture<'_, ()>`: pre-open the HTTPS connection (default no-op;
both providers implement it as a cheap request on the shared client and ignore the result).
Called when the user presses the hotkey so TLS setup overlaps with speaking.

See `crates/javis-llm/src/lib.rs` and `types.rs` (already written). Implement
`anthropic.rs`, `openai.rs`, `sse.rs`.


## javis-memory

Long-term memory modeled on a careful human assistant: few, durable, de-duplicated facts that are
human-readable and editable. No embedding model; BM25 keyword retrieval is plenty for hundreds
of memories and costs nothing.

On disk (`<data_dir>/memory/`): one markdown file per memory, `<id>.md`:
```
---
title: Prefers metric units
kind: preference
pinned: false
created: 2026-11-26T10:00:00Z
updated: 2026-11-26T10:00:00Z
---
Uses Celsius and kilometres. Lives in Ho Chi Minh City.
```
Users may edit or delete these files by hand; the store re-reads the directory on `open`
and tolerates malformed files (logs and skips them).

```rust
pub enum MemoryKind { Profile, Preference, Fact, Project, Episode }   // serde snake_case
pub struct Memory { pub id: String, pub title: String, pub kind: MemoryKind, pub content: String,
                    pub pinned: bool, pub created: DateTime<Utc>, pub updated: DateTime<Utc> }
pub struct MemoryDraft { pub id: Option<String>, pub title: String, pub kind: MemoryKind,
                         pub content: String, pub pinned: bool }

/// Thread-safe (`Send + Sync`, internal RwLock); writes are atomic (temp file + rename).
pub struct MemoryStore;
impl MemoryStore {
    pub fn open(dir: &Path) -> Result<Self, MemoryError>;
    pub fn all(&self) -> Vec<Memory>;                       // newest first
    pub fn get(&self, id: &str) -> Option<Memory>;
    /// `id: None` creates (id = slug of title, made unique); `Some` updates in place.
    /// If a memory with the same normalized title exists, update it instead of duplicating.
    pub fn upsert(&self, draft: MemoryDraft) -> Result<Memory, MemoryError>;
    pub fn delete(&self, id: &str) -> Result<bool, MemoryError>;
    pub fn search(&self, query: &str, limit: usize) -> Vec<(Memory, f32)>;   // BM25, score > 0 only
    /// Stable block for the system prompt: pinned and Profile/Preference memories first, then
    /// the most recently updated others, as "- [id] title: content" lines (content truncated
    /// to ~200 chars), stopping at `budget_chars`. Ends with a line noting how many memories
    /// were omitted (the model can use the `recall` tool for those). "" if there are none.
    pub fn prompt_block(&self, budget_chars: usize) -> String;
    /// Up to `limit` memories relevant to `query` that are NOT already in prompt_block, formatted
    /// the same way; injected into the current user turn. "" if none.
    pub fn relevant_block(&self, query: &str, prompt_block_ids: &HashSet<String>, limit: usize) -> String;
}

/// Append-only JSONL log of past turns at `<data_dir>/conversations.jsonl`.
pub struct TurnRecord { pub session_id: String, pub at: DateTime<Utc>, pub user: String, pub assistant: String }
pub struct ConversationLog;
impl ConversationLog {
    pub fn open(path: &Path) -> Result<Self, MemoryError>;
    pub fn append(&self, rec: &TurnRecord) -> Result<(), MemoryError>;
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<TurnRecord>, MemoryError>;  // BM25
    pub fn recent(&self, n: usize) -> Result<Vec<TurnRecord>, MemoryError>;
}

/// After a session ends: show a model the current memory list + the transcript and ask for a
/// JSON list of operations {"ops":[{"op":"add"|"update"|"delete","id"?,"title","kind","content"}]}.
/// The prompt must teach restraint: only durable, user-specific facts worth knowing in a month
/// (identity, preferences, ongoing projects, people, decisions); never secrets/API keys,
/// never one-off questions ("asked about AAPL price") or info derivable from the web;
/// prefer updating an existing memory over adding a near-duplicate; delete memories the user
/// contradicted. Apply conservatively: ≤ 8 ops, update/delete only existing ids, skip invalid ops.
/// Tolerates JSON wrapped in prose or ```json fences.
pub async fn consolidate(store: &MemoryStore, provider: &dyn LlmProvider, model: &str,
                         transcript: &[Message]) -> Result<ConsolidationReport, MemoryError>;
pub struct ConsolidationReport { pub added: Vec<String>, pub updated: Vec<String>, pub deleted: Vec<String> }

pub mod bm25 { /* small reusable BM25 index: unicode-aware lowercase tokenization, tiny English stopword list, k1=1.2, b=0.75 */ }
```

Agent integration (javis-agent):
- Tools: `remember {title, content, kind?, pinned?}`, `recall {query}` (searches memories AND the
  conversation log), `forget {id}`. Their descriptions tell the model when to use them: remember
  only when the user states a lasting fact/preference or explicitly asks; confirm briefly in speech.
- System prompt is built once per session (stable → provider prompt caching works) and includes
  `prompt_block`. Each user turn is sent as the transcript, prefixed by
  `<relevant_memories>…</relevant_memories>` when `relevant_block` is non-empty.
- `Agent::end_session(&mut self) -> Option<Vec<Message>>` resets and returns the finished
  history if it had ≥ 1 user turn; the app runs `consolidate` on it in the background.
- Every completed turn is appended to the `ConversationLog`.

## javis-agent

```rust
pub struct ToolContext {
    pub workspace: PathBuf,
    pub http: reqwest::Client,
    pub config: Arc<javis_core::Config>,
    pub cancel: tokio_util::sync::CancellationToken,
}

#[async_trait::async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> javis_llm::ToolSpec;
    /// Short phrase spoken while the tool runs if nothing has been said yet this turn,
    /// e.g. "Checking the weather." `None` = silent.
    fn spoken_hint(&self, _input: &serde_json::Value) -> Option<String> { None }
    /// Returns text for the model. Errors become `is_error` tool results (the model sees them).
    async fn call(&self, input: serde_json::Value, ctx: &ToolContext) -> Result<String, AgentError>;
}

pub struct ToolRegistry;
impl ToolRegistry {
    pub fn new() -> Self;
    pub fn register(&mut self, tool: Arc<dyn Tool>);
    pub fn specs(&self) -> Vec<ToolSpec>;
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>>;
    /// Built-ins enabled by config (time, weather, stocks, fetch_url, web_search, files, deep_work,
    /// coding_agent) — `deep_work` needs the smart provider, passed in.
    pub fn with_builtins(cfg: &Config, smart: Arc<dyn LlmProvider>, memory: Option<Arc<MemoryStore>>,
                         log: Option<Arc<ConversationLog>>) -> Self;
}

pub enum AgentEvent {
    TextDelta(String),                                   // raw model text (never thinking)
    ToolStarted { name: String, hint: Option<String> },
    ToolFinished { name: String, ok: bool },
}
pub enum TurnOutcome { Completed { text: String }, Cancelled { partial_text: String } }

/// One user utterance as heard.
pub struct UserTurn {
    pub text: String,
    /// STT confidence 0–1 (None for typed input).
    pub stt_confidence: Option<f32>,
    /// Detected spoken language, if known.
    pub language: Option<String>,
}

pub struct Agent;
impl Agent {
    pub fn new(cfg: Arc<Config>, fast: Arc<dyn LlmProvider>, tools: ToolRegistry,
               memory: Option<Arc<MemoryStore>>, log: Option<Arc<ConversationLog>>) -> Self;
    /// Reset and return the finished history for consolidation (None if no user turn happened).
    pub fn end_session(&mut self) -> Option<Vec<Message>>;
    /// Run one user turn through the model/tool loop, streaming events to `events`.
    /// Honors `cancel` promptly (drops the stream, aborts tools). History is updated either way;
    /// a cancelled reply is stored with its partial text plus " [interrupted]".
    pub async fn run_turn(&mut self, turn: UserTurn, events: tokio::sync::mpsc::UnboundedSender<AgentEvent>, cancel: CancellationToken) -> Result<TurnOutcome, AgentError>;
    pub fn reset(&mut self);
    /// If idle longer than `agent.session_timeout_mins`, end the session and return its history.
    pub fn expire_if_idle(&mut self) -> Option<Vec<Message>>;
}

pub mod speech {
    /// Incrementally splits streamed text into speakable chunks (sentences; first chunk may be
    /// a clause ≥ 30 chars ending in , ; : for faster first audio). Never splits inside numbers
    /// ("3.14", "1,000"), common abbreviations ("e.g.", "Mr.", "U.S."), or URLs.
    /// Skips fenced code blocks entirely.
    pub struct SentenceChunker;
    impl SentenceChunker { pub fn new() -> Self; pub fn push(&mut self, delta: &str) -> Vec<String>; pub fn finish(&mut self) -> Option<String>; }
    /// Strip markdown (headers, emphasis, bullets, links → link text, inline code → content),
    /// replace bare URLs with "a link", collapse whitespace. Returns "" if nothing speakable.
    pub fn sanitize_for_speech(text: &str) -> String;
}

pub mod mcp {
    /// Connect all enabled servers; failures are logged and skipped (never fatal).
    /// Each remote tool is registered as `<server>__<tool>` (truncated/sanitized to 64 chars).
    pub async fn register_servers(cfg: &McpConfig, registry: &mut ToolRegistry) -> McpHandles;
    pub struct McpHandles; // keeps client connections alive; shuts children down on drop
}

pub mod prompt { pub fn system_prompt(cfg: &Config, tools: &[ToolSpec], now: chrono::DateTime<chrono::Local>) -> String; }
```
