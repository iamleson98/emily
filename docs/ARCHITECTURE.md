# Javis — Architecture

Javis is a local, voice-first AI agent for macOS. You hold a hotkey, speak, release; Javis
transcribes locally, asks an LLM provider of your choice (with tools), and speaks the answer
back while the model is still generating.

```
 hotkey ─▶ Capture (cpal, 16 kHz mono, VAD) ─▶ STT (whisper.cpp, Metal)
                                                   │ transcript
                                                   ▼
            ┌────────────────── Agent loop (javis-agent) ──────────────────┐
            │ system prompt + history ─▶ LLM stream (javis-llm, SSE)       │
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
| `javis-core`  | config (TOML), paths, secrets (Keychain + env), shared state enum | — |
| `javis-audio` | mic capture + resample to 16 kHz + VAD endpointing; playback queue; earcons | core |
| `javis-stt`   | `SpeechToText` trait, whisper backend, model catalog + downloader | core |
| `javis-tts`   | `TextToSpeech` trait, Kokoro / macOS `say` / OpenAI backends | core |
| `javis-llm`   | provider-neutral chat types, streaming clients: Anthropic Messages, OpenAI-compatible | core |
| `javis-memory`| long-term memory (markdown files, BM25 recall), conversation log, LLM consolidation | core, llm |
| `javis-agent` | agent loop, tools (builtin, memory, MCP), sentence chunker, speech sanitizer, prompts | core, llm, memory |
| `javis` (app) | CLI, menu-bar shell (tao/tray-icon/global-hotkey), voice orchestrator | all |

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
task to a sub-agent on the `smart` profile that has workspace file tools; the sub-agent writes
files and returns a short summary, which the fast model speaks. Code is never read aloud.

## Voice session state machine (app/orchestrator)

```
Idle ──press──▶ Listening ──release / VAD end / press (toggle)──▶ Transcribing
Transcribing ──empty/short──▶ Idle (soft cue)
Transcribing ──text──▶ Thinking ──first audio queued──▶ Speaking ──done & player idle──▶ Idle
Thinking/Speaking ──press──▶ interrupt (cancel agent, stop player) ──▶ Listening
any ──error──▶ Idle (error cue, spoken short error, logged)
```

Conversation history persists across turns and resets after `agent.session_timeout_mins` idle.

## Files on disk

| what | where |
|---|---|
| config | `~/.config/javis/config.toml` (override: `JAVIS_CONFIG`) |
| models | `~/Library/Application Support/javis/models/` |
| logs | `~/Library/Logs/javis/javis.log`, conversation log `conversations.jsonl` |
| workspace (files the agent writes) | `~/Documents/Javis` (configurable) |
| API keys | macOS Keychain, service `javis`, account = provider id; env vars override |
