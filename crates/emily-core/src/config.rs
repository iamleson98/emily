//! User configuration, loaded from `~/.config/emily/config.toml`.
//!
//! Every field has a default so a missing or partial file is valid. Unknown keys are rejected
//! (`deny_unknown_fields`) so typos surface as errors instead of being silently ignored.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::paths;

/// Root configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// How the conversation is triggered.
    pub hotkey: HotkeyConfig,
    /// Microphone and speaker settings.
    pub audio: AudioConfig,
    /// Speech-to-text settings.
    pub stt: SttConfig,
    /// Text-to-speech settings.
    pub tts: TtsConfig,
    /// LLM profiles and providers.
    pub llm: LlmConfig,
    /// Agent behaviour.
    pub agent: AgentConfig,
    /// Built-in tools.
    pub tools: ToolsConfig,
    /// External MCP tool servers.
    pub mcp: McpConfig,
    /// Long-term memory.
    pub memory: MemoryConfig,
    /// Siri-style behaviour: modes, wake word, follow-up, overlay.
    pub assistant: AssistantConfig,
    /// Token usage reporting (`emily usage`).
    pub usage: UsageConfig,
    /// Schedules and check-ins: when Emily may speak first.
    pub proactive: ProactiveConfig,
    /// Microsoft account for the Windows calendar, contacts, mail drafts, reminders and notes.
    pub microsoft: MicrosoftConfig,
    /// Optional abilities, one `[plugins.<id>]` table each. Core only reads `enabled`; the rest
    /// of a table belongs to the plugin (see `emily-plugin`).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub plugins: BTreeMap<String, toml::Value>,
}

/// When Emily may start talking on her own: the schedules you set up and her check-ins.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ProactiveConfig {
    /// Emily may start check-ins herself (for example "you have Japanese reviews waiting").
    /// Schedules you set up yourself always run. Default: on.
    pub enabled: bool,
    /// Hours when she stays quiet, as `"HH:MM-HH:MM"` (24-hour, local; it may cross midnight).
    /// A schedule whose own time is inside these hours still speaks. `""` or `"off"` = no quiet
    /// hours. Default: `"22:00-07:30"`.
    pub quiet_hours: String,
    /// Most tokens the AI may spend on scheduled `ask` runs in one day. Default: 60000.
    pub daily_token_budget: u64,
    /// Most check-ins she speaks in one day. Default: 3.
    pub max_checkins_per_day: u32,
    /// Which check-ins are allowed.
    pub checkins: CheckinsConfig,
}

/// The check-ins Emily may start herself. You can also say "stop doing that" after one.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct CheckinsConfig {
    /// Japanese reviews are waiting and none were practised today. Default: on.
    pub tutor_due: bool,
    /// The disk is nearly full. Default: on.
    pub low_disk: bool,
    /// A calendar event starts soon. Default: off.
    pub calendar_soon: bool,
}

impl Default for CheckinsConfig {
    fn default() -> Self {
        Self {
            tutor_due: true,
            low_disk: true,
            calendar_soon: false,
        }
    }
}

impl CheckinsConfig {
    /// Whether the check-in called `kind` is allowed; unknown kinds are not.
    pub fn allows(&self, kind: &str) -> bool {
        match kind {
            "tutor_due" => self.tutor_due,
            "low_disk" => self.low_disk,
            "calendar_soon" => self.calendar_soon,
            _ => false,
        }
    }
}

/// The default quiet hours.
pub const DEFAULT_QUIET_HOURS: &str = "22:00-07:30";

impl Default for ProactiveConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            quiet_hours: DEFAULT_QUIET_HOURS.into(),
            daily_token_budget: 60_000,
            max_checkins_per_day: 3,
            checkins: CheckinsConfig::default(),
        }
    }
}

impl ProactiveConfig {
    /// The quiet hours as `(start, end)`; `None` when there are none. The text was checked by
    /// [`Config::validate`], so a bad one yields `None` here.
    pub fn quiet_window(&self) -> Option<(chrono::NaiveTime, chrono::NaiveTime)> {
        parse_quiet_hours(&self.quiet_hours).ok().flatten()
    }
}

/// Parse `"22:00-07:30"` (24-hour). `""` and `"off"` mean no quiet hours; so does a window whose
/// start and end are the same.
pub fn parse_quiet_hours(
    text: &str,
) -> Result<Option<(chrono::NaiveTime, chrono::NaiveTime)>, String> {
    let text = text.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("off") {
        return Ok(None);
    }
    let bad = || format!("proactive.quiet_hours `{text}` must look like \"22:00-07:30\" (24-hour)");
    let (start, end) = text.split_once('-').ok_or_else(bad)?;
    let time = |t: &str| chrono::NaiveTime::parse_from_str(t.trim(), "%H:%M").map_err(|_| bad());
    let (start, end) = (time(start)?, time(end)?);
    Ok((start != end).then_some((start, end)))
}

/// Whether `t` is inside the window (which may cross midnight: 22:00-07:30).
pub fn in_quiet_window(window: Option<(chrono::NaiveTime, chrono::NaiveTime)>, t: chrono::NaiveTime) -> bool {
    match window {
        None => false,
        Some((start, end)) if start < end => t >= start && t < end,
        Some((start, end)) => t >= start || t < end,
    }
}

/// The Microsoft account used by the Windows calendar, contacts, mail, reminders (Microsoft To
/// Do) and notes (OneNote) tools. You register a free app in Microsoft Entra yourself and put
/// its id here; then `emily account login` signs in. See the README.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct MicrosoftConfig {
    /// Application (client) id of your own Entra app. Empty = not set up.
    pub client_id: String,
    /// `common` (personal and work accounts), `consumers` (personal only), `organizations`
    /// (work only), or one tenant id.
    pub tenant: String,
}

impl Default for MicrosoftConfig {
    fn default() -> Self {
        Self {
            client_id: String::new(),
            tenant: "common".into(),
        }
    }
}

/// Prices used by `emily usage` to estimate cost. Currency-neutral: whatever unit you enter
/// is the unit shown. Nothing is assumed; with no prices set only token counts are shown.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct UsageConfig {
    /// Price of one million uncached input tokens.
    pub price_input_per_million: Option<f64>,
    /// Price of one million cached input tokens (cache hits). Defaults to the input price.
    pub price_cached_per_million: Option<f64>,
    /// Price of one million output tokens (reasoning tokens count as output).
    pub price_output_per_million: Option<f64>,
}

/// Old configs may carry a `[tts.vieneu]` table (the removed Vietnamese voice). Drop it and warn
/// once; returns `None` when there is nothing to drop so ordinary configs keep exact error spans.
fn strip_legacy_vieneu(text: &str) -> Option<toml::Table> {
    if !text.contains("vieneu") {
        return None;
    }
    let mut table: toml::Table = text.parse().ok()?;
    table
        .get_mut("tts")
        .and_then(toml::Value::as_table_mut)?
        .remove("vieneu")?;
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        tracing::warn!("ignoring the [tts.vieneu] config table: Vietnamese support was removed");
    });
    Some(table)
}

impl Config {
    /// Load from the default location ([`paths::config_file`]). A missing file yields defaults.
    pub fn load() -> Result<Self, CoreError> {
        Self::load_from(&paths::config_file()?)
    }

    /// Load from an explicit path. A missing file yields defaults.
    pub fn load_from(path: &Path) -> Result<Self, CoreError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::from_toml(&text).map_err(|e| match e {
                CoreError::ConfigParse { message, .. } => CoreError::ConfigParse {
                    path: path.to_path_buf(),
                    message,
                },
                other => other,
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(CoreError::Io {
                path: path.to_path_buf(),
                source,
            }),
        }
    }

    /// Parse and validate TOML text.
    pub fn from_toml(text: &str) -> Result<Self, CoreError> {
        let parse_err = |e: toml::de::Error| CoreError::ConfigParse {
            path: PathBuf::new(),
            message: e.to_string(),
        };
        let cfg: Config = match strip_legacy_vieneu(text) {
            Some(table) => table.try_into().map_err(parse_err)?,
            None => toml::from_str(text).map_err(parse_err)?,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Serialize to pretty TOML.
    pub fn to_toml(&self) -> Result<String, CoreError> {
        toml::to_string_pretty(self).map_err(|e| CoreError::Invalid(e.to_string()))
    }

    /// Write to `path`, creating parent directories.
    pub fn save_to(&self, path: &Path) -> Result<(), CoreError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| CoreError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        std::fs::write(path, self.to_toml()?).map_err(|source| CoreError::Io {
            path: path.to_path_buf(),
            source,
        })
    }

    /// The reasoning effort `deep_work` runs with (a job may still ask for another one):
    ///
    /// 1. `tools.deep_work_effort`, when set;
    /// 2. else the smart profile's own `reasoning_effort`, when the user changed it from the
    ///    built-in one (also "no effort", the provider default);
    /// 3. else [`DEEP_WORK_DEFAULT_EFFORT`]: the built-in smart profile thinks at `high`, which
    ///    is too slow for a background job.
    pub fn deep_work_effort(&self) -> Option<String> {
        if let Some(effort) = &self.tools.deep_work_effort {
            return Some(effort.clone());
        }
        let builtin = LlmConfig::default()
            .profiles
            .remove("smart")
            .and_then(|p| p.reasoning_effort);
        match self.llm.profiles.get(&self.llm.smart_profile) {
            Some(smart) if smart.reasoning_effort != builtin => smart.reasoning_effort.clone(),
            _ => Some(DEEP_WORK_DEFAULT_EFFORT.into()),
        }
    }

    /// Check cross-field invariants.
    pub fn validate(&self) -> Result<(), CoreError> {
        for name in [
            &self.llm.fast_profile,
            &self.llm.smart_profile,
            &self.memory.extract_profile,
        ] {
            let profile = self.llm.profiles.get(name).ok_or_else(|| {
                CoreError::Invalid(format!(
                    "llm profile `{name}` is not defined in [llm.profiles]"
                ))
            })?;
            self.llm.resolve_provider(&profile.provider)?;
            if let Some(effort) = profile.reasoning_effort.as_deref()
                && !REASONING_EFFORTS.contains(&effort)
            {
                return Err(CoreError::Invalid(format!(
                    "llm profile `{name}`: reasoning_effort `{effort}` must be one of {}",
                    REASONING_EFFORTS.join(", ")
                )));
            }
        }
        if let Some(effort) = self.tools.deep_work_effort.as_deref()
            && !REASONING_EFFORTS.contains(&effort)
        {
            return Err(CoreError::Invalid(format!(
                "tools.deep_work_effort `{effort}` must be one of {}",
                REASONING_EFFORTS.join(", ")
            )));
        }
        for (key, price) in [
            (
                "price_input_per_million",
                self.usage.price_input_per_million,
            ),
            (
                "price_cached_per_million",
                self.usage.price_cached_per_million,
            ),
            (
                "price_output_per_million",
                self.usage.price_output_per_million,
            ),
        ] {
            if price.is_some_and(|p| !p.is_finite() || p < 0.0) {
                return Err(CoreError::Invalid(format!(
                    "usage.{key} must be a number of at least 0"
                )));
            }
        }
        parse_quiet_hours(&self.proactive.quiet_hours).map_err(CoreError::Invalid)?;
        if self.proactive.max_checkins_per_day > 20 {
            return Err(CoreError::Invalid(
                "proactive.max_checkins_per_day must be between 0 and 20".into(),
            ));
        }
        let tenant = &self.microsoft.tenant;
        if tenant.is_empty()
            || !tenant
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        {
            return Err(CoreError::Invalid(
                "microsoft.tenant must be `common`, `consumers`, `organizations` or a tenant id"
                    .into(),
            ));
        }
        let client_id = self.microsoft.client_id.trim();
        if !client_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return Err(CoreError::Invalid(
                "microsoft.client_id must be the Application (client) id from Microsoft Entra"
                    .into(),
            ));
        }
        for (id, table) in &self.plugins {
            if id.is_empty()
                || !id
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            {
                return Err(CoreError::Invalid(format!(
                    "plugin id `{id}` must be non-empty and use only [a-z0-9_]"
                )));
            }
            let Some(table) = table.as_table() else {
                return Err(CoreError::Invalid(format!("plugins.{id} must be a table")));
            };
            if table.get("enabled").is_some_and(|v| !v.is_bool()) {
                return Err(CoreError::Invalid(format!(
                    "plugins.{id}.enabled must be true or false"
                )));
            }
        }
        if !(1..=8).contains(&self.stt.beam_size) {
            return Err(CoreError::Invalid(
                "stt.beam_size must be between 1 and 8".into(),
            ));
        }
        if let Some(bad) = self
            .stt
            .languages
            .iter()
            .find(|l| l.len() != 2 || !l.chars().all(|c| c.is_ascii_lowercase()))
        {
            return Err(CoreError::Invalid(format!(
                "stt.languages entry `{bad}` must be a 2-letter lowercase ISO-639-1 code"
            )));
        }
        if !(0.0..=1.0).contains(&self.assistant.wake_sensitivity) {
            return Err(CoreError::Invalid(
                "assistant.wake_sensitivity must be between 0 and 1".into(),
            ));
        }
        if self.assistant.idle_unload_secs > MAX_IDLE_UNLOAD_SECS {
            return Err(CoreError::Invalid(format!(
                "assistant.idle_unload_secs must be between 0 (never unload) and {MAX_IDLE_UNLOAD_SECS}"
            )));
        }
        if self.assistant.wake_phrase.split_whitespace().count() == 0 {
            return Err(CoreError::Invalid(
                "assistant.wake_phrase must not be empty".into(),
            ));
        }
        // `tts.voices` entries with an unknown backend prefix (old `vieneu:` voices) are not an
        // error: the speech router ignores them with a warning.
        if !matches!(self.tts.kanji_language.as_str(), "ja" | "zh") {
            return Err(CoreError::Invalid(
                "tts.kanji_language must be \"ja\" or \"zh\"".into(),
            ));
        }
        if !(0.5..=2.0).contains(&self.tts.speed) {
            return Err(CoreError::Invalid(
                "tts.speed must be between 0.5 and 2.0".into(),
            ));
        }
        if !(0.5..=1.5).contains(&self.tts.japanese_speed) {
            return Err(CoreError::Invalid(
                "tts.japanese_speed must be between 0.5 and 1.5".into(),
            ));
        }
        if self.audio.max_utterance_secs == 0 {
            return Err(CoreError::Invalid(
                "audio.max_utterance_secs must be > 0".into(),
            ));
        }
        for server in &self.mcp.servers {
            if server.name.is_empty()
                || !server
                    .name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                return Err(CoreError::Invalid(format!(
                    "mcp server name `{}` must be non-empty and use only [A-Za-z0-9_-]",
                    server.name
                )));
            }
            if server.command.is_none() == server.url.is_none() {
                return Err(CoreError::Invalid(format!(
                    "mcp server `{}` needs exactly one of `command` or `url`",
                    server.name
                )));
            }
        }
        Ok(())
    }

    /// The agent workspace with `~` expanded.
    ///
    /// The default workspace is `~/Documents/Emily`; when that folder does not exist yet but the
    /// folder the assistant used under its old name (`~/Documents/Javis`) does, the old one keeps
    /// being used so existing files are not orphaned. A workspace set explicitly is never
    /// redirected.
    pub fn workspace_dir(&self) -> PathBuf {
        pick_workspace(
            self.agent.workspace == DEFAULT_WORKSPACE,
            paths::expand_tilde(&self.agent.workspace),
            paths::expand_tilde(LEGACY_WORKSPACE),
        )
    }
}

/// The workspace to use: `dir`, except that the default one yields to `legacy` while only the
/// legacy folder exists.
fn pick_workspace(is_default: bool, dir: PathBuf, legacy: PathBuf) -> PathBuf {
    if is_default && !dir.exists() && legacy.is_dir() {
        legacy
    } else {
        dir
    }
}

/// Push-to-talk behaviour.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum HotkeyMode {
    /// Hold the hotkey while speaking; release to send.
    #[default]
    Hold,
    /// Press once to start; Emily stops when you go quiet (or press again).
    Toggle,
}

/// Hotkey configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct HotkeyConfig {
    /// Accelerator string understood by `global-hotkey`, e.g. `"Alt+Space"`, `"Cmd+Shift+K"`.
    pub key: String,
    /// Hold or toggle.
    pub mode: HotkeyMode,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            key: "Alt+Space".into(),
            mode: HotkeyMode::Hold,
        }
    }
}

/// Audio devices and endpointing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AudioConfig {
    /// Input device name; empty = system default.
    pub input_device: String,
    /// Output device name; empty = system default.
    pub output_device: String,
    /// Hard cap on a single utterance.
    pub max_utterance_secs: u32,
    /// Trailing silence that ends an utterance in toggle mode. Long enough for a pause to think
    /// mid-sentence.
    pub end_silence_ms: u32,
    /// Utterances with less detected speech than this are discarded.
    pub min_speech_ms: u32,
    /// Play short start/stop/error sounds.
    pub earcons: bool,
    /// During a conversation, play Emily's voice and record the microphone through macOS's
    /// built-in echo canceller (a Voice-Processing I/O unit), so her own voice is removed from
    /// what the microphone hears. Needs the default input and output devices (it is not used
    /// when `input_device` or `output_device` is set) and slightly lowers other apps' volume
    /// while a conversation lasts.
    pub echo_cancel: bool,
    /// Talk over Emily to interrupt her, without saying "stop" or "Hey Emily". Needs
    /// `echo_cancel`.
    pub barge_in: bool,
    /// With a named input device that is a headset (its name contains "headset" or "headphone",
    /// or the input and output device are the same one), the echo canceller cannot be used, but
    /// a headset has no speaker echo either: let `barge_in` work on the plain microphone, with a
    /// stricter loudness and length threshold. `false` = no talking over Emily on a named device.
    pub headset_barge_in: bool,
    /// Hands-free listening: answer as soon as the words are recognised and you have been quiet
    /// for about half a second, instead of waiting for `end_silence_ms`. If you start talking
    /// again a moment later (a pause to think), what you said is joined to the new words and
    /// Emily answers once. `false` always waits for the full `end_silence_ms`.
    pub fast_end: bool,
    /// Once your voice is learned (`emily voice enroll`), ignore other voices (videos, the TV,
    /// other people): they no longer interrupt Emily or end up in what she hears. Without a
    /// learned voice this does nothing.
    pub only_my_voice: bool,
}

impl AudioConfig {
    /// Should conversations use the echo canceller? It binds to the default devices, so
    /// naming an input or output device turns it off.
    pub fn use_echo_cancel(&self) -> bool {
        self.echo_cancel
            && self.input_device.trim().is_empty()
            && self.output_device.trim().is_empty()
    }

    /// Should the user be able to interrupt by talking? Needs the echo canceller.
    pub fn use_barge_in(&self) -> bool {
        self.barge_in && self.use_echo_cancel()
    }

    /// Should the user be able to interrupt by talking on a headset, without the echo
    /// canceller? `Ok` when `barge_in`, `echo_cancel` and `headset_barge_in` are on, the echo
    /// canceller cannot be used because a device is named, and the devices look like a
    /// headset. `default_output` is the system default output's name, used when
    /// `output_device` is unset. On `Err` the reason is something to log.
    pub fn headset_barge_in_mode(&self, default_output: Option<&str>) -> Result<(), &'static str> {
        if !self.barge_in || !self.echo_cancel || !self.headset_barge_in {
            return Err("barge-in on a headset is turned off in the config");
        }
        if self.use_echo_cancel() {
            return Err("the echo canceller is used instead");
        }
        let input = self.input_device.trim().to_lowercase();
        if input.is_empty() {
            return Err("only an input device that is named can be a headset");
        }
        let named = |n: &str| n.contains("headset") || n.contains("headphone");
        let output = match self.output_device.trim() {
            "" => default_output.unwrap_or("").trim().to_lowercase(),
            o => o.to_lowercase(),
        };
        if output.is_empty() {
            return Err("the output device is unknown, so the speakers may be close to the mic");
        }
        if output == input || (named(&input) && named(&output)) {
            Ok(())
        } else if named(&input) {
            Err("the output device is not the headset: the microphone would hear the speakers")
        } else {
            Err("the input device does not look like a headset")
        }
    }

    /// Should a hands-free recording end as soon as the transcript is ready?
    pub fn use_fast_end(&self) -> bool {
        self.fast_end
    }
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            input_device: String::new(),
            output_device: String::new(),
            max_utterance_secs: 120,
            end_silence_ms: 1400,
            min_speech_ms: 250,
            earcons: true,
            echo_cancel: true,
            barge_in: true,
            headset_barge_in: true,
            fast_end: true,
            only_my_voice: true,
        }
    }
}

/// Speech-to-text settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct SttConfig {
    /// Model id from the catalog (see `emily models list`) or an absolute path to a ggml file.
    pub model: String,
    /// Languages you speak, as ISO-639-1 codes (`["en"]`, `["en", "ja"]`). One entry forces that
    /// language; several restrict auto-detection to that set (prevents accented English from being
    /// mis-detected as another language). Empty = unrestricted auto-detect.
    pub languages: Vec<String>,
    /// Beam search width; 1 = greedy (fastest). 5 is noticeably more robust for accented speech.
    pub beam_size: u32,
    /// Below this confidence (0–1) a transcript is flagged as uncertain to the model.
    pub low_confidence: f32,
    /// Words/names to bias recognition toward (tickers, product names, jargon).
    pub vocabulary: Vec<String>,
    /// CPU threads; 0 = auto.
    pub threads: u32,
    /// Use the GPU (Metal) when available.
    pub gpu: bool,
}

impl Default for SttConfig {
    fn default() -> Self {
        Self {
            model: "large-v3-turbo-q5_0".into(),
            languages: vec!["en".into()],
            beam_size: 5,
            low_confidence: 0.6,
            vocabulary: Vec::new(),
            threads: 0,
            gpu: true,
        }
    }
}

/// Which TTS engine to use.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum TtsBackend {
    /// Local Kokoro-82M (best quality per CPU).
    #[default]
    Kokoro,
    /// macOS built-in `say` (zero setup).
    System,
    /// OpenAI cloud TTS (needs `openai` key).
    Openai,
    /// Local VOICEVOX (natural Japanese voices; `emily models download voicevox`). The voice is
    /// `No.7/アナウンス`, `No.7` or a numeric style id.
    Voicevox,
}

/// Text-to-speech settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct TtsConfig {
    /// Engine.
    pub backend: TtsBackend,
    /// Voice name. Kokoro: e.g. `af_heart`; system: e.g. `Samantha`; openai: e.g. `alloy`.
    pub voice: String,
    /// Speaking rate multiplier, 0.5–2.0.
    pub speed: f32,
    /// Speaking rate of the Japanese voice (VOICEVOX), 0.5–1.5. Separate from `speed` so a fast
    /// English voice does not rush Japanese for a learner.
    pub japanese_speed: f32,
    /// Kokoro model id from the catalog (see `emily models list`). The default depends on the
    /// processor: see [`default_kokoro_model`].
    pub kokoro_model: String,
    /// OpenAI TTS model, used when backend = "openai".
    pub openai_model: String,
    /// Per-language voices as `"backend:voice"`, used when a sentence is detected to be in that
    /// language (ISO-639-1 key). Backends: `kokoro`, `system` (macOS `say`), `openai`,
    /// `voicevox` (Japanese only: `voicevox:No.7/アナウンス`, `voicevox:冥鳴ひまり`, `voicevox:30`;
    /// free for personal use with the credit "VOICEVOX:<speaker>"). If VOICEVOX is not installed
    /// a `ja` voice falls back to `system:Kyoko`. Languages not listed use `backend`/`voice`
    /// above.
    pub voices: BTreeMap<String, String>,
    /// Language for kanji/hanzi text that has no kana around it to tell them apart: `"ja"`
    /// (default) or `"zh"`. Decides whether "The word 日本 means Japan" is spoken by the `ja` or
    /// the `zh` voice.
    pub kanji_language: String,
}

/// The Kokoro model that runs best on this processor (measured, see docs/REVIEW-1.md X7):
///
/// - **x86-64** (most Windows PCs, Intel Macs): the int8 model. ONNX Runtime has fast 8-bit
///   kernels there (AVX2/VNNI), so it is smaller (about 0.8 GB instead of 1.4 GB while loaded)
///   and usually faster.
/// - **ARM64** (Apple Silicon, ARM Windows): the full model. ONNX Runtime has no fast path for
///   the int8 model's integer convolutions on ARM: on an M2 Pro it took 3.3x as long per
///   sentence (4.4 s instead of 1.3 s for 6 s of speech), for about 30% less memory.
pub fn default_kokoro_model() -> &'static str {
    if cfg!(target_arch = "x86_64") {
        "kokoro-int8-multi-lang"
    } else {
        "kokoro-multi-lang"
    }
}

impl Default for TtsConfig {
    fn default() -> Self {
        Self {
            backend: TtsBackend::Kokoro,
            voice: "af_heart".into(),
            speed: 1.0,
            japanese_speed: 1.0,
            kokoro_model: default_kokoro_model().into(),
            openai_model: "gpt-4o-mini-tts".into(),
            voices: BTreeMap::from([
                ("ja".to_string(), "voicevox:No.7/アナウンス".to_string()),
                ("zh".to_string(), "kokoro:zf_xiaoxiao".to_string()),
            ]),
            kanji_language: "ja".into(),
        }
    }
}

/// Wire protocol spoken by a provider.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// Anthropic Messages API.
    Anthropic,
    /// OpenAI Chat Completions (and compatible servers).
    OpenaiCompatible,
}

/// A fully resolved provider endpoint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    /// Protocol.
    pub kind: ProviderKind,
    /// Base URL, e.g. `https://api.openai.com/v1`.
    pub base_url: String,
    /// Keychain account / secret id holding the API key. `None` = no key (e.g. local Ollama).
    #[serde(default)]
    pub key_id: Option<String>,
    /// Env var that overrides the stored key, e.g. `OPENAI_API_KEY`.
    #[serde(default)]
    pub key_env: Option<String>,
    /// Extra HTTP headers.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

/// One model choice: provider id + model + generation limits.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProfileConfig {
    /// Provider id: a built-in preset (see [`builtin_provider`]) or a key of `[llm.providers]`.
    pub provider: String,
    /// Model id as the provider names it.
    pub model: String,
    /// Output token cap.
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    /// Sampling temperature; `None` = provider default.
    #[serde(default)]
    pub temperature: Option<f32>,
    /// Reasoning effort: `none` (thinking off), `low`, `medium`, `high` or `max`. `None` = provider
    /// default. Sent to OpenAI-compatible servers only (DeepSeek: reasoning tokens count toward
    /// `max_tokens`, `none` disables thinking); the Anthropic client ignores it.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Whether this model supports function/tool calling. Set `false` for free models that
    /// reject `tools`; the agent then runs as plain chat (memory is still injected).
    #[serde(default = "default_true")]
    pub tools: bool,
    /// Size of the model's context window in tokens. When a request comes close to it, older
    /// tool results are shortened early.
    #[serde(default = "default_context_tokens")]
    pub context_tokens: u32,
    /// Output cap for a round in which a whole document is written in one tool call (the
    /// `office` tools are on offer); the larger of this and `max_tokens` is used. `None` = 12000.
    /// Lower it when the provider refuses a bigger cap (Emily also falls back to `max_tokens`
    /// by herself once the provider says so).
    #[serde(default)]
    pub document_max_tokens: Option<u32>,
}

/// Accepted values of `reasoning_effort`.
pub const REASONING_EFFORTS: [&str; 5] = ["none", "low", "medium", "high", "max"];

/// The reasoning effort of a `deep_work` job when neither the config nor the smart profile says
/// otherwise: `high` spends minutes planning before the first file is written.
pub const DEEP_WORK_DEFAULT_EFFORT: &str = "medium";

fn default_max_tokens() -> u32 {
    4096
}

/// Context window assumed for a profile that does not say.
pub const DEFAULT_CONTEXT_TOKENS: u32 = 100_000;

fn default_context_tokens() -> u32 {
    DEFAULT_CONTEXT_TOKENS
}

/// LLM configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct LlmConfig {
    /// Profile used for conversation (latency-sensitive).
    pub fast_profile: String,
    /// Profile used by `deep_work` for code, documents and hard reasoning.
    pub smart_profile: String,
    /// Named profiles. User entries are merged over the built-in `fast` and `smart` defaults.
    #[serde(deserialize_with = "merge_default_profiles")]
    pub profiles: BTreeMap<String, ProfileConfig>,
    /// Custom providers or overrides of built-in presets.
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Per-request timeout for the first byte, seconds.
    pub connect_timeout_secs: u64,
}

impl Default for LlmConfig {
    fn default() -> Self {
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "fast".to_string(),
            ProfileConfig {
                provider: "deepseek".into(),
                model: "deepseek-flash".into(),
                // A cap only (spoken replies stay short because of the prompt); it must fit a long
                // tool call such as a deep_work brief, or the call is cut off.
                max_tokens: 4096,
                temperature: None,
                // Spoken replies are latency critical: no thinking phase before the first token.
                reasoning_effort: Some("none".into()),
                tools: true,
                context_tokens: DEFAULT_CONTEXT_TOKENS,
                document_max_tokens: None,
            },
        );
        profiles.insert(
            "smart".to_string(),
            ProfileConfig {
                provider: "deepseek".into(),
                model: "deepseek-v4-pro".into(),
                // Thinking tokens count toward max_tokens; 16000 let `high` effort burn the whole
                // budget on planning before the first file was written.
                max_tokens: 64000,
                temperature: None,
                reasoning_effort: Some("high".into()),
                tools: true,
                context_tokens: DEFAULT_CONTEXT_TOKENS,
                document_max_tokens: None,
            },
        );
        Self {
            fast_profile: "fast".into(),
            smart_profile: "smart".into(),
            profiles,
            providers: BTreeMap::new(),
            connect_timeout_secs: 20,
        }
    }
}

fn merge_default_profiles<'de, D>(de: D) -> Result<BTreeMap<String, ProfileConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let user = BTreeMap::<String, ProfileConfig>::deserialize(de)?;
    let mut merged = LlmConfig::default().profiles;
    merged.extend(user);
    Ok(merged)
}

impl LlmConfig {
    /// Resolve a provider id: user-defined `[llm.providers.<id>]` wins over a built-in preset.
    pub fn resolve_provider(&self, id: &str) -> Result<ProviderConfig, CoreError> {
        if let Some(p) = self.providers.get(id) {
            return Ok(p.clone());
        }
        builtin_provider(id).ok_or_else(|| {
            CoreError::Invalid(format!(
                "unknown provider `{id}`; use one of {} or define [llm.providers.{id}]",
                BUILTIN_PROVIDERS.join(", ")
            ))
        })
    }

    /// Look up a profile by name.
    pub fn profile(&self, name: &str) -> Result<&ProfileConfig, CoreError> {
        self.profiles
            .get(name)
            .ok_or_else(|| CoreError::Invalid(format!("llm profile `{name}` is not defined")))
    }
}

/// Ids of the built-in provider presets.
pub const BUILTIN_PROVIDERS: &[&str] = &[
    "anthropic",
    "openai",
    "gemini",
    "groq",
    "openrouter",
    "deepseek",
    "meta",
    "xai",
    "mistral",
    "ollama",
];

/// Built-in provider presets.
pub fn builtin_provider(id: &str) -> Option<ProviderConfig> {
    let (kind, base_url, env) = match id {
        "anthropic" => (
            ProviderKind::Anthropic,
            "https://api.anthropic.com",
            "ANTHROPIC_API_KEY",
        ),
        "openai" => (
            ProviderKind::OpenaiCompatible,
            "https://api.openai.com/v1",
            "OPENAI_API_KEY",
        ),
        "gemini" => (
            ProviderKind::OpenaiCompatible,
            "https://generativelanguage.googleapis.com/v1beta/openai",
            "GEMINI_API_KEY",
        ),
        "groq" => (
            ProviderKind::OpenaiCompatible,
            "https://api.groq.com/openai/v1",
            "GROQ_API_KEY",
        ),
        "openrouter" => (
            ProviderKind::OpenaiCompatible,
            "https://openrouter.ai/api/v1",
            "OPENROUTER_API_KEY",
        ),
        "deepseek" => (
            ProviderKind::OpenaiCompatible,
            "https://api.deepseek.com",
            "DEEPSEEK_API_KEY",
        ),
        // Meta Model API (Muse Spark). Base URL from Meta's launch blog; override in
        // [llm.providers.meta] if Meta changes it.
        "meta" => (
            ProviderKind::OpenaiCompatible,
            "https://api.meta.ai/v1",
            "META_API_KEY",
        ),
        "xai" => (
            ProviderKind::OpenaiCompatible,
            "https://api.x.ai/v1",
            "XAI_API_KEY",
        ),
        "mistral" => (
            ProviderKind::OpenaiCompatible,
            "https://api.mistral.ai/v1",
            "MISTRAL_API_KEY",
        ),
        "ollama" => {
            return Some(ProviderConfig {
                kind: ProviderKind::OpenaiCompatible,
                base_url: "http://localhost:11434/v1".into(),
                key_id: None,
                key_env: None,
                headers: BTreeMap::new(),
            });
        }
        _ => return None,
    };
    Some(ProviderConfig {
        kind,
        base_url: base_url.into(),
        key_id: Some(id.into()),
        key_env: Some(env.into()),
        headers: BTreeMap::new(),
    })
}

/// The assistant's default name.
const DEFAULT_NAME: &str = "Emily";
/// Default agent workspace.
const DEFAULT_WORKSPACE: &str = "~/Documents/Emily";
/// Workspace of the assistant's previous name, still used when it exists and the new one does not.
const LEGACY_WORKSPACE: &str = crate::legacy::OLD_WORKSPACE;

/// Agent behaviour.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AgentConfig {
    /// Name the assistant uses for itself; the prompt, the wake-word self-trigger guard and the
    /// menu all derive from it. Keep it in step with `assistant.wake_phrase` ("hey <name>").
    pub name: String,
    /// Folder the agent may read and write (supports `~`).
    pub workspace: String,
    /// Your location for weather/time defaults, e.g. `"Ho Chi Minh City"`. Empty = ask/IP-free.
    pub home_location: String,
    /// Extra instructions appended to the system prompt.
    pub extra_instructions: String,
    /// Keep at most this many messages of history.
    pub max_history_messages: usize,
    /// Keep at most this many characters of history (text, tool results and tool arguments), so
    /// a few bulky tool results cannot fill the model's context.
    pub max_history_chars: usize,
    /// Reset the conversation after this many idle minutes.
    pub session_timeout_mins: u64,
    /// Max model↔tool round trips per user turn.
    pub max_tool_rounds: u32,
    /// Optional external coding agent, e.g. `["claude", "-p"]`. The task is appended as the last arg.
    pub coding_agent_command: Vec<String>,
    /// Timeout for the coding agent, seconds.
    pub coding_agent_timeout_secs: u64,
    /// Trust mode: do what the user says without asking first. Commands, file changes, project
    /// switches and ordinary clicks and typing run at once. Emily still asks before sending
    /// messages, paying or buying, never touches protected places, and still asks in a turn
    /// that has just read a web page, mail, a message or other outside text. Default: off.
    pub trust: bool,
    /// Ask before a web tool (`fetch_url`, `web_search`, `open_url`) runs in a turn that has
    /// read private text (a file, the clipboard, the screen), since a page could get that text
    /// sent out in a link. `false`: web tools never ask. Default: on.
    pub web_asks_after_private: bool,
}

impl AgentConfig {
    /// The name the assistant goes by: `name`, trimmed, or "Emily" when it is blank. The system
    /// prompt, the self-trigger guard and every user-facing text derive from this.
    pub fn display_name(&self) -> &str {
        match self.name.trim() {
            "" => DEFAULT_NAME,
            name => name,
        }
    }
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            name: DEFAULT_NAME.into(),
            workspace: DEFAULT_WORKSPACE.into(),
            home_location: String::new(),
            extra_instructions: String::new(),
            max_history_messages: 80,
            max_history_chars: 60_000,
            session_timeout_mins: 10,
            max_tool_rounds: 8,
            coding_agent_command: Vec::new(),
            coding_agent_timeout_secs: 900,
            trust: false,
            web_asks_after_private: true,
        }
    }
}

/// Web search backend.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SearchProvider {
    /// Disabled.
    #[default]
    None,
    /// Tavily (`tavily` key).
    Tavily,
    /// Brave Search (`brave` key).
    Brave,
    /// DuckDuckGo's public results page: free, no key (unofficial, so it may be rate-limited).
    #[serde(alias = "ddg")]
    DuckDuckGo,
}

/// Built-in tool switches.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ToolsConfig {
    /// Open-Meteo weather (no key).
    pub weather: bool,
    /// Stock quotes.
    pub stocks: bool,
    /// Fetch a URL and return readable text.
    pub fetch_url: bool,
    /// Web search backend.
    pub web_search: SearchProvider,
    /// Workspace file tools (read/write/list/open).
    pub files: bool,
    /// `system_status`: CPU, memory, disk, battery and top processes (read-only).
    pub system_status: bool,
    /// `run_command`: shell commands. `confirm` runs read-only commands at once and asks the
    /// user before anything else; `read_only` refuses everything else; `off` hides the tool.
    pub run_command: CommandMode,
    /// Mac apps through AppleScript: Reminders, Calendar, Notes, Contacts, Mail drafts,
    /// Messages (after the user confirms), Music, apps, volume, clipboard, Shortcuts, and what
    /// is on screen (front app, browser tab).
    pub mac_apps: bool,
    /// Timers and alarms that Emily announces aloud.
    pub timers: bool,
    /// `schedule`: repeating or later tasks and check-ins (offered as the on-demand `schedule`
    /// pack). Needs the voice assistant.
    pub schedules: bool,
    /// `browser`: Emily's own web browser window, for opening pages, filling forms and clicking
    /// (offered as the on-demand `web` pack). Needs Google Chrome (or another Chromium browser).
    pub browser: bool,
    /// Exact arithmetic and unit conversion.
    pub calculator: bool,
    /// Currency exchange rates (open.er-api.com, free, no key).
    pub exchange_rates: bool,
    /// Reasoning effort for the `deep_work` sub-agent (`none`, `low`, `medium`, `high` or
    /// `max`); see [`Config::deep_work_effort`] for what applies when it is unset. DeepSeek maps
    /// `low` to `high`; only `none` (thinking off) really saves tokens there, at the price of
    /// weaker planning on hard tasks. `ask_expert` always uses the smart profile's effort.
    pub deep_work_effort: Option<String>,
    /// How each tool pack is offered; see [`PacksConfig`].
    pub packs: PacksConfig,
}

/// How a tool pack is offered to the model.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum PackMode {
    /// Always in the tool list (costs its description tokens every request).
    Always,
    /// Left out until the model asks for it with `load_tools`; then added for the rest of the
    /// session.
    #[default]
    OnDemand,
    /// Never offered.
    Off,
}

/// The tool packs, by name. A pack groups tools the model rarely needs, so most conversations
/// do not pay for their descriptions (see `load_tools`). A whole-group switch in
/// [`ToolsConfig`] that is off keeps its tools out whatever the pack says.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct PacksConfig {
    /// The Mac control tools: music, volume, apps, clipboard, Shortcuts, screen, UI actions.
    pub control: PackMode,
    /// File administration: delete, move, new folders, undo.
    pub files_admin: PackMode,
    /// Office documents made in one call: Word, Excel and PDF.
    pub office: PackMode,
    /// Stock quotes and exchange rates.
    pub finance: PackMode,
    /// Notes, reminders, mail drafts, messages, contacts and calendar.
    pub apps: PackMode,
    /// Computer care: disk use, clean-up, downloads, uninstalling apps (macOS only for now).
    pub computer: PackMode,
    /// Emily's own browser window: open pages, click, fill forms (asks before anything is sent).
    pub web: PackMode,
    /// Recurring and later tasks, check-ins: add, change, stop.
    pub schedule: PackMode,
}

impl Default for PacksConfig {
    fn default() -> Self {
        Self {
            control: PackMode::OnDemand,
            files_admin: PackMode::OnDemand,
            office: PackMode::OnDemand,
            finance: PackMode::OnDemand,
            apps: PackMode::OnDemand,
            computer: PackMode::OnDemand,
            web: PackMode::OnDemand,
            schedule: PackMode::OnDemand,
        }
    }
}

impl PacksConfig {
    /// The mode of the pack called `name`; `None` for a name that is not a pack.
    pub fn mode(&self, name: &str) -> Option<PackMode> {
        Some(match name {
            "control" => self.control,
            "files_admin" => self.files_admin,
            "office" => self.office,
            "finance" => self.finance,
            "apps" => self.apps,
            "computer" => self.computer,
            "web" => self.web,
            "schedule" => self.schedule,
            _ => return None,
        })
    }
}

/// How the `run_command` tool treats commands outside its read-only allowlist.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CommandMode {
    /// Read-only commands run immediately; others need the user's spoken confirmation.
    #[default]
    Confirm,
    /// Only read-only commands run; everything else is refused.
    ReadOnly,
    /// The tool is not offered.
    Off,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            weather: true,
            stocks: true,
            fetch_url: true,
            web_search: SearchProvider::DuckDuckGo,
            files: true,
            system_status: true,
            run_command: CommandMode::Confirm,
            mac_apps: true,
            timers: true,
            schedules: true,
            browser: true,
            calculator: true,
            exchange_rates: true,
            deep_work_effort: None,
            packs: PacksConfig::default(),
        }
    }
}

/// MCP servers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct McpConfig {
    /// Servers to start/connect at launch.
    pub servers: Vec<McpServerConfig>,
}

/// One MCP server. Exactly one of `command` (stdio) or `url` (streamable HTTP).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    /// Short id; tools are exposed as `<name>__<tool>`.
    pub name: String,
    /// Executable for stdio servers.
    #[serde(default)]
    pub command: Option<String>,
    /// Arguments for `command`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment for `command`.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// URL for streamable-HTTP servers.
    #[serde(default)]
    pub url: Option<String>,
    /// Disabled servers are skipped.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

/// Long-term memory settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct MemoryConfig {
    /// Master switch.
    pub enabled: bool,
    /// After a conversation ends, let a model extract durable facts into memory.
    pub auto_extract: bool,
    /// Profile used for extraction/consolidation (a cheap model is fine).
    pub extract_profile: String,
    /// Character budget for the always-on memory block in the system prompt (pinned, profile and
    /// preference memories; capped at 2500 characters). Other memories are retrieved per turn.
    pub prompt_budget_chars: usize,
    /// Keep a searchable log of past conversations.
    pub conversation_log: bool,
    /// The weekly tidy trims the conversation log to this many days (0 = keep forever).
    pub log_retention_days: u32,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_extract: true,
            extract_profile: "fast".into(),
            prompt_budget_chars: 4000,
            conversation_log: true,
            log_retention_days: 90,
        }
    }
}

/// Longest accepted `assistant.idle_unload_secs` (one day).
pub const MAX_IDLE_UNLOAD_SECS: u32 = 86_400;

/// How a conversation can be started.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AssistantMode {
    /// Listen for the wake phrase (mic open, local keyword spotter only) plus click/hotkey.
    #[default]
    Wake,
    /// Only the menu-bar icon, the overlay orb or the hotkey start a conversation; mic closed.
    Click,
    /// Disabled: mic closed, triggers ignored except the tray's mode menu.
    Off,
}

/// Siri-style behaviour.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AssistantConfig {
    /// Startup mode (also switchable from the tray; the choice is saved back here).
    pub mode: AssistantMode,
    /// Wake phrase, lowercase words.
    pub wake_phrase: String,
    /// 0–1; higher triggers more easily (more false wakes).
    pub wake_sensitivity: f32,
    /// After Emily finishes speaking, keep listening this long for a follow-up (0 = off).
    pub follow_up_secs: u32,
    /// Show the floating orb/transcript overlay.
    pub overlay: bool,
    /// Whole-utterance phrases that end the conversation without calling the model.
    pub end_phrases: Vec<String>,
    /// Extra wake keyword token lines learned by `emily wake calibrate` from the user's own voice.
    pub wake_extra_keywords: Vec<String>,
    /// Follow-up turns allowed in a row without a new wake word or click (0 = no limit, the
    /// default). What keeps background speech, like a TV, from holding a conversation open is
    /// the follow-up window itself: speech must start within `follow_up_secs` of Emily finishing,
    /// and empty, low-confidence or very short captures end the conversation.
    pub max_follow_ups: u32,
    /// Unload the speech models (recogniser and Kokoro voice, about 1.7 GB together) after this
    /// many seconds without a conversation; the next wake word, click or hotkey loads them again
    /// while the user is still talking (0 = keep them loaded). The wake-word spotter always
    /// stays loaded.
    pub idle_unload_secs: u32,
}

impl Default for AssistantConfig {
    fn default() -> Self {
        Self {
            mode: AssistantMode::Wake,
            wake_phrase: "hey emily".into(),
            wake_sensitivity: 0.5,
            follow_up_secs: 12,
            overlay: true,
            end_phrases: [
                "stop",
                "cancel",
                "never mind",
                "nevermind",
                "that's all",
                "that is all",
                "thank you",
                "thanks",
                "thanks emily",
                "thank you emily",
                "goodbye",
                "bye",
                "stop listening",
                "go to sleep",
            ]
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
            wake_extra_keywords: Vec::new(),
            max_follow_ups: 0,
            idle_unload_secs: 300,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_assistant_is_called_emily_by_default_and_the_name_is_configurable() {
        let cfg = Config::default();
        assert_eq!(cfg.agent.name, "Emily");
        assert_eq!(cfg.agent.display_name(), "Emily");
        assert_eq!(cfg.assistant.wake_phrase, "hey emily");
        assert!(
            cfg.assistant
                .end_phrases
                .contains(&"thanks emily".to_owned())
        );

        let named = Config::from_toml("[agent]\nname = \"  Nova \"").expect("config");
        assert_eq!(named.agent.display_name(), "Nova");
        let blank = Config::from_toml("[agent]\nname = \"\"").expect("config");
        assert_eq!(blank.agent.display_name(), "Emily");
    }

    #[test]
    fn a_config_with_its_own_name_and_wake_phrase_is_honoured() {
        let cfg = Config::from_toml(
            "[agent]\nname = \"Nova\"\n[assistant]\nwake_phrase = \"hey nova\"\nwake_extra_keywords = [\"▁HE Y ▁NO VA\"]",
        )
        .expect("config");
        assert_eq!(cfg.assistant.wake_phrase, "hey nova");
        assert_eq!(cfg.agent.display_name(), "Nova");
        assert_eq!(cfg.assistant.wake_extra_keywords, ["▁HE Y ▁NO VA"]);
    }

    #[test]
    fn tool_packs_default_and_parse() {
        let d = Config::default().tools.packs;
        for on_demand in [
            "control",
            "files_admin",
            "office",
            "finance",
            "apps",
            "computer",
            "web",
            "schedule",
        ] {
            assert_eq!(d.mode(on_demand), Some(PackMode::OnDemand), "{on_demand}");
        }
        assert_eq!(d.mode("nope"), None);
        // A partial table keeps the other defaults.
        let cfg = Config::from_toml(
            "[tools.packs]
finance = \"off\"\ncontrol = \"always\"",
        )
        .expect("config");
        assert_eq!(cfg.tools.packs.finance, PackMode::Off);
        assert_eq!(cfg.tools.packs.control, PackMode::Always);
        assert_eq!(cfg.tools.packs.apps, PackMode::OnDemand);
        assert!(Config::from_toml("[tools.packs]\nfinance = \"sometimes\"").is_err());
        assert!(Config::from_toml("[tools.packs]\nmystery = \"off\"").is_err());
        let again = Config::from_toml(&cfg.to_toml().expect("toml")).expect("round trip");
        assert_eq!(again, cfg);
    }

    #[test]
    fn plugin_tables_keep_their_own_keys_and_round_trip() {
        let text = "[plugins.japanese]\nenabled = true\nvoice = \"x\"\n[plugins.other]\n";
        let cfg = Config::from_toml(text).expect("config");
        assert_eq!(cfg.plugins.len(), 2);
        assert_eq!(cfg.plugins["japanese"]["voice"].as_str(), Some("x"));
        let again = Config::from_toml(&cfg.to_toml().expect("toml")).expect("round trip");
        assert_eq!(again, cfg);
        assert!(Config::default().plugins.is_empty());
        assert!(
            !Config::default()
                .to_toml()
                .expect("toml")
                .contains("plugins")
        );
    }

    #[test]
    fn bad_plugin_tables_are_rejected() {
        for bad in [
            "[plugins.Japanese]\nenabled = true",
            "[plugins.\"a-b\"]\nenabled = true",
            "[plugins]\njapanese = true",
            "[plugins.japanese]\nenabled = \"yes\"",
        ] {
            assert!(Config::from_toml(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_old_workspace_is_kept_until_the_new_one_exists() {
        let root =
            std::env::temp_dir().join(format!("emily-workspace-test-{}", std::process::id()));
        let (new, old) = (root.join("Emily"), root.join("Javis"));
        std::fs::create_dir_all(&root).expect("mkdir");
        // Neither exists: the new default.
        assert_eq!(pick_workspace(true, new.clone(), old.clone()), new);
        // Only the old one: it keeps being used.
        std::fs::create_dir(&old).expect("mkdir");
        assert_eq!(pick_workspace(true, new.clone(), old.clone()), old);
        // A workspace set explicitly is never redirected.
        assert_eq!(pick_workspace(false, new.clone(), old.clone()), new);
        // Both: the new one.
        std::fs::create_dir(&new).expect("mkdir");
        assert_eq!(pick_workspace(true, new.clone(), old), new);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn idle_unload_defaults_to_five_minutes_and_is_validated() {
        let mut cfg = Config::default();
        assert_eq!(cfg.assistant.idle_unload_secs, 300);
        assert_eq!(
            (cfg.assistant.follow_up_secs, cfg.assistant.max_follow_ups),
            (12, 0)
        );
        cfg.assistant.idle_unload_secs = 0;
        assert!(cfg.validate().is_ok(), "0 means never unload");
        cfg.assistant.idle_unload_secs = MAX_IDLE_UNLOAD_SECS;
        assert!(cfg.validate().is_ok());
        cfg.assistant.idle_unload_secs = MAX_IDLE_UNLOAD_SECS + 1;
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("idle_unload_secs"), "{err}");
        let parsed = Config::from_toml("[assistant]\nidle_unload_secs = 60").unwrap();
        assert_eq!(parsed.assistant.idle_unload_secs, 60);
    }

    /// A config written when Emily still supported Vietnamese must keep loading.
    #[test]
    fn old_vietnamese_config_still_loads() {
        let cfg = Config::from_toml(
            r#"
            [stt]
            languages = ["en", "vi"]

            [tts]
            backend = "kokoro"

            [tts.voices]
            vi = "vieneu:Kim Thanh"
            ja = "system:Kyoko"

            [tts.vieneu]
            python = "~/Library/Application Support/emily/vieneu/venv/bin/python"
            script = ""
            port = 8771
            idle_shutdown_mins = 15
            speed = 1.35
            "#,
        )
        .unwrap();
        assert_eq!(cfg.stt.languages, ["en", "vi"]);
        assert_eq!(cfg.tts.voices["vi"], "vieneu:Kim Thanh");
        // The dead table is dropped, not re-saved.
        assert!(!cfg.to_toml().unwrap().contains("[tts.vieneu]"));
        // Other typos in the same file are still rejected.
        assert!(Config::from_toml("[tts.vieneu]\nport = 1\n[tts]\nbogus = 1").is_err());
    }

    #[test]
    fn history_and_context_limits_have_defaults_and_can_be_left_out_of_the_file() {
        let cfg = Config::default();
        assert_eq!(cfg.agent.max_history_messages, 80);
        assert_eq!(cfg.agent.max_history_chars, 60_000);
        let old: Config = toml::from_str("[agent]\nmax_history_messages = 40\n").unwrap();
        assert_eq!(old.agent.max_history_chars, 60_000);
        let profile: ProfileConfig =
            toml::from_str("provider = \"deepseek\"\nmodel = \"m\"\n").unwrap();
        assert_eq!(profile.context_tokens, DEFAULT_CONTEXT_TOKENS);
        assert_eq!(DEFAULT_CONTEXT_TOKENS, 100_000);
        let big: ProfileConfig =
            toml::from_str("provider = \"p\"\nmodel = \"m\"\ncontext_tokens = 200000\n").unwrap();
        assert_eq!(big.context_tokens, 200_000);
    }

    #[test]
    fn defaults_are_english_only() {
        let cfg = Config::default();
        assert_eq!(cfg.stt.languages, ["en"]);
        assert!(!cfg.tts.voices.contains_key("vi"));
        assert!(cfg.assistant.end_phrases.iter().all(|p| p.is_ascii()));
    }

    #[test]
    fn tools_system_and_command_defaults() {
        let cfg = Config::default();
        assert!(cfg.tools.system_status);
        assert_eq!(cfg.tools.run_command, CommandMode::Confirm);
    }

    #[test]
    fn run_command_modes_parse_in_snake_case() {
        for (text, mode) in [
            ("confirm", CommandMode::Confirm),
            ("read_only", CommandMode::ReadOnly),
            ("off", CommandMode::Off),
        ] {
            let cfg = Config::from_toml(&format!("[tools]\nrun_command = \"{text}\"\n")).unwrap();
            assert_eq!(cfg.tools.run_command, mode);
            let again = Config::from_toml(&cfg.to_toml().unwrap()).unwrap();
            assert_eq!(again.tools.run_command, mode);
        }
        assert!(Config::from_toml("[tools]\nrun_command = \"readonly\"\n").is_err());
        let cfg = Config::from_toml("[tools]\nsystem_status = false\n").unwrap();
        assert!(!cfg.tools.system_status);
        assert_eq!(cfg.tools.run_command, CommandMode::Confirm);
    }

    #[test]
    fn web_asks_after_private_is_on_by_default_and_can_be_turned_off() {
        assert!(Config::default().agent.web_asks_after_private);
        assert!(Config::from_toml("").unwrap().agent.web_asks_after_private);
        let cfg = Config::from_toml("[agent]\nweb_asks_after_private = false\n").unwrap();
        assert!(!cfg.agent.web_asks_after_private);
    }

    #[test]
    fn trust_mode_is_off_by_default_and_parses_as_a_yes_no() {
        assert!(!Config::default().agent.trust);
        assert!(!Config::from_toml("").unwrap().agent.trust);
        let cfg = Config::from_toml("[agent]\ntrust = true\n").unwrap();
        assert!(cfg.agent.trust);
        let again = Config::from_toml(&cfg.to_toml().unwrap()).unwrap();
        assert!(again.agent.trust);
        assert!(Config::from_toml("[agent]\ntrust = \"yes\"\n").is_err());
        assert!(Config::from_toml("[agent]\ntrust = 1\n").is_err());
    }

    #[test]
    fn empty_file_is_default() {
        let cfg = Config::from_toml("").unwrap();
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn default_roundtrips_through_toml() {
        let text = Config::default().to_toml().unwrap();
        assert_eq!(Config::from_toml(&text).unwrap(), Config::default());
    }

    #[test]
    fn echo_cancel_and_barge_in_are_on_by_default() {
        let a = Config::default().audio;
        assert!(a.echo_cancel && a.barge_in);
        assert!(a.use_echo_cancel() && a.use_barge_in());
        // Absent from an older config file: still on.
        let cfg = Config::from_toml("[audio]\nearcons = false\n").unwrap();
        assert!(cfg.audio.use_echo_cancel() && cfg.audio.use_barge_in());
    }

    #[test]
    fn a_named_device_turns_echo_cancellation_off() {
        let mut a = Config::default().audio;
        a.input_device = "USB Mic".into();
        assert!(!a.use_echo_cancel() && !a.use_barge_in());
        a.input_device = "  ".into();
        assert!(a.use_echo_cancel(), "blank means the default");
        a.output_device = "Speakers".into();
        assert!(!a.use_echo_cancel() && !a.use_barge_in());
    }

    #[test]
    fn a_named_headset_gets_barge_in_without_the_echo_canceller() {
        let mut a = Config::default().audio;
        assert!(a.headset_barge_in, "on by default");
        let mode = |a: &AudioConfig, out: Option<&str>| a.headset_barge_in_mode(out);
        assert!(
            mode(&a, None).is_err(),
            "the default devices use the echo unit"
        );
        a.input_device = "Logitech USB Headset".into();
        assert!(!a.use_echo_cancel() && !a.use_barge_in());
        // Output unset: the system default output decides.
        assert!(mode(&a, Some("Logitech USB Headset")).is_ok());
        assert!(
            mode(&a, Some("MacBook Pro Speakers")).is_err(),
            "speakers by default"
        );
        assert!(mode(&a, None).is_err(), "unknown default output");
        // Output named.
        a.output_device = "MacBook Pro Speakers".into();
        assert!(mode(&a, Some("Logitech USB Headset")).is_err());
        a.output_device = "Logitech USB Headset".into();
        assert!(mode(&a, None).is_ok());
        // Any case, and "headphone" works too.
        a.input_device = "Jabra HEADPHONES".into();
        a.output_device = String::new();
        assert!(mode(&a, Some("Jabra Headphones")).is_ok());
        // An unknown USB device is only a headset when it is also the output.
        a.input_device = "USB Audio".into();
        assert!(mode(&a, Some("Speakers")).is_err());
        a.output_device = "USB Audio".into();
        assert!(mode(&a, None).is_ok());
    }

    #[test]
    fn headset_barge_in_can_be_turned_off_and_respects_barge_in() {
        let mut a = Config::default().audio;
        a.input_device = "Logitech USB Headset".into();
        let out = Some("Logitech USB Headset");
        assert!(a.headset_barge_in_mode(out).is_ok());
        a.headset_barge_in = false;
        assert!(a.headset_barge_in_mode(out).is_err());
        a.headset_barge_in = true;
        a.barge_in = false;
        assert!(a.headset_barge_in_mode(out).is_err());
        a.barge_in = true;
        a.echo_cancel = false;
        assert!(a.headset_barge_in_mode(out).is_err());
        let cfg = Config::from_toml("[audio]\nheadset_barge_in = false\n").unwrap();
        assert!(!cfg.audio.headset_barge_in);
    }

    #[test]
    fn fast_end_is_on_by_default_and_independent_of_barge_in() {
        let mut a = AudioConfig::default();
        assert!(a.fast_end && a.use_fast_end());
        let cfg: Config = toml::from_str("[audio]\nfast_end = false\n").unwrap();
        assert!(!cfg.audio.fast_end && !cfg.audio.use_fast_end());
        a.barge_in = false;
        assert!(a.use_fast_end());
    }

    #[test]
    fn barge_in_needs_echo_cancellation() {
        let mut a = Config::default().audio;
        a.echo_cancel = false;
        assert!(!a.use_echo_cancel() && !a.use_barge_in());
        a.echo_cancel = true;
        a.barge_in = false;
        assert!(a.use_echo_cancel() && !a.use_barge_in());
    }

    #[test]
    fn partial_override() {
        let cfg = Config::from_toml(
            r#"
            [hotkey]
            mode = "toggle"
            [llm.profiles.fast]
            provider = "groq"
            model = "llama-3.3-70b-versatile"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.hotkey.mode, HotkeyMode::Toggle);
        assert_eq!(cfg.hotkey.key, "Alt+Space");
        assert_eq!(cfg.llm.profiles["fast"].provider, "groq");
        assert_eq!(cfg.llm.profiles["fast"].max_tokens, 4096);
    }

    #[test]
    fn microsoft_settings_parse_and_validate() {
        let d = Config::default();
        assert_eq!(d.microsoft.client_id, "");
        assert_eq!(d.microsoft.tenant, "common");
        let cfg = Config::from_toml(
            "[microsoft]\nclient_id = \"11111111-2222-3333-4444-555555555555\"\ntenant = \"consumers\"",
        )
        .unwrap();
        assert_eq!(cfg.microsoft.tenant, "consumers");
        assert!(Config::from_toml("[microsoft]\ntenant = \"a/b\"").is_err());
        assert!(Config::from_toml("[microsoft]\nclient_id = \"x y\"").is_err());
    }

    #[test]
    fn usage_prices_and_deep_work_effort_parse_and_validate() {
        let d = Config::default();
        assert_eq!(d.usage, UsageConfig::default());
        assert_eq!(d.tools.deep_work_effort, None);
        let cfg = Config::from_toml(
            "[usage]\nprice_input_per_million = 0.27\nprice_output_per_million = 1.1\n\
             [tools]\ndeep_work_effort = \"none\"",
        )
        .unwrap();
        assert_eq!(cfg.usage.price_input_per_million, Some(0.27));
        assert_eq!(cfg.usage.price_cached_per_million, None);
        assert_eq!(cfg.tools.deep_work_effort.as_deref(), Some("none"));
        let bad = Config::from_toml("[tools]\ndeep_work_effort = \"turbo\"").unwrap_err();
        assert!(bad.to_string().contains("deep_work_effort"));
        let neg = Config::from_toml("[usage]\nprice_output_per_million = -1.0").unwrap_err();
        assert!(neg.to_string().contains("price_output_per_million"));
    }

    #[test]
    fn reasoning_effort_defaults_and_validation() {
        let cfg = Config::default();
        assert_eq!(cfg.llm.profiles["smart"].max_tokens, 64000);
        assert_eq!(cfg.llm.profiles["fast"].model, "deepseek-flash");
        assert_eq!(
            cfg.llm.profiles["fast"].reasoning_effort.as_deref(),
            Some("none")
        );
        assert_eq!(
            cfg.llm.profiles["smart"].reasoning_effort.as_deref(),
            Some("high")
        );
        // An old profile without the key still loads, with no effort set.
        let old =
            Config::from_toml("[llm.profiles.fast]\nprovider = \"groq\"\nmodel = \"m\"").unwrap();
        assert_eq!(old.llm.profiles["fast"].reasoning_effort, None);
        for ok in ["none", "low", "medium", "high", "max"] {
            let t = format!(
                "[llm.profiles.smart]\nprovider = \"deepseek\"\nmodel = \"m\"\nreasoning_effort = \"{ok}\""
            );
            assert!(Config::from_toml(&t).is_ok(), "{ok}");
        }
        let bad = "[llm.profiles.smart]\nprovider = \"deepseek\"\nmodel = \"m\"\nreasoning_effort = \"turbo\"";
        let err = Config::from_toml(bad).unwrap_err();
        assert!(err.to_string().contains("reasoning_effort"));
    }

    #[test]
    fn deep_work_effort_respects_what_the_user_set() {
        // Nothing set: the built-in smart profile is too slow for a background job.
        assert_eq!(
            Config::default().deep_work_effort().as_deref(),
            Some("medium")
        );
        // The deep_work setting wins over everything.
        let both = Config::from_toml(
            "[tools]\ndeep_work_effort = \"low\"\n\
             [llm.profiles.smart]\nprovider = \"deepseek\"\nmodel = \"m\"\nreasoning_effort = \"max\"",
        )
        .unwrap();
        assert_eq!(both.deep_work_effort().as_deref(), Some("low"));
        // A smart profile the user changed keeps its effort, including "none" and "unset".
        for (line, want) in [
            ("reasoning_effort = \"max\"", Some("max")),
            ("reasoning_effort = \"none\"", Some("none")),
            ("", None),
        ] {
            let cfg = Config::from_toml(&format!(
                "[llm.profiles.smart]\nprovider = \"deepseek\"\nmodel = \"m\"\n{line}"
            ))
            .unwrap();
            assert_eq!(cfg.deep_work_effort().as_deref(), want, "{line}");
        }
        // Only the limits changed: the effort is still the built-in one.
        let tokens = Config::from_toml(
            "[llm.profiles.smart]\nprovider = \"deepseek\"\nmodel = \"m\"\nmax_tokens = 1000\n\
             reasoning_effort = \"high\"",
        )
        .unwrap();
        assert_eq!(tokens.deep_work_effort().as_deref(), Some("medium"));
    }

    #[test]
    fn unknown_key_rejected() {
        assert!(Config::from_toml("[audio]\nbogus = 1").is_err());
    }

    #[test]
    fn unknown_provider_rejected() {
        let err = Config::from_toml("[llm.profiles.fast]\nprovider = \"nope\"\nmodel = \"m\"")
            .unwrap_err();
        assert!(err.to_string().contains("unknown provider"));
    }

    #[test]
    fn custom_provider_resolves() {
        let cfg = Config::from_toml(
            r#"
            [llm.providers.lmstudio]
            kind = "openai_compatible"
            base_url = "http://localhost:1234/v1"
            [llm.profiles.fast]
            provider = "lmstudio"
            model = "qwen"
            "#,
        )
        .unwrap();
        let p = cfg.llm.resolve_provider("lmstudio").unwrap();
        assert_eq!(p.base_url, "http://localhost:1234/v1");
        assert!(p.key_id.is_none());
    }

    #[test]
    fn mcp_server_needs_one_transport() {
        assert!(Config::from_toml("[[mcp.servers]]\nname = \"x\"").is_err());
        assert!(Config::from_toml("[[mcp.servers]]\nname = \"x\"\ncommand = \"npx\"").is_ok());
        assert!(
            Config::from_toml("[[mcp.servers]]\nname = \"bad name\"\ncommand = \"npx\"").is_err()
        );
    }

    #[test]
    fn proactive_defaults_and_parse() {
        let d = Config::default().proactive;
        assert!(d.enabled);
        assert_eq!(d.quiet_hours, "22:00-07:30");
        assert_eq!(d.daily_token_budget, 60_000);
        assert_eq!(d.max_checkins_per_day, 3);
        assert!(d.checkins.tutor_due && d.checkins.low_disk && !d.checkins.calendar_soon);
        assert!(d.checkins.allows("low_disk") && !d.checkins.allows("calendar_soon"));
        assert!(!d.checkins.allows("nope"));
        assert!(Config::default().tools.schedules);
        let cfg = Config::from_toml(
            "[proactive]\nquiet_hours = \"23:15-06:00\"\n[proactive.checkins]\nlow_disk = false",
        )
        .unwrap();
        assert!(cfg.proactive.checkins.tutor_due && !cfg.proactive.checkins.low_disk);
        let again = Config::from_toml(&cfg.to_toml().unwrap()).unwrap();
        assert_eq!(again, cfg);
    }

    #[test]
    fn quiet_hours_parse_cross_midnight_and_reject_junk() {
        use chrono::NaiveTime;
        let t = |h, m| NaiveTime::from_hms_opt(h, m, 0).unwrap();
        let window = Config::default().proactive.quiet_window();
        assert_eq!(window, Some((t(22, 0), t(7, 30))));
        assert!(in_quiet_window(window, t(23, 0)));
        assert!(in_quiet_window(window, t(2, 0)));
        assert!(in_quiet_window(window, t(7, 29)));
        assert!(!in_quiet_window(window, t(7, 30)));
        assert!(!in_quiet_window(window, t(12, 0)));
        assert!(!in_quiet_window(window, t(21, 59)));
        // A window inside one day.
        let day = parse_quiet_hours("13:00-14:00").unwrap();
        assert!(in_quiet_window(day, t(13, 30)) && !in_quiet_window(day, t(14, 0)));
        for off in ["", "off", " OFF ", "08:00-08:00"] {
            assert_eq!(parse_quiet_hours(off).unwrap(), None, "{off}");
        }
        assert!(!in_quiet_window(None, t(3, 0)));
        for bad in ["22:00", "25:00-07:00", "nine-ten", "22:00-", "22:00 to 07:00"] {
            assert!(parse_quiet_hours(bad).is_err(), "{bad}");
            let toml = format!("[proactive]\nquiet_hours = \"{bad}\"");
            assert!(Config::from_toml(&toml).is_err(), "{bad}");
        }
        assert!(Config::from_toml("[proactive]\nmax_checkins_per_day = 99").is_err());
    }
}
