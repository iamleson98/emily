# Module contracts

The public API each crate must expose. Implementers may add private helpers and extra public
items, but must not change these signatures without updating this file. Already-written files
(`emily-core/*`, `emily-llm/src/{lib,types,error}.rs`) are the source of truth for their types.

Workspace-wide: Rust 2021 edition, `#![warn(missing_docs)]`, `thiserror` in libraries,
no `unwrap`/`expect` on runtime paths, `tracing` for logs (never log API keys or full audio).
Build with `CARGO_TARGET_DIR` set to the shared target dir given in your brief.

---

## emily-audio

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
/// Read a WAV file (any rate/channels) into mono f32 @ 16 kHz. Used by `emily transcribe`.
pub fn read_wav_16k_mono(path: &Path) -> Result<Vec<f32>, AudioError>;
/// Write mono f32 to a 16-bit WAV (debug dumps).
pub fn write_wav(path: &Path, samples: &[f32], sample_rate: u32) -> Result<(), AudioError>;
```

## emily-stt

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

## emily-tts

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
pub fn from_config(cfg: &emily_core::config::TtsConfig, models_dir: &Path) -> Result<Box<dyn TextToSpeech>, TtsError>;

pub mod models { /* same shape as emily-stt::models; Kokoro bundles are tar.bz2 → extract */ }
```

## emily-llm

`LlmProvider::warm(&self) -> BoxFuture<'_, ()>`: pre-open the HTTPS connection (default no-op;
both providers implement it as a cheap request on the shared client and ignore the result).
Called when the user presses the hotkey so TLS setup overlaps with speaking.

See `crates/emily-llm/src/lib.rs` and `types.rs` (already written). Implement
`anthropic.rs`, `openai.rs`, `sse.rs`.


## emily-memory

Long-term memory modeled on a careful human assistant: few, durable, de-duplicated facts that are
human-readable and editable, plus short summaries of past conversations. English only.

**Markdown is the source of truth.** On disk (`<data_dir>/memory/`): one file per memory, `<id>.md`:
```
---
title: Prefers metric units
kind: preference
pinned: false
created: 2026-11-26T10:00:00Z
updated: 2026-11-26T10:00:00Z
valid_until: 2026-12-31        # optional: stops being retrieved after this date
superseded_by: new-memory-id   # optional: replaced by another memory; kept as history
retired: 2027-03-01T00:00:00Z  # optional: set by the weekly tidy; excluded from retrieval
last_used: 2026-12-02T09:00:00Z  # optional: last time recall surfaced it (day granularity)
use_count: 4                   # optional
---
Uses Celsius and kilometres. Lives in Ho Chi Minh City.
```
All lifecycle keys are optional; files without them load unchanged. Users may edit, add or delete
files by hand: `open` and `refresh` (also run when a session builds its prompt and on every
`recall` call) pick the changes up. Malformed files are logged and skipped, never overwritten.
Writes are atomic (temp file + rename).

**Derived index** (`<data_dir>/memory/.emily-index.sqlite`, rusqlite `bundled`, WAL). A cache:
deleting it (or a corrupt/older-schema file) rebuilds it from the markdown at the next open. It is
reconciled at open by file mtime and size (unchanged files are not read) and a content hash (a
touched but identical file is not re-indexed). A failing index never fails a write; without one the
store works from the files alone (keyword search is then unavailable).

| table | contents |
|---|---|
| `meta(key, value)` | `last_tidy` (RFC 3339) |
| `docs(n, id UNIQUE, mtime_ns, size, file_hash, emb_hash, title, kind, pinned, created, updated, valid_until, superseded_by, retired, last_used, use_count, content)` | parsed memories; `emb_hash` = hash of `"title. content"` |
| `fts` FTS5(`title`, `content`), `tokenize='porter unicode61'`, rowid = `docs.n` | keyword search (English stemming) |
| `vectors(hash, model, dim, vec BLOB)` PK `(hash, model)` | L2-normalized little-endian f32, keyed by content hash and `Embedder::model_id`; unused or other-model vectors are garbage-collected |

**Tiers.** `profile` = pinned memories and kinds `profile`/`preference`: always in the system prompt
(`prompt_block`, capped at 2500 chars whatever `prompt_budget_chars` says). `fact` (kinds `fact`,
`project`): retrieved per turn and by `recall`. `episode`: a 1-3 sentence summary of a finished
conversation written by consolidation; retrieved like facts but ranked lower unless the query is
about the past. Inactive memories (superseded, retired, expired by `valid_until`) are never
retrieved or listed by `all()`; `all_including_inactive()` and `get()` still see them.

```rust
pub enum MemoryKind { Profile, Preference, Fact, Project, Episode }   // serde snake_case
pub struct Memory { pub id: String, pub title: String, pub kind: MemoryKind, pub content: String,
                    pub pinned: bool, pub created: DateTime<Utc>, pub updated: DateTime<Utc>,
                    pub life: Lifecycle }
pub struct Lifecycle { pub valid_until: Option<DateTime<Utc>>, pub superseded_by: Option<String>,
                       pub retired: Option<DateTime<Utc>>, pub last_used: Option<DateTime<Utc>>,
                       pub use_count: u32 }
pub struct MemoryDraft { pub id: Option<String>, pub title: String, pub kind: MemoryKind,
                         pub content: String, pub pinned: bool }

/// Embeddings; plug in at runtime with `MemoryStore::set_embedder(Some(Arc<dyn Embedder>))`
/// (None unloads it and frees the in-RAM vector cache). Expected default width: 384.
pub trait Embedder: Send + Sync {
    fn dim(&self) -> usize;
    fn embed(&self, texts: &[&str], kind: EmbedKind /* Query | Passage */) -> Result<Vec<Vec<f32>>, MemoryError>;
    fn model_id(&self) -> &str;                       // stored with every vector
    fn min_similarity(&self) -> f32 { 0.30 }          // cosine below which a semantic hit is ignored
    fn duplicate_similarity(&self) -> f32 { 0.90 }    // cosine at/above which two memories are duplicates
}
// emily_memory::HashedNgramEmbedder: deterministic character-n-gram embedder for tests/eval only.

/// Thread-safe (`Send + Sync`); writes are atomic (temp file + rename).
pub struct MemoryStore;
impl MemoryStore {
    pub fn open(dir: &Path) -> Result<Self, MemoryError>;   // reconciles the index with the files
    pub fn refresh(&self) -> Result<(), MemoryError>;       // pick up outside edits (one stat per file)
    pub fn all(&self) -> Vec<Memory>;                       // active memories, newest first
    pub fn all_including_inactive(&self) -> Vec<Memory>;
    pub fn get(&self, id: &str) -> Option<Memory>;          // any state
    /// `id: None`: same normalized title -> update in place; else a near-duplicate is merged into
    /// (in place if one text contains the other, otherwise the old memory is superseded by the new
    /// one); else create. `Some(id)`: update that memory. Episodes skip duplicate control.
    pub fn upsert(&self, draft: MemoryDraft) -> Result<Memory, MemoryError>;
    pub fn upsert_outcome(&self, draft: MemoryDraft) -> Result<(Memory, Outcome), MemoryError>; // Created|Updated|Superseded
    /// Keep `old_id` as history (superseded_by = new id, unpinned) and create the replacement.
    pub fn supersede(&self, old_id: &str, draft: MemoryDraft) -> Result<Memory, MemoryError>;
    pub fn update_life(&self, id: &str, f: impl FnOnce(&mut Lifecycle)) -> Result<Option<Memory>, MemoryError>;
    pub fn delete(&self, id: &str) -> Result<bool, MemoryError>;
    pub fn find_near_duplicate(&self, title: &str, content: &str) -> Option<(Memory, f32)>;
    pub fn near_duplicates(&self, title: &str, content: &str, exclude: Option<&str>, max: usize) -> Vec<(Memory, f32)>;
    pub fn set_embedder(&self, e: Option<Arc<dyn Embedder>>);
    pub fn embed_pending(&self, batch: usize) -> Result<usize, MemoryError>; // compute missing vectors (call in the background)
    pub fn recall(&self, query: &str, opts: &RecallOptions /* limit, about_past: Option<bool> */) -> Vec<Hit>;
    pub fn search(&self, query: &str, limit: usize) -> Vec<(Memory, f32)>;  // recall with defaults
    pub fn touch(&self, ids: &[String]);                    // record use (file rewritten at most once a day)
    /// Always-on tier only (pinned/profile/preference), then a line counting what `recall` can find.
    pub fn prompt_block(&self, budget_chars: usize) -> String;
    /// Hybrid hits not already in prompt_block, one "- [id] title: content" line each; marks them used.
    pub fn relevant_block(&self, query: &str, prompt_block_ids: &HashSet<String>, limit: usize) -> String;
    pub fn last_tidy(&self) -> Option<DateTime<Utc>>;
    pub fn claim_tidy(&self, at: DateTime<Utc>, every_days: i64) -> bool;
}
```

**Retrieval scoring** (`store.recall`). Candidates: FTS5 BM25 top 50 (title weighted 3x content) and,
when an embedder is loaded, exact cosine over the cached vectors (top 50, cosine >=
`min_similarity`). Fused with reciprocal rank fusion, then small boosts:
```
rrf   = 1/(60 + rank_bm25) + 1/(60 + rank_semantic)        (a missing list adds 0)
tier  = episode ? (past_query ? 1.5 : 0.6) : 1.0
boost = 1 + 0.15*pinned + 0.10*min(1, ln(1+use_count)/ln(11))
          + 0.10*exp(-days_since(max(last_used, updated))/30)
          + (episode && past_query ? 0.5*exp(-days_since(created)/14) : 0)
score = rrf * tier * boost
```
`past_query` is `about_past` when given, else detected from cues ("yesterday", "last week", "last
time", "what did we...", "remember when"...). Past cue words are dropped from the keyword query;
if nothing is left, the newest episodes are returned. Without an embedder the semantic term is
absent and everything else is identical.

```rust
/// Append-only JSONL log of past turns at `<data_dir>/conversations.jsonl`.
pub struct TurnRecord { pub session_id: String, pub at: DateTime<Utc>, pub user: String, pub assistant: String }
pub struct ConversationLog;
impl ConversationLog {
    pub fn open(path: &Path) -> Result<Self, MemoryError>;
    pub fn append(&self, rec: &TurnRecord) -> Result<(), MemoryError>;
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<TurnRecord>, MemoryError>;  // BM25 over the last 2000 turns
    pub fn recent(&self, n: usize) -> Result<Vec<TurnRecord>, MemoryError>;
    /// Streams the file into a temp file and renames it; keeps unparsable lines. (kept, removed).
    pub fn prune_older_than(&self, cutoff: DateTime<Utc>, dry_run: bool) -> Result<(usize, usize), MemoryError>;
}

/// After a session ends: show a model the active memories + the transcript and ask for
/// {"ops":[{"op":"add"|"update"|"delete","id"?,"title","kind","content","supersede"?,"valid_until"?}],
///  "episode":{"title","summary"}?}.
/// The prompt must teach restraint: only durable, user-specific facts worth knowing in a month
/// (identity, preferences, ongoing projects, people, decisions); never secrets/API keys,
/// never one-off questions or info derivable from the web. Contradicted facts are updated with
/// `supersede: true` (old file kept as history); refinements are plain updates. An episode is a
/// 1-3 sentence summary of the conversation, omitted for trivial chats. Apply conservatively:
/// <= 8 ops, update/delete only existing ids, adds go through the store's duplicate control,
/// skip invalid ops. Tolerates JSON wrapped in prose or ```json fences.
pub async fn consolidate(store: &MemoryStore, provider: &dyn LlmProvider, model: &str,
                         transcript: &[Message]) -> Result<ConsolidationReport, MemoryError>;
pub struct ConsolidationReport { pub added: Vec<String>, pub updated: Vec<String>, pub deleted: Vec<String>,
                                 pub episode: Option<String> }

pub mod tidy { /* weekly maintenance, see below */ }
pub mod eval { /* retrieval eval fixture + recall@3 / MRR, see below */ }
pub mod bm25 { /* small in-memory BM25 index (used by the conversation log): unicode-aware tokenization, tiny English stopword list, k1=1.2, b=0.75 */ }
```

**Weekly tidy** (`tidy::run_if_due`, called by the app after consolidation at conversation end, at
most once per 7 days; the claim is recorded in the index before the work starts):
1. find duplicate clusters (near-duplicate relation, union-find, <= 6 per cluster); a model
   (extract profile) merges each (<= 8 per run): the best entry keeps the merged text, the others
   get `superseded_by`;
2. retire (mark `retired`, never delete) unpinned `project` memories unused for 90 days
   (`max(last_used, updated)`) and episodes unused for 365 days;
3. delete superseded files whose `updated` is older than 180 days;
4. trim the conversation log to `[memory] log_retention_days` (default 90, 0 = keep forever).

`tidy::plan` computes all of this without writing or calling a model. CLI: `emily memory tidy
[--dry-run] [--no-llm]`; `--dry-run` and `--no-llm` never read the Keychain.

**Eval** (`emily_memory::eval`, fixture `crates/emily-memory/eval/memory_eval.json`, English): 39
memories and 43 questions (keyword, paraphrase, past-tense/episode, should-return-nothing).
`cargo test -p emily-memory --test eval -- --nocapture` prints recall@3 and MRR for BM25-only and
hybrid; call `eval::evaluate(&store, &Fixture::builtin())` with any embedder to measure it.

Agent integration (emily-agent):
- Tools: `remember {title, content, kind?, pinned?}`, `recall {query, about_past?}` (hybrid search
  of memories and episodes with dates, plus the conversation log; marks hits as used; read-only),
  `forget {id}`. Their descriptions tell the model when to use them: remember only when the user
  states a lasting fact/preference or explicitly asks; confirm briefly in speech.
- System prompt is built once per session (stable -> provider prompt caching works) and includes
  `prompt_block`. Each user turn is sent as the transcript, prefixed by
  `<relevant_memories>...</relevant_memories>` when `relevant_block` is non-empty.
- `Agent::end_session(&mut self) -> Option<Vec<Message>>` resets and returns the finished
  history if it had >= 1 user turn; the app runs `consolidate` (then the weekly tidy if due) on it
  in the background.
- Every completed turn is appended to the `ConversationLog`.

## emily-agent

```rust
pub struct ToolContext {
    pub workspace: PathBuf,
    pub http: reqwest::Client,
    pub config: Arc<emily_core::Config>,
    pub cancel: tokio_util::sync::CancellationToken,
}

#[async_trait::async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> emily_llm::ToolSpec;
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
    /// task_status, cancel_task, coding_agent) — `deep_work` needs the smart provider, passed in.
    pub fn with_builtins(cfg: &Config, smart: Arc<dyn LlmProvider>, memory: Option<Arc<MemoryStore>>,
                         log: Option<Arc<ConversationLog>>) -> Self;
    /// Same, with the registry that tracks the background job (owned by the app's runtime).
    pub fn with_builtins_and_jobs(cfg: &Config, smart: Arc<dyn LlmProvider>, memory: Option<Arc<MemoryStore>>,
                                  log: Option<Arc<ConversationLog>>, jobs: JobRegistry) -> Self;
}

/// Background jobs (`deep_work`). One at a time; cloned handles share state.
pub struct JobRegistry;
impl JobRegistry {
    pub fn new() -> Self;
    pub fn start(&self, title: &str) -> Result<JobHandle, String>;   // Err: names the running job
    pub fn status(&self) -> JobStatus;          // Running{id,title,elapsed,files,last_progress} | Idle{last}
    pub fn cancel(&self) -> Option<String>;     // signals the job's own token; returns its title
    pub fn set_listener(&self, tx: UnboundedSender<JobEvent>);   // JobEvent::{Changed, Finished(FinishedJob)}
    pub async fn wait_idle(&self);
}
pub enum JobOutcome { Done, Unfinished, Failed, Cancelled }

/// Tool behavior:
/// - `deep_work {task, title, budget_secs?}`: required `title` (2–5 words). Starts the sub-agent on a
///   background task and returns at once ("started working on <title> in the background"). A second
///   call while one runs is an error naming the running job. The job's cancel token is its own: it
///   is NOT tied to `ToolContext.cancel`. It ends with the sub-agent's summary, at the time budget
///   (default 600 s, max 900; honest messages for no files / partial files), or via `cancel_task`.
///   The sub-agent has `read_file`, `write_file`, `append_file`, `list_files` (not `open_file`);
///   its prompt: plan first, modules of ~250 lines, one file per call, `append_file` for long files.
///   A truncated call (`__truncated`) returns an error telling it to write smaller pieces.
/// - `task_status {}`: what runs (elapsed minutes, files so far, last progress) or the last result.
/// - `cancel_task {}`: stops the running job; files already written stay.
/// - `append_file {path, content}`: sandboxed like `write_file`; sub-agent only (not in the fast registry).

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

pub mod prompt { pub fn system_prompt(cfg: &Config, tools: &[ToolSpec]) -> String; pub fn session_context(now: chrono::DateTime<chrono::Local>, memory_block: Option<&str>) -> String; }
```
