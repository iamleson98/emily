# Audio crate reference (macOS, Rust 1.100, verified 2026-11-26)

All snippets compile under `cargo check` in `/private/tmp/claude-501/-Users-leminh-Library-Application-Support-Claude-scratch-workspaces-fb546c0c-144f-48a7-a1ab-380a89e8a01f-a05515be-7971-4ff1-8d39-cac9492a20fe-scratch-2026-11-26-2c0bb1/1441d9cb-4b32-4bc2-b510-05ce78d87895/scratchpad/research-audio` (scratch crate, edition 2024, no warnings besides dead-code suppression). Nothing was run against a microphone or speaker.

## Cargo.toml

```toml
[dependencies]
cpal = "0.18.2"
rodio = "0.23.0"        # default features; includes the default output stream
rubato = "5.1.0"        # re-exports audioadapter_buffers; no extra dep needed
earshot = "1.2.2"       # VAD option A (pure Rust, no native deps)
voice_activity_detector = "0.2.1"  # VAD option B (Silero via ort)
```

No feature flags were required for these snippets.

---

## 1. cpal 0.18.2

Verified items: `cpal::default_host()`, `HostTrait::default_input_device/default_output_device`, `DeviceTrait::default_input_config/default_output_config` (returns `SupportedStreamConfig`), `build_input_stream::<T>(config, data_cb, err_cb, timeout: Option<Duration>)`, `StreamTrait::play/pause`. Config sample rate and channels are `u32` / `u16`.

```rust
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{InputCallbackInfo, SampleFormat, Stream, SupportedStreamConfig};
use std::error::Error;

/// Default input device + its default config (sample format, channels, rate).
pub fn default_input() -> Result<(cpal::Device, SupportedStreamConfig), Box<dyn Error>> {
    let host = cpal::default_host();
    let dev = host.default_input_device().ok_or("no default input device")?;
    let cfg = dev.default_input_config()?;
    Ok((dev, cfg))
}

/// Default output device + its default config.
pub fn default_output() -> Result<(cpal::Device, SupportedStreamConfig), Box<dyn Error>> {
    let host = cpal::default_host();
    let dev = host.default_output_device().ok_or("no default output device")?;
    let cfg = dev.default_output_config()?;
    Ok((dev, cfg))
}

/// Interleaved -> mono f32 in [-1, 1], generic over the sample type.
fn downmix<T: Copy + Into<f32>>(data: &[T], channels: usize, out: &mut Vec<f32>) {
    out.clear();
    out.extend(data.chunks_exact(channels).map(|frame| {
        frame.iter().map(|&s| s.into()).sum::<f32>() / channels as f32
    }));
}

/// Builds and starts an input stream that delivers mono f32 frames.
/// i16 is scaled to [-1, 1); f32 is passed through.
/// The returned Stream MUST be kept alive (dropping it stops capture).
pub fn start_input(
    dev: &cpal::Device,
    cfg: &SupportedStreamConfig,
    mut on_mono: impl FnMut(&[f32]) + Send + 'static,
) -> Result<Stream, Box<dyn Error>> {
    let channels = cfg.channels() as usize;
    let config = cfg.clone().into(); // StreamConfig
    let err_fn = |e: cpal::Error| eprintln!("input stream error: {e}");
    let mut scratch: Vec<f32> = Vec::new(); // reused; avoids per-callback allocation
    let stream = match cfg.sample_format() {
        SampleFormat::F32 => dev.build_input_stream(
            config,
            move |data: &[f32], _: &InputCallbackInfo| {
                downmix(data, channels, &mut scratch);
                on_mono(&scratch);
            },
            err_fn,
            None,
        )?,
        SampleFormat::I16 => dev.build_input_stream(
            config,
            move |data: &[i16], _: &InputCallbackInfo| {
                downmix(data, channels, &mut scratch);
                for s in scratch.iter_mut() {
                    *s /= 32768.0; // i16 -> [-1, 1)
                }
                on_mono(&scratch);
            },
            err_fn,
            None,
        )?,
        other => return Err(format!("unsupported input sample format: {other}").into()),
    };
    stream.play()?; // streams start stopped; play() begins callbacks
    Ok(stream)
}

/// Pause (keeps the stream object; `play()` resumes).
pub fn pause_input(stream: &Stream) -> Result<(), Box<dyn Error>> {
    stream.pause()?;
    Ok(())
}

#[allow(dead_code)]
fn assert_send<T: Send>() {}
const _: fn() = || {
    assert_send::<Stream>();
};
```

Gotchas:
- Streams are created stopped; call `play()`. `pause()` keeps the stream object.
- The `Stream` must stay alive; dropping it stops capture. The data callback must be `Send + 'static`.
- The callback runs on a realtime thread: avoid allocation and locks in it (the snippet reuses a scratch `Vec`).
- `build_input_stream` in 0.18 takes a fourth `timeout` argument (pass `None`).
- Match on `cfg.sample_format()`; the snippet handles F32 and I16 and errors otherwise. Add other arms if the device reports I24/I32 etc.

## 2. rodio 0.23.0

The 0.22+ API replaced `OutputStream`/`Sink` with `DeviceSinkBuilder` / `MixerDeviceSink` / `Player`. `buffer::SamplesBuffer` is the Vec-backed source. `ChannelCount` and `SampleRate` are `NonZero<u16>` / `NonZero<u32>`.

```rust
use rodio::buffer::SamplesBuffer;
use rodio::{DeviceSinkBuilder, MixerDeviceSink, Player};
use std::error::Error;
use std::num::NonZero;

/// The MixerDeviceSink owns the cpal output stream. It MUST outlive every Player
/// connected to its mixer; dropping it silences all audio.
pub fn open_output() -> Result<MixerDeviceSink, Box<dyn Error>> {
    Ok(DeviceSinkBuilder::open_default_sink()?)
}

/// Queue mono f32 samples at `sample_rate` Hz on a new Player.
pub fn play_mono(sink: &MixerDeviceSink, samples: Vec<f32>, sample_rate: u32) -> Result<Player, Box<dyn Error>> {
    let player = Player::connect_new(sink.mixer());
    let src = SamplesBuffer::new(
        NonZero::new(1u16).unwrap(),
        NonZero::new(sample_rate).unwrap(),
        samples,
    );
    player.append(src);
    Ok(player)
}

/// Interruption: drop queued audio immediately.
/// `clear()` removes all sources and pauses; call `play()` before appending again.
pub fn interrupt(player: &Player) {
    player.clear();
    // or player.stop(): empties the queue (see rodio docs)
}

pub fn wait_and_check(player: &Player) -> bool {
    player.sleep_until_end(); // blocks current thread until queue drains
    player.empty() // true when nothing left to play
}

#[allow(dead_code)]
fn assert_send<T: Send>() {}
const _: fn() = || {
    assert_send::<Player>();
    assert_send::<MixerDeviceSink>();
};
```

Gotchas:
- `MixerDeviceSink` owns the cpal output stream. Keep it alive for as long as any `Player` is used; dropping it silences everything (and prints a message unless `log_on_drop(false)`).
- `Player` is dropped-to-stop: dropping it stops its sounds unless `detach()` is called.
- `clear()` pauses the player, so call `play()` before appending again. `stop()` empties the queue (see rodio docs for the exact pause state).
- `sleep_until_end()` blocks the calling thread; do not call it on the audio/UI thread.

## 3. rubato 5.1.0

Use `Fft` (synchronous FFT resampler). `FixedSync::Both` suits whole clips; `FixedSync::Input` gives a fixed input chunk for streaming. `process_all` handles the chunk loop, the final partial chunk and trims startup delay; `process` with `Indexing::partial_len` handles a short final chunk in streaming mode. Input/output use `audioadapter` traits; `SequentialSlice` wraps a `&[f32]` mono buffer. `Resampler` requires `Send`.

```rust
use rubato::audioadapter_buffers::direct::SequentialSlice;
use rubato::{Fft, FixedSync, Indexing, Resampler};
use std::error::Error;

/// Whole in-memory clip (mono f32) -> 16 kHz. Handles the final partial chunk and trims startup delay.
pub fn resample_clip_to_16k(input: &[f32], in_rate: usize) -> Result<Vec<f32>, Box<dyn Error>> {
    let mut rs = Fft::<f32>::new(in_rate, 16_000, 1024, 1, FixedSync::Both)?;
    let adapter = SequentialSlice::new(input, 1, input.len())?;
    let out = rs.process_all(&adapter, input.len(), None)?;
    Ok(out.take_data())
}

/// Streaming resampler: fixed input chunk, `push` any length, `finish` flushes the tail.
pub struct Streamer {
    rs: Fft<f32>,
    pending: Vec<f32>,
}

impl Streamer {
    pub fn new(in_rate: usize) -> Result<Self, Box<dyn Error>> {
        Ok(Self {
            rs: Fft::<f32>::new(in_rate, 16_000, 1024, 1, FixedSync::Input)?,
            pending: Vec::new(),
        })
    }

    /// Returns resampled 16 kHz mono samples available so far.
    pub fn push(&mut self, input: &[f32]) -> Result<Vec<f32>, Box<dyn Error>> {
        self.pending.extend_from_slice(input);
        let need = self.rs.input_frames_next();
        let mut out = Vec::new();
        while self.pending.len() >= need {
            let adapter = SequentialSlice::new(&self.pending[..need], 1, need)?;
            let o = self.rs.process(&adapter, None)?;
            out.extend(o.take_data());
            self.pending.drain(..need);
        }
        Ok(out)
    }

    /// Flushes the final partial chunk by zero-padding and telling rubato how many frames are real.
    pub fn finish(&mut self) -> Result<Vec<f32>, Box<dyn Error>> {
        let n = self.pending.len();
        if n == 0 {
            return Ok(Vec::new());
        }
        let need = self.rs.input_frames_next();
        let mut padded = std::mem::take(&mut self.pending);
        padded.resize(need, 0.0);
        let adapter = SequentialSlice::new(&padded, 1, need)?;
        let idx = Indexing {
            input_offset: 0,
            output_offset: 0,
            partial_len: Some(n),
            active_channels_mask: None,
        };
        let o = self.rs.process(&adapter, Some(&idx))?;
        Ok(o.take_data())
    }
}
```

Gotchas:
- Choose `in_rate` from `cpal` (`cfg.sample_rate()`), typically 48000 or 44100. Output is fixed at 16000.
- `process_all` is simplest for a captured utterance. For live streaming, `Streamer::push` produces output in whole chunks; the last `output_delay()` frames of the filter tail are not flushed by `finish()` (feed silence after the utterance if the tail matters).
- `Fft::new` returns `Result<_, ResamplerConstructionError>`. Keep one resampler per stream (it holds filter state).
- `take_data()` returns the interleaved `Vec<f32>`; for mono that is the samples directly.

## 4. VAD: earshot 1.2.2 vs voice_activity_detector 0.2.1

| | earshot 1.2.2 | voice_activity_detector 0.2.1 |
|---|---|---|
| Model | Pure-Rust fixed-weight predictor (`DefaultPredictor`) | Silero VAD v5 ONNX, embedded via `include_bytes!` |
| Sample rate / frame | 16 kHz, exactly 256 samples (16 ms) | 16 kHz, exactly 512 samples (32 ms); 8 kHz uses 256 |
| Input | `predict_f32(&[f32])` or `predict_i16(&[i16])` | `predict(IntoIterator<Item: Sample>)`; f32 used via `.iter().copied()` |
| Output | `f32` score in [0,1] | `f32` speech probability in [0,1] |
| Stateful | yes, per `Detector` (one per stream) | yes, RNN state inside; `reset()` between utterances |
| Native deps | none | `ort` 2.0.0-rc.10 (pinned); its default `download-binaries` feature downloads ONNX Runtime at build time (tens of MB) |
| Build cost | negligible | adds ort + ort-sys + ndarray |

The `Detector` is ~8 KiB; `Detector::default_boxed()` allocates it on the heap.

```rust
use earshot::Detector;
use voice_activity_detector::VoiceActivityDetector;

/// earshot: 256 samples (16 ms) per frame at 16 kHz, f32 in [-1, 1]. Returns score in [0, 1].
pub fn earshot_score(det: &mut Detector, frame: &[f32]) -> f32 {
    det.predict_f32(frame)
}

pub fn earshot_new() -> Box<Detector> {
    Detector::default_boxed()
}

/// voice_activity_detector (Silero v5 via ort): 16 kHz requires chunk_size 512 (32 ms).
pub fn silero_new() -> Result<VoiceActivityDetector, voice_activity_detector::Error> {
    VoiceActivityDetector::builder()
        .sample_rate(16_000i64)
        .chunk_size(512usize)
        .build()
}

/// Returns speech probability in [0, 1] for one 512-sample chunk. Keep the same instance across frames (it holds RNN state).
pub fn silero_score(vad: &mut VoiceActivityDetector, chunk: &[f32]) -> f32 {
    vad.predict(chunk.iter().copied())
}

#[allow(dead_code)]
fn assert_send<T: Send>() {}
const _: fn() = || {
    assert_send::<VoiceActivityDetector>();
};
```

**Recommendation: `earshot` for end-of-utterance detection at 16 kHz.** It needs no native runtime, no model download, and runs in microseconds per 16 ms frame. Use the 16 kHz path and feed it the `rubato` output in 256-sample frames; add a hangover of several hundred ms of consecutive low-score frames to declare end-of-utterance. Caveat: I did not measure accuracy on real speech here. If false end-of-utterance events appear in noisy rooms, switch to `voice_activity_detector` (Silero), accepting the ONNX Runtime dependency.
