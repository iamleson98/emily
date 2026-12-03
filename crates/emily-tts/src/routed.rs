//! Language-routed speech: pick a voice per chunk from the detected language.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use emily_core::config::{TtsBackend, TtsConfig};
use emily_core::{LazyModel, Lease};

use crate::error::TtsError;
use crate::lang::{kanji_label, split_spans};
use crate::mix;
use crate::polish;
use crate::span_cache::{self, SpanCache};
use crate::system::strip_say_commands;
use crate::voicevox::{self, SharedEngine, VoiceStyle};
use crate::{
    KokoroTts, OpenAiTts, Speech, SystemTts, TextToSpeech, looks_like_kokoro_voice, models,
};

/// Shown once when a configured macOS voice is not installed.
const INSTALL_HINT: &str = "Install a better voice in System Settings › Accessibility › \
Spoken Content › System Voice › Manage Voices";

/// How long a backend that failed to set up (missing model, Keychain denied, no API key) is
/// left alone before the next attempt. Keeps a broken backend from re-prompting per sentence.
const FAILURE_TTL: Duration = Duration::from_secs(5 * 60);

/// A backend plus the voice to use on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) backend: TtsBackend,
    /// Empty = the backend's own default voice.
    pub(crate) voice: String,
}

impl Target {
    /// Parse `"backend:voice"` (`kokoro:zf_xiaoxiao`, `system:Kyoko`, `openai:alloy`,
    /// `voicevox:No.7/アナウンス`).
    pub(crate) fn parse(spec: &str) -> Option<Self> {
        let (backend, voice) = spec.split_once(':')?;
        let backend = match backend.trim().to_ascii_lowercase().as_str() {
            "kokoro" => TtsBackend::Kokoro,
            "system" => TtsBackend::System,
            "openai" => TtsBackend::Openai,
            "voicevox" => TtsBackend::Voicevox,
            _ => return None,
        };
        Some(Self {
            backend,
            voice: voice.trim().to_owned(),
        })
    }
}

/// One line of `say -v '?'`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InstalledVoice {
    pub(crate) name: String,
    /// Locale such as `ja_JP`.
    pub(crate) locale: String,
}

/// Parse `say -v '?'` output: `Name<spaces>locale<spaces># sample text`. Names may contain
/// spaces and parentheses (`Eddy (Japanese (Japan))`), so the locale is the last token before `#`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn parse_say_voices(output: &str) -> Vec<InstalledVoice> {
    output
        .lines()
        .filter_map(|line| {
            let head = line.split('#').next()?.trim_end();
            let (name, locale) = head.rsplit_once(char::is_whitespace)?;
            let valid = locale.len() >= 5
                && locale.contains('_')
                && locale
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_');
            let name = name.trim();
            (valid && !name.is_empty()).then(|| InstalledVoice {
                name: name.to_owned(),
                locale: locale.to_owned(),
            })
        })
        .collect()
}

/// Parse the Windows voice listing: one `Name<TAB>en-US` line per voice. The culture is turned
/// into the `en_US` form of [`InstalledVoice::locale`].
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn parse_windows_voices(output: &str) -> Vec<InstalledVoice> {
    output
        .lines()
        .filter_map(|line| {
            let (name, culture) = line.trim_end().split_once('\t')?;
            let (name, culture) = (name.trim(), culture.trim());
            (!name.is_empty() && !culture.is_empty()).then(|| InstalledVoice {
                name: name.to_owned(),
                locale: culture.replace('-', "_"),
            })
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn installed_say_voices() -> Vec<InstalledVoice> {
    match Command::new("say").args(["-v", "?"]).output() {
        Ok(out) if out.status.success() => parse_say_voices(&String::from_utf8_lossy(&out.stdout)),
        _ => Vec::new(),
    }
}

/// The voices SAPI has installed, from a fixed PowerShell script (no quotes in it).
#[cfg(windows)]
fn installed_say_voices() -> Vec<InstalledVoice> {
    use std::os::windows::process::CommandExt;
    // CREATE_NO_WINDOW: no console window flashes up.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const LIST_SCRIPT: &str = "Add-Type -AssemblyName System.Speech; \
$s = New-Object System.Speech.Synthesis.SpeechSynthesizer; \
$s.GetInstalledVoices() | Where-Object { $_.Enabled } | ForEach-Object { $_.VoiceInfo.Name + [char]9 + $_.VoiceInfo.Culture.Name }";
    match Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", LIST_SCRIPT])
        .stdin(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        Ok(out) if out.status.success() => {
            parse_windows_voices(&String::from_utf8_lossy(&out.stdout))
        }
        _ => Vec::new(),
    }
}

/// No system voices elsewhere.
#[cfg(not(any(target_os = "macos", windows)))]
fn installed_say_voices() -> Vec<InstalledVoice> {
    Vec::new()
}

/// The locale prefix of voices that can speak `lang`.
fn locale_prefix(lang: &str) -> &'static str {
    match lang {
        "ja" => "ja_",
        "zh" => "zh_",
        "en" => "en_",
        _ => "\0",
    }
}

/// Pick the installed voice for a requested macOS voice: the voice itself if present, otherwise
/// any installed voice of the language's locale (preferring plain names over the novelty
/// "Eddy (Japanese (Japan))" variants), otherwise `None`.
pub(crate) fn pick_system_voice(
    installed: &[InstalledVoice],
    wanted: &str,
    lang: &str,
) -> Option<String> {
    if wanted.is_empty() {
        return Some(String::new());
    }
    if let Some(v) = installed
        .iter()
        .find(|v| v.name.eq_ignore_ascii_case(wanted))
    {
        return Some(v.name.clone());
    }
    let prefix = locale_prefix(lang);
    let mut candidates: Vec<&InstalledVoice> = installed
        .iter()
        .filter(|v| v.locale.starts_with(prefix))
        .collect();
    candidates.sort_by_key(|v| (v.name.contains('('), v.name.clone()));
    candidates.first().map(|v| v.name.clone())
}

/// Backends created on first use, shared by all routes.
struct Backends {
    cfg: TtsConfig,
    /// The Kokoro engine (326 MB model plus ONNX working memory): loaded on first use or
    /// [`TextToSpeech::prewarm`] and unloaded after the idle period. Calls that arrive while it
    /// loads wait for the load.
    kokoro: LazyModel<KokoroTts, TtsError>,
    system: Mutex<HashMap<String, Arc<SystemTts>>>,
    openai: Mutex<HashMap<String, Arc<OpenAiTts>>>,
    /// Where `models_dir/voicevox` lives. The engine itself is the process-wide
    /// [`voicevox::shared`] one (about 200 MB), so a plugin using the same voice shares it.
    models_dir: PathBuf,
    /// Idle period handed to every VOICEVOX engine this router uses.
    voicevox_idle: Mutex<Duration>,
    /// Backends that failed to set up, with the time and message of the failure.
    failed: Mutex<HashMap<BackendKey, (Instant, String)>>,
    failure_ttl: Duration,
    /// Recently spoken short spans of the local voices (a drill repeats a few of them), so a
    /// repeat is not synthesised again and does not even wake the engine.
    spans: Mutex<SpanCache>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum BackendKey {
    Kokoro,
    OpenAi(String),
    Voicevox,
}

/// A copy of a load error, for every caller that waited for the same load.
fn clone_error(e: &TtsError) -> TtsError {
    match e {
        TtsError::ModelMissing { dir, missing, id } => TtsError::ModelMissing {
            dir: dir.clone(),
            missing: missing.clone(),
            id: id.clone(),
        },
        TtsError::UnknownModel(m) => TtsError::UnknownModel(m.clone()),
        TtsError::UnknownVoice { voice, available } => TtsError::UnknownVoice {
            voice: voice.clone(),
            available: available.clone(),
        },
        TtsError::Unavailable(m) => TtsError::Unavailable(m.clone()),
        other => TtsError::Synthesis(other.to_string()),
    }
}

/// The directory and default voice of the configured Kokoro model, after checking that its
/// files exist and the voice resolves. Loads nothing.
fn kokoro_setup(cfg: &TtsConfig, models_dir: &Path) -> Result<(PathBuf, String), TtsError> {
    let dir = models::resolve_dir(&cfg.kokoro_model, models_dir);
    let info = match models::find(&cfg.kokoro_model) {
        Some(info) => info,
        None if dir.is_absolute() && dir.is_dir() => models::infer(&dir),
        None => return Err(TtsError::UnknownModel(cfg.kokoro_model.clone())),
    };
    let missing = models::missing_files(info, &dir);
    if !missing.is_empty() {
        return Err(TtsError::ModelMissing {
            dir,
            missing: missing.join(", "),
            id: info.id.to_owned(),
        });
    }
    let voice = if looks_like_kokoro_voice(&cfg.voice) {
        cfg.voice.as_str()
    } else {
        "af_heart"
    };
    crate::kokoro::resolve_voice(info.voices, voice)?;
    Ok((dir, voice.to_owned()))
}

fn load_kokoro(cfg: &TtsConfig, models_dir: &Path) -> Result<KokoroTts, TtsError> {
    let (dir, voice) = kokoro_setup(cfg, models_dir)?;
    KokoroTts::load(&dir, &voice, cfg.speed, 0)
}

fn poisoned() -> TtsError {
    TtsError::Synthesis("backend cache poisoned".into())
}

/// Bump when synthesis changes in a way that alters the audio of a sentence. (Changes to the
/// trimming, loudness and pause stage are caught by [`polish_fingerprint`].)
const CACHE_FORMAT: u32 = 2;

/// 64-bit FNV-1a over `bytes`, continuing from `hash`.
fn fnv1a(mut hash: u64, bytes: &[u8]) -> u64 {
    for b in bytes {
        hash = (hash ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// A fingerprint of what [`polish::finish_chunk`] does: a fixed test signal run through it with
/// several kinds of text, hashed. Part of the cache identity, so changing the post-processing
/// (trim thresholds, loudness target, pause lengths) retires saved audio without anyone having
/// to remember to bump [`CACHE_FORMAT`].
fn polish_fingerprint() -> u64 {
    static FINGERPRINT: OnceLock<u64> = OnceLock::new();
    *FINGERPRINT.get_or_init(|| {
        let rate = 24_000_u32;
        let probe = || Speech {
            samples: (0..rate as usize)
                .map(|i| {
                    let edge = i < 3_000 || i >= rate as usize - 3_000;
                    let amp = if edge { 0.001 } else { 0.3 };
                    amp * (i as f32 * 0.05).sin()
                })
                .collect(),
            sample_rate: rate,
        };
        let mut hash = 0xcbf2_9ce4_8422_2325;
        for text in ["Hello there.", "Really?", "Well, okay", "Wow!", "One two..."] {
            let out = polish::finish_chunk(probe(), text);
            hash = fnv1a(hash, &(out.samples.len() as u64).to_le_bytes());
            hash = fnv1a(hash, &out.sample_rate.to_le_bytes());
            for s in &out.samples {
                hash = fnv1a(hash, &s.to_bits().to_le_bytes());
            }
        }
        hash
    })
}

/// Size and modification time (seconds) of `path`, `0:0` when it is missing.
fn file_stamp(path: &Path) -> String {
    let meta = std::fs::metadata(path).ok();
    let secs = meta
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    format!("{}:{secs}", meta.map_or(0, |m| m.len()))
}

impl Backends {
    /// See [`TextToSpeech::cache_identity`]. Only an all-local setup has one: Kokoro as the
    /// default voice, with local voices (Kokoro or VOICEVOX) for the other languages, and every
    /// configured VOICEVOX voice installed (without it Japanese goes to a system voice that
    /// depends on the Mac). The text covers every setting that reaches the audio, the size and
    /// modification time of the model files (a re-download or upgrade changes them), the
    /// VOICEVOX files, and a fingerprint of the post-processing.
    fn cache_identity(&self) -> Option<String> {
        let targets: Vec<Target> = self
            .cfg
            .voices
            .values()
            .map(|spec| Target::parse(spec))
            .collect::<Option<_>>()?;
        let local = |t: &Target| matches!(t.backend, TtsBackend::Kokoro | TtsBackend::Voicevox);
        if self.cfg.backend != TtsBackend::Kokoro || !targets.iter().all(local) {
            return None;
        }
        let voicevox = if targets.iter().any(|t| t.backend == TtsBackend::Voicevox) {
            if !voicevox::install::is_installed(&self.models_dir) {
                return None;
            }
            voicevox::install::signature(&self.models_dir)
        } else {
            String::new()
        };
        let dir = models::resolve_dir(&self.cfg.kokoro_model, &self.models_dir);
        let info = models::find(&self.cfg.kokoro_model).unwrap_or_else(|| models::infer(&dir));
        Some(format!(
            "tts{CACHE_FORMAT}|{:?}|{}:{}|voices.bin:{}|voicevox:{voicevox}|polish:{:016x}",
            self.cfg,
            info.model_file,
            file_stamp(&dir.join(info.model_file)),
            file_stamp(&dir.join("voices.bin")),
            polish_fingerprint(),
        ))
    }

    /// The error to return instead of retrying `key`, while its last failure is recent.
    fn recent_failure(&self, key: &BackendKey) -> Option<TtsError> {
        let mut failed = self.failed.lock().ok()?;
        match failed.get(key) {
            Some((at, msg)) if at.elapsed() < self.failure_ttl => {
                Some(TtsError::Unavailable(msg.clone()))
            }
            Some(_) => {
                failed.remove(key);
                None
            }
            None => None,
        }
    }

    /// Run `create`, remembering a failure so the next attempts within the TTL fail fast.
    fn guarded<T>(
        &self,
        key: BackendKey,
        create: impl FnOnce() -> Result<T, TtsError>,
    ) -> Result<T, TtsError> {
        if let Some(e) = self.recent_failure(&key) {
            return Err(e);
        }
        create().inspect_err(|e| {
            if let Ok(mut failed) = self.failed.lock() {
                failed.insert(key, (Instant::now(), e.to_string()));
            }
        })
    }

    /// The Kokoro engine, waiting for it to load if necessary. Failures are remembered for
    /// [`FAILURE_TTL`] like for the other backends, so a broken model costs one attempt per
    /// pause, not one per sentence.
    fn kokoro(&self) -> Result<Lease<KokoroTts>, TtsError> {
        if let Some(e) = self.recent_failure(&BackendKey::Kokoro) {
            return Err(e);
        }
        match self.kokoro.get() {
            Ok(lease) => Ok(lease),
            Err(e) => {
                let err = clone_error(&e);
                if let Ok(mut failed) = self.failed.lock() {
                    failed.insert(BackendKey::Kokoro, (Instant::now(), err.to_string()));
                }
                Err(err)
            }
        }
    }

    /// The shared VOICEVOX engine for `voice` (not yet loaded), after checking the install.
    fn voicevox_engine(&self, voice: &str) -> Result<Arc<SharedEngine>, TtsError> {
        if let Some(e) = self.recent_failure(&BackendKey::Voicevox) {
            return Err(e);
        }
        voicevox::check_installed(&voicevox::install::dir(&self.models_dir)).inspect_err(|e| {
            self.remember_failure(BackendKey::Voicevox, e);
        })?;
        let engine = voicevox::shared(&self.models_dir, &VoiceStyle::parse(voice));
        if let Ok(idle) = self.voicevox_idle.lock() {
            engine.set_idle(*idle);
        }
        Ok(engine)
    }

    /// The VOICEVOX engine, waiting for it to load if necessary. Failures are remembered like
    /// Kokoro's so a broken install costs one attempt per pause.
    fn voicevox(&self, voice: &str) -> Result<Lease<voicevox::VoicevoxEngine>, TtsError> {
        let engine = self.voicevox_engine(voice)?;
        engine.get().map_err(|e| {
            let err = clone_error(&e);
            self.remember_failure(BackendKey::Voicevox, &err);
            err
        })
    }

    fn remember_failure(&self, key: BackendKey, e: &TtsError) {
        if let Ok(mut failed) = self.failed.lock() {
            failed.insert(key, (Instant::now(), e.to_string()));
        }
    }

    fn system(&self, voice: &str) -> Result<Arc<SystemTts>, TtsError> {
        let mut map = self.system.lock().map_err(|_| poisoned())?;
        Ok(Arc::clone(map.entry(voice.to_owned()).or_insert_with(
            || {
                let voice = (!voice.is_empty()).then(|| voice.to_owned());
                Arc::new(SystemTts::new(voice, self.cfg.speed))
            },
        )))
    }

    fn openai(&self, voice: &str) -> Result<Arc<OpenAiTts>, TtsError> {
        let mut map = self.openai.lock().map_err(|_| poisoned())?;
        if let Some(t) = map.get(voice) {
            return Ok(Arc::clone(t));
        }
        let key = self.guarded(BackendKey::OpenAi(voice.to_owned()), || {
            Ok(emily_core::secrets::resolve("openai", None)?)
        })?;
        let voice_name = if voice.is_empty() { "alloy" } else { voice };
        let tts = Arc::new(OpenAiTts::new(
            key,
            self.cfg.openai_model.clone(),
            voice_name.to_owned(),
            self.cfg.speed,
        ));
        map.insert(voice.to_owned(), Arc::clone(&tts));
        Ok(tts)
    }

    /// Speak one span, from the memory of recent spans when this voice has said exactly this
    /// before. Only the local voices are remembered (the system voice is already instant and a
    /// cloud voice costs money, so a repeat there is rare enough not to be worth the memory).
    fn speak(&self, target: &Target, text: &str) -> Result<Speech, TtsError> {
        let remembered = matches!(target.backend, TtsBackend::Kokoro | TtsBackend::Voicevox)
            && SpanCache::wanted(text);
        if !remembered {
            return self.synthesize_span(target, text);
        }
        let key = span_cache::key(&format!("{:?}", target.backend), &target.voice, text);
        let hit = self.spans.lock().ok().and_then(|mut c| c.get(&key));
        if let Some(speech) = hit {
            tracing::debug!(chars = text.chars().count(), "span repeated; not synthesised");
            return Ok(speech);
        }
        let speech = self.synthesize_span(target, text)?;
        if let Ok(mut cache) = self.spans.lock() {
            cache.put(key, &speech);
        }
        Ok(speech)
    }

    fn synthesize_span(&self, target: &Target, text: &str) -> Result<Speech, TtsError> {
        match target.backend {
            TtsBackend::Kokoro => {
                let engine = self.kokoro()?;
                let waited = engine.waited();
                if !waited.is_zero() {
                    // The voice was still loading (or unloaded) when the sentence was ready.
                    tracing::info!(
                        tts_wait_ms = waited.as_millis() as u64,
                        "speech waited for the voice to load"
                    );
                }
                if target.voice.is_empty() {
                    engine.synthesize(text)
                } else {
                    engine.synthesize_with_voice(text, &target.voice)
                }
            }
            TtsBackend::System => self.system(&target.voice)?.synthesize(text),
            TtsBackend::Openai => self.openai(&target.voice)?.synthesize(text),
            TtsBackend::Voicevox => {
                let engine = self.voicevox(&target.voice)?;
                engine.synthesize(text, self.cfg.japanese_speed)
            }
        }
    }
}

/// Text-to-speech that picks the voice by the language of each chunk (see [`crate::detect_language`]).
///
/// Chunks in a language with an entry in [`TtsConfig::voices`] use that `backend:voice`; all
/// others use the default backend and voice. Backends are created on first use and cached, and
/// Kokoro voices share one loaded model. If a routed backend cannot be used (missing macOS
/// voice with no same-locale substitute, missing Kokoro model, missing API key), the chunk is
/// spoken with the default instead, so the assistant never goes silent over a voice choice.
pub struct RoutedTts {
    default: Target,
    voices: BTreeMap<String, Target>,
    backends: Backends,
    /// `say -v '?'`, queried once.
    installed: OnceLock<Vec<InstalledVoice>>,
    /// Source of `installed`; replaced in tests.
    list_installed: fn() -> Vec<InstalledVoice>,
    hinted: AtomicBool,
    /// Language of Han-only text (`tts.kanji_language`): `"ja"` or `"zh"`.
    kanji: &'static str,
    /// Backends whose failure was already warned about (and when), so a fallback logs once per
    /// failure TTL instead of once per sentence.
    warned: Mutex<HashMap<BackendKey, Instant>>,
}

impl RoutedTts {
    /// Build from config. Nothing is loaded except the default backend when it is Kokoro (so a
    /// missing model is reported at startup, with the `emily models download` hint).
    pub fn new(cfg: &TtsConfig, models_dir: &Path) -> Result<Self, TtsError> {
        Self::with_idle_unload(cfg, models_dir, Duration::ZERO)
    }

    /// Like [`RoutedTts::new`], unloading the Kokoro engine after `idle` without use (zero:
    /// never). The model's files are still verified now (a missing model is reported at
    /// start-up), but it is only loaded by the first sentence or [`TextToSpeech::prewarm`].
    pub fn with_idle_unload(
        cfg: &TtsConfig,
        models_dir: &Path,
        idle: Duration,
    ) -> Result<Self, TtsError> {
        Self::build(cfg, models_dir, idle, installed_say_voices)
    }

    fn build(
        cfg: &TtsConfig,
        models_dir: &Path,
        idle: Duration,
        list_installed: fn() -> Vec<InstalledVoice>,
    ) -> Result<Self, TtsError> {
        let default = default_target(cfg);
        let mut voices = BTreeMap::new();
        for (lang, spec) in &cfg.voices {
            match Target::parse(spec) {
                Some(t) => {
                    voices.insert(lang.trim().to_ascii_lowercase(), t);
                }
                None if spec
                    .trim_start()
                    .to_ascii_lowercase()
                    .starts_with("vieneu:") =>
                {
                    tracing::warn!(
                        language = lang.as_str(),
                        spec = spec.as_str(),
                        "ignoring tts voice: the VieNeu backend (Vietnamese) was removed"
                    );
                }
                None => tracing::warn!(
                    language = lang.as_str(),
                    spec = spec.as_str(),
                    "ignoring tts voice: expected `kokoro:<voice>`, `system:<voice>`, `openai:<voice>` or `voicevox:<voice>`"
                ),
            }
        }
        let backends = Backends {
            cfg: cfg.clone(),
            kokoro: {
                let (cfg, dir) = (cfg.clone(), models_dir.to_path_buf());
                LazyModel::new("tts", idle, move || load_kokoro(&cfg, &dir))
            },
            system: Mutex::new(HashMap::new()),
            openai: Mutex::new(HashMap::new()),
            models_dir: models_dir.to_path_buf(),
            voicevox_idle: Mutex::new(idle),
            failed: Mutex::new(HashMap::new()),
            failure_ttl: FAILURE_TTL,
            spans: Mutex::default(),
        };
        match default.backend {
            TtsBackend::Kokoro => {
                kokoro_setup(cfg, models_dir)?;
            }
            TtsBackend::Openai => {
                backends.openai(&default.voice)?;
            }
            TtsBackend::Voicevox => {
                voicevox::check_installed(&voicevox::install::dir(models_dir))?;
            }
            TtsBackend::System => {}
        }
        Ok(Self {
            default,
            voices,
            backends,
            installed: OnceLock::new(),
            list_installed,
            hinted: AtomicBool::new(false),
            kanji: kanji_label(&cfg.kanji_language),
            warned: Mutex::new(HashMap::new()),
        })
    }

    /// Which backend and voice speak `text`.
    #[cfg(test)]
    pub(crate) fn route(&self, text: &str) -> Target {
        self.route_lang(crate::lang::detect_language_with(text, self.kanji))
    }

    /// Which backend and voice speak a span of language `lang` (`None` = default).
    fn route_lang(&self, lang: Option<&str>) -> Target {
        let Some(lang) = lang else {
            return self.default.clone();
        };
        let Some(target) = self.voices.get(lang) else {
            return self.default.clone();
        };
        if target.backend != TtsBackend::System {
            return target.clone();
        }
        self.resolve_system(target, lang)
    }

    /// The installed macOS/Windows voice that stands in for the system voice `target` in `lang`
    /// (the voice itself, another voice of the language, or the default voice).
    fn resolve_system(&self, target: &Target, lang: &str) -> Target {
        let installed = self.installed.get_or_init(self.list_installed);
        match pick_system_voice(installed, &target.voice, lang) {
            Some(voice) => {
                if !voice.eq_ignore_ascii_case(&target.voice) {
                    tracing::info!(
                        language = lang,
                        wanted = target.voice.as_str(),
                        using = voice.as_str(),
                        "macOS voice not installed; using another voice for this language"
                    );
                    self.hint_once();
                }
                Target {
                    backend: TtsBackend::System,
                    voice,
                }
            }
            None => {
                tracing::warn!(
                    language = lang,
                    wanted = target.voice.as_str(),
                    "no macOS voice for this language; using the default voice"
                );
                self.hint_once();
                self.default.clone()
            }
        }
    }

    fn hint_once(&self) {
        if !self.hinted.swap(true, Ordering::Relaxed) {
            tracing::warn!("{INSTALL_HINT}");
        }
    }
}

/// The configured default backend and voice, ignoring a Kokoro-style voice on other backends.
fn default_target(cfg: &TtsConfig) -> Target {
    let voice = cfg.voice.trim();
    let voice = if cfg.backend != TtsBackend::Kokoro && looks_like_kokoro_voice(voice) {
        ""
    } else {
        voice
    };
    Target {
        backend: cfg.backend,
        voice: voice.to_owned(),
    }
}

impl RoutedTts {
    /// The voice that stands in for `target` when its backend cannot be set up, if it has a
    /// better one than the default voice. VOICEVOX only speaks Japanese, so the default (an
    /// English voice) would be wrong: Japanese falls back to the system Japanese voice (Kyoko).
    fn fallback_for(&self, target: &Target) -> Option<Target> {
        match target.backend {
            TtsBackend::Voicevox => {
                let kyoko = Target {
                    backend: TtsBackend::System,
                    voice: "Kyoko".into(),
                };
                Some(self.resolve_system(&kyoko, "ja"))
            }
            _ => None,
        }
    }

    /// Log that `target` is unavailable, once per failure TTL.
    fn warn_unavailable(&self, target: &Target, using: &Target, e: &TtsError) {
        let key = match target.backend {
            TtsBackend::Voicevox => BackendKey::Voicevox,
            TtsBackend::Kokoro => BackendKey::Kokoro,
            _ => BackendKey::OpenAi(target.voice.clone()),
        };
        let ttl = self.backends.failure_ttl;
        let due = self.warned.lock().is_ok_and(|mut w| {
            let due = w.get(&key).is_none_or(|at| at.elapsed() >= ttl);
            if due {
                w.insert(key, Instant::now());
            }
            due
        });
        if due {
            tracing::warn!(error = %e, ?target, ?using, "routed voice unavailable; using another voice");
        }
    }

    /// Speak one chunk with `target`, falling back (to the target's own fallback voice, else the
    /// default voice) when the routed backend cannot be set up.
    ///
    /// With `exact`, a voice that cannot be used is an error instead: the caller wants this
    /// voice's audio or nothing.
    fn speak_chunk(&self, target: &Target, text: &str, exact: bool) -> Result<Speech, TtsError> {
        match self.backends.speak(target, text) {
            Err(e) if exact && is_unavailable(&e) => Err(e),
            Err(e) if *target != self.default && is_unavailable(&e) => {
                let using = self
                    .fallback_for(target)
                    .unwrap_or_else(|| self.default.clone());
                self.warn_unavailable(target, &using, &e);
                self.backends.speak(&using, text)
            }
            Err(e) if *target == self.default && is_unavailable(&e) => {
                // A default that has its own fallback (VOICEVOX not installed) still speaks.
                match self.fallback_for(target) {
                    Some(using) => {
                        self.warn_unavailable(target, &using, &e);
                        self.backends.speak(&using, text)
                    }
                    None => Err(e),
                }
            }
            other => other,
        }
    }

    /// The text split into per-voice chunks (adjacent spans on the same voice are merged).
    fn plan(&self, text: &str) -> Vec<(Target, String)> {
        let mut plan: Vec<(Target, String)> = Vec::new();
        for span in split_spans(text, self.kanji) {
            let target = self.route_lang(span.lang);
            match plan.last_mut() {
                Some((t, chunk)) if *t == target => {
                    chunk.push(' ');
                    chunk.push_str(&span.text);
                }
                _ => plan.push((target, span.text)),
            }
        }
        plan
    }
}

impl RoutedTts {
    /// The default target and every routed one.
    fn targets(&self) -> impl Iterator<Item = &Target> {
        std::iter::once(&self.default).chain(self.voices.values())
    }

    /// Synthesise `text` (already stripped of `say` commands) per language span, unpolished.
    ///
    /// With `exact`, nothing is substituted: a span whose voice is unavailable or fails makes the
    /// whole call fail, instead of being spoken by another voice or left out.
    fn synthesize_planned(&self, text: &str, exact: bool) -> Result<Speech, TtsError> {
        let plan = self.plan(text);
        match plan.as_slice() {
            [] => self.speak_chunk(&self.default, "", exact),
            [(target, _)] => self.speak_chunk(target, text.trim(), exact),
            _ if exact => {
                let parts = plan
                    .iter()
                    .map(|(target, chunk)| self.speak_chunk(target, chunk, true))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(mix::concat(parts))
            }
            _ => {
                // A Japanese span that fails is retried with the Japanese fallback voice, not with
                // the default (English) one, which would read it as noise.
                let parts = speak_each(
                    &plan,
                    |target| {
                        self.fallback_for(target)
                            .unwrap_or_else(|| self.default.clone())
                    },
                    |target, chunk| self.speak_chunk(target, chunk, false),
                )?;
                Ok(mix::concat(parts))
            }
        }
    }
}

/// Speak every chunk of a mixed reply. A chunk that fails (a Japanese span that cannot be parsed
/// or synthesised) is tried again with the voice `retry_with` names for its target (the Japanese
/// fallback voice for a Japanese span, else the default voice), and if that fails too it is skipped,
/// so the rest of the reply still plays. Only when no chunk at all could be spoken is the last
/// error returned.
fn speak_each(
    plan: &[(Target, String)],
    retry_with: impl Fn(&Target) -> Target,
    mut speak: impl FnMut(&Target, &str) -> Result<Speech, TtsError>,
) -> Result<Vec<Speech>, TtsError> {
    let mut parts = Vec::with_capacity(plan.len());
    let mut last_error = None;
    for (target, chunk) in plan {
        let mut result = speak(target, chunk);
        if let Err(first) = &result {
            tracing::warn!(error = %first, ?target, "a span could not be spoken");
            let retry = retry_with(target);
            if retry != *target {
                result = speak(&retry, chunk);
            }
        }
        match result {
            Ok(speech) => parts.push(speech),
            Err(e) => {
                tracing::warn!(error = %e, ?target, "skipping a span that could not be spoken");
                last_error = Some(e);
            }
        }
    }
    match (parts.is_empty(), last_error) {
        (true, Some(e)) => Err(e),
        _ => Ok(parts),
    }
}

impl RoutedTts {
    fn synthesize_inner(&self, text: &str, exact: bool) -> Result<Speech, TtsError> {
        // `say` embedded commands could otherwise be split across spans and slip through.
        let text = strip_say_commands(text);
        let started = Instant::now();
        let raw = self.synthesize_planned(&text, exact)?;
        let synth = started.elapsed();
        let audio_secs = raw.samples.len() as f32 / raw.sample_rate.max(1) as f32;
        // The one place every engine's chunk is trimmed and given its end-of-chunk pause.
        let speech = polish::finish_chunk(raw, &text);
        tracing::debug!(
            chars = text.chars().count(),
            synth_ms = synth.as_millis() as u64,
            raw_audio_ms = (audio_secs * 1000.0) as u64,
            rtf = synth.as_secs_f32() / audio_secs.max(0.001),
            "chunk synthesised"
        );
        Ok(speech)
    }
}

impl TextToSpeech for RoutedTts {
    fn synthesize(&self, text: &str) -> Result<Speech, TtsError> {
        self.synthesize_inner(text, false)
    }

    fn synthesize_exact(&self, text: &str) -> Result<Speech, TtsError> {
        self.synthesize_inner(text, true)
    }

    fn cache_identity(&self) -> Option<String> {
        self.backends.cache_identity()
    }

    fn set_idle_unload(&self, idle: Duration) {
        self.backends.kokoro.set_idle(idle);
        if let Ok(mut current) = self.backends.voicevox_idle.lock() {
            *current = idle;
        }
        for target in self.targets() {
            if target.backend == TtsBackend::Voicevox
                && let Ok(engine) = self.backends.voicevox_engine(&target.voice)
            {
                engine.set_idle(idle);
            }
        }
    }

    fn prewarm(&self) {
        let uses_kokoro = self.default.backend == TtsBackend::Kokoro
            || self
                .voices
                .values()
                .any(|t| t.backend == TtsBackend::Kokoro);
        if uses_kokoro {
            self.backends.kokoro.prewarm();
        }
        // Only when installed: otherwise the first sentence falls back without a failed load.
        for target in self.targets() {
            if target.backend == TtsBackend::Voicevox
                && let Ok(engine) = self.backends.voicevox_engine(&target.voice)
            {
                engine.prewarm();
            }
        }
    }

    fn warm(&self) {
        let installed = self.installed.get_or_init(self.list_installed);
        let targets = std::iter::once((&self.default, None))
            .chain(self.voices.iter().map(|(l, t)| (t, Some(l.as_str()))));
        for (target, lang) in targets {
            match target.backend {
                TtsBackend::System => {
                    let voice = lang
                        .and_then(|l| pick_system_voice(installed, &target.voice, l))
                        .unwrap_or_else(|| target.voice.clone());
                    let _ = self.backends.system(&voice);
                }
                // Loading the model is expensive: only the default engine is created eagerly
                // (in `new`); routed Kokoro voices load on first use.
                TtsBackend::Kokoro | TtsBackend::Voicevox => {}
                TtsBackend::Openai => {
                    if let Err(e) = self.backends.openai(&target.voice) {
                        tracing::warn!(error = %e, "OpenAI TTS not available");
                    }
                }
            }
        }
    }
}

/// Errors that mean "this backend cannot be set up", as opposed to a failed synthesis.
fn is_unavailable(e: &TtsError) -> bool {
    matches!(
        e,
        TtsError::ModelMissing { .. }
            | TtsError::UnknownModel(_)
            | TtsError::UnknownVoice { .. }
            | TtsError::Unavailable(_)
            | TtsError::Config(_)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn voice(name: &str, locale: &str) -> InstalledVoice {
        InstalledVoice {
            name: name.into(),
            locale: locale.into(),
        }
    }

    const SAY_OUTPUT: &str = "\
Eddy (Japanese (Japan)) ja_JP    # こんにちは! 私の名前はEddyです。
Kyoko               ja_JP    # こんにちは! 私の名前はKyokoです。
Samantha            en_US    # Hello! My name is Samantha.
Tingting            zh_CN    # 你好！我叫婷婷。
garbage line without locale
";

    #[test]
    fn parses_windows_listing() {
        let v = parse_windows_voices(
            "Microsoft David Desktop\ten-US\r\nMicrosoft Zira Desktop\ten-US\r\nbad line\r\n",
        );
        assert_eq!(v.len(), 2);
        assert_eq!(v[0], voice("Microsoft David Desktop", "en_US"));
        assert!(parse_windows_voices("").is_empty());
    }

    #[test]
    fn parses_say_listing() {
        let v = parse_say_voices(SAY_OUTPUT);
        assert_eq!(v.len(), 4);
        assert_eq!(v[0], voice("Eddy (Japanese (Japan))", "ja_JP"));
        assert_eq!(v[2], voice("Samantha", "en_US"));
        assert!(parse_say_voices("").is_empty());
    }

    #[test]
    fn target_parsing() {
        let t = Target::parse("system:Kyoko").unwrap();
        assert_eq!((t.backend, t.voice.as_str()), (TtsBackend::System, "Kyoko"));
        assert_eq!(
            Target::parse(" Kokoro : zf_xiaoxiao ").unwrap().backend,
            TtsBackend::Kokoro
        );
        let v = Target::parse("voicevox:No.7/アナウンス").unwrap();
        assert_eq!(
            (v.backend, v.voice.as_str()),
            (TtsBackend::Voicevox, "No.7/アナウンス")
        );
        assert!(Target::parse("kyoko").is_none());
        assert!(Target::parse("espeak:x").is_none());
    }

    #[test]
    fn removed_vieneu_prefix_is_ignored() {
        // Old configs may still say `vi = "vieneu:Kim Thanh"`: no backend, just a warning.
        assert!(Target::parse("vieneu:Kim Thanh").is_none());
        let mut cfg = system_cfg();
        cfg.voices.insert("vi".into(), "vieneu:Kim Thanh".into());
        let r = router(&cfg, all_voices);
        assert!(!r.voices.contains_key("vi"));
        assert_eq!(r.route("Xin chào").voice, "Samantha");
    }

    #[test]
    fn missing_voice_falls_back_within_the_locale() {
        let installed = parse_say_voices(SAY_OUTPUT);
        assert_eq!(
            pick_system_voice(&installed, "kyoko", "ja").as_deref(),
            Some("Kyoko")
        );
        // Kyoko requested but absent: the plain-named ja voice beats the novelty "Eddy (...)".
        let without_kyoko: Vec<_> = installed
            .iter()
            .filter(|v| v.name != "Kyoko")
            .cloned()
            .collect();
        assert_eq!(
            pick_system_voice(&without_kyoko, "Kyoko", "ja").as_deref(),
            Some("Eddy (Japanese (Japan))")
        );
        assert_eq!(
            pick_system_voice(&installed, "Nobody", "ja").as_deref(),
            Some("Kyoko")
        );
        assert_eq!(
            pick_system_voice(&[voice("Samantha", "en_US")], "Kyoko", "ja"),
            None
        );
        assert_eq!(pick_system_voice(&installed, "", "ja").as_deref(), Some(""));
    }

    fn router(cfg: &TtsConfig, installed: fn() -> Vec<InstalledVoice>) -> RoutedTts {
        RoutedTts::build(cfg, Path::new("/nonexistent"), Duration::ZERO, installed).unwrap()
    }

    /// A models folder with the files of the default Kokoro model (empty, but non-zero sized).
    fn fake_models(voices_bytes: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("kokoro-multi-lang");
        std::fs::create_dir_all(model.join("espeak-ng-data")).unwrap();
        std::fs::create_dir_all(model.join("dict")).unwrap();
        for f in ["model.onnx", "tokens.txt", "lexicon-us-en.txt", "lexicon-zh.txt"] {
            std::fs::write(model.join(f), b"x").unwrap();
        }
        std::fs::write(model.join("voices.bin"), vec![1u8; voices_bytes]).unwrap();
        dir
    }

    /// All-Kokoro: Chinese by Kokoro, Japanese not routed (VOICEVOX is tested separately).
    fn kokoro_cfg() -> TtsConfig {
        TtsConfig {
            kokoro_model: "kokoro-multi-lang".into(),
            voices: BTreeMap::from([("zh".to_owned(), "kokoro:zf_xiaoxiao".to_owned())]),
            ..TtsConfig::default()
        }
    }

    fn identity_of(cfg: &TtsConfig, models: &Path) -> Option<String> {
        RoutedTts::build(cfg, models, Duration::ZERO, all_voices)
            .unwrap()
            .cache_identity()
    }

    #[test]
    fn a_local_voice_has_an_identity_that_follows_every_setting_and_the_model_files() {
        let models = fake_models(10);
        let base = identity_of(&kokoro_cfg(), models.path()).expect("local voice");
        assert_eq!(identity_of(&kokoro_cfg(), models.path()), Some(base.clone()));

        let changed = |edit: fn(&mut TtsConfig)| {
            let mut cfg = kokoro_cfg();
            edit(&mut cfg);
            identity_of(&cfg, models.path()).expect("still local")
        };
        assert_ne!(changed(|c| c.voice = "af_bella".into()), base, "voice");
        assert_ne!(changed(|c| c.speed = 1.2), base, "speed");
        assert_ne!(changed(|c| c.japanese_speed = 0.8), base, "japanese speed");
        assert_ne!(
            changed(|c| {
                c.voices.insert("ja".into(), "kokoro:jf_alpha".into());
            }),
            base,
            "language voice"
        );
        // A model file of another size (re-downloaded, upgraded) is another voice.
        let other = fake_models(11);
        assert_ne!(identity_of(&kokoro_cfg(), other.path()), Some(base.clone()));
        // So is one replaced by a file of the same size but another date.
        let voices = models.path().join("kokoro-multi-lang").join("voices.bin");
        std::fs::File::options()
            .write(true)
            .open(&voices)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(86_400))
            .unwrap();
        assert_ne!(identity_of(&kokoro_cfg(), models.path()), Some(base));
    }

    #[test]
    fn a_configured_voicevox_voice_that_is_not_installed_means_no_identity() {
        // The default config routes Japanese to VOICEVOX, which is not installed here: Japanese
        // would be spoken by whichever system voice the Mac has.
        let models = fake_models(10);
        assert!(!voicevox::install::is_installed(models.path()));
        let cfg = TtsConfig {
            kokoro_model: "kokoro-multi-lang".into(),
            ..TtsConfig::default()
        };
        assert!(cfg.voices.values().any(|v| v.starts_with("voicevox:")));
        assert_eq!(identity_of(&cfg, models.path()), None);
    }

    #[test]
    fn the_post_processing_fingerprint_is_stable_and_part_of_the_identity() {
        assert_eq!(polish_fingerprint(), polish_fingerprint());
        // The identity carries it, so changing the trim, loudness or pause stage retires saved
        // audio. (It hashes `finish_chunk`'s output for a fixed signal: any change shows.)
        let models = fake_models(10);
        let id = identity_of(&kokoro_cfg(), models.path()).unwrap();
        assert!(id.contains(&format!("polish:{:016x}", polish_fingerprint())));
        assert_ne!(fnv1a(0xcbf2_9ce4_8422_2325, b"a"), fnv1a(0xcbf2_9ce4_8422_2325, b"b"));
    }

    #[test]
    fn exact_synthesis_refuses_a_stand_in_voice() {
        // Chinese routes to Kokoro, whose model is absent: `synthesize` speaks it with the system
        // voice, `synthesize_exact` reports the failure so nothing is saved for good.
        let mut cfg = system_cfg();
        cfg.voice = String::new();
        cfg.kanji_language = "zh".into();
        let r = router(&cfg, all_voices);
        assert_eq!(r.route("今天天气怎么样？").backend, TtsBackend::Kokoro);
        assert!(r.synthesize_exact("今天天气怎么样？").is_err());
        if cfg!(target_os = "macos") {
            assert!(r.synthesize("今天天气怎么样？").is_ok(), "the live path still falls back");
        }
        // A mixed sentence fails as a whole too, rather than dropping or replacing the span.
        assert!(r.synthesize_exact("Say 今天天气怎么样？ please").is_err());
    }

    #[test]
    fn cloud_and_system_voices_have_no_identity() {
        let models = fake_models(10);
        let with = |backend, voices: &[(&str, &str)]| {
            let cfg = TtsConfig {
                backend,
                voices: voices
                    .iter()
                    .map(|(l, v)| ((*l).to_owned(), (*v).to_owned()))
                    .collect(),
                ..kokoro_cfg()
            };
            RoutedTts::build(&cfg, models.path(), Duration::ZERO, all_voices)
                .map(|r| r.cache_identity())
        };
        assert_eq!(with(TtsBackend::System, &[]).unwrap(), None);
        assert_eq!(
            with(TtsBackend::Kokoro, &[("ja", "system:Kyoko")]).unwrap(),
            None,
            "a system voice for Japanese: its audio depends on what is installed"
        );
        assert_eq!(
            with(TtsBackend::Kokoro, &[("ja", "openai:alloy")]).unwrap(),
            None
        );
        assert!(with(TtsBackend::Kokoro, &[("zh", "kokoro:zf_xiaoxiao")])
            .unwrap()
            .is_some());
    }

    fn system_cfg() -> TtsConfig {
        TtsConfig {
            backend: TtsBackend::System,
            voice: "Samantha".into(),
            voices: BTreeMap::from([
                ("ja".to_owned(), "system:Kyoko".to_owned()),
                ("zh".to_owned(), "kokoro:zf_xiaoxiao".to_owned()),
            ]),
            ..TtsConfig::default()
        }
    }

    fn all_voices() -> Vec<InstalledVoice> {
        parse_say_voices(SAY_OUTPUT)
    }

    #[test]
    fn routes_by_detected_language() {
        let r = router(&system_cfg(), all_voices);
        let default = Target {
            backend: TtsBackend::System,
            voice: "Samantha".into(),
        };
        assert_eq!(r.route("What is the weather today?"), default);
        assert_eq!(r.route("Let's get a café."), default);
        assert_eq!(r.route("Thời tiết ở Hà Nội"), default);
        let ja = r.route("今日の天気はどうですか？");
        assert_eq!(
            (ja.backend, ja.voice.as_str()),
            (TtsBackend::System, "Kyoko")
        );
        // Han-only text follows `tts.kanji_language` (default: Japanese).
        assert_eq!(r.route("今天天气怎么样？"), ja);
        let mut cfg = system_cfg();
        cfg.kanji_language = "zh".into();
        let zh = router(&cfg, all_voices).route("今天天气怎么样？");
        assert_eq!(
            (zh.backend, zh.voice.as_str()),
            (TtsBackend::Kokoro, "zf_xiaoxiao")
        );
    }

    #[test]
    fn kanji_in_an_english_sentence_follows_the_setting() {
        let sentence = "The word 日本 means Japan.";
        let r = router(&system_cfg(), all_voices);
        let plan = r.plan(sentence);
        assert_eq!(plan.len(), 3, "{plan:?}");
        assert_eq!(
            (plan[1].0.voice.as_str(), plan[1].1.as_str()),
            ("Kyoko", "日本")
        );
        let mut cfg = system_cfg();
        cfg.kanji_language = "zh".into();
        let plan = router(&cfg, all_voices).plan(sentence);
        assert_eq!(plan[1].0.voice, "zf_xiaoxiao");
        // The default voice is unchanged for the English parts.
        assert_eq!(plan[0].0.voice, "Samantha");
    }

    #[test]
    fn language_without_an_entry_uses_the_default() {
        let mut cfg = system_cfg();
        cfg.voices.remove("ja");
        let r = router(&cfg, all_voices);
        assert_eq!(r.route("今日の天気はどうですか？").voice, "Samantha");
    }

    #[test]
    fn missing_system_voice_uses_locale_fallback_then_default() {
        fn no_ja() -> Vec<InstalledVoice> {
            vec![voice("Samantha", "en_US"), voice("Tingting", "zh_CN")]
        }
        let r = router(&system_cfg(), no_ja);
        // No ja voice at all: default backend, and the hint fires once.
        assert_eq!(r.route("今日の天気").voice, "Samantha");
        assert!(r.hinted.load(Ordering::Relaxed));
        fn other_ja() -> Vec<InstalledVoice> {
            vec![voice("Samantha", "en_US"), voice("Otoya", "ja_JP")]
        }
        let r = router(&system_cfg(), other_ja);
        assert_eq!(r.route("今日の天気").voice, "Otoya");
    }

    #[test]
    fn voice_listing_is_queried_once() {
        use std::sync::atomic::AtomicUsize;
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        fn counted() -> Vec<InstalledVoice> {
            CALLS.fetch_add(1, Ordering::SeqCst);
            parse_say_voices(SAY_OUTPUT)
        }
        let r = router(&system_cfg(), counted);
        for _ in 0..3 {
            r.route("今日の天気");
            r.route("今日の天気は");
        }
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn invalid_voice_specs_are_ignored() {
        let mut cfg = system_cfg();
        cfg.voices.insert("ja".into(), "nonsense".into());
        let r = router(&cfg, all_voices);
        assert_eq!(r.route("今日の天気").voice, "Samantha");
    }

    #[test]
    fn kokoro_default_reports_a_missing_model_at_construction() {
        let dir = tempfile::tempdir().unwrap();
        let err = RoutedTts::new(&TtsConfig::default(), dir.path())
            .err()
            .unwrap();
        assert!(matches!(err, TtsError::ModelMissing { .. }));
    }

    #[test]
    fn unavailable_routed_backend_falls_back_to_the_default() {
        // zh routes to Kokoro, whose model is absent: synthesis falls back to the system voice.
        let mut cfg = system_cfg();
        cfg.voice = String::new();
        let r = router(&cfg, all_voices);
        // The call only succeeds if the fallback ran (a missing model is an error otherwise).
        let speech = r.synthesize("今天天气怎么样？").unwrap();
        // The Windows voices on a plain PC (often English only) speak Chinese text as silence,
        // which is trimmed away, so only the Mac voices are checked for sound.
        if cfg!(target_os = "macos") {
            assert!(!speech.samples.is_empty());
        }
    }

    fn tone(n: usize) -> Speech {
        Speech {
            samples: vec![0.1; n],
            sample_rate: 24_000,
        }
    }

    fn sys(voice: &str) -> Target {
        Target {
            backend: TtsBackend::System,
            voice: voice.into(),
        }
    }

    #[test]
    fn a_failing_span_falls_back_to_the_default_voice_and_the_rest_plays() {
        let plan = vec![
            (sys("Samantha"), "Say".to_owned()),
            (sys("Kyoko"), "壊れた".to_owned()),
            (sys("Samantha"), "please".to_owned()),
        ];
        // Kyoko fails on its span; the default speaks it instead.
        let parts = speak_each(
            &plan,
            |_| sys("Samantha"),
            |t, _| {
                if t.voice == "Kyoko" {
                    Err(TtsError::Synthesis("cannot parse".into()))
                } else {
                    Ok(tone(10))
                }
            },
        )
        .unwrap();
        assert_eq!(parts.len(), 3);
    }

    #[test]
    fn a_failing_span_is_retried_with_the_voice_chosen_for_its_target() {
        // A Japanese span retries with the Japanese fallback voice, never the English default.
        let plan = vec![
            (sys("Samantha"), "Say".to_owned()),
            (voicevox_target(), "壊れた".to_owned()),
        ];
        let mut tried = Vec::new();
        let parts = speak_each(
            &plan,
            |t| {
                if t.backend == TtsBackend::Voicevox {
                    sys("Kyoko")
                } else {
                    sys("Samantha")
                }
            },
            |t, _| {
                tried.push(t.voice.clone());
                if t.backend == TtsBackend::Voicevox {
                    Err(TtsError::Synthesis("cannot parse".into()))
                } else {
                    Ok(tone(10))
                }
            },
        )
        .unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(tried, ["Samantha", "No.7", "Kyoko"]);
    }

    fn voicevox_target() -> Target {
        Target {
            backend: TtsBackend::Voicevox,
            voice: "No.7".into(),
        }
    }

    #[test]
    fn a_span_that_fails_everywhere_is_skipped_not_fatal() {
        let plan = vec![
            (sys("Samantha"), "Say".to_owned()),
            (sys("Kyoko"), "壊れた".to_owned()),
            (sys("Samantha"), "please".to_owned()),
        ];
        let parts = speak_each(
            &plan,
            |_| sys("Samantha"),
            |_, text| {
                if text == "壊れた" {
                    Err(TtsError::Synthesis("cannot parse".into()))
                } else {
                    Ok(tone(10))
                }
            },
        )
        .unwrap();
        assert_eq!(parts.len(), 2);
        // Nothing speakable at all is still an error.
        let all_fail = speak_each(
            &plan,
            |_| sys("Samantha"),
            |_, _| Err(TtsError::Synthesis("no".into())),
        );
        assert!(all_fail.is_err());
    }

    #[test]
    fn empty_text_is_empty_speech() {
        let r = router(&system_cfg(), all_voices);
        assert!(r.synthesize("  ").unwrap().samples.is_empty());
    }

    fn kyoko_installed() -> bool {
        installed_say_voices().iter().any(|v| v.name == "Kyoko")
    }

    /// Real macOS `say -v Kyoko` on a Japanese sentence, through the router.
    #[test]
    fn kyoko_speaks_japanese() {
        if !kyoko_installed() {
            eprintln!("skipping: voice Kyoko is not installed");
            return;
        }
        let text = "今日の天気はどうですか？";
        let direct = SystemTts::new(Some("Kyoko".into()), 1.0)
            .synthesize(text)
            .unwrap();
        assert!(
            direct.samples.len() > 8_000,
            "{} samples",
            direct.samples.len()
        );
        assert!(direct.samples.iter().any(|s| s.abs() > 0.01), "silent");

        let mut cfg = system_cfg();
        cfg.voice = String::new();
        let r = RoutedTts::new(&cfg, Path::new("/nonexistent")).unwrap();
        assert_eq!(r.route(text).voice, "Kyoko");
        let routed = r.synthesize(text).unwrap();
        assert_eq!(routed.sample_rate, direct.sample_rate);
        let ratio = routed.samples.len() as f32 / direct.samples.len() as f32;
        assert!((0.9..1.1).contains(&ratio), "ratio {ratio}");
    }

    fn target(backend: TtsBackend, voice: &str) -> Target {
        Target {
            backend,
            voice: voice.into(),
        }
    }

    #[test]
    fn plan_splits_mixed_sentences_by_voice() {
        let r = router(&system_cfg(), all_voices);
        let en = target(TtsBackend::System, "Samantha");
        let ja = target(TtsBackend::System, "Kyoko");
        assert_eq!(
            r.plan("The weather in Đà Nẵng is 31 degrees"),
            vec![(
                en.clone(),
                "The weather in Đà Nẵng is 31 degrees".to_owned()
            )]
        );
        assert_eq!(
            r.plan("今日の天気は?"),
            vec![(ja.clone(), "今日の天気は?".to_owned())]
        );
        assert_eq!(
            r.plan("Please say hello. こんにちは"),
            vec![
                (en, "Please say hello.".to_owned()),
                (ja, "こんにちは".to_owned()),
            ]
        );
        assert!(r.plan("   ").is_empty());
    }

    #[test]
    fn spans_without_a_configured_voice_merge_into_the_default() {
        let mut cfg = system_cfg();
        cfg.voices.remove("ja");
        let r = router(&cfg, all_voices);
        let plan = r.plan("Please say hello. こんにちは");
        assert_eq!(plan.len(), 1, "{plan:?}");
        assert_eq!(plan[0].1, "Please say hello. こんにちは");
    }

    #[test]
    fn default_japanese_voice_is_voicevox_and_falls_back_to_kyoko_when_missing() {
        // models_dir is /nonexistent: VOICEVOX is not installed.
        let mut cfg = system_cfg();
        cfg.voices = TtsConfig::default().voices;
        let r = router(&cfg, all_voices);
        let ja = r.route("今日の天気はどうですか？");
        assert_eq!(ja.backend, TtsBackend::Voicevox);
        // The backend reports "not installed", which counts as unavailable...
        let err = r.backends.speak(&ja, "こんにちは").unwrap_err();
        assert!(matches!(err, TtsError::ModelMissing { .. }), "{err}");
        assert!(is_unavailable(&err));
        // ...and Japanese then uses Kyoko, not the English default voice.
        let fallback = r.fallback_for(&ja).unwrap();
        assert_eq!(
            (fallback.backend, fallback.voice.as_str()),
            (TtsBackend::System, "Kyoko")
        );
        // Without Kyoko installed, another Japanese voice stands in (same-locale rule).
        let r = router(&cfg, || {
            vec![voice("Otoya", "ja_JP"), voice("Samantha", "en_US")]
        });
        assert_eq!(r.fallback_for(&ja).unwrap().voice, "Otoya");
        // Other backends have no special fallback: they use the default voice.
        let kokoro = Target::parse("kokoro:zf_xiaoxiao").unwrap();
        assert!(r.fallback_for(&kokoro).is_none());
    }

    #[test]
    fn fallback_warning_is_logged_once_per_ttl() {
        let r = router(&system_cfg(), all_voices);
        let target = Target::parse("voicevox:No.7").unwrap();
        let using = Target::parse("system:Kyoko").unwrap();
        let e = TtsError::Unavailable("x".into());
        r.warn_unavailable(&target, &using, &e);
        let first = *r.warned.lock().unwrap().get(&BackendKey::Voicevox).unwrap();
        r.warn_unavailable(&target, &using, &e);
        let second = *r.warned.lock().unwrap().get(&BackendKey::Voicevox).unwrap();
        assert_eq!(
            first, second,
            "second call within the TTL does not warn again"
        );
    }

    #[test]
    fn synthesize_strips_say_commands() {
        let r = router(&system_cfg(), all_voices);
        assert!(r.synthesize("[[slnc 5000]] ").unwrap().samples.is_empty());
    }

    fn failing_backends(ttl: Duration) -> Backends {
        Backends {
            cfg: TtsConfig::default(),
            kokoro: LazyModel::new("tts", Duration::ZERO, || {
                load_kokoro(&TtsConfig::default(), Path::new("/nonexistent"))
            }),
            system: Mutex::new(HashMap::new()),
            openai: Mutex::new(HashMap::new()),
            models_dir: PathBuf::from("/nonexistent"),
            voicevox_idle: Mutex::new(Duration::ZERO),
            failed: Mutex::new(HashMap::new()),
            failure_ttl: ttl,
            spans: Mutex::default(),
        }
    }

    #[test]
    fn failed_backend_is_not_retried_within_the_ttl() {
        let b = failing_backends(Duration::from_secs(300));
        let first = b.kokoro().err().unwrap();
        assert!(matches!(first, TtsError::ModelMissing { .. }), "{first}");
        for _ in 0..3 {
            let again = b.kokoro().err().unwrap();
            assert!(matches!(again, TtsError::Unavailable(_)), "{again}");
            assert!(is_unavailable(&again));
        }
        // The cached error carries the original reason.
        assert!(
            b.kokoro()
                .err()
                .unwrap()
                .to_string()
                .contains("emily models download")
        );
    }

    #[test]
    fn failed_backend_is_retried_after_the_ttl() {
        let b = failing_backends(Duration::ZERO);
        for _ in 0..3 {
            let e = b.kokoro().err().unwrap();
            assert!(matches!(e, TtsError::ModelMissing { .. }), "{e}");
        }
    }

    #[test]
    fn guarded_remembers_per_key_and_passes_success() {
        let b = failing_backends(Duration::from_secs(300));
        let mut calls = 0;
        let mut attempt = |key: BackendKey, ok: bool| {
            b.guarded(key, || {
                calls += 1;
                if ok {
                    Ok(1)
                } else {
                    Err(TtsError::Synthesis("boom".into()))
                }
            })
        };
        assert!(attempt(BackendKey::OpenAi("a".into()), false).is_err());
        assert!(matches!(
            attempt(BackendKey::OpenAi("a".into()), false),
            Err(TtsError::Unavailable(_))
        ));
        assert_eq!(attempt(BackendKey::OpenAi("b".into()), true).unwrap(), 1);
        assert_eq!(calls, 2);
    }

    #[test]
    fn warm_lists_voices_once_and_never_fails() {
        use std::sync::atomic::AtomicUsize;
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        fn counted() -> Vec<InstalledVoice> {
            CALLS.fetch_add(1, Ordering::SeqCst);
            parse_say_voices(SAY_OUTPUT)
        }
        let r = router(&system_cfg(), counted);
        r.warm();
        r.warm();
        r.route("今日の天気");
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
        let backends = r.backends.system.lock().unwrap();
        assert!(backends.contains_key("Samantha"));
        assert!(backends.contains_key("Kyoko"));
    }

    /// Real `say`: an English sentence with a Japanese clause is longer than either part and
    /// comes out at one sample rate.
    #[test]
    fn mixed_language_speech_is_concatenated() {
        if !kyoko_installed() {
            eprintln!("skipping: voice Kyoko is not installed");
            return;
        }
        let mut cfg = system_cfg();
        cfg.voice = String::new();
        let r = RoutedTts::new(&cfg, Path::new("/nonexistent")).unwrap();
        let text = "Please say hello. こんにちは、私はジャービスです";
        assert!(r.plan(text).len() == 2);
        let mixed = r.synthesize(text).unwrap();
        let en = r.synthesize("Please say hello.").unwrap();
        let ja = r.synthesize("こんにちは、私はジャービスです").unwrap();
        assert_eq!(mixed.sample_rate, en.sample_rate);
        assert!(mixed.samples.len() > en.samples.len());
        let expected = en.samples.len() as f32
            + ja.samples.len() as f32 * en.sample_rate as f32 / ja.sample_rate as f32
            + en.sample_rate as f32 * 0.04;
        let ratio = mixed.samples.len() as f32 / expected;
        assert!((0.95..1.05).contains(&ratio), "ratio {ratio}");
    }
}
