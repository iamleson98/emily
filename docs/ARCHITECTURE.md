# Emily — Architecture

Emily is a local, voice-first AI agent for macOS. You hold a hotkey, speak, release; Emily
transcribes locally, asks an LLM provider of your choice (with tools), and speaks the answer
back while the model is still generating.

Emily is English-only; Vietnamese (including the VieNeu TTS sidecar) was removed on 2026-11-27 for weight.

```
 hotkey ─▶ Capture (cpal, 16 kHz mono, VAD) ─▶ STT (whisper.cpp, Metal)
                                                   │ transcript
                                                   ▼
            ┌────────────────── Agent loop (emily-agent) ──────────────────┐
            │ system prompt + history ─▶ LLM stream (emily-llm, SSE)       │
            │   text deltas ─▶ SentenceChunker ─▶ speech sanitizer ─┐     │
            │   tool calls  ─▶ ToolRegistry (builtin + MCP) ─▶ loop │     │
            └───────────────────────────────────────────────────────┼─────┘
                                                                    ▼
                                        TTS worker (Kokoro / say / cloud) ─▶ Player (rodio)
```

Latency comes from overlap: the first sentence is synthesized and played while the LLM is
still producing the second one. Speech is never blocked on the full reply.

## Crates

| crate | responsibility | depends on |
|---|---|---|
| `emily-core`  | config (TOML), paths, secrets (Keychain + env), shared state enum | — |
| `emily-audio` | mic capture + resample to 16 kHz + VAD endpointing; playback queue; earcons | core |
| `emily-stt`   | `SpeechToText` trait, whisper backend, model catalog + downloader | core |
| `emily-tts`   | `TextToSpeech` trait, Kokoro / macOS `say` / OpenAI backends | core |
| `emily-llm`   | provider-neutral chat types, streaming clients: Anthropic Messages, OpenAI-compatible | core |
| `emily-memory`| long-term memory (markdown files + derived SQLite FTS5/vector index, hybrid recall, episodes, weekly tidy), conversation log, LLM consolidation | core, llm |
| `emily-agent` | agent loop, tools (builtin, memory, MCP), sentence chunker, speech sanitizer, prompts | core, llm, memory |
| `emily` (app) | CLI, menu-bar shell (tao/tray-icon/global-hotkey), voice orchestrator | all |

Rules:
- Library crates use `thiserror` error enums; the app uses `anyhow`.
- Blocking/CPU work (STT, TTS synthesis) runs in `tokio::task::spawn_blocking`.
- Objects that are `!Send` (cpal `Stream`, rodio output stream, tao event loop) live on a
  dedicated thread; the rest of the system talks to them through channels via a `Send + Clone`
  handle.
- No `unwrap()`/`expect()` on runtime paths (tests and truly-invariant cases excepted).
- Every public item has a doc comment. Tests live next to the code (`#[cfg(test)]`).

## Model routing

Two LLM *profiles* are configured: `fast` (talks to you; low latency) and `smart` (heavy work).
The fast model has a `deep_work` tool. For code, documents, or multi-step reasoning it hands the
task (plus a 2 to 5 word `title`) to a sub-agent on the `smart` profile that has workspace file
tools, and the call returns at once: the sub-agent runs as a **background job** while the
conversation goes on. Code is never read aloud.

Profiles take an optional `reasoning_effort` (`none`, `low`, `high`, `max`; OpenAI-compatible
clients only): `fast` defaults to `none` so spoken replies skip DeepSeek's thinking phase, `smart` to
`high` with `max_tokens` 64000 because reasoning tokens count toward the output cap. If a `deep_work`
round ends at the output limit with no tool call and no text, the loop nudges the model (at most
twice) to write the first file now, and otherwise fails with an explanatory message.

The sub-agent plans first and builds in pieces: modules of about 250 lines, one file per
`write_file` call, and `append_file` to continue a longer file (a call cut off at the output limit
is lost whole, so one giant call is never right). `append_file` is offered to the sub-agent only.

Background jobs live in a `JobRegistry` (emily-agent) owned by the app's `Runtime`, so it survives
config reloads. One job runs at a time; it records id, title, start time, files written, last
progress and state. The fast model has `task_status` and `cancel_task`. Only `cancel_task`, the
time budget (600 s default, 900 max) and app shutdown stop a job: wake words, cancelled turns, the
end of a conversation and the follow-up timeout do not.

Event flow: the job reports to the registry; the registry sends `JobEvent`s (`Changed`,
`Finished`) to the orchestrator, which updates the menu-bar status line ("Working on: chess
program, 2 min"; never spoken), posts a macOS notification (`osascript`, text passed as arguments,
no shell) and feeds `Event::TaskFinished` to the reducer. In Standby the reducer speaks "Your chess
program is ready." plus the sub-agent's summary through the notice path and opens the follow-up
window; during a conversation it queues the announcement and speaks it right after the current
reply (never over the user or mid-sentence). Announcements are English only.

## Voice session state machine (app/orchestrator)

```
Idle ──press──▶ Listening ──release / VAD end / press (toggle)──▶ Transcribing
Transcribing ──empty/short──▶ Idle (soft cue)
Transcribing ──text──▶ Thinking ──first audio queued──▶ Speaking ──done & player idle──▶ Idle
Thinking/Speaking ──press──▶ interrupt (cancel agent, stop player) ──▶ Listening
any ──error──▶ Idle (error cue, spoken short error, logged)
```

Conversation history persists across turns and resets after `agent.session_timeout_mins` idle.

## Idle memory: lazily loaded speech models

The recogniser (whisper, about 600 MB with Metal buffers) and the Kokoro voice (326 MB model plus
ONNX working memory) are only needed during a conversation, so they are not kept loaded. Each lives
in a `emily_core::LazyModel<T>`: `get()` loads on the calling blocking thread and returns a shared
`Lease`; concurrent callers during a load wait for that one load; a failed load is returned to its
waiters and retried on the next use; a watcher thread drops the model once
`[assistant] idle_unload_secs` (default 300, 0 = never unload) have passed since the last use, never
while a lease is out (the period restarts when the lease ends). The wake-word spotter (small)
stays loaded. `LazyStt` (emily-stt) and the Kokoro slot in `RoutedTts` (emily-tts) use it; system
`say` and OpenAI voices need nothing.

The reducer emits `Action::PrewarmModels` whenever a conversation starts (wake word, click, hotkey,
barge-in) and when a follow-up window opens. The shell calls `Runtime::prewarm_models`, which starts
both loads at once on background threads: whisper is ready within its 0.3 to 0.8 s long before the
user stops talking, Kokoro (1.8 to 2.8 s) before the first reply sentence exists (STT plus first LLM
token). If a sentence is ready before Kokoro is, `synthesize` waits for the load instead of
switching voices and logs `tts_wait_ms`. `CachedTts` answers the fixed phrases (tool hints, error
notices) from memory without touching the engine, so those play instantly even while Kokoro loads
or after it was unloaded. The phrases are also saved under `~/Library/Caches/emily/phrases/<voice identity>/` (keyed by `TextToSpeech::cache_identity`: voice settings plus model file sizes), so a launch synthesises nothing and does not even load Kokoro, and the audio is read from disk when spoken instead of held in memory. Background `deep_work` jobs do not
use the models; the spoken completion announcement simply loads the voice on demand. Logs:
`models loaded` (model, load_ms) and `models unloaded` (model, idle_secs, unload_ms).
`cargo run --release -p emily --example idle_footprint` measures footprint per step.

## Files on disk

| what | where |
|---|---|
| config | `~/.config/emily/config.toml` (override: `EMILY_CONFIG`) |
| models | `~/Library/Application Support/emily/models/` |
| logs | `~/Library/Logs/emily/emily.log`, conversation log `conversations.jsonl` |
| memories | `~/Library/Application Support/emily/memory/<id>.md` (source of truth) and `.emily-index.sqlite` (rebuildable cache) |
| workspace (files the agent writes) | `~/Documents/Emily` (configurable) |
| API keys | macOS Keychain, service `emily`, account = provider id; env vars override |

## Long-term memory

Markdown files are the source of truth; a derived SQLite file next to them (FTS5 with the porter
stemmer, plus embedding vectors keyed by content hash and model id) makes retrieval fast and is
rebuilt from the files whenever it is missing or stale (only changed files are re-read, so opening
5,000 memories takes about 16 ms warm). Memories have three tiers: `profile` (pinned/profile/
preference, always in the prompt, at most 2,500 characters), `fact` (retrieved per turn by hybrid
BM25 + cosine fused with RRF, then small pin/use/recency boosts) and `episode` (a short summary of
each finished conversation, ranked below facts unless the user asks about the past). Changed facts
are superseded rather than overwritten; near-duplicates are merged on write; a weekly background
tidy merges duplicate clusters, retires unused project memories, prunes old superseded files and
trims the conversation log (`[memory] log_retention_days`, default 90). Embeddings are optional:
the store takes an `Option<Arc<dyn Embedder>>` that can be set and unset at runtime, and works with
BM25 alone. See CONTRACTS.md for the schema and scoring formula.
