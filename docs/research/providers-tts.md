# Providers and local TTS research (as of 2026-11-26)

Items marked UNCONFIRMED could not be verified from an official source in this session.

## Part 1a. Muse Spark (Meta)

| Item | Finding | Source |
|---|---|---|
| Vendor | Meta. Developer API is "Meta Model API" (public preview, US developers) | https://developer.meta.com/ai/products/meta-model-api/ |
| Model ids | `muse-spark-1.3` (not used to improve products), `muse-spark-1.3-contributor` (used to improve products) | https://dev.meta.ai/models/muse-spark/ |
| OpenAI-compatible | Yes: "Point your existing OpenAI SDK compatible client at Meta Model API" | https://dev.meta.ai/models/muse-spark/ |
| Base URL | Blog says `api.meta.ai/v1` (older 1.1 guidance). Current base URL UNCONFIRMED | https://developer.meta.com/ai/resources/blog/build-with-muse-spark/ |
| Auth | Bearer API key from dev.meta.ai. Exact header UNCONFIRMED (OpenAI-style assumed) | https://developer.meta.com/ai/resources/blog/build-with-muse-spark/ |
| Pricing per 1M tokens | muse-spark-1.3: $1.25 in / $0.15 cached / $4.25 out. muse-spark-1.3-contributor: $0.10 in / $0.002 cached / $0.20 out. 1M context | https://dev.meta.ai/models/muse-spark/ |
| Tool calling | Stated as "reliable tool calling"; interface details not documented on fetched page | https://dev.meta.ai/models/muse-spark/ |
| Streaming | Not confirmed on fetched page (UNCONFIRMED) | - |

Caution: the contributor tier trains on your code/data. Use `muse-spark-1.3`, not the contributor id, for the assistant. Also, search results disagreed on whether 1.1, 1.2 or 1.3 is current; 1.3 is the newest seen.

## Part 1b. DeepSeek

| Item | Finding | Source |
|---|---|---|
| Model ids | `deepseek-flash` (legacy alias `deepseek-v4-flash` still accepted), `deepseek-v4-pro` | https://api-docs.deepseek.com/quick_start/pricing |
| Legacy names | `deepseek-chat` and `deepseek-reasoner` deprecate 2026/07/24 15:59 UTC per search snippet, mapping to deepseek-v4-flash non-thinking and thinking. Date not confirmed on fetched pages | https://api-docs.deepseek.com/quick_start/pricing (snippet) |
| Base URL | OpenAI format `https://api.deepseek.com`; Anthropic format `https://api.deepseek.com/anthropic` | https://api-docs.deepseek.com/quick_start/pricing |
| Price per 1M (off-peak / peak) | deepseek-flash: cache hit $0.003 / $0.006; cache miss $0.15 / $0.30; output $0.60 / $1.20. deepseek-v4-pro: cache hit $0.022 / $0.044; cache miss $0.66 / $1.32; output $1.98 / $3.96. Peak = 01:00-04:00 and 06:00-10:00 UTC, Mon-Fri | https://api-docs.deepseek.com/quick_start/pricing |
| Streaming tool calls | Thinking mode supports tool calls. Must pass `reasoning_content` back on every later request that carries `tools`, or the API returns 400 | https://api-docs.deepseek.com/guides/thinking_mode |
| reasoning_content in deltas | Yes; streamed per chunk in `delta.reasoning_content`, separate from `content` | https://api-docs.deepseek.com/guides/thinking_mode |

## Part 1c. Free or cheap OpenAI-compatible options

| Provider | Base URL | Model ids | Free limits | Source / status |
|---|---|---|---|---|
| OpenRouter | `https://openrouter.ai/api/v1` (UNCONFIRMED) | Free router `openrouter/free` (random pick, filters by required capabilities such as tools). Named free-tier examples: NVIDIA Nemotron 3 Ultra (tool calling listed), LiquidAI LFM3-1.7B | Not confirmed. Use the free-router for tool calls; don't add paid models to the fallback list | https://openrouter.ai/openrouter/free , https://openrouter.ai/collections/free-models |
| Google Gemini | `https://generativelanguage.googleapis.com/v1beta/openai/` | Flash model id: UNCONFIRMED. Current examples show gemini-3.x Flash names; check AI Studio | Limits per project, reset midnight Pacific. Exact free Flash numbers UNCONFIRMED (forum shows 10 RPM / 250 RPD for 2.5 Flash, undated) | https://ai.google.dev/gemini-api/docs/openai ; limits at https://aistudio.google.com/rate-limit |
| Groq | `https://api.groq.com/openai/v1` (UNCONFIRMED) | Tool-capable model ids: UNCONFIRMED (openai/gpt-oss-120b listed in rate-limit table; tool support not confirmed on page) | Free plan has no card; per-model limits on console limits page. Developer tier table: gpt-oss-120b 30 RPM / 1K RPD / 8K TPM / 200K TPD | https://console.groq.com/docs/rate-limits |
| Cerebras | - | - | Not researched | - |

## Part 1d. OpenAI-compatibility quirks

- `max_tokens` vs `max_completion_tokens`: UNCONFIRMED for each provider in this session. Send `max_tokens` by default for compatibility; OpenAI reasoning models want `max_completion_tokens`.
- `stream_options: {include_usage: true}`: UNCONFIRMED per provider.
- `tool_choice`: UNCONFIRMED per provider. Mixed support is common on free tiers.
- DeepSeek thinking mode requires echoing `reasoning_content` back when tools are present (see above).

## Part 2. Local TTS

### Kyutai Pocket TTS

| Item | Finding | Source |
|---|---|---|
| Release / paper | Paper arXiv 2509.06926 (Sep 8, 2025). Tech report dated Jan 13, 2026 | https://huggingface.co/kyutai/pocket-tts |
| Params | ~100M (smaller English variants 18.2M, 6.9M, 1.9M) | https://huggingface.co/kyutai/pocket-tts , https://raw.githubusercontent.com/kyutai-labs/pocket-tts/main/README.md |
| License | Model card: cc-by-4.0 (one secondary source says MIT; the card is primary). Repo license not stated on README | https://huggingface.co/kyutai/pocket-tts |
| Access | Gated HF repo: must accept conditions | https://huggingface.co/kyutai/pocket-tts |
| Languages | Card: English, French, German, Portuguese, Italian, Spanish. README adds Dutch; community adds Czech, Hindi, Korean, Persian, Japanese. Vietnamese: not listed (UNCONFIRMED) | README and card above |
| Voice cloning | Yes; `--voice` takes WAV; voice states exportable to safetensors | https://raw.githubusercontent.com/kyutai-labs/pocket-tts/main/README.md |
| Streaming | Yes (audio streaming) | same |
| Latency | ~200 ms to first audio chunk; ~6x real-time on MacBook Air M4 CPU, 2 cores. GPU gave no speedup for batch 1 per README (T4 ~2.6x in one measurement) | README |
| Rust | Official standalone Rust port built on xn-ptts (CPU only, no training checkpoints). Community: Candle (Rust) with PyO3 bindings; sherpa-onnx bindings listed | README |
| Maturity | Official Python package on PyPI (pocket-tts 1.0.x). Rust port maturity UNCONFIRMED (no crate version or stars checked) | https://pypi.org/project/pocket-tts/ |

### Kokoro-82M

| Item | Finding | Source |
|---|---|---|
| Release | v1.0 released 2025 Jan 27 (8 languages, 54 voices). v0.19 Dec 25, 2024 (1 language, 10 voices) | https://huggingface.co/hexgrad/Kokoro-82M |
| Params | 82M | model name |
| License | Apache-2.0 weights; inference code MIT. Dependency espeak-ng is GPLv3 (phonemizer) | https://huggingface.co/hexgrad/Kokoro-82M ; ONNX export https://huggingface.co/christopherthompson81/kokoro-82m-onnx |
| Languages | 8 languages in v1.0 (codes not listed on fetched page). Vietnamese: NOT confirmed. Treat as unsupported until VOICES.md is checked | https://huggingface.co/hexgrad/Kokoro-82M |
| Voices | 54 in v1.0 (full list in VOICES.md). Speed parameter: not on fetched card (standard in the inference API; UNCONFIRMED here) | same |
| sherpa-onnx | Kokoro support in sherpa-onnx not confirmed from its README fetch. Project already builds via sherpa-rs 0.6.8 per user | https://github.com/k2-fsa/sherpa-onnx |

## Recommendation (low latency, sentence-by-sentence streaming)

- Kokoro-82M is the lower-risk choice for Rust today: already builds via sherpa-rs 0.6.8, small (82M), Apache-2.0 weights, sentence-level chunking fits. Its weakness is the GPL espeak-ng dependency and unconfirmed Vietnamese.
- Pocket TTS has better stated latency (~200 ms first chunk) and voice cloning, but its official Rust port is CPU-only, has no published streaming-chunk API, and its weights are gated. Integration risk is higher.
- Verdict: keep Kokoro for the first release and benchmark Pocket TTS's Rust port on your M2 Pro before switching. Confirm Vietnamese support before committing either.

Sources are inline in the tables above.
