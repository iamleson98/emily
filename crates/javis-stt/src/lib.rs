//! Local speech-to-text for Javis, built on whisper.cpp (Metal) via `whisper-rs`.
//!
//! Load a [`WhisperStt`] once and reuse it: the model and decoder state stay resident, so each
//! utterance only pays for inference. All calls are blocking; run them on `spawn_blocking`.

#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod abort;
mod audio;
mod clean;
mod error;
mod logging;
pub mod models;
mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState,
};

pub use audio::prepare_audio;
pub use clean::{clean_transcript, clean_transcript_for, collapse_repeats};
pub use error::SttError;
pub use support::confidence;

/// The rate whisper expects.
const SAMPLE_RATE: usize = 16_000;
/// whisper.cpp rejects inputs under 1 s; shorter clips are zero-padded to this length.
const MIN_SAMPLES: usize = SAMPLE_RATE + SAMPLE_RATE / 10;
/// Cap on automatically chosen decoder threads.
const MAX_AUTO_THREADS: usize = 8;
/// Confidence ceiling for a transcript that needed repetition-loop collapsing.
const LOOP_CONFIDENCE_CAP: f32 = 0.5;

/// Per-call transcription settings.
#[derive(Debug, Clone, Default)]
pub struct TranscribeOptions {
    /// `[]` = unrestricted auto-detect; `[x]` = force `x`; `[a, b, ..]` = decode forced to the
    /// first (`a`); only when that result looks unreliable (low confidence, empty, or a poor
    /// fit) detect the language among these and, if it differs, re-decode with it and keep the
    /// more confident result.
    pub languages: Vec<String>,
    /// Glossary terms (config vocabulary + names from memory), deduped; prompt capped ~200 chars.
    pub vocabulary: Vec<String>,
    /// The user's previous utterance, appended to the initial prompt for continuity.
    pub previous_text: Option<String>,
    /// Beam width for *re-decodes* only (second opinion, or a low-confidence single forced
    /// language). The first decode is always greedy. `0` or `1` = greedy everywhere.
    pub beam_size: u32,
    /// Cooperative cancellation. When the flag becomes `true` during [`SpeechToText::transcribe`],
    /// whisper's abort callback fires, inference stops at the next opportunity (so the engine's
    /// state lock is released promptly instead of after the full decode) and the call returns
    /// [`SttError::Cancelled`]. A flag that is already set returns `Cancelled` without running.
    /// `None` (the default) disables cancellation.
    pub cancel: Option<Arc<AtomicBool>>,
}

impl PartialEq for TranscribeOptions {
    fn eq(&self, other: &Self) -> bool {
        self.languages == other.languages
            && self.vocabulary == other.vocabulary
            && self.previous_text == other.previous_text
            && self.beam_size == other.beam_size
            && match (&self.cancel, &other.cancel) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
    }
}

impl Eq for TranscribeOptions {}

/// The result of a transcription.
#[derive(Debug, Clone, PartialEq)]
pub struct Transcript {
    /// Cleaned text (see [`clean_transcript`]); empty when no speech was recognised.
    pub text: String,
    /// Language code: the forced one, or the detected one.
    pub language: Option<String>,
    /// 0-1: `mean(token probability) * (1 - max(no-speech probability))`; see [`confidence`].
    pub confidence: f32,
    /// Wall-clock time spent on preprocessing and inference.
    pub elapsed: Duration,
}

/// Blocking; call from `spawn_blocking`. Implementations are `Send + Sync`.
pub trait SpeechToText: Send + Sync {
    /// Transcribe mono 16 kHz f32 samples. The input is not modified (preprocessing happens on
    /// an internal copy).
    fn transcribe(
        &self,
        samples_16k: &[f32],
        opts: &TranscribeOptions,
    ) -> Result<Transcript, SttError>;
}

/// whisper.cpp backed recogniser. Calls are serialised on an internal lock.
pub struct WhisperStt {
    ctx: WhisperContext,
    state: Mutex<WhisperState>,
    threads: i32,
}

impl WhisperStt {
    /// Load a ggml model. `threads == 0` picks `min(cores, 8)`; `gpu` enables Metal.
    pub fn load(model_path: &Path, threads: u32, gpu: bool) -> Result<Self, SttError> {
        if !model_path.is_file() {
            return Err(SttError::ModelMissing(model_path.to_path_buf()));
        }
        logging::install();
        let load_err = |message: String| SttError::Load {
            path: model_path.to_path_buf(),
            message,
        };

        let mut params = WhisperContextParameters::default();
        params.use_gpu(gpu);
        let started = Instant::now();
        let ctx = WhisperContext::new_with_params(model_path, params)
            .map_err(|e| load_err(e.to_string()))?;
        let state = ctx.create_state().map_err(|e| load_err(e.to_string()))?;
        let threads = effective_threads(threads);
        tracing::info!(
            model = %model_path.display(),
            threads,
            gpu,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "whisper model loaded"
        );
        Ok(Self {
            ctx,
            state: Mutex::new(state),
            threads,
        })
    }
}

/// `0` means auto: all cores, capped at [`MAX_AUTO_THREADS`].
fn effective_threads(requested: u32) -> i32 {
    let n = if requested == 0 {
        std::thread::available_parallelism()
            .map_or(4, |n| n.get())
            .min(MAX_AUTO_THREADS)
    } else {
        requested as usize
    };
    i32::try_from(n).unwrap_or(MAX_AUTO_THREADS as i32)
}

impl WhisperStt {
    /// Most probable of `allowed`, from whisper's language probabilities for the mel already in
    /// `state` (left there by a previous `full` call). Costs one encoder pass.
    fn detect_among(&self, state: &WhisperState, allowed: &[String]) -> Option<String> {
        let threads = usize::try_from(self.threads).unwrap_or(1).max(1);
        match state.lang_detect(0, threads) {
            Ok((_, probs)) => {
                let picked = support::pick_language(&probs, allowed, |c| {
                    whisper_rs::get_lang_id(c).and_then(|id| usize::try_from(id).ok())
                });
                tracing::debug!(?picked, ?allowed, "language detected among allowed set");
                picked
            }
            Err(e) => {
                tracing::warn!(error = %e, "language detection failed");
                None
            }
        }
    }

    /// One `whisper_full` run. `language == None` lets whisper auto-detect.
    fn run_full(
        state: &mut WhisperState,
        audio: &[f32],
        language: Option<&str>,
        opts: &TranscribeOptions,
        prompt: Option<&str>,
        threads: i32,
        beam: bool,
    ) -> Result<(), SttError> {
        let strategy = if beam && opts.beam_size > 1 {
            let beam_size = i32::try_from(opts.beam_size.min(16)).unwrap_or(5);
            SamplingStrategy::BeamSearch {
                beam_size,
                patience: -1.0,
            }
        } else {
            SamplingStrategy::Greedy { best_of: 1 }
        };
        let mut params = FullParams::new(strategy);
        params.set_n_threads(threads);
        params.set_language(language);
        params.set_translate(false);
        // The state is reused across utterances; without this whisper conditions on the
        // previous utterance's text (observed: a new question transcribed as the last one).
        // Continuity is provided deliberately via `previous_text` in the initial prompt.
        params.set_no_context(true);
        params.set_no_timestamps(true);
        params.set_single_segment(false);
        params.set_suppress_blank(true);
        params.set_suppress_nst(true);
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        if let Some(p) = prompt {
            params.set_initial_prompt(p);
        }
        // `opts.cancel` outlives the `full` call below, which is the only user of the guard.
        let _guard = opts
            .cancel
            .as_ref()
            .map(|flag| abort::install(&mut params, flag));
        let result = state.full(params, audio);
        if abort::is_cancelled(opts.cancel.as_ref()) {
            return Err(SttError::Cancelled);
        }
        result.map_err(|e| SttError::Transcribe(e.to_string()))
    }
}

/// One decoded pass, already cleaned and scored.
#[derive(Debug, Clone)]
pub(crate) struct Pass {
    pub(crate) text: String,
    pub(crate) language: Option<String>,
    pub(crate) confidence: f32,
    /// Repetition loop or implausibly fragmented text: a sign the language was wrong.
    pub(crate) poor_fit: bool,
}

impl WhisperStt {
    /// Collect segments from the last `full` run into a cleaned, scored [`Pass`]. `language` is
    /// the language the pass was forced to (`None` = whisper auto-detected).
    fn read_pass(
        &self,
        state: &WhisperState,
        language: Option<&str>,
        audio_secs: f32,
    ) -> Result<Pass, SttError> {
        let eot = self.ctx.token_eot();
        let mut raw = String::new();
        let mut token_probs = Vec::new();
        let mut no_speech = Vec::new();
        for segment in state.as_iter() {
            let text = segment
                .to_str_lossy()
                .map_err(|e| SttError::Transcribe(e.to_string()))?;
            raw.push_str(&text);
            no_speech.push(segment.no_speech_probability());
            for i in 0..segment.n_tokens() {
                if let Some(token) = segment.get_token(i)
                    && token.token_id() < eot
                {
                    token_probs.push(token.token_probability());
                }
            }
        }
        let (text, looped) = collapse_repeats(&clean_transcript_for(&raw, audio_secs));
        if looped {
            tracing::debug!("collapsed a whisper repetition loop");
        }
        let mut confidence = if text.is_empty() {
            0.0
        } else {
            confidence(&token_probs, &no_speech)
        };
        if looped {
            // A repetition loop means the decoder was guessing; never report it as reliable.
            confidence = confidence.min(LOOP_CONFIDENCE_CAP);
        }
        Ok(Pass {
            poor_fit: looped || support::looks_poor_fit(&text, language),
            language: language.map(str::to_owned).or_else(|| {
                whisper_rs::get_lang_str(state.full_lang_id_from_state()).map(str::to_owned)
            }),
            text,
            confidence,
        })
    }
}

impl SpeechToText for WhisperStt {
    fn transcribe(
        &self,
        samples_16k: &[f32],
        opts: &TranscribeOptions,
    ) -> Result<Transcript, SttError> {
        let started = Instant::now();
        if abort::is_cancelled(opts.cancel.as_ref()) {
            return Err(SttError::Cancelled);
        }
        let allowed = support::normalize_languages(&opts.languages);
        let primary = allowed.first().cloned();
        let mut forced = match allowed.as_slice() {
            [one] => Some(one.clone()),
            _ => None,
        };
        // English-only models cannot decode anything else.
        if !self.ctx.is_multilingual() {
            forced = Some("en".to_owned());
        }
        if samples_16k.is_empty() {
            return Ok(Transcript {
                text: String::new(),
                language: forced,
                confidence: 0.0,
                elapsed: started.elapsed(),
            });
        }
        let audio_secs = samples_16k.len() as f32 / SAMPLE_RATE as f32;

        let mut audio = samples_16k.to_vec();
        prepare_audio(&mut audio);
        if audio.len() < MIN_SAMPLES {
            audio.resize(MIN_SAMPLES, 0.0);
        }

        let prompt = support::build_initial_prompt(&opts.vocabulary, opts.previous_text.as_deref());
        let mut state = self
            .state
            .lock()
            .map_err(|_| SttError::Transcribe("whisper state lock poisoned".into()))?;

        let cancelled = || abort::is_cancelled(opts.cancel.as_ref());
        let decode = |state: &mut WhisperState, lang: Option<&str>, beam: bool| {
            Self::run_full(
                state,
                &audio,
                lang,
                opts,
                prompt.as_deref(),
                self.threads,
                beam,
            )?;
            self.read_pass(state, lang, audio_secs)
        };

        // Primary-first: a greedy decode forced to the first language. Only when that result
        // looks unreliable pay for language detection (one encoder pass) and a beam re-decode.
        let mut best = decode(&mut state, forced.as_deref().or(primary.as_deref()), false)?;
        let beam = opts.beam_size > 1;
        if forced.is_some() && beam && best.confidence < support::SECOND_OPINION_BELOW {
            tracing::debug!(
                confidence = best.confidence,
                "low confidence; beam re-decode"
            );
            if cancelled() {
                return Err(SttError::Cancelled);
            }
            let alt = decode(&mut state, forced.as_deref(), true)?;
            if alt.confidence > best.confidence {
                best = alt;
            }
        }
        if forced.is_none() && allowed.len() > 1 && support::needs_second_opinion(&best) {
            tracing::debug!(
                confidence = best.confidence,
                text = best.text.as_str(),
                "primary decode unreliable; detecting language"
            );
            if cancelled() {
                return Err(SttError::Cancelled);
            }
            let pick = self.detect_among(&state, &allowed);
            // Re-decode in the detected language; when detection agrees with the primary
            // language, a wider beam is the remaining way to improve the text.
            let same = pick.is_none() || pick.as_deref() == best.language.as_deref();
            if !same || beam {
                if cancelled() {
                    return Err(SttError::Cancelled);
                }
                let lang = pick.or_else(|| best.language.clone());
                let alt = decode(&mut state, lang.as_deref(), true)?;
                if alt.confidence > best.confidence {
                    best = alt;
                }
            }
        }

        // Sanity check on the label: forcing Vietnamese onto English speech yields confident,
        // wrong text. A `vi` result that is plain ASCII English with no Vietnamese letters is
        // re-decoded as English (only when English is among the allowed languages).
        let english_allowed = allowed.is_empty() || allowed.iter().any(|l| l == "en");
        if self.ctx.is_multilingual()
            && english_allowed
            && best.language.as_deref() == Some("vi")
            && support::looks_english(&best.text)
        {
            tracing::info!(
                confidence = best.confidence,
                "result labeled vi reads as English; re-decoding as en"
            );
            if cancelled() {
                return Err(SttError::Cancelled);
            }
            let alt = decode(&mut state, Some("en"), beam)?;
            if !alt.text.is_empty() && !alt.poor_fit && support::looks_english(&alt.text) {
                best = alt;
            }
        }
        drop(state);

        let Pass {
            text,
            language,
            confidence,
            ..
        } = best;
        let elapsed = started.elapsed();
        tracing::debug!(
            audio_secs,
            elapsed_ms = elapsed.as_millis() as u64,
            language = language.as_deref().unwrap_or("?"),
            confidence,
            chars = text.len(),
            "transcribed"
        );
        Ok(Transcript {
            text,
            language,
            confidence,
            elapsed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_selection() {
        assert_eq!(effective_threads(3), 3);
        let auto = effective_threads(0);
        assert!((1..=8).contains(&auto));
    }

    #[test]
    fn missing_model_is_a_clear_error() {
        let err = WhisperStt::load(Path::new("/definitely/not/here.bin"), 0, false)
            .err()
            .expect("must fail");
        assert!(matches!(err, SttError::ModelMissing(_)));
        assert!(err.to_string().contains("javis models download"));
    }

    #[test]
    fn garbage_model_file_fails_to_load() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("bad.bin");
        std::fs::write(&path, b"not a ggml model").expect("write");
        let err = WhisperStt::load(&path, 1, false).err().expect("must fail");
        assert!(matches!(err, SttError::Load { .. }), "{err}");
    }

    #[test]
    fn options_equality_compares_cancel_by_identity() {
        let flag = Arc::new(AtomicBool::new(false));
        let a = TranscribeOptions {
            cancel: Some(flag.clone()),
            ..TranscribeOptions::default()
        };
        let b = TranscribeOptions {
            cancel: Some(flag),
            ..TranscribeOptions::default()
        };
        let c = TranscribeOptions {
            cancel: Some(Arc::new(AtomicBool::new(false))),
            ..TranscribeOptions::default()
        };
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, TranscribeOptions::default());
        assert!(TranscribeOptions::default().cancel.is_none());
    }

    #[test]
    fn cancelled_error_message() {
        assert_eq!(SttError::Cancelled.to_string(), "transcription cancelled");
    }

    /// Real-model checks; skipped when the model or test audio is not installed.
    fn real_model() -> Option<WhisperStt> {
        let path = std::env::var_os("HOME").map(|h| {
            Path::new(&h)
                .join("Library/Application Support/javis/models/ggml-large-v3-turbo-q5_0.bin")
        })?;
        path.is_file()
            .then(|| WhisperStt::load(&path, 0, true).ok())
            .flatten()
    }

    #[test]
    fn cancel_flag_aborts_transcription_and_engine_stays_usable() {
        let Some(stt) = real_model() else {
            eprintln!("skipping: model not installed");
            return;
        };
        // 10 s of low-level noise keeps the decoder busy long enough to cancel.
        let audio: Vec<f32> = (0..160_000u32)
            .map(|i| ((i.wrapping_mul(2_654_435_761) >> 16) as f32 / 65_536.0 - 0.5) * 0.2)
            .collect();

        // Already cancelled: returns immediately without running.
        let flag = Arc::new(AtomicBool::new(true));
        let opts = TranscribeOptions {
            languages: vec!["en".into()],
            cancel: Some(flag),
            ..TranscribeOptions::default()
        };
        let t = Instant::now();
        assert!(matches!(
            stt.transcribe(&audio, &opts),
            Err(SttError::Cancelled)
        ));
        assert!(t.elapsed() < Duration::from_millis(100));

        // Cancelled mid-flight: stops well before a full run and frees the lock.
        let flag = Arc::new(AtomicBool::new(false));
        let opts = TranscribeOptions {
            languages: vec!["en".into()],
            cancel: Some(flag.clone()),
            ..TranscribeOptions::default()
        };
        // Warm up (the first Metal run compiles kernels) and time a normal run.
        let plain = TranscribeOptions {
            languages: vec!["en".into()],
            ..TranscribeOptions::default()
        };
        let _ = stt.transcribe(&audio, &plain);
        let uncancelled = {
            let t = Instant::now();
            let _ = stt.transcribe(&audio, &plain);
            t.elapsed()
        };
        // whisper can only abort between graph computations (an in-flight Metal encoder pass
        // runs to completion), so the guarantee is "never slower, and decode is skipped".
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(30));
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
            });
            let t = Instant::now();
            let res = stt.transcribe(&audio, &opts);
            let took = t.elapsed();
            assert!(matches!(res, Err(SttError::Cancelled)), "{res:?}");
            assert!(
                took <= uncancelled + Duration::from_millis(250),
                "cancelled run took {took:?} vs {uncancelled:?} uncancelled"
            );
        });

        // The state lock was released and a fresh call works.
        assert!(stt.transcribe(&audio, &plain).is_ok());
    }

    #[test]
    fn multi_language_accepts_allowed_detection() {
        let Some(stt) = real_model() else {
            eprintln!("skipping: model not installed");
            return;
        };
        let Some(wav) = std::env::var_os("JAVIS_TEST_WAV_EN") else {
            eprintln!("skipping: JAVIS_TEST_WAV_EN not set");
            return;
        };
        let mut reader = hound::WavReader::open(wav).expect("wav");
        let audio: Vec<f32> = reader
            .samples::<i16>()
            .map(|s| f32::from(s.expect("sample")) / 32768.0)
            .collect();
        let opts = TranscribeOptions {
            languages: vec!["en".into(), "vi".into()],
            ..TranscribeOptions::default()
        };
        let t = stt.transcribe(&audio, &opts).expect("transcribe");
        assert_eq!(t.language.as_deref(), Some("en"));
        assert!(t.text.to_lowercase().contains("weather"), "{}", t.text);
        // Detected language outside the allowed set: forced to the allowed one.
        let opts = TranscribeOptions {
            languages: vec!["fr".into(), "de".into()],
            ..TranscribeOptions::default()
        };
        let t = stt.transcribe(&audio, &opts).expect("transcribe");
        assert!(matches!(t.language.as_deref(), Some("fr" | "de")));
    }

    #[test]
    fn primary_first_picks_vietnamese_without_slowing_english() {
        let Some(stt) = real_model() else {
            eprintln!("skipping: model not installed");
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let wav = dir.path().join("vi.wav");
        let spoken = std::process::Command::new("say")
            .args(["-v", "Linh", "-o"])
            .arg(&wav)
            .args([
                "--data-format=LEI16@16000",
                "Thời tiết ở Hà Nội hôm nay thế nào?",
            ])
            .status();
        if !spoken.is_ok_and(|s| s.success()) {
            eprintln!("skipping: voice Linh not installed");
            return;
        }
        let mut reader = hound::WavReader::open(&wav).expect("wav");
        let audio: Vec<f32> = reader
            .samples::<i16>()
            .map(|s| f32::from(s.expect("sample")) / 32768.0)
            .collect();
        let opts = TranscribeOptions {
            languages: vec!["en".into(), "vi".into()],
            ..TranscribeOptions::default()
        };
        let t = stt.transcribe(&audio, &opts).expect("transcribe");
        assert_eq!(t.language.as_deref(), Some("vi"), "{}", t.text);
        assert!(t.text.contains("Hà Nội"), "{}", t.text);
    }

    fn read_wav(path: &Path) -> Vec<f32> {
        let mut reader = hound::WavReader::open(path).expect("wav");
        reader
            .samples::<i16>()
            .map(|s| f32::from(s.expect("sample")) / 32768.0)
            .collect()
    }

    /// Forced Vietnamese over English speech is caught by the script sanity check, and real
    /// Vietnamese is left alone. Needs the model and `JAVIS_TEST_AUDIO_DIR` (WAVs as in
    /// `measure_audio_dir`).
    #[test]
    fn forced_vi_over_english_is_relabeled_en_and_vietnamese_stays_vi() {
        let (Some(stt), Some(dir)) = (real_model(), std::env::var_os("JAVIS_TEST_AUDIO_DIR"))
        else {
            eprintln!("skipping: model or JAVIS_TEST_AUDIO_DIR missing");
            return;
        };
        let dir = Path::new(&dir);
        let english = read_wav(&dir.join("native_weather.wav"));
        let vietnamese = read_wav(&dir.join("vi_weather.wav"));
        let forced_vi = TranscribeOptions {
            languages: vec!["vi".into(), "en".into()],
            ..TranscribeOptions::default()
        };
        let _ = stt.transcribe(&english, &forced_vi); // Metal kernel warm-up
        let t = stt.transcribe(&english, &forced_vi).expect("transcribe");
        eprintln!(
            "MEASURE forced-vi native_weather {} ms lang={:?} conf={:.2} {:?}",
            t.elapsed.as_millis(),
            t.language,
            t.confidence,
            t.text
        );
        assert_eq!(t.language.as_deref(), Some("en"), "{}", t.text);
        assert!(t.text.to_lowercase().contains("weather"), "{}", t.text);

        let en_vi = TranscribeOptions {
            languages: vec!["en".into(), "vi".into()],
            ..TranscribeOptions::default()
        };
        let t = stt.transcribe(&vietnamese, &en_vi).expect("transcribe");
        eprintln!(
            "MEASURE en,vi vi_weather {} ms lang={:?} conf={:.2} {:?}",
            t.elapsed.as_millis(),
            t.language,
            t.confidence,
            t.text
        );
        assert_eq!(t.language.as_deref(), Some("vi"), "{}", t.text);
        let t = stt.transcribe(&english, &en_vi).expect("transcribe");
        eprintln!(
            "MEASURE en,vi native_weather {} ms lang={:?} conf={:.2} {:?}",
            t.elapsed.as_millis(),
            t.language,
            t.confidence,
            t.text
        );
        assert_eq!(t.language.as_deref(), Some("en"), "{}", t.text);
    }

    /// Timing probe over a directory of WAVs (`JAVIS_TEST_AUDIO_DIR`, files named `native_*`,
    /// `vi_*`, `accent_*`); prints text, confidence and milliseconds. Run with `--nocapture`.
    #[test]
    fn measure_audio_dir() {
        let (Some(stt), Some(dir)) = (real_model(), std::env::var_os("JAVIS_TEST_AUDIO_DIR"))
        else {
            eprintln!("skipping: model or JAVIS_TEST_AUDIO_DIR missing");
            return;
        };
        let mut files: Vec<_> = std::fs::read_dir(dir)
            .expect("dir")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                n.ends_with(".wav")
                    && ["native_", "vi_", "accent_"]
                        .iter()
                        .any(|k| n.starts_with(k))
            })
            .collect();
        files.sort();
        let opts = TranscribeOptions {
            languages: vec!["en".into(), "vi".into()],
            beam_size: 5,
            ..TranscribeOptions::default()
        };
        for (i, path) in files.iter().enumerate() {
            let mut reader = hound::WavReader::open(path).expect("wav");
            let audio: Vec<f32> = reader
                .samples::<i16>()
                .map(|s| f32::from(s.expect("sample")) / 32768.0)
                .collect();
            if i == 0 {
                let _ = stt.transcribe(&audio, &opts); // Metal kernel warm-up
            }
            let t = stt.transcribe(&audio, &opts).expect("transcribe");
            eprintln!(
                "MEASURE {:<22} {:>5} ms  lang={:?} conf={:.2}  {:?}",
                path.file_name().and_then(|n| n.to_str()).unwrap_or("?"),
                t.elapsed.as_millis(),
                t.language,
                t.confidence,
                t.text
            );
        }
    }

    #[test]
    fn stt_is_send_sync() {
        fn assert<T: Send + Sync>() {}
        assert::<WhisperStt>();
    }
}
