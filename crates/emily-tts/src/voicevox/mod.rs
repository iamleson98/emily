//! VOICEVOX: natural neural Japanese speech, plus Open JTalk's readings and pitch accent.
//!
//! VOICEVOX core is a C library; it is loaded at run time (see `ffi`) from
//! `models_dir/voicevox/` (installed by `emily models download voicevox`, see [`install`]).
//! One [`VoicevoxEngine`] speaks with one voice style (for example `No.7/アナウンス`). Besides
//! plain [`synthesize`](VoicevoxEngine::synthesize) it can [`analyze`](VoicevoxEngine::analyze)
//! text into accent phrases (reading and pitch accent) and speak edited phrases with
//! [`synthesize_phrases`](VoicevoxEngine::synthesize_phrases), which is how a tutor says a word
//! with an exact accent.
//!
//! **Terms:** the voices are free for personal use if the speaker is credited; show
//! [`VoicevoxEngine::credit`] ("VOICEVOX:No.7") wherever the voice is heard or shown.
//!
//! The engine needs about 200 MB while loaded. Use [`shared`] so the speech router and any plugin
//! share one engine, loaded on first use and unloaded when idle.

mod ffi;
pub mod install;

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use emily_core::LazyModel;
use serde::{Deserialize, Serialize};

use crate::Speech;
use crate::error::TtsError;

/// The voice used when a config says just `voicevox:` (No.7, announcer style).
pub const DEFAULT_VOICE: &str = "No.7/アナウンス";

/// VOICEVOX output rate.
const SAMPLE_RATE: u32 = 24_000;

/// How long a shared engine stays loaded without use until someone says otherwise (the same
/// five minutes as `assistant.idle_unload_secs`).
const DEFAULT_IDLE: Duration = Duration::from_secs(300);

/// Which voice style to speak with.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum VoiceStyle {
    /// `No.7/アナウンス` or `No.7` (the speaker's ノーマル style, else its first one).
    Named {
        /// Speaker name as in the voice metadata (matched exactly, or ASCII case-insensitively).
        speaker: String,
        /// Style name, exact match; `None` = the default style.
        style: Option<String>,
    },
    /// A numeric style id (`30`).
    Id(u32),
}

impl VoiceStyle {
    /// Parse the part after `voicevox:` in a voice spec: `No.7/アナウンス`, `No.7`, `30`.
    /// Empty means [`DEFAULT_VOICE`].
    pub fn parse(spec: &str) -> Self {
        let spec = spec.trim();
        let spec = if spec.is_empty() { DEFAULT_VOICE } else { spec };
        if let Ok(id) = spec.parse::<u32>() {
            return Self::Id(id);
        }
        match spec.split_once('/') {
            Some((speaker, style)) if !style.trim().is_empty() => Self::Named {
                speaker: speaker.trim().to_owned(),
                style: Some(style.trim().to_owned()),
            },
            _ => Self::Named {
                speaker: spec.trim_end_matches('/').trim().to_owned(),
                style: None,
            },
        }
    }
}

impl fmt::Display for VoiceStyle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Named {
                speaker,
                style: Some(s),
            } => write!(f, "{speaker}/{s}"),
            Self::Named {
                speaker,
                style: None,
            } => f.write_str(speaker),
            Self::Id(id) => write!(f, "{id}"),
        }
    }
}

/// One speaker of a voice model, from its metadata JSON.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SpeakerMeta {
    name: String,
    styles: Vec<StyleMeta>,
}

#[derive(Debug, Clone, Deserialize)]
struct StyleMeta {
    name: String,
    id: u32,
    /// `talk` or `streaming_talk` (No.7's type) speak text; `singing_teacher`, `frame_decode`
    /// and `sing` do not.
    #[serde(default = "talk", rename = "type")]
    kind: String,
}

impl StyleMeta {
    fn speaks_text(&self) -> bool {
        matches!(self.kind.as_str(), "talk" | "streaming_talk")
    }
}

fn talk() -> String {
    "talk".to_owned()
}

/// A style found in the metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StyleRef {
    pub(crate) speaker: String,
    pub(crate) style: String,
    pub(crate) id: u32,
}

/// Parse a voice model's metadata JSON.
pub(crate) fn parse_metas(json: &str) -> Result<Vec<SpeakerMeta>, TtsError> {
    serde_json::from_str(json)
        .map_err(|e| TtsError::Synthesis(format!("unreadable VOICEVOX voice metadata: {e}")))
}

/// Find the talk style `want` names in `metas`.
pub(crate) fn find_style(metas: &[SpeakerMeta], want: &VoiceStyle) -> Option<StyleRef> {
    let talk_styles = |s: &SpeakerMeta| -> Vec<StyleRef> {
        s.styles
            .iter()
            .filter(|st| st.speaks_text())
            .map(|st| StyleRef {
                speaker: s.name.clone(),
                style: st.name.clone(),
                id: st.id,
            })
            .collect()
    };
    match want {
        VoiceStyle::Id(id) => metas.iter().flat_map(talk_styles).find(|st| st.id == *id),
        VoiceStyle::Named { speaker, style } => {
            let exact = metas.iter().find(|s| s.name == *speaker);
            let speaker_meta =
                exact.or_else(|| metas.iter().find(|s| s.name.eq_ignore_ascii_case(speaker)))?;
            let styles = talk_styles(speaker_meta);
            match style {
                Some(name) => styles.into_iter().find(|st| st.style == *name),
                None => {
                    let normal = styles.iter().position(|st| st.style == "ノーマル");
                    let i = normal.unwrap_or(0);
                    styles.into_iter().nth(i)
                }
            }
        }
    }
}

/// `speaker/style` for every talk style, for "available" lists in errors.
fn describe_styles(metas: &[SpeakerMeta]) -> Vec<String> {
    metas
        .iter()
        .flat_map(|s| {
            s.styles
                .iter()
                .filter(|st| st.speaks_text())
                .map(|st| format!("{}/{}", s.name, st.name))
        })
        .collect()
}

/// One mora (syllable-like unit) of an accent phrase.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mora {
    /// The mora in katakana (`ア`, `メ`, `キョ`).
    pub text: String,
    /// Consonant phoneme, `None` for a bare vowel.
    #[serde(default)]
    pub consonant: Option<String>,
    /// Consonant length in seconds (recomputed by `synthesize_phrases`).
    #[serde(default)]
    pub consonant_length: Option<f32>,
    /// Vowel phoneme (`a`, `N`, `cl`, ...).
    pub vowel: String,
    /// Vowel length in seconds (recomputed by `synthesize_phrases`).
    #[serde(default)]
    pub vowel_length: f32,
    /// Pitch (log F0; 0 for unvoiced).
    #[serde(default)]
    pub pitch: f32,
}

/// An accent phrase: moras spoken with one pitch contour.
///
/// `accent` is the **1-based mora of the downstep** (the last high mora). VOICEVOX writes flat
/// (heiban) words as `accent == moras.len()`, and a word with the drop on its first mora
/// (atamadaka, `雨` アメ) as `accent == 1`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccentPhrase {
    /// The moras, in order.
    pub moras: Vec<Mora>,
    /// 1-based downstep mora (see the type documentation).
    pub accent: usize,
    /// The pause that follows the phrase, if any.
    #[serde(default)]
    pub pause_mora: Option<Mora>,
    /// Whether the phrase is a question (rising end).
    #[serde(default)]
    pub is_interrogative: bool,
}

impl AccentPhrase {
    /// The phrase as katakana.
    pub fn reading(&self) -> String {
        self.moras.iter().map(|m| m.text.as_str()).collect()
    }

    /// Is the word flat (heiban: no drop inside the word)?
    pub fn is_flat(&self) -> bool {
        self.accent == self.moras.len()
    }

    /// Set the downstep mora (1-based, `1..=moras.len()`; the mora count means flat). Returns
    /// whether `accent` was in range. Pitch is only recomputed by `synthesize_phrases`.
    pub fn set_accent(&mut self, accent: usize) -> bool {
        let ok = (1..=self.moras.len()).contains(&accent);
        if ok {
            self.accent = accent;
        }
        ok
    }
}

/// A loaded VOICEVOX voice: Open JTalk, the synthesizer and one voice model, speaking one style.
///
/// Calls are serialised internally (one synthesis at a time uses all cores anyway).
pub struct VoicevoxEngine {
    // Field order matters: the synthesizer is dropped before the dictionary it uses.
    synth: ffi::Synthesizer,
    _jtalk: ffi::OpenJtalk,
    core: &'static ffi::Core,
    style_id: u32,
    credit: String,
    busy: Mutex<()>,
}

impl fmt::Debug for VoicevoxEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VoicevoxEngine")
            .field("style_id", &self.style_id)
            .field("credit", &self.credit)
            .finish_non_exhaustive()
    }
}

fn unavailable(msg: String) -> TtsError {
    TtsError::Unavailable(format!("VOICEVOX could not be loaded: {msg}"))
}

/// Check that VOICEVOX is installed in `dir` (the `voicevox` directory), without loading it.
pub fn check_installed(dir: &Path) -> Result<(), TtsError> {
    let missing = install::missing_files(dir);
    if missing.is_empty() {
        Ok(())
    } else {
        Err(TtsError::ModelMissing {
            dir: dir.to_path_buf(),
            missing: missing.join(", "),
            id: install::ID.to_owned(),
        })
    }
}

impl VoicevoxEngine {
    /// Load the engine from the install directory `dir` (`models_dir/voicevox`) for `style`.
    ///
    /// Opens every `voices/*.vvm`, reads its metadata and loads only the model that has the
    /// style. Missing or damaged files give an error, never a crash.
    pub fn load(dir: &Path, style: &VoiceStyle) -> Result<Self, TtsError> {
        check_installed(dir)?;
        let core =
            ffi::Core::get(&install::core_lib(dir), &install::ort_lib(dir)).map_err(unavailable)?;
        let jtalk = ffi::OpenJtalk::new(core, &install::dict_dir(dir)).map_err(unavailable)?;
        let synth = ffi::Synthesizer::new(core, &jtalk, 0).map_err(unavailable)?;

        let mut available = Vec::new();
        let mut found = None;
        for path in install::voice_files(dir) {
            let model = match ffi::VoiceModelFile::open(core, &path) {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!(error = %e, "skipping unreadable VOICEVOX voice model");
                    continue;
                }
            };
            let metas = parse_metas(&model.metas_json())?;
            if let Some(style_ref) = find_style(&metas, style) {
                found = Some((model, style_ref));
                break;
            }
            available.extend(describe_styles(&metas));
        }
        let Some((model, style_ref)) = found else {
            return Err(TtsError::UnknownVoice {
                voice: style.to_string(),
                available: available.join(", "),
            });
        };
        synth.load_model(&model).map_err(unavailable)?;
        tracing::info!(
            speaker = style_ref.speaker.as_str(),
            style = style_ref.style.as_str(),
            id = style_ref.id,
            "VOICEVOX voice loaded"
        );
        Ok(Self {
            synth,
            _jtalk: jtalk,
            core,
            style_id: style_ref.id,
            credit: format!("VOICEVOX:{}", style_ref.speaker),
            busy: Mutex::new(()),
        })
    }

    /// The credit the VOICEVOX terms require wherever this voice is heard or shown, such as
    /// `VOICEVOX:No.7`.
    pub fn credit(&self) -> String {
        self.credit.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.busy.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Speak `text` at `speed` (1.0 = normal; VOICEVOX's `speedScale`). Empty text gives empty
    /// samples.
    pub fn synthesize(&self, text: &str, speed: f32) -> Result<Speech, TtsError> {
        // VOICEVOX fails on text with nothing to say, such as the 」 left over when a sentence
        // is split at the 。 inside 「おはようございます。」.
        if !has_speakable(text) {
            return Ok(empty());
        }
        let _busy = self.lock();
        let query = self
            .synth
            .audio_query(text, self.style_id)
            .map_err(TtsError::Synthesis)?;
        self.render(&query, speed)
    }

    /// Reading and pitch accent of `text`, one entry per accent phrase.
    pub fn analyze(&self, text: &str) -> Result<Vec<AccentPhrase>, TtsError> {
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        let _busy = self.lock();
        let json = self
            .synth
            .accent_phrases(text, self.style_id)
            .map_err(TtsError::Synthesis)?;
        parse_phrases(&json)
    }

    /// Speak accent phrases, for example from [`analyze`](Self::analyze) with an edited
    /// `accent`. Pitch and lengths are recomputed first, so the edit is heard.
    pub fn synthesize_phrases(
        &self,
        phrases: &[AccentPhrase],
        speed: f32,
    ) -> Result<Speech, TtsError> {
        if phrases.is_empty() {
            return Ok(empty());
        }
        let input = serde_json::to_string(phrases)
            .map_err(|e| TtsError::Synthesis(format!("cannot encode accent phrases: {e}")))?;
        let _busy = self.lock();
        let recomputed = self
            .synth
            .replace_mora_data(&input, self.style_id)
            .map_err(TtsError::Synthesis)?;
        let query = self
            .core
            .audio_query_from_phrases(&recomputed)
            .map_err(TtsError::Synthesis)?;
        self.render(&query, speed)
    }

    /// Patch the speed into an audio query, synthesise and decode the WAV, at the same loudness
    /// as Emily's other voices (No.7 speaks short words softly).
    fn render(&self, query_json: &str, speed: f32) -> Result<Speech, TtsError> {
        let query = with_speed(query_json, speed)?;
        let wav = self
            .synth
            .synthesis(&query, self.style_id)
            .map_err(TtsError::Synthesis)?;
        decode_wav(&wav).map(crate::polish::match_loudness)
    }
}

fn empty() -> Speech {
    Speech {
        samples: Vec::new(),
        sample_rate: SAMPLE_RATE,
    }
}

fn parse_phrases(json: &str) -> Result<Vec<AccentPhrase>, TtsError> {
    serde_json::from_str(json)
        .map_err(|e| TtsError::Synthesis(format!("unreadable VOICEVOX accent phrases: {e}")))
}

/// Set `speedScale` in an audio query JSON.
fn with_speed(query_json: &str, speed: f32) -> Result<String, TtsError> {
    let bad = |e: serde_json::Error| TtsError::Synthesis(format!("bad VOICEVOX audio query: {e}"));
    let mut v: serde_json::Value = serde_json::from_str(query_json).map_err(bad)?;
    if speed.is_finite() && speed > 0.0 {
        v["speedScale"] = serde_json::json!(speed);
    }
    serde_json::to_string(&v).map_err(bad)
}

/// Decode the library's WAV bytes (16-bit PCM, mono, 24 kHz) to samples in -1..1.
fn decode_wav(wav: &[u8]) -> Result<Speech, TtsError> {
    let bad = |e: hound::Error| TtsError::Audio(format!("VOICEVOX returned a bad WAV: {e}"));
    let mut reader = hound::WavReader::new(std::io::Cursor::new(wav)).map_err(bad)?;
    let spec = reader.spec();
    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Int => {
            let scale = 1.0 / (1u64 << (spec.bits_per_sample.saturating_sub(1))) as f32;
            reader
                .samples::<i32>()
                .map(|s| s.map(|v| v as f32 * scale))
                .collect::<Result<_, _>>()
                .map_err(bad)?
        }
        hound::SampleFormat::Float => reader
            .samples::<f32>()
            .collect::<Result<_, _>>()
            .map_err(bad)?,
    };
    // Mono in practice; average if a build ever returns more channels.
    let ch = usize::from(spec.channels.max(1));
    let samples = if ch == 1 {
        samples
    } else {
        samples
            .chunks(ch)
            .map(|c| c.iter().sum::<f32>() / ch as f32)
            .collect()
    };
    Ok(Speech {
        samples,
        sample_rate: spec.sample_rate,
    })
}

/// Whether `text` has anything to pronounce (a letter, a digit, kana or kanji), not just
/// spaces, brackets and punctuation.
fn has_speakable(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

/// A lazily loaded, idle-unloaded VOICEVOX engine shared by everything in the process.
pub type SharedEngine = LazyModel<VoicevoxEngine, TtsError>;

/// The process-wide engine for `style`, installed under `models_dir/voicevox`. The same
/// arguments always give the same engine, so the speech router and a plugin load VOICEVOX once.
/// It is loaded on first use (or `prewarm`) and unloaded after an idle period (five minutes
/// unless [`LazyModel::set_idle`] says otherwise).
pub fn shared(models_dir: &Path, style: &VoiceStyle) -> Arc<SharedEngine> {
    type Engines = HashMap<(PathBuf, VoiceStyle), Arc<SharedEngine>>;
    static ENGINES: Mutex<Option<Engines>> = Mutex::new(None);
    let dir = install::dir(models_dir);
    let mut map = ENGINES.lock().unwrap_or_else(|e| e.into_inner());
    let map = map.get_or_insert_with(HashMap::new);
    Arc::clone(map.entry((dir.clone(), style.clone())).or_insert_with(|| {
        let style = style.clone();
        Arc::new(LazyModel::new("voicevox", DEFAULT_IDLE, move || {
            VoicevoxEngine::load(&dir, &style)
        }))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brackets_and_punctuation_alone_are_not_speakable() {
        for text in ["", "  ", "」", "。」", "『』", "……", "— !"] {
            assert!(!has_speakable(text), "{text:?}");
        }
        for text in ["あ", "「おはよう」", "元気", "3時"] {
            assert!(has_speakable(text), "{text:?}");
        }
    }

    const METAS: &str = r#"[
      {"name":"四国めたん","speaker_uuid":"a","version":"0.17.1","styles":[
        {"name":"ノーマル","id":2,"type":"talk"},{"name":"あまあま","id":0,"type":"talk"}]},
      {"name":"No.7","speaker_uuid":"b","version":"0.17.1","styles":[
        {"name":"アナウンス","id":30,"type":"streaming_talk"},{"name":"ノーマル","id":29,"type":"streaming_talk"},
        {"name":"読み聞かせ","id":31,"type":"talk"},{"name":"歌","id":6000,"type":"sing"}]}
    ]"#;

    #[test]
    fn voice_specs_parse() {
        assert_eq!(
            VoiceStyle::parse("No.7/アナウンス"),
            VoiceStyle::Named {
                speaker: "No.7".into(),
                style: Some("アナウンス".into())
            }
        );
        assert_eq!(
            VoiceStyle::parse(" No.7 "),
            VoiceStyle::Named {
                speaker: "No.7".into(),
                style: None
            }
        );
        assert_eq!(VoiceStyle::parse("30"), VoiceStyle::Id(30));
        assert_eq!(VoiceStyle::parse("冥鳴ひまり").to_string(), "冥鳴ひまり");
        assert_eq!(VoiceStyle::parse(""), VoiceStyle::parse(DEFAULT_VOICE));
        assert_eq!(VoiceStyle::parse("No.7/").to_string(), "No.7");
    }

    #[test]
    fn styles_are_found_in_metas() {
        let metas = parse_metas(METAS).expect("metas");
        let find = |spec: &str| find_style(&metas, &VoiceStyle::parse(spec)).map(|s| s.id);
        assert_eq!(find("No.7/アナウンス"), Some(30));
        assert_eq!(
            find("no.7/アナウンス"),
            Some(30),
            "ASCII-insensitive speaker"
        );
        assert_eq!(find("No.7"), Some(29), "default is ノーマル");
        assert_eq!(find("四国めたん"), Some(2));
        assert_eq!(find("30"), Some(30));
        assert_eq!(find("6000"), None, "singing styles cannot speak text");
        assert_eq!(find("No.7/ない"), None);
        assert_eq!(find("No.8"), None);
        let s = find_style(&metas, &VoiceStyle::Id(30)).expect("30");
        assert_eq!(
            (s.speaker.as_str(), s.style.as_str()),
            ("No.7", "アナウンス")
        );
        assert!(describe_styles(&metas).contains(&"No.7/読み聞かせ".to_owned()));
    }

    #[test]
    fn broken_metas_are_an_error() {
        assert!(parse_metas("not json").is_err());
    }

    const PHRASES: &str = r#"[{"moras":[
        {"text":"ア","consonant":null,"consonant_length":null,"vowel":"a","vowel_length":0.1,"pitch":5.9},
        {"text":"メ","consonant":"m","consonant_length":0.05,"vowel":"e","vowel_length":0.09,"pitch":5.5}],
        "accent":1,"pause_mora":null,"is_interrogative":false}]"#;

    #[test]
    fn accent_phrases_parse_and_round_trip() {
        let mut phrases = parse_phrases(PHRASES).expect("phrases");
        assert_eq!(phrases.len(), 1);
        let p = &mut phrases[0];
        assert_eq!(p.reading(), "アメ");
        assert_eq!(p.accent, 1);
        assert!(!p.is_flat());
        assert_eq!(p.moras[1].consonant.as_deref(), Some("m"));
        assert!(p.set_accent(2));
        assert!(p.is_flat());
        assert!(!p.set_accent(0) && !p.set_accent(3));
        // Serialised back in the shape VOICEVOX expects (all fields present).
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&phrases).expect("json")).expect("v");
        assert_eq!(json[0]["accent"], 2);
        assert!(json[0]["pause_mora"].is_null());
        assert!(json[0]["moras"][0]["consonant"].is_null());
        assert_eq!(json[0]["moras"][1]["vowel"], "e");
    }

    #[test]
    fn speed_is_patched_into_the_query() {
        let q = with_speed(r#"{"speedScale":1.0,"x":1}"#, 0.9).expect("speed");
        let v: serde_json::Value = serde_json::from_str(&q).expect("json");
        assert!((v["speedScale"].as_f64().expect("f") - 0.9).abs() < 1e-6);
        assert_eq!(v["x"], 1);
        let same = with_speed(r#"{"speedScale":1.0}"#, f32::NAN).expect("speed");
        assert!(same.contains("1.0"));
        assert!(with_speed("nope", 1.0).is_err());
    }

    #[test]
    fn wav_decodes_to_samples() {
        let mut buf = Vec::new();
        {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 24_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::new(std::io::Cursor::new(&mut buf), spec).expect("w");
            for s in [0i16, 16384, -32768] {
                w.write_sample(s).expect("s");
            }
            w.finalize().expect("fin");
        }
        let speech = decode_wav(&buf).expect("decode");
        assert_eq!(speech.sample_rate, 24_000);
        assert_eq!(speech.samples, vec![0.0, 0.5, -1.0]);
        assert!(decode_wav(b"junk").is_err());
    }

    #[test]
    fn missing_install_is_a_clear_error_not_a_crash() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = VoicevoxEngine::load(&dir.path().join("voicevox"), &VoiceStyle::parse(""))
            .expect_err("must fail");
        assert!(matches!(err, TtsError::ModelMissing { .. }), "{err}");
        assert!(err.to_string().contains("emily models download voicevox"));
    }

    #[test]
    fn corrupt_install_is_an_error_not_a_crash() {
        if install::build().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = install::dir(tmp.path());
        for rel in [
            install::core_lib(&dir),
            install::ort_lib(&dir),
            install::dict_dir(&dir).join("sys.dic"),
            install::dict_dir(&dir).join("unk.dic"),
            install::dict_dir(&dir).join("char.bin"),
            install::dict_dir(&dir).join("matrix.bin"),
            install::voices_dir(&dir).join("6.vvm"),
        ] {
            std::fs::create_dir_all(rel.parent().expect("parent")).expect("dirs");
            std::fs::write(rel, b"not a real file").expect("write");
        }
        let err = VoicevoxEngine::load(&dir, &VoiceStyle::parse("")).expect_err("must fail");
        assert!(matches!(err, TtsError::Unavailable(_)), "{err}");
    }

    #[test]
    fn shared_returns_one_engine_per_voice() {
        let a = shared(Path::new("/models"), &VoiceStyle::parse("No.7/アナウンス"));
        let b = shared(Path::new("/models"), &VoiceStyle::parse("No.7/アナウンス"));
        let c = shared(Path::new("/models"), &VoiceStyle::parse("30"));
        assert!(Arc::ptr_eq(&a, &b));
        assert!(!Arc::ptr_eq(&a, &c));
        assert!(!a.is_loaded());
    }

    /// Lay the Phase 0 download out like an install (symlinks) under a temp dir.
    #[cfg(unix)]
    fn phase0_install() -> Option<(tempfile::TempDir, PathBuf)> {
        let home = std::env::var("HOME").ok()?;
        let src = Path::new(&home).join("Library/Caches/emily-phase0/voicevox");
        let tmp = tempfile::tempdir().ok()?;
        let dir = install::dir(tmp.path());
        let link = |from: PathBuf, to: PathBuf| {
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            assert!(from.exists(), "{} missing", from.display());
            std::os::unix::fs::symlink(from, to).unwrap();
        };
        let core = install::core_lib(&dir);
        let ort = install::ort_lib(&dir);
        link(
            src.join("voicevox_core-osx-arm64-0.17.1/lib")
                .join(core.file_name().unwrap()),
            core,
        );
        link(
            src.join("voicevox_onnxruntime-osx-arm64-1.17.3/lib")
                .join(ort.file_name().unwrap()),
            ort,
        );
        link(
            src.join("open_jtalk_dic_utf_8-1.11"),
            install::dict_dir(&dir),
        );
        link(
            src.join("models/6.vvm"),
            install::voices_dir(&dir).join("6.vvm"),
        );
        Some((tmp, dir))
    }

    /// Needs the Phase 0 download in `~/Library/Caches/emily-phase0/voicevox` (macOS arm64).
    /// Run with `cargo test -p emily-tts --release -- --ignored voicevox --nocapture`.
    #[cfg(unix)]
    #[test]
    #[ignore = "needs the Phase 0 VOICEVOX download"]
    fn voicevox_real_engine() {
        use std::time::Instant;
        let (_tmp, dir) = phase0_install().expect("phase 0 download");
        let t = Instant::now();
        let engine = VoicevoxEngine::load(&dir, &VoiceStyle::parse(DEFAULT_VOICE)).expect("load");
        println!("load: {:?}", t.elapsed());
        assert_eq!(engine.credit(), "VOICEVOX:No.7");

        let t = Instant::now();
        let speech = engine
            .synthesize("おばあさんは元気です。", 1.0)
            .expect("synth");
        println!("synth: {:?}", t.elapsed());
        let secs = speech.samples.len() as f32 / speech.sample_rate as f32;
        assert_eq!(speech.sample_rate, 24_000);
        assert!(secs > 0.5, "{secs}");
        let slow = engine
            .synthesize("おばあさんは元気です。", 0.8)
            .expect("slow");
        assert!(
            slow.samples.len() > speech.samples.len(),
            "speed is applied"
        );
        assert!(
            engine
                .synthesize("  ", 1.0)
                .expect("empty")
                .samples
                .is_empty()
        );
        // Pieces the sentence splitter makes of 「おはようございます。」 — your turn.
        for piece in ["「おはようございます。", "」", "「あ」", "『さ』。"] {
            let result = engine.synthesize(piece, 1.0);
            println!(
                "{piece:?}: {:?}",
                result
                    .as_ref()
                    .map(|s| s.samples.len())
                    .map_err(|e| e.to_string())
            );
            assert!(result.is_ok(), "{piece}");
        }
        assert!(
            engine
                .synthesize("」", 1.0)
                .expect("bracket")
                .samples
                .is_empty()
        );

        let t = Instant::now();
        let mut phrases = engine.analyze("雨").expect("analyze");
        println!("analyze: {:?}", t.elapsed());
        assert_eq!(phrases.len(), 1);
        assert_eq!(phrases[0].reading(), "アメ");
        assert_eq!(phrases[0].accent, 1);
        let before = engine.synthesize_phrases(&phrases, 1.0).expect("before");
        assert!(phrases[0].set_accent(2)); // 飴 (flat)
        let t = Instant::now();
        let after = engine.synthesize_phrases(&phrases, 1.0).expect("after");
        println!("synthesize_phrases: {:?}", t.elapsed());
        assert!(!after.samples.is_empty());
        assert_ne!(
            before.samples, after.samples,
            "accent edit changes the audio"
        );

        // The shared engine loads once and serves leases.
        let shared = shared(dir.parent().unwrap(), &VoiceStyle::parse(DEFAULT_VOICE));
        let lease = shared.get().expect("shared");
        assert!(
            !lease
                .synthesize("こんにちは。", 1.0)
                .unwrap()
                .samples
                .is_empty()
        );
    }
}
