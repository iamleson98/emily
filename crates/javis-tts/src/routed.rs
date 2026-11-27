//! Language-routed speech: pick a voice per chunk from the detected language.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use javis_core::config::{TtsBackend, TtsConfig};

use crate::error::TtsError;
use crate::lang::split_spans;
use crate::mix;
use crate::system::strip_say_commands;
use crate::{
    KokoroTts, OpenAiTts, Speech, SystemTts, TextToSpeech, VieneuSidecar, VieneuTts,
    looks_like_kokoro_voice, models,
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
    /// Parse `"backend:voice"` (`kokoro:zf_xiaoxiao`, `system:Linh`, `openai:alloy`, `vieneu:Kim Thanh`).
    pub(crate) fn parse(spec: &str) -> Option<Self> {
        let (backend, voice) = spec.split_once(':')?;
        let backend = match backend.trim().to_ascii_lowercase().as_str() {
            "kokoro" => TtsBackend::Kokoro,
            "system" => TtsBackend::System,
            "openai" => TtsBackend::Openai,
            "vieneu" => TtsBackend::Vieneu,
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
    /// Locale such as `vi_VN`.
    pub(crate) locale: String,
}

/// Parse `say -v '?'` output: `Name<spaces>locale<spaces># sample text`. Names may contain
/// spaces and parentheses (`Eddy (Japanese (Japan))`), so the locale is the last token before `#`.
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

fn installed_say_voices() -> Vec<InstalledVoice> {
    match Command::new("say").args(["-v", "?"]).output() {
        Ok(out) if out.status.success() => parse_say_voices(&String::from_utf8_lossy(&out.stdout)),
        _ => Vec::new(),
    }
}

/// The locale prefix of voices that can speak `lang`.
fn locale_prefix(lang: &str) -> &'static str {
    match lang {
        "vi" => "vi_",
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
    models_dir: PathBuf,
    cfg: TtsConfig,
    kokoro: Mutex<Option<Arc<KokoroTts>>>,
    system: Mutex<HashMap<String, Arc<SystemTts>>>,
    openai: Mutex<HashMap<String, Arc<OpenAiTts>>>,
    /// One sidecar manager shared by all VieNeu voices; created (not started) on first need.
    vieneu_sidecar: OnceLock<Arc<VieneuSidecar>>,
    vieneu: Mutex<HashMap<String, Arc<VieneuTts>>>,
    /// Backends that failed to set up, with the time and message of the failure.
    failed: Mutex<HashMap<BackendKey, (Instant, String)>>,
    failure_ttl: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum BackendKey {
    Kokoro,
    OpenAi(String),
}

fn poisoned() -> TtsError {
    TtsError::Synthesis("backend cache poisoned".into())
}

impl Backends {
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

    fn kokoro(&self) -> Result<Arc<KokoroTts>, TtsError> {
        let mut slot = self.kokoro.lock().map_err(|_| poisoned())?;
        if let Some(k) = slot.as_ref() {
            return Ok(Arc::clone(k));
        }
        let engine = self.guarded(BackendKey::Kokoro, || self.load_kokoro())?;
        *slot = Some(Arc::clone(&engine));
        Ok(engine)
    }

    fn load_kokoro(&self) -> Result<Arc<KokoroTts>, TtsError> {
        let dir = models::resolve_dir(&self.cfg.kokoro_model, &self.models_dir);
        let info = match models::find(&self.cfg.kokoro_model) {
            Some(info) => info,
            None if dir.is_absolute() && dir.is_dir() => models::infer(&dir),
            None => return Err(TtsError::UnknownModel(self.cfg.kokoro_model.clone())),
        };
        let missing = models::missing_files(info, &dir);
        if !missing.is_empty() {
            return Err(TtsError::ModelMissing {
                dir,
                missing: missing.join(", "),
                id: info.id.to_owned(),
            });
        }
        let default_voice = if looks_like_kokoro_voice(&self.cfg.voice) {
            self.cfg.voice.as_str()
        } else {
            "af_heart"
        };
        Ok(Arc::new(KokoroTts::load(
            &dir,
            default_voice,
            self.cfg.speed,
            0,
        )?))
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
            Ok(javis_core::secrets::resolve("openai", None)?)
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

    fn sidecar(&self) -> Arc<VieneuSidecar> {
        Arc::clone(
            self.vieneu_sidecar
                .get_or_init(|| Arc::new(VieneuSidecar::new(&self.cfg.vieneu))),
        )
    }

    fn vieneu(&self, voice: &str) -> Result<Arc<VieneuTts>, TtsError> {
        let mut map = self.vieneu.lock().map_err(|_| poisoned())?;
        Ok(Arc::clone(map.entry(voice.to_owned()).or_insert_with(
            || Arc::new(VieneuTts::new(self.sidecar(), voice, self.cfg.vieneu.speed)),
        )))
    }

    fn speak(&self, target: &Target, text: &str) -> Result<Speech, TtsError> {
        match target.backend {
            TtsBackend::Vieneu => self.vieneu(&target.voice)?.synthesize(text),
            TtsBackend::Kokoro => {
                let engine = self.kokoro()?;
                if target.voice.is_empty() {
                    engine.synthesize(text)
                } else {
                    engine.synthesize_with_voice(text, &target.voice)
                }
            }
            TtsBackend::System => self.system(&target.voice)?.synthesize(text),
            TtsBackend::Openai => self.openai(&target.voice)?.synthesize(text),
        }
    }
}

/// Text-to-speech that picks the voice by the language of each chunk (see [`detect_language`]).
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
}

impl RoutedTts {
    /// Build from config. Nothing is loaded except the default backend when it is Kokoro (so a
    /// missing model is reported at startup, with the `javis models download` hint).
    pub fn new(cfg: &TtsConfig, models_dir: &Path) -> Result<Self, TtsError> {
        Self::build(cfg, models_dir, installed_say_voices)
    }

    fn build(
        cfg: &TtsConfig,
        models_dir: &Path,
        list_installed: fn() -> Vec<InstalledVoice>,
    ) -> Result<Self, TtsError> {
        let default = default_target(cfg);
        let mut voices = BTreeMap::new();
        for (lang, spec) in &cfg.voices {
            match Target::parse(spec) {
                Some(t) => {
                    voices.insert(lang.trim().to_ascii_lowercase(), t);
                }
                None => tracing::warn!(
                    language = lang.as_str(),
                    spec = spec.as_str(),
                    "ignoring tts voice: expected `kokoro:<voice>`, `system:<voice>` or `openai:<voice>`"
                ),
            }
        }
        let backends = Backends {
            models_dir: models_dir.to_path_buf(),
            cfg: cfg.clone(),
            kokoro: Mutex::new(None),
            system: Mutex::new(HashMap::new()),
            openai: Mutex::new(HashMap::new()),
            vieneu_sidecar: OnceLock::new(),
            vieneu: Mutex::new(HashMap::new()),
            failed: Mutex::new(HashMap::new()),
            failure_ttl: FAILURE_TTL,
        };
        match default.backend {
            TtsBackend::Kokoro => {
                backends.kokoro()?;
            }
            TtsBackend::Openai => {
                backends.openai(&default.voice)?;
            }
            TtsBackend::System | TtsBackend::Vieneu => {}
        }
        Ok(Self {
            default,
            voices,
            backends,
            installed: OnceLock::new(),
            list_installed,
            hinted: AtomicBool::new(false),
        })
    }

    /// Which backend and voice speak `text`.
    #[cfg(test)]
    pub(crate) fn route(&self, text: &str) -> Target {
        self.route_lang(crate::detect_language(text))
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

    fn uses_vieneu(&self) -> bool {
        self.default.backend == TtsBackend::Vieneu
            || self
                .voices
                .values()
                .any(|t| t.backend == TtsBackend::Vieneu)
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
    /// Speak one chunk with `target`, falling back to the default voice when the routed
    /// backend cannot be set up.
    fn speak_chunk(&self, target: &Target, text: &str) -> Result<Speech, TtsError> {
        match self.backends.speak(target, text) {
            // VieNeu loads in the background and can crash: any failure (not only "not ready")
            // is answered with the system voice for the language, so speech never stalls.
            Err(e) if target.backend == TtsBackend::Vieneu => {
                let fallback = self.vieneu_fallback(target);
                tracing::info!(error = %e, ?fallback, "VieNeu unavailable; using the fallback voice");
                self.backends.speak(&fallback, text)
            }
            Err(e) if *target != self.default && is_unavailable(&e) => {
                tracing::warn!(error = %e, ?target, "routed voice unavailable; using the default");
                self.backends.speak(&self.default, text)
            }
            other => other,
        }
    }

    /// The voice used while VieNeu is not available: the macOS voice for the language the
    /// `vieneu:` entry serves (Linh for Vietnamese), else the default voice.
    fn vieneu_fallback(&self, target: &Target) -> Target {
        let lang = self
            .voices
            .iter()
            .find(|(_, t)| *t == target)
            .map(|(l, _)| l.as_str());
        let wanted = match lang {
            Some("vi") => "Linh",
            Some("ja") => "Kyoko",
            _ => "",
        };
        let installed = self.installed.get_or_init(self.list_installed);
        match lang.filter(|_| !wanted.is_empty()) {
            Some(lang) => pick_system_voice(installed, wanted, lang).map_or_else(
                || self.default.clone(),
                |voice| Target {
                    backend: TtsBackend::System,
                    voice,
                },
            ),
            None => self.default.clone(),
        }
    }

    /// The text split into per-voice chunks (adjacent spans on the same voice are merged).
    fn plan(&self, text: &str) -> Vec<(Target, String)> {
        let mut plan: Vec<(Target, String)> = Vec::new();
        for span in split_spans(text) {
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

impl TextToSpeech for RoutedTts {
    fn synthesize(&self, text: &str) -> Result<Speech, TtsError> {
        // `say` embedded commands could otherwise be split across spans and slip through.
        let text = strip_say_commands(text);
        let plan = self.plan(&text);
        match plan.as_slice() {
            [] => self.speak_chunk(&self.default, ""),
            [(target, _)] => self.speak_chunk(target, text.trim()),
            _ => {
                let parts = plan
                    .iter()
                    .map(|(target, chunk)| self.speak_chunk(target, chunk))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(mix::concat(parts))
            }
        }
    }

    fn await_ready(&self, timeout: Duration) -> bool {
        match self.backends.vieneu_sidecar.get() {
            Some(sidecar) => sidecar.wait_ready(timeout).is_ok(),
            None => !self.uses_vieneu() || self.backends.sidecar().wait_ready(timeout).is_ok(),
        }
    }

    fn warm(&self) {
        if self.uses_vieneu() {
            // Starts in the background; speech falls back until it answers.
            self.backends.sidecar().ensure_started();
        }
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
                TtsBackend::Kokoro | TtsBackend::Vieneu => {}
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
Linh                vi_VN    # Xin chào! Tên tôi là Linh.
Samantha            en_US    # Hello! My name is Samantha.
Tingting            zh_CN    # 你好！我叫婷婷。
garbage line without locale
";

    #[test]
    fn parses_say_listing() {
        let v = parse_say_voices(SAY_OUTPUT);
        assert_eq!(v.len(), 5);
        assert_eq!(v[0], voice("Eddy (Japanese (Japan))", "ja_JP"));
        assert_eq!(v[2], voice("Linh", "vi_VN"));
        assert!(parse_say_voices("").is_empty());
    }

    #[test]
    fn target_parsing() {
        let t = Target::parse("system:Linh").unwrap();
        assert_eq!((t.backend, t.voice.as_str()), (TtsBackend::System, "Linh"));
        assert_eq!(
            Target::parse(" Kokoro : zf_xiaoxiao ").unwrap().backend,
            TtsBackend::Kokoro
        );
        assert!(Target::parse("linh").is_none());
        assert!(Target::parse("espeak:x").is_none());
    }

    #[test]
    fn vieneu_prefix_parses() {
        let t = Target::parse("vieneu:Kim Thanh").unwrap();
        assert_eq!(
            (t.backend, t.voice.as_str()),
            (TtsBackend::Vieneu, "Kim Thanh")
        );
        assert_eq!(Target::parse("VieNeu:").unwrap().voice, "");
    }

    fn vieneu_cfg(port: u16, python: &str) -> TtsConfig {
        let mut cfg = system_cfg();
        cfg.voice = String::new();
        cfg.voices.insert("vi".into(), "vieneu:Kim Thanh".into());
        cfg.vieneu.port = port;
        cfg.vieneu.python = python.into();
        cfg
    }

    #[test]
    fn vieneu_fallback_is_the_system_voice_for_the_language() {
        let r = router(&vieneu_cfg(1, "/nonexistent/python"), all_voices);
        let vi = r.route("Xin chào, bạn khỏe không?");
        assert_eq!(vi.backend, TtsBackend::Vieneu);
        let fb = r.vieneu_fallback(&vi);
        assert_eq!(
            (fb.backend, fb.voice.as_str()),
            (TtsBackend::System, "Linh")
        );
    }

    #[test]
    fn not_installed_vieneu_speaks_with_the_fallback_without_blocking() {
        let r = router(&vieneu_cfg(1, "/nonexistent/python"), all_voices);
        let t = Instant::now();
        let speech = r.synthesize("Xin chào, bạn khỏe không?").unwrap();
        assert!(!speech.samples.is_empty());
        assert!(t.elapsed() < Duration::from_secs(20));
        r.warm(); // must not start anything or fail
    }

    #[test]
    fn failing_vieneu_server_falls_back_too() {
        // A fake sidecar that is "ready" but answers 500.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 4\r\nconnection: close\r\n\r\nboom",
                );
            }
        });
        let r = router(&vieneu_cfg(port, "/nonexistent/python"), all_voices);
        let sc = crate::vieneu::tests::ready_sidecar(port);
        r.backends.vieneu_sidecar.set(sc).unwrap();
        let speech = r.synthesize("Xin chào, bạn khỏe không?").unwrap();
        assert!(!speech.samples.is_empty());
        server.join().unwrap();
    }

    #[test]
    fn missing_voice_falls_back_within_the_locale() {
        let installed = parse_say_voices(SAY_OUTPUT);
        assert_eq!(
            pick_system_voice(&installed, "linh", "vi").as_deref(),
            Some("Linh")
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
            pick_system_voice(&installed, "Nobody", "vi").as_deref(),
            Some("Linh")
        );
        assert_eq!(
            pick_system_voice(&[voice("Samantha", "en_US")], "Linh", "vi"),
            None
        );
        assert_eq!(pick_system_voice(&installed, "", "vi").as_deref(), Some(""));
    }

    fn router(cfg: &TtsConfig, installed: fn() -> Vec<InstalledVoice>) -> RoutedTts {
        RoutedTts::build(cfg, Path::new("/nonexistent"), installed).unwrap()
    }

    fn system_cfg() -> TtsConfig {
        let mut cfg = TtsConfig {
            backend: TtsBackend::System,
            voice: "Samantha".into(),
            ..TtsConfig::default()
        };
        cfg.voices.insert("vi".into(), "system:Linh".into());
        cfg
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
        let vi = r.route("Thời tiết ở Hà Nội hôm nay thế nào?");
        assert_eq!(
            (vi.backend, vi.voice.as_str()),
            (TtsBackend::System, "Linh")
        );
        let ja = r.route("今日の天気はどうですか？");
        assert_eq!(
            (ja.backend, ja.voice.as_str()),
            (TtsBackend::System, "Kyoko")
        );
        let zh = r.route("今天天气怎么样？");
        assert_eq!(
            (zh.backend, zh.voice.as_str()),
            (TtsBackend::Kokoro, "zf_xiaoxiao")
        );
    }

    #[test]
    fn language_without_an_entry_uses_the_default() {
        let mut cfg = system_cfg();
        cfg.voices.remove("vi");
        let r = router(&cfg, all_voices);
        assert_eq!(r.route("Xin chào, bạn khỏe không?").voice, "Samantha");
    }

    #[test]
    fn missing_system_voice_uses_locale_fallback_then_default() {
        fn no_vi() -> Vec<InstalledVoice> {
            vec![voice("Samantha", "en_US"), voice("Tingting", "zh_CN")]
        }
        let r = router(&system_cfg(), no_vi);
        // No vi voice at all: default backend, and the hint fires once.
        assert_eq!(r.route("Xin chào, bạn khỏe không?").voice, "Samantha");
        assert!(r.hinted.load(Ordering::Relaxed));
        fn other_vi() -> Vec<InstalledVoice> {
            vec![voice("Samantha", "en_US"), voice("Mai", "vi_VN")]
        }
        let r = router(&system_cfg(), other_vi);
        assert_eq!(r.route("Xin chào, bạn khỏe không?").voice, "Mai");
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
            r.route("Xin chào, bạn khỏe không?");
            r.route("今日の天気");
        }
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn invalid_voice_specs_are_ignored() {
        let mut cfg = system_cfg();
        cfg.voices.insert("vi".into(), "nonsense".into());
        let r = router(&cfg, all_voices);
        assert_eq!(r.route("Xin chào, bạn khỏe không?").voice, "Samantha");
    }

    #[test]
    fn kokoro_default_loads_eagerly_and_reports_missing_model() {
        let dir = tempfile::tempdir().unwrap();
        let err = RoutedTts::new(&TtsConfig::default(), dir.path())
            .err()
            .unwrap();
        assert!(matches!(err, TtsError::ModelMissing { .. }));
    }

    #[test]
    fn unavailable_routed_backend_falls_back_to_the_default() {
        // zh routes to Kokoro, whose model is absent: synthesis falls back to `say`.
        let mut cfg = system_cfg();
        cfg.voice = String::new();
        let r = router(&cfg, all_voices);
        let speech = r.synthesize("今天天气怎么样？").unwrap();
        assert!(!speech.samples.is_empty());
    }

    #[test]
    fn empty_text_is_empty_speech() {
        let r = router(&system_cfg(), all_voices);
        assert!(r.synthesize("  ").unwrap().samples.is_empty());
    }

    fn linh_installed() -> bool {
        installed_say_voices().iter().any(|v| v.name == "Linh")
    }

    /// Real macOS `say -v Linh` on a Vietnamese sentence.
    #[test]
    fn linh_speaks_vietnamese() {
        if !linh_installed() {
            eprintln!("skipping: voice Linh is not installed");
            return;
        }
        let text = "Thời tiết ở Hà Nội hôm nay thế nào?";
        let direct = SystemTts::new(Some("Linh".into()), 1.0)
            .synthesize(text)
            .unwrap();
        assert!(
            direct.samples.len() > 8_000,
            "{} samples",
            direct.samples.len()
        );
        assert!(direct.samples.iter().any(|s| s.abs() > 0.01), "silent");

        // Through the router with the default config (Linh is the vi voice).
        let mut cfg = system_cfg();
        cfg.voice = String::new();
        let r = RoutedTts::new(&cfg, Path::new("/nonexistent")).unwrap();
        assert_eq!(r.route(text).voice, "Linh");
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
        let vi = target(TtsBackend::System, "Linh");
        assert_eq!(
            r.plan("The weather in Đà Nẵng is 31 degrees"),
            vec![(
                en.clone(),
                "The weather in Đà Nẵng is 31 degrees".to_owned()
            )]
        );
        assert_eq!(
            r.plan("Good morning, Lê Minh"),
            vec![(en.clone(), "Good morning, Lê Minh".to_owned())]
        );
        assert_eq!(
            r.plan("Tôi muốn mở Spotify và nghe nhạc"),
            vec![(vi.clone(), "Tôi muốn mở Spotify và nghe nhạc".to_owned())]
        );
        assert_eq!(
            r.plan("Please say hello. Xin chào, tôi là Javis"),
            vec![
                (en, "Please say hello.".to_owned()),
                (vi, "Xin chào, tôi là Javis".to_owned()),
            ]
        );
        assert!(r.plan("   ").is_empty());
    }

    #[test]
    fn spans_without_a_configured_voice_merge_into_the_default() {
        let mut cfg = system_cfg();
        cfg.voices.remove("vi");
        let r = router(&cfg, all_voices);
        let plan = r.plan("Please say hello. Xin chào, tôi là Javis");
        assert_eq!(plan.len(), 1, "{plan:?}");
        assert_eq!(plan[0].1, "Please say hello. Xin chào, tôi là Javis");
    }

    #[test]
    fn synthesize_strips_say_commands() {
        let r = router(&system_cfg(), all_voices);
        assert!(r.synthesize("[[slnc 5000]] ").unwrap().samples.is_empty());
    }

    fn failing_backends(ttl: Duration) -> Backends {
        Backends {
            models_dir: PathBuf::from("/nonexistent"),
            cfg: TtsConfig::default(),
            kokoro: Mutex::new(None),
            system: Mutex::new(HashMap::new()),
            openai: Mutex::new(HashMap::new()),
            vieneu_sidecar: OnceLock::new(),
            vieneu: Mutex::new(HashMap::new()),
            failed: Mutex::new(HashMap::new()),
            failure_ttl: ttl,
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
                .contains("javis models download")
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
        r.route("Xin chào, bạn khỏe không?");
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
        let backends = r.backends.system.lock().unwrap();
        assert!(backends.contains_key("Samantha"));
        assert!(backends.contains_key("Linh"));
        assert!(backends.contains_key("Kyoko"));
    }

    /// Real `say`: an English sentence with a Vietnamese clause is longer than either part and
    /// comes out at one sample rate.
    #[test]
    fn mixed_language_speech_is_concatenated() {
        if !linh_installed() {
            eprintln!("skipping: voice Linh is not installed");
            return;
        }
        let mut cfg = system_cfg();
        cfg.voice = String::new();
        let r = RoutedTts::new(&cfg, Path::new("/nonexistent")).unwrap();
        let text = "Please say hello. Xin chào, tôi là Javis";
        assert!(r.plan(text).len() == 2);
        let mixed = r.synthesize(text).unwrap();
        let en = r.synthesize("Please say hello.").unwrap();
        let vi = r.synthesize("Xin chào, tôi là Javis").unwrap();
        assert_eq!(mixed.sample_rate, en.sample_rate);
        assert!(mixed.samples.len() > en.samples.len());
        let expected = en.samples.len() as f32
            + vi.samples.len() as f32 * en.sample_rate as f32 / vi.sample_rate as f32
            + en.sample_rate as f32 * 0.04;
        let ratio = mixed.samples.len() as f32 / expected;
        assert!((0.95..1.05).contains(&ratio), "ratio {ratio}");
    }
}
