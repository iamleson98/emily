# Wake word, HUD overlay, and echo-cancelled mic research (2026-11-26)

Scratch crate (sources kept, target deleted): `/private/tmp/claude-501/-Users-leminh-Library-Application-Support-Claude-scratch-workspaces-fb546c0c-144f-48a7-a1ab-380a89e8a01f-a05515be-7971-4ff1-8d39-cac9492a20fe-scratch-2026-11-26-2c0bb1/1441d9cb-4b32-4bc2-b510-05ce78d87895/scratchpad/research-wake`
Toolchain: rustc 1.100.0. Only `cargo check --release` was run. Nothing was executed.

## Exact Cargo lines

```toml
sherpa-rs = { version = "0.6.8", default-features = false, features = ["tts", "download-binaries", "static"] }
sherpa-rs-sys = "0.6.8"   # needed for the raw KWS stream loop (see Part 1a)
tao = "0.38"
softbuffer = "0.4.8"
tiny-skia = "0.12.0"
# rustpotter = "3.0.2"    # does NOT build here, see Part 1b
```

Sherpa KWS needs no extra feature. `sherpa_rs::keyword_spot` is compiled unconditionally (`src/lib.rs:5`). No `kws` feature exists in sherpa-rs 0.6.8 (its features are `cuda`, `default`, `directml`, `download-binaries`, `static`, `sys`, `tts`).

---

## Part 1a. sherpa-onnx keyword spotting (sherpa-rs 0.6.8)

### Module and API (read from source)

Source: `~/.cargo/registry/src/*/sherpa-rs-0.6.8/src/keyword_spot.rs`

- `KeywordSpotConfig` fields: `zipformer_encoder`, `zipformer_decoder`, `zipformer_joiner`, `tokens`, `keywords` (a **file path**), `max_active_path` (default 4), `keywords_threshold` (default 0.1), `keywords_score` (default 3.0), `num_trailing_blanks` (1), `sample_rate` (16000), `feature_dim` (80), `debug`, `num_threads`, `provider` (default "cpu").
- `KeywordSpot::new(config) -> Result<KeywordSpot>`.
- `KeywordSpot::extract_keyword(&mut self, samples: Vec<f32>, sample_rate: u32) -> Result<Option<String>>`.
- Audio: mono f32 at 16 kHz. Chunk size is free. Use about 100 ms (1600 samples).
- Detections: the result `keyword` string, or None.

**Bug for a continuous mic loop:** `extract_keyword` calls `SherpaOnnxOnlineStreamInputFinished` on every call. It also never calls `SherpaOnnxResetKeywordStream` after a hit, and it has no way to reach the stream. Do not feed chunks through this wrapper. Use the raw C API via `sherpa-rs-sys`, as in `src/kws.rs` (verified with `cargo check`). The C API calls are in `sherpa-rs-sys-0.6.8/sherpa-onnx/sherpa-onnx/c-api/c-api.h:679-826`. The header also declares `SherpaOnnxCreateKeywordStreamWithKeywords` (per-stream keywords at runtime). It is not used in the snippet.

### Custom keywords: format and tokenization

Source: `sherpa-rs-sys-0.6.8/sherpa-onnx/sherpa-onnx/csrc/utils.cc` (`EncodeBase`).

- Each keyword line is a sequence of **tokens already present in `tokens.txt`**, optionally followed by `:score` (boost), `#threshold`, and `@original phrase`.
- Example shape: `▁HE LL O ▁WORLD :1.5 #0.35 @HELLO WORLD`.
- Unknown tokens are an error (`has_oov`). The C++ code does **no** BPE or text splitting at runtime. C API raw text is **not** accepted for KWS.
- Tokenization without Python at runtime: tokenize once offline and paste the result into the config. Options:
  - `sherpa-onnx-cli text2token` (offline Python tool, per the sherpa-onnx docs search result). Not verified against the current docs.
  - Pure lookup: greedy longest-match against `tokens.txt`. Good enough for a fixed phrase, but it is not guaranteed to equal sentencepiece output.
- Upper-case entries are typical for GigaSpeech models. Check the model's `tokens.txt` before writing the line.
- **Boost (`:score`)** adds score per matched token. Higher means easier to trigger.
- **Threshold (`#`)** is an acoustic probability threshold for triggering. Lower means easier to trigger and more false accepts. The C++ default is 0.25. The sherpa-rs default is 0.1.

### Model: sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01

- URL: `https://github.com/k2-fsa/sherpa-onnx/releases/download/kws-models/sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01.tar.bz2`
- HEAD (`curl -sIL`): 302 to a GitHub release-assets host, then 200 with `content-length: 17626723` (about 16.8 MiB).
- Archive contents: **not verified**. I did not download the archive, per instructions. Expect encoder/decoder/joiner ONNX files (often int8 variants), `tokens.txt`, and possibly `bpe.model` plus test waves. Confirm after download.

### Snippet (compiles with `cargo check --release`)

`src/kws.rs` in the scratch crate. Key parts:

```rust
let cfg = sherpa_rs_sys::SherpaOnnxKeywordSpotterConfig {
    feat_config: sherpa_rs_sys::SherpaOnnxFeatureConfig { sample_rate: 16000, feature_dim: 80 },
    keywords_buf: kw_buf.as_ptr(),           // in-memory keyword lines (tokens + :score #thr @phrase)
    keywords_buf_size: kw_buf.as_bytes().len() as i32,
    keywords_file: mem::zeroed(),
    max_active_paths: 4,
    keywords_score: 1.5,
    keywords_threshold: 0.25,
    num_trailing_blanks: 1,
    model_config: /* transducer encoder/decoder/joiner, tokens, provider "cpu" ... */,
};
let spotter = sherpa_rs_sys::SherpaOnnxCreateKeywordSpotter(&cfg);
let stream = sherpa_rs_sys::SherpaOnnxCreateKeywordStream(spotter);
// per chunk:
sherpa_rs_sys::SherpaOnnxOnlineStreamAcceptWaveform(stream, 16000, ptr, len);
while sherpa_rs_sys::SherpaOnnxIsKeywordStreamReady(spotter, stream) == 1 {
    sherpa_rs_sys::SherpaOnnxDecodeKeywordStream(spotter, stream);
}
let r = sherpa_rs_sys::SherpaOnnxGetKeywordResult(spotter, stream);
// if (*r).keyword is non-empty: destroy r, call SherpaOnnxResetKeywordStream(spotter, stream)
```

`cargo check --release` passed with zero errors or warnings for `kws.rs` and `overlay.rs`. This does not prove runtime correctness.

---

## Part 1b. rustpotter (pure Rust)

- Latest on crates.io index: **3.0.2**. Publish date and maintenance activity: **not verified** (the index has no dates, and I did not check the GitHub repo).
- Source: `~/.cargo/registry/src/*/rustpotter-3.0.2/`, README and `src/lib.rs`.
- Two modes: wakeword references (DTW over MFCCs, built from 3 to 8 wav samples) and wakeword models (neural net, needs training data).
- Personal training path: `WakewordRef::new_from_sample_files(name, Option<threshold>, Option<avg_threshold>, Vec<String> /*wav paths*/, mfcc_size: u16)`, using `WakewordRefBuildFromFiles` (`src/wakewords/comp/wakeword_ref_build.rs:42`). `Rustpotter::add_wakeword_ref(key, wk)`. `process_samples(Vec<T>) -> Option<RustpotterDetection { name, avg_score, score, scores, counter, gain }>`. `get_samples_per_frame()` gives the frame size.
- Defaults (`src/constants.rs`): threshold 0.5, avg_threshold 0.2, min_scores 5.
- Accuracy and CPU, from the README only: DTW accuracy is lower than a well-trained model. It is cheap per frame, but the detector takes a DTW pass over each record.
- **Build failure:** `rustpotter 3.0.2` pulls `candle-core 0.2.2` and `candle-nn 0.2.2`. In this scratch resolution `candle-core` fails with E0277 (`bf16: SampleUniform`, `StandardNormal: Distribution<bf16>`). Pinning `rand` to 0.8.5 and adding a `half` feature did not fix it. **rustpotter cannot be `cargo check`ed here.** The snippet is kept as `src/wake.rs.uncompiled` and is not verified.

Snippet API shape (not compiled):

```rust
use rustpotter::{Rustpotter, RustpotterConfig, WakewordRef, WakewordRefBuildFromFiles};
let mut cfg = RustpotterConfig::default();
cfg.fmt.sample_rate = 16000; cfg.fmt.channels = 1;
cfg.detector.threshold = 0.5; cfg.detector.avg_threshold = 0.2; cfg.detector.min_scores = 5;
let mut rp = Rustpotter::new(&cfg)?;
let wk = WakewordRef::new_from_sample_files("hey javis".into(), Some(0.5), Some(0.2), wav_paths, 16)?;
rp.add_wakeword_ref("hey javis", wk)?;
let frame: Vec<f32> = /* rp.get_samples_per_frame() samples */;
if let Some(d) = rp.process_samples(frame) { println!("{}", d.name); }
```

---

## Part 1c. Recommendation for "Hey Javis"

1. **Primary: sherpa-onnx KWS** (zipformer GigaSpeech 3.3M, streaming, no training step). It is a small model, runs on CPU, and avoids a personal enrollment step. Use the raw FFI loop above, not `KeywordSpot::extract_keyword`. Tokenize `hey javis` offline using the model's `tokens.txt`. Tune `keywords_threshold` (`#`) and `keywords_score` (`:`) on the user's own recordings. Note the false-accept risk: "Javis" is close to "Jarvis" and similar names. Test before shipping.
2. **Fallback: rustpotter** with 5 to 8 user samples. Good UX (enrollment), but **not buildable** against current crates here. Revisit only after its candle dependency is fixed or pinned to a working version.

Both options are unverified for accent robustness. Test with the user's voice before deciding.

---

## Part 2. Siri-like HUD overlay (tao 0.38, macOS)

### What tao 0.38 provides (source: `tao-0.38.0/src/window.rs`, `src/platform_impl/macos/`)

| Need | tao 0.38 API | Notes |
|---|---|---|
| Borderless | `WindowBuilder::with_decorations(false)` (`window.rs:498`), `Window::set_decorations` | Verified |
| Transparent | `WindowBuilder::with_transparent(true)` (`window.rs:487`) | Window is clear, but pixels need alpha from the drawing layer (see softbuffer limit) |
| Always on top | `with_always_on_top(true)` (`window.rs:521`), `set_always_on_top` (`window.rs:1126`) | Floating window level |
| All Spaces | `with_visible_on_all_workspaces(true)` (`window.rs:594`), `set_visible_on_all_workspaces` (`window.rs:1236`) | Sets `CanJoinAllSpaces` |
| No focus | `with_focusable(false)` (`window.rs:572`), `set_focusable` (`window.rs:876`) | Sets `canBecomeKeyWindow` and `canBecomeMainWindow` to false (`platform_impl/macos/window.rs:71-78`). Does **not** set a non-activating panel style. |
| Ignore clicks | `Window::set_ignore_cursor_events(bool) -> Result<(), ExternalError>` (`window.rs:1340`) | Whole-window only. Orb-only clicks need hit-testing: poll `cursor_position()` (`window.rs:1350`) and toggle the flag. |
| Accessory app (no Dock, less activation) | `EventLoopExtMacOS::set_activation_policy(ActivationPolicy::Accessory)` (`src/platform/macos.rs:317`) | Safe API |

Notes on focus: tao has no NSPanel or `NSWindowStyleMaskNonactivatingPanel` option. "Doesn't steal focus" is therefore only partly met. Clicking the window may still activate the app. Full non-activation needs `objc2-app-kit` calls (unsafe) on the NSWindow. I did not verify this path.

### softbuffer and raw-window-handle versions

- softbuffer **0.4.8** (latest, crates index). It depends on `raw-window-handle 0.6`. tao 0.38 defaults to `rwh_06`. **Compatible.** `cargo check` passed.
- **Transparency limit:** softbuffer's macOS backend (`softbuffer-0.4.8/src/backends/cg.rs:323-327`) uses `CGImageAlphaInfo::NoneSkipFirst`. The alpha byte is ignored, so the window renders **opaque**. The semi-transparent circle will sit on a black square. Per-pixel alpha on macOS needs a different surface: an NSView/CALayer bitmap with premultiplied ARGB (unsafe objc2 calls), or a wgpu surface with a PreMultiplied alpha mode (heavy).

### tiny-skia, text

- `tiny-skia 0.12.0` (crates index). Renders premultiplied RGBA. Works for the orb.
- Text: `fontdue 0.9.5` or `ab_glyph 0.2.32` (both on crates index). Not compiled here.

### Snippet (compiles with `cargo check --release`)

`src/overlay.rs`, key parts:

```rust
let window = Rc::new(WindowBuilder::new()
    .with_inner_size(LogicalSize::new(360.0, 120.0))
    .with_decorations(false)
    .with_transparent(true)
    .with_always_on_top(true)
    .with_visible_on_all_workspaces(true)
    .with_focusable(false)
    .build(&event_loop)?);
window.set_ignore_cursor_events(true)?;
let context = softbuffer::Context::new(window.clone())?;
let mut surface = softbuffer::Surface::new(&context, window.clone())?;
// draw: tiny_skia::Pixmap, PathBuilder::push_circle, Paint, fill_path
// copy premultiplied RGB to softbuffer 0x00RRGGBB, then buf.present()
```

Limits: the window is opaque on macOS (see above), and clicks are not yet hit-tested to the orb.

---

## Part 3. Echo-cancelled mic (VoiceProcessingIO) without unsafe code

**Answer: yes via coreaudio-rs directly, no via cpal.**

- **coreaudio-rs 0.14.2**: `IOType::VoiceProcessingIO` exists (`src/audio_unit/types.rs:464`). `AudioUnit::new` (`audio_unit/mod.rs:120`), `set_property` (`mod.rs:261`, safe wrapper over an unsafe free fn), and `set_input_callback` (`render_callback.rs:546`, safe `FnMut` closure) are public and safe to call from your code. The crate itself uses unsafe internally.
- **cpal 0.18.2**: no VoiceProcessingIO. Its macOS device code only creates `DefaultOutput` and `HalOutput` units (`cpal-0.18.2/src/host/coreaudio/macos/device.rs:234,244`).
- **Caveat (not verified against Apple docs):** VPIO's echo reference comes from its own output bus (bus 0). For AEC to work during TTS playback, the TTS audio has to go through that same unit. Playback via rodio or cpal would probably not be cancelled. This needs testing on the M2 Pro.

---

## Sources

- sherpa-rs 0.6.8 source: `~/.cargo/registry/src/*/sherpa-rs-0.6.8/src/keyword_spot.rs`, `src/lib.rs`
- sherpa-rs-sys 0.6.8 C API: `~/.cargo/registry/src/*/sherpa-rs-sys-0.6.8/sherpa-onnx/sherpa-onnx/c-api/c-api.h`, `csrc/utils.cc`, `csrc/keyword-spotter.h`
- Keyword line format: sherpa-onnx docs search result, https://k2-fsa.github.io/sherpa/onnx/kws/index.html (docs subpage with model list returned 404)
- Model archive HEAD: https://github.com/k2-fsa/sherpa-onnx/releases/download/kws-models/sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01.tar.bz2
- rustpotter 3.0.2 source and README: `~/.cargo/registry/src/*/rustpotter-3.0.2/`, https://github.com/GiviMAD/rustpotter
- tao 0.38.0 source: `~/.cargo/registry/src/*/tao-0.38.0/src/window.rs`, `src/platform_impl/macos/window.rs`, `src/platform/macos.rs`
- softbuffer 0.4.8 source: `~/.cargo/registry/src/*/softbuffer-0.4.8/src/backends/cg.rs`
- coreaudio-rs 0.14.2 and cpal 0.18.2 source: `~/.cargo/registry/src/*/coreaudio-rs-0.14.2/src/audio_unit/`, `~/.cargo/registry/src/*/cpal-0.18.2/src/host/coreaudio/macos/device.rs`
- Crate versions: crates.io index (`index.crates.io`)

## Not verified

- sherpa KWS model archive contents (not downloaded).
- Runtime behaviour of the KWS raw loop and the overlay window (cargo check only, no GUI run).
- rustpotter maintenance dates and accuracy numbers.
- VPIO echo cancellation on playback routed through other units.
- Non-activating NSPanel behaviour (needs unsafe objc2 calls).
