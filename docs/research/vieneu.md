# VieNeu-TTS research (as of 2026-11-26)

## 1. What it is

- Open-source Vietnamese TTS by Phạm Nguyễn Ngọc Bảo (pnnbao97). Code: https://github.com/pnnbao97/VieNeu-TTS . Models: https://huggingface.co/pnnbao-ump (collection https://huggingface.co/collections/pnnbao-ump/vieneu-tts). PyPI: https://pypi.org/project/vieneu/ (latest 3.8.5, released 2026-11-19; Python >=3.10).
- Versions per GitHub README: **v3 Turbo** = default and latest open-source; **v3 Nano** = preview for weak CPUs/edge; **v3 full** = "coming soon"; **v4** = proprietary (API only); v2, v2-CPU, v2-Turbo, v1 = deprecated.
- Architecture (v3 Turbo): original design, "trained from scratch" (~10,000 h English-Vietnamese, per HF card). Codec: **MOSS-Audio-Tokenizer-Nano** (OpenMOSS-Team). Phonemizer: **sea-g2p** (same author). Backbone parameter count: UNCONFIRMED (HF page lists 0.1B BF16 safetensors). The HF card also mentions a Qwen3 backbone in install notes: UNCONFIRMED which is accurate.
- Older 0.5B/0.3B repos (pnnbao-ump/VieNeu-TTS, VieNeu-TTS-0.3B) are NeuTTS-Air-derived (0.5B) and from-scratch (0.3B), Apache-2.0 per HF card, with GGUF Q4 variant. The PyPI listing reportedly says 0.3B is CC BY-NC 4.0: UNCONFIRMED, conflicts with HF card.
- License: v3 Turbo **Apache-2.0** (GitHub README and HF card, https://huggingface.co/ngoctham/VieNeu-TTS-v3-Turbo, which is a mirror-looking repo; the primary is pnnbao-ump/VieNeu-TTS-v3-Turbo).
- Languages: Vietnamese, with En-Vi code-switching. Nano is weaker on English.
- Sample rate: **48 kHz** (Turbo); 24 kHz (Nano).
- Quality claims: author's own marketing ("next-gen on-device"); no independent MOS evaluation found: UNCONFIRMED.

## 2. Voices

Preset voices (v3 Turbo, SDK 3.3.0+, HF card table; GitHub README lists 25 total with a slightly different set):

| Voice | Gender | Region | Style |
|---|---|---|---|
| Adam (default in HF card) | M | South | Natural |
| Xuân Vĩnh | M | South | Natural |
| Thái Sơn | M | South | Storytelling |
| Minh Triết | M | South | News |
| Đức Trí | M | South | Audiobook |
| Thục Đoan | F | South | Storytelling |
| Thùy Dung | F | South | News |
| Mỹ Duyên | F | South | Audiobook |
| **Kim Thanh** | **F** | **South** | **Audiobook** |
| Quang Sơn / Ngọc Trân | M / F | Central | Natural |
| Phạm Tuyên, Minh Đức, Thanh Bình, Ngọc Huyền, Trúc Ly, Đoan Trang, Ngọc Linh, Mai Anh, Quỳnh Anh | — | North | various |

- **Kim Thanh exists**, listed as a Southern female voice in the v3 Turbo model card and in the GitHub README ("Southern" group). Confirmed for v3 Turbo only; the older v2 card lists Southern voices Nguyên, Đoan, not Kim Thanh.
- Default in GitHub README is "Hải Đăng"; HF card default is "Adam": conflicting, UNCONFIRMED which is current.
- Voice cloning: reference clip of **3-8 s** via `ref_audio`; auto denoise (`denoise=True`), trimmed to ≤8 s. Turbo needs **no transcript** in its examples. Legacy v2 path passes `ref_text` as well.
- Preset storage: `voices.json`-style files via `vieneu.voice.presets`; `save_voices()` writes to "the default voices file" (path not documented). Older repos ship reference codes/embeddings; the v3 Turbo HF repo root has **no** voice JSON or reference-code file in its listing (presets appear to be built into the package or in the ONNX heads: UNCONFIRMED).

## 3. Runtime and speed (Apple Silicon)

| Option | Status |
|---|---|
| ONNX Runtime, CPU (torch-free) | Official default for `pip install vieneu`. int8 default backbone. |
| PyTorch, CUDA | Official GPU path; user must install CUDA torch first. |
| PyTorch MPS | Not mentioned anywhere: UNCONFIRMED support. |
| GGUF / llama.cpp | Only for v2 / 0.3B repos (`VieNeu-TTS-0.3B-q4-gguf`). **Not for v3 Turbo**. |
| macOS installer | README: "coming in an upcoming release"; use `uv sync` (CPU) now. |

Speed (author-reported, not independently measured; no Apple Silicon numbers in the GitHub README):
- Turbo streaming: first audio **~140 ms (int8) / ~300 ms (fp32)** on CPU; RTF 0.35-0.37 (int8), 0.55-0.62 (fp32). RTF <1 on CPU.
- Nano: RTF 0.22 (16 steps), 0.11 (8 steps). Turbo int8 ~1.6x faster and ~4x smaller than fp32.
- HF card claims "2-3x realtime on a laptop" and "~7x on Apple Silicon": source is the author's card, UNCONFIRMED.
- For an M2 Pro expect the CPU/ONNX path to be the practical one; no measured number from us (we did not run it).

Streaming: **yes** for v3 Turbo, frame-by-frame on both ONNX and CUDA backends. OpenAI-compatible server: `POST /v1/audio/speech` (`uv run vieneu-web` = Web UI at http://127.0.0.1:7860). Nano is not frame-streamed.

## 4. Integration paths

Model files (v3 Turbo HF repo `pnnbao-ump/VieNeu-TTS-v3-Turbo`, sizes from HF API tree):

Root:
- `model.safetensors` 261,835,312 B (~250 MB), BF16 PyTorch weights
- `denoiser.onnx` 42,661,414 B (~41 MB)
- `speaker_encoder.onnx` 28,303,423 B (~27 MB), needed for cloning
- `config.json`, `tokenizer.json` (22 KB), `tokenizer_config.json`, `special_tokens_map.json`

`onnx/` (fp32):
- `vieneu_backbone_shared.data` 415,319,040 B (~396 MB)
- `vieneu_acoustic_cached.onnx` 14,305,779 B
- `vieneu_prefill.onnx` 324,499 B; `vieneu_decode_step.onnx` 306,134 B
- `vieneu_v3_heads.npz` 25,809,928 B
- Total ~440 MB

`onnx_int8/` (default CPU path):
- `vieneu_backbone_shared.data` 103,891,968 B (~99 MB)
- `vieneu_acoustic_cached.onnx` 7,207,223 B; `vieneu_prefill.onnx` 1,090,823 B; `vieneu_decode_step.onnx` 1,062,040 B
- `vieneu_v3_heads.npz` 52,219,622 B (note: larger than fp32 heads, not explained: UNCONFIRMED)
- `config.json`, `tokenizer.json`
- Total ~165 MB

Not located: the MOSS-Audio-Tokenizer-Nano decoder ONNX (codec decoder) in the VieNeu repo. Likely in OpenMOSS-Team's repo: UNCONFIRMED, not checked.

Phonemizer: **sea-g2p** (pip package; Python, no espeak-ng mentioned in the README). Not verified that espeak is unneeded: UNCONFIRMED.

Inference pipeline (inferred from README component list, not documented step by step):
1. Text normalization, then sea-g2p → phoneme/token IDs (`tokenizer.json`).
2. Optional: reference audio → `denoiser.onnx` → `speaker_encoder.onnx` → speaker embedding (clone path).
3. `vieneu_prefill.onnx` on prompt tokens + speaker context → KV cache.
4. Loop `vieneu_decode_step.onnx` (+ `vieneu_v3_heads.npz` for output heads, sampling, repetition penalty) → codec tokens per frame; stream each frame.
5. `vieneu_acoustic_cached.onnx` turns frames into acoustic features; MOSS codec decoder → 48 kHz PCM. (Exact I/O tensor names: UNCONFIRMED, need to inspect ONNX graphs.)

Ranked paths:
- **(b) Python sidecar (most robust now):** `pip install vieneu` (Python ≥3.10) and run `vieneu-web` or the OpenAI-compatible `/v1/audio/speech` endpoint on localhost; Rust talks HTTP and reads streamed PCM. Pros: no reimplementation of the pipeline, uses the author's tested code, Kim Thanh preset works. Cons: Python runtime + ~0.5-1 GB footprint, process management.
- **(a) Native Rust (feasible but significant work):** `ort` crate for the five ONNX graphs + `tokenizer.json` via `tokenizers` crate; sea-g2p and MOSS codec decode must be ported or reproduced (sea-g2p is Python: UNCONFIRMED whether a Rust port exists). `llama-cpp-2` is **not applicable** because v3 Turbo has no GGUF. Expect substantial effort and risk of output mismatch.
- **(c) Other:** MPS/PyTorch via `tch` or Python-only; not evaluated.

## 5. Recommendation

- For first audio <1 s on the M2 Pro: **sidecar (b)** running `vieneu` v3 Turbo on the ONNX/int8 CPU path. Author claims ~140-300 ms first audio on CPU, which is plausible but not measured here; verify with a 10-line benchmark before committing.
- Keep the native `ort` path as a later optimization, only after the sidecar works and the ONNX graph I/O is inspected.
- Caveats: all speed and quality numbers are the author's; no Apple Silicon numbers in official docs; macOS installer not yet released; license is Apache-2.0 for Turbo but the older 0.3B repo may be non-commercial (UNCONFIRMED); Kim Thanh confirmed only for v3 Turbo; v4 is closed.

Sources checked: https://github.com/pnnbao97/VieNeu-TTS ; https://huggingface.co/ngoctham/VieNeu-TTS-v3-Turbo ; https://huggingface.co/pnnbao-ump/vieneu-tts ; https://huggingface.co/api/models/pnnbao-ump/VieNeu-TTS-v3-Turbo/tree/main (and onnx, onnx_int8 subtrees) ; https://pypi.org/project/vieneu/
