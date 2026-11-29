//! Local Kokoro-82M synthesis through sherpa-onnx.

use std::path::Path;
use std::sync::Mutex;

use sherpa_rs::OnnxConfig;
use sherpa_rs::tts::{CommonTtsConfig, KokoroTtsConfig};

use crate::error::TtsError;
use crate::models::{self, Layout, ModelInfo};
use crate::{Speech, TextToSpeech};

/// Kokoro's native output rate, used for empty results (real audio reports its own rate).
const KOKORO_SAMPLE_RATE: u32 = 24_000;
/// Cap on automatically chosen ONNX threads.
const MAX_AUTO_THREADS: usize = 6;

/// ONNX threads when the config says 0 (auto). On Apple Silicon: the number of performance
/// cores, because threads on the efficiency cores slow every step down (M2 Pro, full model,
/// 6 s of speech: 6 threads 1.14 s, 8 threads 1.27 s). Elsewhere: the logical CPUs. Both capped.
fn auto_threads() -> usize {
    let logical = std::thread::available_parallelism().map_or(4, |n| n.get());
    let n = performance_cores().unwrap_or(logical);
    n.clamp(1, MAX_AUTO_THREADS)
}

/// macOS: `hw.perflevel0.physicalcpu` (the fast cores; absent on Intel Macs).
#[cfg(target_os = "macos")]
fn performance_cores() -> Option<usize> {
    let out = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "hw.perflevel0.physicalcpu"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    parse_core_count(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(not(target_os = "macos"))]
fn performance_cores() -> Option<usize> {
    None
}

/// A positive core count from `sysctl -n` output.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_core_count(text: &str) -> Option<usize> {
    text.trim().parse::<usize>().ok().filter(|&n| n > 0)
}
/// Voices missing from a model, mapped to the closest one it has.
const VOICE_FALLBACKS: &[(&str, &str)] = &[("af_heart", "af_bella")];

/// Resolve `voice` against a model's voice list, returning `(speaker_id, actual_voice)`.
///
/// Order: exact match, explicit fallback (`af_heart` becomes `af_bella` on v0.19), then the first
/// voice with the same two-letter language/gender prefix. Otherwise an error listing the choices.
pub(crate) fn resolve_voice(
    voices: &'static [&'static str],
    voice: &str,
) -> Result<(i32, &'static str), TtsError> {
    let find = |name: &str| voices.iter().position(|v| *v == name);
    let sid = |i: usize| i32::try_from(i).unwrap_or(0);
    let voice = voice.trim();
    if let Some(i) = find(voice) {
        return Ok((sid(i), voices[i]));
    }
    if let Some(i) = VOICE_FALLBACKS
        .iter()
        .find(|(from, _)| *from == voice)
        .and_then(|(_, to)| find(to))
    {
        return Ok((sid(i), voices[i]));
    }
    let prefix: String = voice.chars().take(2).collect();
    if prefix.len() == 2
        && voice.chars().nth(2) == Some('_')
        && let Some(i) = voices.iter().position(|v| v.starts_with(&prefix))
    {
        return Ok((sid(i), voices[i]));
    }
    Err(TtsError::UnknownVoice {
        voice: voice.to_owned(),
        available: voices.join(", "),
    })
}

/// Kokoro-82M running locally. Synthesis is serialised on an internal lock because sherpa's
/// TTS object is not thread-safe.
pub struct KokoroTts {
    engine: Mutex<sherpa_rs::tts::KokoroTts>,
    /// The loaded model's voice list, for resolving per-call voices.
    voices: &'static [&'static str],
    /// Speaker id and name used by [`TextToSpeech::synthesize`].
    sid: i32,
    voice: &'static str,
    speed: f32,
}

impl KokoroTts {
    /// Load the model in `model_dir` (as extracted by [`models::download`]).
    ///
    /// All model files are verified first, because sherpa dereferences a null pointer when
    /// handed a bad path. `speed` is clamped to 0.5-2.0; `threads == 0` picks `min(cores, 6)`.
    pub fn load(model_dir: &Path, voice: &str, speed: f32, threads: u32) -> Result<Self, TtsError> {
        let info = models::infer(model_dir);
        let missing = models::missing_files(info, model_dir);
        if !missing.is_empty() {
            return Err(TtsError::ModelMissing {
                dir: model_dir.to_path_buf(),
                missing: missing.join(", "),
                id: info.id.to_owned(),
            });
        }
        let (sid, actual) = resolve_voice(info.voices, voice)?;
        if actual != voice.trim() {
            tracing::info!(
                requested = voice,
                using = actual,
                "voice not in this model; substituted"
            );
        }
        let config = sherpa_config(info, model_dir, actual, threads)?;
        let started = std::time::Instant::now();
        let engine = sherpa_rs::tts::KokoroTts::new(config);
        tracing::info!(
            model = info.id,
            voice = actual,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "kokoro loaded"
        );
        Ok(Self {
            engine: Mutex::new(engine),
            voices: info.voices,
            sid,
            voice: actual,
            speed: if speed.is_finite() {
                speed.clamp(0.5, 2.0)
            } else {
                1.0
            },
        })
    }

    /// The default voice (after any substitution), used by [`TextToSpeech::synthesize`].
    pub fn voice(&self) -> &str {
        self.voice
    }

    /// Synthesise `text` with `voice` (a speaker of the loaded model, resolved like in
    /// [`KokoroTts::load`]) instead of the default one. The loaded model is shared, so switching
    /// voices costs nothing.
    pub fn synthesize_with_voice(&self, text: &str, voice: &str) -> Result<Speech, TtsError> {
        let (sid, _) = resolve_voice(self.voices, voice)?;
        self.synthesize_sid(text, sid)
    }

    fn synthesize_sid(&self, text: &str, sid: i32) -> Result<Speech, TtsError> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(Speech {
                samples: Vec::new(),
                sample_rate: KOKORO_SAMPLE_RATE,
            });
        }
        let mut engine = self
            .engine
            .lock()
            .map_err(|_| TtsError::Synthesis("Kokoro engine lock poisoned".into()))?;
        let audio = engine
            .create(text, sid, self.speed)
            .map_err(|e| TtsError::Synthesis(format!("{e:#}")))?;
        Ok(Speech {
            samples: audio.samples,
            sample_rate: audio.sample_rate,
        })
    }
}

fn path_str(dir: &Path, name: &str) -> Result<String, TtsError> {
    dir.join(name)
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| TtsError::Synthesis("model path is not valid UTF-8".into()))
}

fn sherpa_config(
    info: &ModelInfo,
    dir: &Path,
    voice: &str,
    threads: u32,
) -> Result<KokoroTtsConfig, TtsError> {
    let num_threads = if threads == 0 {
        auto_threads()
    } else {
        threads as usize
    };
    let (dict_dir, lexicon) = match info.layout {
        Layout::EnV019 => (String::new(), String::new()),
        Layout::MultiLang => {
            // The lexicon option is a comma-separated list, so commas in paths cannot work.
            let dir_s = path_str(dir, "")?;
            if dir_s.contains(',') {
                return Err(TtsError::Synthesis(
                    "the Kokoro model directory path must not contain a comma".into(),
                ));
            }
            // British voices (bf_*, bm_*) use the GB English lexicon when present.
            let english = if voice.starts_with('b') && dir.join("lexicon-gb-en.txt").is_file() {
                "lexicon-gb-en.txt"
            } else {
                "lexicon-us-en.txt"
            };
            (
                path_str(dir, "dict")?,
                format!(
                    "{},{}",
                    path_str(dir, english)?,
                    path_str(dir, "lexicon-zh.txt")?
                ),
            )
        }
    };
    Ok(KokoroTtsConfig {
        model: path_str(dir, info.model_file)?,
        voices: path_str(dir, "voices.bin")?,
        tokens: path_str(dir, "tokens.txt")?,
        data_dir: path_str(dir, "espeak-ng-data")?,
        dict_dir,
        lexicon,
        lang: String::new(),
        length_scale: 1.0,
        onnx_config: OnnxConfig {
            provider: "cpu".into(),
            debug: false,
            num_threads: i32::try_from(num_threads).unwrap_or(4),
        },
        common_config: CommonTtsConfig {
            rule_fars: String::new(),
            rule_fsts: String::new(),
            max_num_sentences: 1,
            silence_scale: 1.0,
        },
    })
}

impl TextToSpeech for KokoroTts {
    fn synthesize(&self, text: &str) -> Result<Speech, TtsError> {
        self.synthesize_sid(text, self.sid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_voice_ids() {
        let m = models::find("kokoro-multi-lang").expect("m");
        assert_eq!(
            resolve_voice(m.voices, "af_heart").expect("v"),
            (3, "af_heart")
        );
        assert_eq!(
            resolve_voice(m.voices, "zm_yunyang").expect("v"),
            (52, "zm_yunyang")
        );
        assert_eq!(
            resolve_voice(m.voices, " bf_emma ").expect("v"),
            (21, "bf_emma")
        );
    }

    #[test]
    fn af_heart_maps_to_af_bella_on_v0_19() {
        let m = models::find("kokoro-en").expect("m");
        assert_eq!(
            resolve_voice(m.voices, "af_heart").expect("v"),
            (1, "af_bella")
        );
    }

    #[test]
    fn prefix_fallback_and_errors() {
        let m = models::find("kokoro-en").expect("m");
        // Same language and gender, nearest available.
        assert_eq!(
            resolve_voice(m.voices, "am_puck").expect("v"),
            (5, "am_adam")
        );
        assert_eq!(
            resolve_voice(m.voices, "bm_daniel").expect("v"),
            (9, "bm_george")
        );
        let err = resolve_voice(m.voices, "zz_nobody").expect_err("unknown");
        assert!(err.to_string().contains("af_bella"));
        assert!(resolve_voice(m.voices, "Samantha").is_err());
        assert!(resolve_voice(m.voices, "").is_err());
    }

    #[test]
    fn load_with_missing_files_never_reaches_sherpa() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = KokoroTts::load(dir.path(), "af_heart", 1.0, 0)
            .err()
            .expect("must fail");
        match &err {
            TtsError::ModelMissing { id, .. } => assert_eq!(id, "kokoro-en"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(err.to_string().contains("emily models download kokoro-en"));
        let bad = KokoroTts::load(Path::new("/definitely/not/here"), "af_heart", 1.0, 0);
        assert!(matches!(bad, Err(TtsError::ModelMissing { .. })));
    }

    #[test]
    fn config_for_multi_lang_lists_lexicons() {
        // Paths are joined the way the system joins them (`\` on Windows), so the expected
        // values are built the same way.
        let at = |dir: &str, name: &str| Path::new(dir).join(name).to_string_lossy().into_owned();
        let info = models::find("kokoro-multi-lang").expect("m");
        let cfg = sherpa_config(info, Path::new("/m/k"), "af_heart", 3).expect("cfg");
        assert_eq!(cfg.dict_dir, at("/m/k", "dict"));
        assert_eq!(
            cfg.lexicon,
            format!(
                "{},{}",
                at("/m/k", "lexicon-us-en.txt"),
                at("/m/k", "lexicon-zh.txt")
            )
        );
        assert_eq!(cfg.onnx_config.num_threads, 3);
        assert!(cfg.model.ends_with(&at("/m/k", "model.onnx")));
        let q = models::find("kokoro-int8-multi-lang").expect("int8");
        let qcfg = sherpa_config(q, Path::new("/m/q"), "af_heart", 1).expect("cfg");
        assert_eq!(qcfg.model, at("/m/q", "model.int8.onnx"));
        assert_eq!(qcfg.dict_dir, at("/m/q", "dict"));
        assert!(sherpa_config(info, Path::new("/m,k"), "af_heart", 1).is_err());
        let en = models::find("kokoro-en").expect("m");
        let cfg = sherpa_config(en, Path::new("/m/k"), "af_bella", 0).expect("cfg");
        assert!(cfg.dict_dir.is_empty() && cfg.lexicon.is_empty());
        assert!((1..=6).contains(&cfg.onnx_config.num_threads));
    }

    /// Needs a downloaded model: `EMILY_KOKORO_DIR=/path/to/kokoro-multi-lang cargo test -- --ignored`.
    #[test]
    #[ignore = "requires a downloaded Kokoro model"]
    fn real_model_synthesizes() {
        let dir = std::env::var("EMILY_KOKORO_DIR").expect("EMILY_KOKORO_DIR");
        let tts = KokoroTts::load(Path::new(&dir), "af_heart", 1.0, 0).expect("load");
        let speech = tts.synthesize("Hello from Emily.").expect("speech");
        assert!(speech.samples.len() > 8_000);
        assert!(speech.sample_rate >= 16_000);
    }

    #[test]
    fn core_counts_parse_and_auto_threads_stay_in_range() {
        assert_eq!(parse_core_count("6\n"), Some(6));
        assert_eq!(parse_core_count("0"), None);
        assert_eq!(parse_core_count(""), None);
        assert!((1..=MAX_AUTO_THREADS).contains(&auto_threads()));
    }
}
