//! Safe RAII wrapper over the sherpa-onnx keyword-spotter C API.
//!
//! This is the only module in the crate that uses `unsafe`. `sherpa_rs::keyword_spot` cannot be
//! used for a live stream (it calls `InputFinished` on every chunk and never resets the stream
//! after a hit), so the stream loop is driven through `sherpa-rs-sys` directly.
//!
//! # Two staggered lanes
//!
//! sherpa-onnx's keyword decoder silently re-initializes a stream's encoder state whenever the
//! stream has seen more than 1.5 s of trailing blanks (the threshold is hard-coded), and again
//! every ~1.6 s for as long as the silence lasts. A phrase whose first ~0.2 s falls just before
//! such a reset loses its onset and is missed: measured with a clean synthetic "Hey Emily" at
//! 100 ms offsets, 2 of every 16 start times (12 %) failed on a single stream. The reset cannot be
//! disabled, so the spotter runs the *same* audio through two streams whose resets are offset
//! by half a period ([`STAGGER_SAMPLES`]); an onset can only fall in one lane's blind spot at a
//! time. Costs 2x the (tiny) decode CPU. Detections from either lane count; both lanes restart
//! after a hit.

#![allow(unsafe_code)] // FFI to the sherpa-onnx C API; everything unsafe is in this file.

use std::ffi::{CStr, CString};
use std::ptr::NonNull;

use sherpa_rs_sys as sys;

use crate::error::WakeError;
use crate::keywords::Tuning;
use crate::models::ModelFiles;

/// Sample rate the model expects.
pub(crate) const SAMPLE_RATE: i32 = 16_000;
/// Mel feature dimension of the model.
const FEATURE_DIM: i32 = 80;
/// Beam width of the keyword decoder.
const MAX_ACTIVE_PATHS: i32 = 4;
/// Blank frames that must follow the last piece before a match fires.
const NUM_TRAILING_BLANKS: i32 = 1;
/// sherpa's result times restart from zero at each of its silence-triggered state resets, which
/// come every ~1.6 s of blank frames (see the module docs), so a reported time can be short by
/// a whole number of these periods. Measured: a phrase after 3 s / 6 s of silence reported
/// "ended 2.0 s / 6.8 s ago" instead of 0.4 s.
const TIME_EPOCH_SECS: f64 = 1.6;
/// A keyword is reported within about a second of its last piece; a larger "ago" means the time
/// was reported against an earlier epoch and is folded back by whole epochs.
const PLAUSIBLE_AGO_SECS: f64 = 1.0;
/// Lane B starts this much audio after lane A (about half of sherpa's ~1.6 s reset period).
const STAGGER_SAMPLES: usize = 12_800;

/// The model's file paths as C strings, kept alive while a config built from them is in use.
struct CPaths {
    encoder: CString,
    decoder: CString,
    joiner: CString,
    tokens: CString,
    provider: CString,
}

fn cstr(s: &str) -> Result<CString, WakeError> {
    CString::new(s).map_err(|_| WakeError::Spotter("string contains an interior NUL byte".into()))
}

impl CPaths {
    fn new(files: &ModelFiles) -> Result<Self, WakeError> {
        let path = |p: &std::path::Path| {
            p.to_str()
                .ok_or_else(|| WakeError::Spotter(format!("non-UTF-8 path {}", p.display())))
                .and_then(cstr)
        };
        Ok(Self {
            encoder: path(&files.encoder)?,
            decoder: path(&files.decoder)?,
            joiner: path(&files.joiner)?,
            tokens: path(&files.tokens)?,
            provider: cstr("cpu")?,
        })
    }

    /// The transducer model config. Borrows `self`'s strings: it must not outlive `self`.
    fn model_config(&self) -> sys::SherpaOnnxOnlineModelConfig {
        // SAFETY: `SherpaOnnxOnlineModelConfig` is a C struct made of integers and (nullable)
        // pointers, for which the all-zero bit pattern is valid ("unset"); sherpa-onnx treats
        // zeroed members as absent. The fields we need are filled in below.
        let mut model: sys::SherpaOnnxOnlineModelConfig = unsafe { std::mem::zeroed() };
        model.transducer.encoder = self.encoder.as_ptr();
        model.transducer.decoder = self.decoder.as_ptr();
        model.transducer.joiner = self.joiner.as_ptr();
        model.tokens = self.tokens.as_ptr();
        model.provider = self.provider.as_ptr();
        model.num_threads = 1;
        model.debug = 0;
        model
    }
}

/// A keyword that fired.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Hit {
    /// The `@label` of the keyword line that matched.
    pub label: String,
    /// How many seconds before the end of the audio fed so far the keyword's last token was
    /// emitted: an estimate of how long ago the phrase ended (the detection itself waits for a
    /// trailing blank, so it comes later), if sherpa reported a time.
    pub ended_secs_ago: Option<f64>,
}

type RawStream = NonNull<sys::SherpaOnnxOnlineStream>;

/// A keyword spotter plus its continuous input streams (see the module docs).
///
/// Created from a model, a keywords buffer and tuning; fed with 16 kHz mono `f32`; destroyed on
/// drop. The underlying objects are used from one thread at a time, so the type is `Send` (it may
/// move to the detector thread) but deliberately not `Sync`.
pub(crate) struct Spotter {
    spotter: NonNull<sys::SherpaOnnxKeywordSpotter>,
    /// Lane A: always present.
    lane_a: RawStream,
    /// Lane B: absent until [`STAGGER_SAMPLES`] of audio have passed since the last (re)start.
    lane_b: Option<RawStream>,
    /// Audio still to arrive before lane B is created.
    b_delay_left: usize,
    /// Samples fed since construction or the last reset.
    fed: u64,
    /// Value of `fed` when lane B was created (lane B's clock starts there).
    b_origin: u64,
}

// SAFETY: the spotter and streams are plain heap objects owned exclusively by this struct (the
// C API keeps no thread-local state and no pointers back to the creating thread). Moving the
// owner to another thread is therefore sound. `Sync` is intentionally not implemented because
// every method that touches a stream takes `&mut self`.
unsafe impl Send for Spotter {}

impl Spotter {
    /// Load the model and compile `keywords` (the contents of a sherpa keywords file).
    pub(crate) fn new(
        files: &ModelFiles,
        keywords: &str,
        tuning: Tuning,
    ) -> Result<Self, WakeError> {
        let paths = CPaths::new(files)?;
        let keywords = cstr(keywords)?;
        let model = paths.model_config();

        // SAFETY: all-zero is a valid "unset" config for this C struct (integers and nullable
        // pointers); the fields we need are set below.
        let mut config: sys::SherpaOnnxKeywordSpotterConfig = unsafe { std::mem::zeroed() };
        config.feat_config = sys::SherpaOnnxFeatureConfig {
            sample_rate: SAMPLE_RATE,
            feature_dim: FEATURE_DIM,
        };
        config.model_config = model;
        config.max_active_paths = MAX_ACTIVE_PATHS;
        config.num_trailing_blanks = NUM_TRAILING_BLANKS;
        config.keywords_score = tuning.boost;
        config.keywords_threshold = tuning.threshold;
        config.keywords_buf = keywords.as_ptr();
        config.keywords_buf_size = i32::try_from(keywords.as_bytes().len())
            .map_err(|_| WakeError::Spotter("keywords buffer too large".into()))?;

        // SAFETY: `config` and every C string it points to (`paths`, `keywords`) are alive until
        // after this call returns; sherpa-onnx copies what it needs during creation and does
        // not retain the pointers.
        let spotter = unsafe { sys::SherpaOnnxCreateKeywordSpotter(&config) };
        let spotter = NonNull::new(spotter.cast_mut())
            .ok_or_else(|| WakeError::Spotter("could not create the keyword spotter".into()))?;

        let Some(lane_a) = Self::create_stream(spotter) else {
            // SAFETY: `spotter` is valid and not used again after this.
            unsafe { sys::SherpaOnnxDestroyKeywordSpotter(spotter.as_ptr()) };
            return Err(WakeError::Spotter(
                "could not create the keyword stream".into(),
            ));
        };
        Ok(Self {
            spotter,
            lane_a,
            lane_b: None,
            b_delay_left: STAGGER_SAMPLES,
            fed: 0,
            b_origin: 0,
        })
    }

    fn create_stream(spotter: NonNull<sys::SherpaOnnxKeywordSpotter>) -> Option<RawStream> {
        // SAFETY: `spotter` is a valid, live spotter pointer.
        let stream = unsafe { sys::SherpaOnnxCreateKeywordStream(spotter.as_ptr()) };
        NonNull::new(stream.cast_mut())
    }

    /// Feed 16 kHz mono samples and decode everything that became ready. Returns the keyword
    /// that fired, if any. On a hit every stream is replaced by a fresh one immediately and
    /// decoding stops, so any frames still pending are dropped with the old streams.
    pub(crate) fn process(&mut self, samples: &[f32]) -> Option<Hit> {
        self.feed(self.lane_a, samples);
        self.fed += samples.len() as u64;
        match self.lane_b {
            Some(b) => self.feed(b, samples),
            None => {
                self.b_delay_left = self.b_delay_left.saturating_sub(samples.len());
                if self.b_delay_left == 0 {
                    self.lane_b = Self::create_stream(self.spotter);
                    self.b_origin = self.fed;
                }
            }
        }
        // Each lane's result times are relative to when that lane's stream was created.
        let lanes = [(Some(self.lane_a), 0), (self.lane_b, self.b_origin)];
        for (stream, origin) in lanes {
            let Some(stream) = stream else { continue };
            if let Some((label, last_token_secs)) = self.decode_ready(stream) {
                let fed_secs = self.fed as f64 / f64::from(SAMPLE_RATE);
                let ended_secs_ago = last_token_secs
                    .map(|t| fed_secs - (origin as f64 / f64::from(SAMPLE_RATE) + f64::from(t)))
                    .filter(|ago| ago.is_finite())
                    .map(|ago| {
                        let ago = ago.max(0.0);
                        if ago > PLAUSIBLE_AGO_SECS {
                            ago.rem_euclid(TIME_EPOCH_SECS)
                        } else {
                            ago
                        }
                    });
                self.reset();
                return Some(Hit {
                    label,
                    ended_secs_ago,
                });
            }
        }
        None
    }

    fn feed(&self, stream: RawStream, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let n = i32::try_from(samples.len()).unwrap_or(i32::MAX);
        // SAFETY: `stream` is a live stream of this spotter; `samples` is a live slice of at
        // least `n` floats and sherpa-onnx copies the data before returning.
        unsafe {
            sys::SherpaOnnxOnlineStreamAcceptWaveform(
                stream.as_ptr(),
                SAMPLE_RATE,
                samples.as_ptr(),
                n,
            );
        }
    }

    /// Decode all ready frames of `stream`; returns a keyword as soon as one fires.
    fn decode_ready(&self, stream: RawStream) -> Option<(String, Option<f32>)> {
        // SAFETY (calls in the loop): `spotter` and `stream` are valid and only used from this
        // thread (`&self` methods are reachable only through `&mut Spotter`). `Decode` is only
        // called while `IsReady` returned 1, as the C API demands.
        while unsafe { sys::SherpaOnnxIsKeywordStreamReady(self.spotter.as_ptr(), stream.as_ptr()) }
            == 1
        {
            unsafe { sys::SherpaOnnxDecodeKeywordStream(self.spotter.as_ptr(), stream.as_ptr()) };
            if let Some(hit) = self.take_result(stream) {
                return Some(hit);
            }
        }
        None
    }

    /// Forget all audio and decoder state: replace the streams with fresh ones (lane B restarts
    /// [`STAGGER_SAMPLES`] later).
    ///
    /// `SherpaOnnxResetKeywordStream` only re-initializes the decoder and encoder states: the
    /// stream keeps its feature extractor (and a running frame counter) forever. A new stream
    /// starts from a genuinely clean slate.
    pub(crate) fn reset(&mut self) {
        if let Some(b) = self.lane_b.take() {
            // SAFETY: `b` was created by `create_stream`, is owned by us and `take()` removed it
            // from `self`, so it is destroyed exactly once.
            unsafe { sys::SherpaOnnxDestroyOnlineStream(b.as_ptr()) };
        }
        self.b_delay_left = STAGGER_SAMPLES;
        self.fed = 0;
        self.b_origin = 0;
        match Self::create_stream(self.spotter) {
            Some(fresh) => {
                // SAFETY: the old lane A stream is owned by us and replaced right after, so it
                // is destroyed exactly once and never used again.
                unsafe { sys::SherpaOnnxDestroyOnlineStream(self.lane_a.as_ptr()) };
                self.lane_a = fresh;
            }
            None => {
                // Allocation failure: fall back to the in-place reset of the existing stream.
                // SAFETY: both pointers are valid.
                unsafe {
                    sys::SherpaOnnxResetKeywordStream(self.spotter.as_ptr(), self.lane_a.as_ptr());
                }
            }
        }
    }

    /// The current non-empty keyword result of `stream` (label, time of its last token), if any.
    fn take_result(&self, stream: RawStream) -> Option<(String, Option<f32>)> {
        // SAFETY: `spotter` and `stream` are valid. The returned result (when non-null) is
        // owned by us until `SherpaOnnxDestroyKeywordResult`; its `keyword` member is a valid
        // NUL-terminated string (or null) and `timestamps` (when non-null) points at `count`
        // floats, both for that lifetime, and we copy what we need out before freeing.
        unsafe {
            let result = sys::SherpaOnnxGetKeywordResult(self.spotter.as_ptr(), stream.as_ptr());
            if result.is_null() {
                return None;
            }
            let keyword_ptr = (*result).keyword;
            let keyword = if keyword_ptr.is_null() {
                None
            } else {
                let s = CStr::from_ptr(keyword_ptr)
                    .to_string_lossy()
                    .trim()
                    .to_owned();
                (!s.is_empty()).then_some(s)
            };
            let count = usize::try_from((*result).count).unwrap_or(0);
            let timestamps = (*result).timestamps;
            let last = (count > 0 && !timestamps.is_null()).then(|| *timestamps.add(count - 1));
            sys::SherpaOnnxDestroyKeywordResult(result);
            keyword.map(|k| (k, last))
        }
    }
}

impl Drop for Spotter {
    fn drop(&mut self) {
        // SAFETY: every pointer was created by the matching `Create*` call, is owned exclusively
        // by `self` and is destroyed exactly once here, streams before the spotter (a stream
        // references the spotter's model state).
        unsafe {
            if let Some(b) = self.lane_b.take() {
                sys::SherpaOnnxDestroyOnlineStream(b.as_ptr());
            }
            sys::SherpaOnnxDestroyOnlineStream(self.lane_a.as_ptr());
            sys::SherpaOnnxDestroyKeywordSpotter(self.spotter.as_ptr());
        }
    }
}

/// A plain streaming recognizer over the same transducer, for decoding what was said (used to
/// calibrate the wake word to a voice).
pub(crate) struct Recognizer {
    recognizer: NonNull<sys::SherpaOnnxOnlineRecognizer>,
}

// SAFETY: same reasoning as for `Spotter`: exclusively owned heap objects, no thread-affine
// state, `&mut self` for every use.
unsafe impl Send for Recognizer {}

/// What the recognizer heard.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Transcript {
    /// BPE tokens as in `tokens.txt` (word starts carry the `▁` marker).
    pub tokens: Vec<String>,
}

impl Recognizer {
    /// Load the model with greedy decoding and no endpointing.
    pub(crate) fn new(files: &ModelFiles) -> Result<Self, WakeError> {
        let paths = CPaths::new(files)?;
        let method = cstr("greedy_search")?;
        // SAFETY: all-zero is a valid "unset" config for this C struct (integers and nullable
        // pointers); the fields we need are set below.
        let mut config: sys::SherpaOnnxOnlineRecognizerConfig = unsafe { std::mem::zeroed() };
        config.feat_config = sys::SherpaOnnxFeatureConfig {
            sample_rate: SAMPLE_RATE,
            feature_dim: FEATURE_DIM,
        };
        config.model_config = paths.model_config();
        config.decoding_method = method.as_ptr();
        config.max_active_paths = MAX_ACTIVE_PATHS;
        config.enable_endpoint = 0;
        // SAFETY: `config` and the C strings it points to (`paths`, `method`) outlive the call;
        // sherpa-onnx copies what it needs during creation.
        let recognizer = unsafe { sys::SherpaOnnxCreateOnlineRecognizer(&config) };
        NonNull::new(recognizer.cast_mut())
            .map(|recognizer| Self { recognizer })
            .ok_or_else(|| WakeError::Spotter("could not create the recognizer".into()))
    }

    /// Transcribe one whole clip (16 kHz mono). Silence is added around it so the decoder has
    /// context before the speech and can flush the last piece.
    pub(crate) fn transcribe(&mut self, samples: &[f32]) -> Result<Transcript, WakeError> {
        let lead = vec![0.0f32; SAMPLE_RATE as usize / 2];
        let tail = vec![0.0f32; SAMPLE_RATE as usize];
        // SAFETY (whole block): `recognizer` is valid; the stream is created, used and destroyed
        // here only; `Decode` is only called while `IsReady` returned 1; the result (when
        // non-null) is owned by us until destroyed and its `tokens_arr` holds `count` valid
        // NUL-terminated strings (or null) for that lifetime, copied out before freeing.
        unsafe {
            let stream = sys::SherpaOnnxCreateOnlineStream(self.recognizer.as_ptr());
            let stream = NonNull::new(stream.cast_mut()).ok_or_else(|| {
                WakeError::Spotter("could not create the recognizer stream".into())
            })?;
            for part in [&lead[..], samples, &tail[..]] {
                if part.is_empty() {
                    continue;
                }
                let n = i32::try_from(part.len())
                    .map_err(|_| WakeError::Spotter("clip too long".into()))?;
                sys::SherpaOnnxOnlineStreamAcceptWaveform(
                    stream.as_ptr(),
                    SAMPLE_RATE,
                    part.as_ptr(),
                    n,
                );
            }
            sys::SherpaOnnxOnlineStreamInputFinished(stream.as_ptr());
            while sys::SherpaOnnxIsOnlineStreamReady(self.recognizer.as_ptr(), stream.as_ptr()) == 1
            {
                sys::SherpaOnnxDecodeOnlineStream(self.recognizer.as_ptr(), stream.as_ptr());
            }
            let mut tokens = Vec::new();
            let result =
                sys::SherpaOnnxGetOnlineStreamResult(self.recognizer.as_ptr(), stream.as_ptr());
            if !result.is_null() {
                let count = usize::try_from((*result).count).unwrap_or(0);
                let arr = (*result).tokens_arr;
                if !arr.is_null() {
                    for i in 0..count {
                        let p = *arr.add(i);
                        if !p.is_null() {
                            // sherpa turns the word-start marker `▁` into a plain space when it
                            // reads the symbol table; turn it back so tokens match tokens.txt.
                            let tok = CStr::from_ptr(p).to_string_lossy().replace(' ', "▁");
                            tokens.push(tok);
                        }
                    }
                }
                sys::SherpaOnnxDestroyOnlineRecognizerResult(result);
            }
            sys::SherpaOnnxDestroyOnlineStream(stream.as_ptr());
            Ok(Transcript { tokens })
        }
    }
}

impl Drop for Recognizer {
    fn drop(&mut self) {
        // SAFETY: created by `SherpaOnnxCreateOnlineRecognizer`, owned exclusively by `self`
        // and destroyed exactly once here (all its streams were destroyed in `transcribe`).
        unsafe { sys::SherpaOnnxDestroyOnlineRecognizer(self.recognizer.as_ptr()) };
    }
}
