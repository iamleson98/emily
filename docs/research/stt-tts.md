# STT and TTS crate reference (macOS, Apple Silicon, Rust 1.100)

Verified 2026-11-26 on this machine: rustc/cargo 1.100.0, cmake 4.4.4, Metal enabled.
Scratch crates: `.../scratchpad/research-stt` (whisper-rs) and `.../scratchpad/research-tts` (sherpa-rs). Both `cargo build` cleanly.

---

## Part A: Speech-to-text, whisper-rs 0.16.0

### Cargo.toml

```toml
[dependencies]
whisper-rs = { version = "0.16.0", features = ["metal"] }
```

Optional features: `coreml`, `openmp`, `openblas`, `log_backend` (route whisper logs to the `log` crate), `tracing_backend`. The crate bundles whisper.cpp through `whisper-rs-sys 0.15.0`.

### Build

- `cargo build` works as-is with cmake 4.4.4. Verified: `GGML_METAL:BOOL=ON` and `ggml-metal*.o` objects are produced.
- No env workaround is needed. The bundled whisper.cpp declares `cmake_minimum_required(VERSION 3.5)`, which cmake 4 still accepts. The `CMAKE_POLICY_VERSION_MINIMUM=3.5` fallback was not needed and was not tested.
- The first build takes about 45 s.

### Snippet (compiles, `src/main.rs`)

```rust
use std::path::Path;
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

fn transcribe(model: &Path, audio_16k_mono: &[f32]) -> Result<String, Box<dyn std::error::Error>> {
    whisper_rs::install_logging_hooks(); // silences whisper/ggml stderr (no log backend => dropped)

    let mut cparams = WhisperContextParameters::default();
    cparams.use_gpu(true); // Metal

    let ctx = WhisperContext::new_with_params(model, cparams)?; // takes AsRef<Path>
    let mut state = ctx.create_state()?;

    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    // beam: SamplingStrategy::BeamSearch { beam_size: 5, patience: -1.0 }
    params.set_language(Some("en")); // Some("auto") or None => auto-detect
    params.set_initial_prompt("Hello, this is a voice assistant.");
    params.set_no_timestamps(true);
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_n_threads(4);

    state.full(params, audio_16k_mono)?; // &[f32], 16 kHz mono

    let mut text = String::new();
    for seg in state.as_iter() {          // WhisperSegment
        text.push_str(&seg.to_str_lossy()?); // Result<Cow<str>>; .to_str() errors on invalid UTF-8
    }
    Ok(text.trim().to_string())
}
```

Notes:
- `SamplingStrategy::Greedy { best_of }` and `BeamSearch { beam_size, patience }` are the two variants.
- Segment text: `state.as_iter()` yields `WhisperSegment`. Use `seg.to_str_lossy()` or `seg.to_str()`. The old `full_get_segment_text` pattern is gone. `state.full_n_segments()` and `state.get_segment(i)` also exist if indexed access is needed. Timestamps are `start_timestamp()`/`end_timestamp()` in centiseconds, and they are unused when `no_timestamps` is on.
- Logging: `whisper_rs::install_logging_hooks()` redirects whisper.cpp and ggml logs into the `log`/`tracing` hooks. With no backend feature enabled, they are dropped. Call it once at startup.
- `new_with_params` takes `AsRef<Path>`. Passing `&str` also works.
- `WhisperContextParameters` setters: `use_gpu`, `flash_attn`, `gpu_device`. They chain via `&mut Self`.

### Model downloads (ggerganov/whisper.cpp on HF, HEAD verified with curl -sIL)

| Model | URL | Size (bytes) | Size |
|---|---|---|---|
| large-v3-turbo-q5_0 | https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin | 574041195 | ~574 MB |
| large-v3-turbo | https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo.bin | 1624555275 | ~1.62 GB |
| base.en | https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.en.bin | 147964211 | ~148 MB |
| small.en | https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.en.bin | 487614201 | ~488 MB |

---

## Part B: Text-to-speech, Kokoro-82M

### Options evaluated

- **sherpa-rs 0.6.8 (chosen).** Exposes `sherpa_rs::tts::{KokoroTts, KokoroTtsConfig, CommonTtsConfig}`, and `sherpa_rs::OnnxConfig`. It wraps sherpa-onnx v1.12.9, using a prebuilt shared lib that `sherpa-rs-sys` downloads at build time (`download-binaries`, the default feature). Works on macOS arm64. Builds cleanly.
- **kokoro-en 0.1.5.** Pulls `espeak-rs-sys` (espeak-ng built from source with cmake). Build FAILED here with SIGTRAP in the espeak `intonations` step. Rejected.
- **kokoro-micro 1.3.0.** Pure ONNX-runtime approach. Not built, because its build path is unverified. Viable fallback.
- Others from `cargo search kokoro` (kokoro-tiny, kokoro-cli, sayd-kokoro, and others) were not evaluated.
- espeak-ng system install: not needed for sherpa-rs. The espeak data ships inside the model tarball (`espeak-ng-data/`).

### Cargo.toml

```toml
[dependencies]
sherpa-rs = "0.6.8"   # default features: download-binaries, tts
eyre = "0.6.14"       # sherpa-rs returns eyre::Result
```

Build workaround (required):
- `sherpa-rs-sys` copies `libonnxruntime*.dylib` into `target/<profile>/deps/` inside its build script, but cargo creates `deps/` only after build scripts run. On a clean target the build panics with `Failed to copy ... libonnxruntime.1.17.1.dylib`. Workaround: `mkdir -p target/debug/deps` (or `target/release/deps`) before the first build, then `cargo build`.

Runtime workaround (required):
- The binary links `@rpath/libonnxruntime.1.17.1.dylib` and `@rpath/libsherpa-onnx-c-api.dylib`, and the crate adds no rpath. Put this in the project's `.cargo/config.toml`:

```toml
[target.aarch64-apple-darwin]
rustflags = ["-C", "link-arg=-Wl,-rpath,@executable_path/deps"]
```

- Verified: `otool -l` shows `path @executable_path/deps`, and the binary loads the dylibs.
- Alternative: set `DYLD_LIBRARY_PATH` to the deps dir. Not tested.
- Caution: `KokoroTts::new` does not check the C API's null return. If a model path is wrong, sherpa prints `Errors in config` and the `create` call afterward can misbehave. Check that the files exist before constructing.

### Snippet (compiles, `src/main.rs`)

```rust
use sherpa_rs::tts::{CommonTtsConfig, KokoroTts, KokoroTtsConfig};
use sherpa_rs::OnnxConfig;

/// model_dir contains model.onnx, voices.bin, tokens.txt, espeak-ng-data/
/// Returns (samples as f32 in -1..1, sample_rate in Hz).
fn synthesize(model_dir: &str, text: &str, sid: i32, speed: f32) -> eyre::Result<(Vec<f32>, u32)> {
    let p = |f: &str| format!("{model_dir}/{f}");
    let mut tts = KokoroTts::new(KokoroTtsConfig {
        model: p("model.onnx"),
        voices: p("voices.bin"),
        tokens: p("tokens.txt"),
        data_dir: p("espeak-ng-data"),
        dict_dir: String::new(),   // needed only for multi-lang v1_x
        lexicon: String::new(),    // needed only for multi-lang v1_x
        lang: String::new(),
        length_scale: 1.0,
        onnx_config: OnnxConfig { provider: "cpu".into(), debug: false, num_threads: 2 },
        common_config: CommonTtsConfig {
            rule_fars: String::new(),
            rule_fsts: String::new(),
            max_num_sentences: 1,
            silence_scale: 1.0,
        },
    });
    let audio = tts.create(text, sid, speed)?; // sid = speaker id, speed = 1.0 is normal
    Ok((audio.samples, audio.sample_rate))
}
```

- `tts.create(text, sid, speed)` returns `TtsAudio { samples: Vec<f32>, sample_rate: u32 }`.
- The `speed` argument is the playback speed multiplier. `length_scale` is a separate knob in the config.
- Runtime: not executed with a real model. The 320 MB model was not downloaded, per the brief. Running with a bad path confirmed that the dylibs load and that sherpa reports the missing `model.onnx`.

### Kokoro model (sherpa-onnx releases, tag `tts-models`)

| Model | URL | Size (bytes) |
|---|---|---|
| kokoro-en-v0_19 | https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/kokoro-en-v0_19.tar.bz2 | 319625534 (~320 MB) |
| kokoro-multi-lang-v1_0 | https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/kokoro-multi-lang-v1_0.tar.bz2 | 349886476 (~350 MB) |
| kokoro-int8-en-v0_19 | https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/kokoro-int8-en-v0_19.tar.bz2 | 103248205 (~103 MB) |

Sizes were checked with HEAD only. Not downloaded.

Model directory layout, for kokoro-en-v0_19 (from upstream docs, not inspected because the tarball was not downloaded):
- `model.onnx`
- `voices.bin`
- `tokens.txt`
- `espeak-ng-data/`

Multi-lang v1_0 adds `dict/` and lexicon files (upstream; unverified). Pass them through `dict_dir` and `lexicon`, and set `lang`.

Unverified from upstream docs, not from a run:
- v0_19 has 11 speakers (`sid` 0 to 10).
- Output sample rate is 24000 Hz. Read it from `TtsAudio.sample_rate` rather than hard-coding it.

### Recommendation

Use **sherpa-rs + kokoro-en-v0_19** (or the int8 variant for a smaller download). It is the only candidate that built here, it exposes a stable Kokoro config API, and it returns the sample rate with the audio. Apply the two workarounds above.

### Scratch projects

- `.../scratchpad/research-stt`: whisper-rs with metal, `cargo build` OK.
- `.../scratchpad/research-tts`: sherpa-rs, `cargo build` OK, with `.cargo/config.toml` rpath and the `target/debug/deps` pre-create.
