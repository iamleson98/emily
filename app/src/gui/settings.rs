//! The everyday settings, as one flat form, and how they are written to `config.toml`.
//!
//! The Settings window shows a [`SettingsForm`] ([`read`] fills it from the config) and sends
//! it back. [`save`] compares it with what the file says now and writes **only the values that
//! changed**, by editing the file as a `toml_edit` document. So the user's comments, the order
//! of the file, settings this form does not know (MCP servers, token limits, prices) and every
//! value left alone stay byte for byte as they were. The result must still be a valid Emily
//! config (the existing parser and checks) before anything is written; the write itself goes
//! through a temporary file, so a crash cannot leave half a config behind.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use emily_core::Config;
use emily_core::config::{AssistantMode, CommandMode, HotkeyMode, SearchProvider};
use serde::{Deserialize, Serialize};
use toml_edit::{DocumentMut, Item, Table, TableLike, Value};

use crate::mode_store::{edit_config, set_value};

/// Longest accepted text field (paths are allowed more).
const MAX_TEXT: usize = 200;
/// Longest accepted folder path.
const MAX_PATH: usize = 1024;
/// Smallest change in a number that counts as a change (the sliders use steps of 0.05).
const EPSILON: f32 = 0.004;

/// The tools that can be switched on and off one by one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolSwitches {
    /// Weather.
    pub weather: bool,
    /// Stock prices.
    pub stocks: bool,
    /// Read web pages.
    pub fetch_url: bool,
    /// Files in the workspace folder.
    pub files: bool,
    /// Battery, memory, disk.
    pub system_status: bool,
    /// Apps on the Mac (Reminders, Calendar, Notes, ...).
    pub mac_apps: bool,
    /// Timers and alarms.
    pub timers: bool,
    /// Calculator and unit conversion.
    pub calculator: bool,
    /// Currency rates.
    pub exchange_rates: bool,
}

/// How sure the pronunciation scorer must be before it corrects a sound
/// (`[plugins.japanese] strictness`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Strictness {
    /// Correct only clear mistakes.
    Gentle,
    /// The tuned default.
    #[default]
    Normal,
    /// Correct smaller slips too.
    Strict,
}

/// The Japanese tutor's own settings (`[plugins.japanese]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JapaneseSettings {
    /// New words added to a day's practice (1 to 20).
    pub new_per_day: u32,
    /// How long a pause ends the person's turn while practising, in milliseconds (500 to 4000).
    pub pause_ms: u32,
    /// How sure I must be before I correct a sound.
    pub strictness: Strictness,
}

/// What the Japanese tutor uses when the config says nothing. These must match
/// `plugins/japanese/src/config.rs`; a test checks it when the plugin is built in.
impl Default for JapaneseSettings {
    fn default() -> Self {
        Self {
            new_per_day: 5,
            pause_ms: 1200,
            strictness: Strictness::Normal,
        }
    }
}

/// The plugins that are compiled into this build, and their simple settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginsForm {
    /// Each compiled-in plugin and whether it is switched on (`[plugins.<id>] enabled`).
    pub enabled: BTreeMap<String, bool>,
    /// The Japanese tutor's settings.
    pub japanese: JapaneseSettings,
}

/// A provider and a model name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelChoice {
    /// Provider id, such as `deepseek`.
    pub provider: String,
    /// Model name.
    pub model: String,
}

/// Everything the Settings window can change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsForm {
    /// What the assistant is called.
    pub name: String,
    /// Home town for weather.
    pub home_location: String,
    /// The folder Emily may read and write.
    pub workspace: String,
    /// Wake word, click only, or off.
    pub mode: AssistantMode,
    /// 0 to 1: higher wakes more easily.
    pub wake_sensitivity: f32,
    /// Show the floating orb.
    pub overlay: bool,
    /// The keyboard shortcut.
    pub hotkey: String,
    /// Hold to talk, or press once.
    pub hotkey_mode: HotkeyMode,
    /// The voice (a Kokoro voice name, or a system voice name).
    pub voice: String,
    /// The voice for Japanese, as `backend:voice` (`voicevox:No.7/アナウンス`).
    pub ja_voice: String,
    /// Language of text made only of kanji: `ja` or `zh`.
    pub kanji_language: String,
    /// Speaking speed, 0.5 to 2.
    pub speed: f32,
    /// Speed of the Japanese voice, 0.5 to 1.5 (`tts.japanese_speed`).
    pub japanese_speed: f32,
    /// Microphone name; empty is the system default.
    pub input_device: String,
    /// Ignore voices that are not yours.
    pub only_my_voice: bool,
    /// Tool switches.
    pub tools: ToolSwitches,
    /// Web search service.
    pub web_search: SearchProvider,
    /// What Emily may do with the terminal.
    pub run_command: CommandMode,
    /// Trust mode: do what I say without asking (still asks before sending messages or paying).
    pub trust: bool,
    /// Model for talking.
    pub fast: ModelChoice,
    /// Model for heavy work.
    pub smart: ModelChoice,
    /// The plugins.
    pub plugins: PluginsForm,
}

/// Fill the form from a config.
pub fn read(cfg: &Config) -> SettingsForm {
    let choice = |name: &str| {
        cfg.llm.profile(name).map_or_else(
            |_| ModelChoice {
                provider: String::new(),
                model: String::new(),
            },
            |p| ModelChoice {
                provider: p.provider.clone(),
                model: p.model.clone(),
            },
        )
    };
    SettingsForm {
        name: cfg.agent.name.clone(),
        home_location: cfg.agent.home_location.clone(),
        workspace: cfg.agent.workspace.clone(),
        mode: cfg.assistant.mode,
        wake_sensitivity: cfg.assistant.wake_sensitivity,
        overlay: cfg.assistant.overlay,
        hotkey: cfg.hotkey.key.clone(),
        hotkey_mode: cfg.hotkey.mode,
        voice: cfg.tts.voice.clone(),
        ja_voice: cfg.tts.voices.get("ja").cloned().unwrap_or_default(),
        kanji_language: cfg.tts.kanji_language.clone(),
        speed: cfg.tts.speed,
        japanese_speed: cfg.tts.japanese_speed,
        input_device: cfg.audio.input_device.clone(),
        only_my_voice: cfg.audio.only_my_voice,
        tools: ToolSwitches {
            weather: cfg.tools.weather,
            stocks: cfg.tools.stocks,
            fetch_url: cfg.tools.fetch_url,
            files: cfg.tools.files,
            system_status: cfg.tools.system_status,
            mac_apps: cfg.tools.mac_apps,
            timers: cfg.tools.timers,
            calculator: cfg.tools.calculator,
            exchange_rates: cfg.tools.exchange_rates,
        },
        web_search: cfg.tools.web_search,
        run_command: cfg.tools.run_command,
        trust: cfg.agent.trust,
        fast: choice(&cfg.llm.fast_profile),
        smart: choice(&cfg.llm.smart_profile),
        plugins: PluginsForm {
            enabled: crate::plugins::compiled(cfg)
                .into_iter()
                .map(|(id, on)| (id.to_owned(), on))
                .collect(),
            japanese: japanese_settings(cfg),
        },
    }
}

/// The tutor's numbers from `[plugins.japanese]`, or its defaults.
fn japanese_settings(cfg: &Config) -> JapaneseSettings {
    let default = JapaneseSettings::default();
    let table = cfg.plugins.get("japanese");
    let number = |key: &str, fallback: u32| {
        table
            .and_then(|t| t.get(key))
            .and_then(toml::Value::as_integer)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(fallback)
    };
    JapaneseSettings {
        new_per_day: number("new_per_day", default.new_per_day),
        pause_ms: number("pause_ms", default.pause_ms),
        strictness: table
            .and_then(|t| t.get("strictness"))
            .and_then(toml::Value::as_str)
            .and_then(|word| serde_json::from_value(serde_json::Value::from(word)).ok())
            .unwrap_or(default.strictness),
    }
}

fn plain_text(what: &str, value: &str, max: usize, required: bool) -> Result<()> {
    if required && value.trim().is_empty() {
        bail!("{what} cannot be empty.");
    }
    if value.chars().count() > max {
        bail!("{what} is too long (at most {max} letters).");
    }
    if value.chars().any(char::is_control) {
        bail!("{what} has a character that is not allowed.");
    }
    Ok(())
}

/// Check the form's values before anything is written. The messages are for the user.
pub fn check(form: &SettingsForm) -> Result<()> {
    plain_text("The name", &form.name, 40, true)?;
    plain_text("The home town", &form.home_location, MAX_TEXT, false)?;
    plain_text("The workspace folder", &form.workspace, MAX_PATH, true)?;
    plain_text("The shortcut", &form.hotkey, 60, true)?;
    plain_text("The voice", &form.voice, 80, true)?;
    plain_text("The Japanese voice", &form.ja_voice, 80, true)?;
    if !matches!(form.kanji_language.as_str(), "ja" | "zh") {
        bail!("Kanji-only text must be read as Japanese or Chinese.");
    }
    if !(1..=20).contains(&form.plugins.japanese.new_per_day) {
        bail!("New words per day must be between 1 and 20.");
    }
    if !(500..=4000).contains(&form.plugins.japanese.pause_ms) {
        bail!("The pause must be between 500 and 4000 milliseconds.");
    }
    if !(0.5..=1.5).contains(&form.japanese_speed) {
        bail!("The Japanese speed must be between 0.5 and 1.5.");
    }
    plain_text("The microphone", &form.input_device, MAX_TEXT, false)?;
    for (what, choice) in [("fast", &form.fast), ("heavy-work", &form.smart)] {
        plain_text(
            &format!("The {what} model's provider"),
            &choice.provider,
            80,
            true,
        )?;
        plain_text(
            &format!("The {what} model name"),
            &choice.model,
            MAX_TEXT,
            true,
        )?;
    }
    if !(0.0..=1.0).contains(&form.wake_sensitivity) {
        bail!("Wake word sensitivity must be between 0 and 1.");
    }
    if !(0.5..=2.0).contains(&form.speed) {
        bail!("Speaking speed must be between 0.5 and 2.");
    }
    if let (_, Some(problem)) = crate::tray::parse_hotkey(&form.hotkey) {
        bail!("That shortcut does not work: {problem}");
    }
    Ok(())
}

/// A TOML value for a number with at most two decimals (so `0.7` is written as `0.7`, not
/// `0.699999988`).
fn number(value: f32) -> Value {
    Value::from((f64::from(value) * 100.0).round() / 100.0)
}

/// The serde name of an enum value (`"read_only"`), which is how the config spells it.
fn name_of<T: Serialize>(value: &T) -> Result<String> {
    match serde_json::to_value(value)? {
        serde_json::Value::String(s) => Ok(s),
        other => bail!("unexpected value {other}"),
    }
}

/// The table at `path` inside `table`, created (as an invisible parent) when missing.
fn table_at<'a>(table: &'a mut dyn TableLike, path: &[&str]) -> Result<&'a mut dyn TableLike> {
    let Some((first, rest)) = path.split_first() else {
        return Ok(table);
    };
    let item = table.entry(first).or_insert_with(|| {
        let mut created = Table::new();
        created.set_implicit(true);
        Item::Table(created)
    });
    let inner = item
        .as_table_like_mut()
        .with_context(|| format!("`{first}` in the config is not a table"))?;
    table_at(inner, rest)
}

/// Set `path` (the last part is the key) to `value`, keeping the comment on the old value.
fn put(doc: &mut DocumentMut, path: &[&str], value: Value) -> Result<()> {
    let (key, parents) = path.split_last().context("empty path")?;
    let table = table_at(doc.as_table_mut(), parents)?;
    let slot = table.entry(key).or_insert(Item::None);
    set_value(slot, value);
    Ok(())
}

/// Write the model choice of one profile. A new provider forgets the old one's reasoning effort
/// (effort levels belong to a provider). A profile the file does not have yet is created whole.
fn put_profile(
    doc: &mut DocumentMut,
    cfg: &Config,
    profile: &str,
    old: &ModelChoice,
    new: &ModelChoice,
) -> Result<()> {
    let exists = doc
        .get("llm")
        .and_then(Item::as_table_like)
        .and_then(|t| t.get("profiles"))
        .and_then(Item::as_table_like)
        .is_some_and(|t| t.contains_key(profile));
    if !exists {
        // The file relies on the built-in profile: write the parts a profile needs.
        let base = cfg.llm.profile(profile).context("profile is missing")?;
        let table = table_at(doc.as_table_mut(), &["llm", "profiles", profile])?;
        table.insert("provider", Item::Value(Value::from(base.provider.as_str())));
        table.insert("model", Item::Value(Value::from(base.model.as_str())));
        table.insert(
            "max_tokens",
            Item::Value(Value::from(i64::from(base.max_tokens))),
        );
        table.insert("tools", Item::Value(Value::from(base.tools)));
        if let Some(t) = base.temperature {
            table.insert("temperature", Item::Value(number(t)));
        }
        if let Some(e) = &base.reasoning_effort {
            table.insert("reasoning_effort", Item::Value(Value::from(e.as_str())));
        }
    }
    if old.provider != new.provider {
        put(
            doc,
            &["llm", "profiles", profile, "provider"],
            Value::from(new.provider.as_str()),
        )?;
        table_at(doc.as_table_mut(), &["llm", "profiles", profile])?.remove("reasoning_effort");
    }
    if old.model != new.model || old.provider != new.provider {
        put(
            doc,
            &["llm", "profiles", profile, "model"],
            Value::from(new.model.as_str()),
        )?;
    }
    Ok(())
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < EPSILON
}

fn trimmed(choice: &ModelChoice) -> ModelChoice {
    ModelChoice {
        provider: choice.provider.trim().to_owned(),
        model: choice.model.trim().to_owned(),
    }
}

/// Write a text value when it differs. Returns whether it did.
fn put_text(doc: &mut DocumentMut, path: &[&str], old: &str, new: &str) -> Result<bool> {
    if old == new {
        return Ok(false);
    }
    put(doc, path, Value::from(new))?;
    Ok(true)
}

/// Write a yes/no value when it differs. Returns whether it did.
fn put_flag(doc: &mut DocumentMut, path: &[&str], old: bool, new: bool) -> Result<bool> {
    if old == new {
        return Ok(false);
    }
    put(doc, path, Value::from(new))?;
    Ok(true)
}

/// Apply `form` to `doc`: write what differs from the file's current effective settings.
/// Returns whether anything changed.
pub fn apply(doc: &mut DocumentMut, form: &SettingsForm) -> Result<bool> {
    check(form)?;
    let current = Config::from_toml(&doc.to_string())
        .context("the config file has a problem; fix it first (Open config file)")?;
    let before = read(&current);
    let mut changed = false;

    changed |= put_text(doc, &["agent", "name"], &before.name, form.name.trim())?;
    changed |= put_text(
        doc,
        &["agent", "home_location"],
        &before.home_location,
        form.home_location.trim(),
    )?;
    changed |= put_text(
        doc,
        &["agent", "workspace"],
        &before.workspace,
        form.workspace.trim(),
    )?;
    if before.mode != form.mode {
        put(
            doc,
            &["assistant", "mode"],
            Value::from(name_of(&form.mode)?),
        )?;
        changed = true;
    }
    if !close(before.wake_sensitivity, form.wake_sensitivity) {
        put(
            doc,
            &["assistant", "wake_sensitivity"],
            number(form.wake_sensitivity),
        )?;
        changed = true;
    }
    changed |= put_flag(doc, &["assistant", "overlay"], before.overlay, form.overlay)?;
    changed |= put_text(doc, &["hotkey", "key"], &before.hotkey, form.hotkey.trim())?;
    if before.hotkey_mode != form.hotkey_mode {
        put(
            doc,
            &["hotkey", "mode"],
            Value::from(name_of(&form.hotkey_mode)?),
        )?;
        changed = true;
    }
    changed |= put_text(doc, &["tts", "voice"], &before.voice, form.voice.trim())?;
    if before.ja_voice != form.ja_voice.trim() {
        keep_default_voices(doc, &current)?;
        put(
            doc,
            &["tts", "voices", "ja"],
            Value::from(form.ja_voice.trim()),
        )?;
        changed = true;
    }
    changed |= put_text(
        doc,
        &["tts", "kanji_language"],
        &before.kanji_language,
        &form.kanji_language,
    )?;
    if !close(before.speed, form.speed) {
        put(doc, &["tts", "speed"], number(form.speed))?;
        changed = true;
    }
    if !close(before.japanese_speed, form.japanese_speed) {
        put(doc, &["tts", "japanese_speed"], number(form.japanese_speed))?;
        changed = true;
    }
    changed |= put_text(
        doc,
        &["audio", "input_device"],
        &before.input_device,
        form.input_device.trim(),
    )?;
    changed |= put_flag(
        doc,
        &["audio", "only_my_voice"],
        before.only_my_voice,
        form.only_my_voice,
    )?;

    let (old, new) = (&before.tools, &form.tools);
    for (key, was, now) in [
        ("weather", old.weather, new.weather),
        ("stocks", old.stocks, new.stocks),
        ("fetch_url", old.fetch_url, new.fetch_url),
        ("files", old.files, new.files),
        ("system_status", old.system_status, new.system_status),
        ("mac_apps", old.mac_apps, new.mac_apps),
        ("timers", old.timers, new.timers),
        ("calculator", old.calculator, new.calculator),
        ("exchange_rates", old.exchange_rates, new.exchange_rates),
    ] {
        changed |= put_flag(doc, &["tools", key], was, now)?;
    }
    if before.web_search != form.web_search {
        put(
            doc,
            &["tools", "web_search"],
            Value::from(name_of(&form.web_search)?),
        )?;
        changed = true;
    }
    if before.run_command != form.run_command {
        put(
            doc,
            &["tools", "run_command"],
            Value::from(name_of(&form.run_command)?),
        )?;
        changed = true;
    }

    changed |= put_flag(doc, &["agent", "trust"], before.trust, form.trust)?;
    changed |= apply_plugins(doc, &before.plugins, &form.plugins)?;

    for (profile, was, now) in [
        (&current.llm.fast_profile, &before.fast, trimmed(&form.fast)),
        (
            &current.llm.smart_profile,
            &before.smart,
            trimmed(&form.smart),
        ),
    ] {
        if *was != now {
            put_profile(doc, &current, profile, was, &now)?;
            changed = true;
        }
    }
    Ok(changed)
}

/// A `[tts.voices]` table in the file replaces the built-in per-language voices instead of
/// adding to them. Before the first language is written into a file that has no such table, put
/// the voices in effect there, so the languages the person did not touch keep their voice.
fn keep_default_voices(doc: &mut DocumentMut, current: &Config) -> Result<()> {
    let has_table = doc
        .get("tts")
        .and_then(Item::as_table_like)
        .and_then(|t| t.get("voices"))
        .is_some();
    if has_table {
        return Ok(());
    }
    for (language, voice) in &current.tts.voices {
        put(
            doc,
            &["tts", "voices", language],
            Value::from(voice.as_str()),
        )?;
    }
    Ok(())
}

/// Write the plugin switches and the Japanese tutor's numbers that differ. Only plugins this
/// build has are touched; a number is written only when the tutor is compiled in.
fn apply_plugins(doc: &mut DocumentMut, was: &PluginsForm, now: &PluginsForm) -> Result<bool> {
    let mut changed = false;
    for (id, before) in &was.enabled {
        if let Some(after) = now.enabled.get(id) {
            changed |= put_flag(doc, &["plugins", id, "enabled"], *before, *after)?;
        }
    }
    if was.enabled.contains_key("japanese") {
        for (key, before, after) in [
            (
                "new_per_day",
                was.japanese.new_per_day,
                now.japanese.new_per_day,
            ),
            ("pause_ms", was.japanese.pause_ms, now.japanese.pause_ms),
        ] {
            if before != after {
                put(
                    doc,
                    &["plugins", "japanese", key],
                    Value::from(i64::from(after)),
                )?;
                changed = true;
            }
        }
        if was.japanese.strictness != now.japanese.strictness {
            put(
                doc,
                &["plugins", "japanese", "strictness"],
                Value::from(name_of(&now.japanese.strictness)?),
            )?;
            changed = true;
        }
    }
    Ok(changed)
}

/// Save `form` into the config file at `path` (see the module notes). Returns whether the file
/// changed. Errors are worded for the user and nothing is written when there is one.
pub fn save(path: &Path, form: &SettingsForm) -> Result<bool> {
    edit_config(path, |doc| apply(doc, form))
}

/// Set `microsoft.client_id` (the Setup window's Microsoft step).
pub fn save_microsoft_client_id(path: &Path, client_id: &str) -> Result<bool> {
    let id = client_id.trim().to_owned();
    edit_config(path, |doc| {
        let old = doc
            .get("microsoft")
            .and_then(Item::as_table_like)
            .and_then(|t| t.get("client_id"))
            .and_then(Item::as_str)
            .unwrap_or_default();
        if old == id {
            return Ok(false);
        }
        put(doc, &["microsoft", "client_id"], Value::from(id.as_str()))?;
        Ok(true)
    })
}

/// Set `audio.input_device` (the microphone chosen in Setup). Empty means the default.
pub fn save_input_device(path: &Path, device: &str) -> Result<bool> {
    let device = device.trim().to_owned();
    plain_text("The microphone", &device, MAX_TEXT, false)?;
    edit_config(path, |doc| {
        let old = doc
            .get("audio")
            .and_then(Item::as_table_like)
            .and_then(|t| t.get("input_device"))
            .and_then(Item::as_str)
            .unwrap_or_default()
            .to_owned();
        put_text(doc, &["audio", "input_device"], &old, &device)
    })
}

/// Turn `audio.only_my_voice` on or off (after the voice was learned).
pub fn save_only_my_voice(path: &Path, on: bool) -> Result<bool> {
    edit_config(path, |doc| {
        let old = doc
            .get("audio")
            .and_then(Item::as_table_like)
            .and_then(|t| t.get("only_my_voice"))
            .and_then(Item::as_bool);
        if old == Some(on) {
            return Ok(false);
        }
        put(doc, &["audio", "only_my_voice"], Value::from(on))?;
        Ok(true)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    fn form_of(text: &str) -> SettingsForm {
        read(&Config::from_toml(text).expect("config"))
    }

    const ORIGINAL: &str = r#"# my own settings, hand written
[agent]
name = "Emily"            # what she is called
workspace = "~/Documents/Emily"

[hotkey]
key = "Alt+Space"   # my favourite
mode = "hold"

[assistant]
mode = "wake"   # wake, click or off
wake_phrase = "hey emily"
follow_up_secs = 9

[tts]
voice = "af_heart"
speed = 1.0

# my servers
[[mcp.servers]]
name = "notes"
command = "notes-server"

[llm.profiles.fast]
provider = "deepseek"
model = "deepseek-flash"
max_tokens = 777
reasoning_effort = "high"

[llm.profiles.smart]
provider = "deepseek"
model = "deepseek-v4-pro"
max_tokens = 4000
"#;

    fn saved(original: &str, change: impl FnOnce(&mut SettingsForm)) -> (String, Config) {
        let d = dir();
        let path = d.path().join("config.toml");
        std::fs::write(&path, original).expect("write");
        let mut form = form_of(original);
        change(&mut form);
        let changed = save(&path, &form).expect("save");
        let text = std::fs::read_to_string(&path).expect("read");
        assert_eq!(changed, text != original);
        (text, Config::load_from(&path).expect("load"))
    }

    #[test]
    fn the_japanese_voice_and_kanji_language_are_written_and_the_rest_kept() {
        let (text, cfg) = saved(ORIGINAL, |f| {
            f.ja_voice = "voicevox:No.7/ノーマル".into();
            f.kanji_language = "zh".into();
        });
        assert_eq!(cfg.tts.voices["ja"], "voicevox:No.7/ノーマル");
        // The Chinese voice of the defaults is untouched.
        assert!(cfg.tts.voices.contains_key("zh"));
        assert_eq!(cfg.tts.kanji_language, "zh");
        assert!(text.contains("# my servers"), "{text}");
        let (_, back) = saved(&text, |f| f.kanji_language = "ja".into());
        assert_eq!(back.tts.kanji_language, "ja");
    }

    #[test]
    fn a_plugin_switch_and_the_tutor_numbers_are_written_to_their_own_table() {
        let form = form_of(ORIGINAL);
        assert_eq!(form.plugins.japanese, JapaneseSettings::default());
        let compiled = !form.plugins.enabled.is_empty();
        let (text, cfg) = saved(ORIGINAL, |f| {
            f.plugins.enabled.insert("japanese".into(), false);
            f.plugins.japanese.new_per_day = 9;
            f.plugins.japanese.pause_ms = 2000;
            f.plugins.japanese.strictness = Strictness::Strict;
        });
        if compiled {
            let table = &cfg.plugins["japanese"];
            assert_eq!(table["enabled"].as_bool(), Some(false));
            assert_eq!(table["new_per_day"].as_integer(), Some(9));
            assert_eq!(table["pause_ms"].as_integer(), Some(2000));
            assert_eq!(table["strictness"].as_str(), Some("strict"));
            assert!(text.contains("# my servers"), "{text}");
        } else {
            // This build has no plugins: nothing in `[plugins]` is touched.
            assert!(cfg.plugins.is_empty(), "{text}");
        }
    }

    #[test]
    fn plugin_numbers_and_languages_are_checked() {
        let base = form_of(ORIGINAL);
        for change in [
            (|f: &mut SettingsForm| f.plugins.japanese.new_per_day = 0) as fn(&mut SettingsForm),
            |f| f.plugins.japanese.new_per_day = 21,
            |f| f.plugins.japanese.pause_ms = 499,
            |f| f.plugins.japanese.pause_ms = 4001,
            |f| f.japanese_speed = 0.4,
            |f| f.japanese_speed = 1.6,
            |f| f.kanji_language = "fr".into(),
            |f| f.ja_voice = "  ".into(),
        ] {
            let mut form = base.clone();
            change(&mut form);
            assert!(check(&form).is_err());
        }
        assert!(check(&base).is_ok());
    }

    #[cfg(feature = "plugin-japanese")]
    #[test]
    fn the_tutor_defaults_here_match_the_plugins_own() {
        let theirs = emily_japanese::Config::default();
        let ours = JapaneseSettings::default();
        assert_eq!(
            (ours.new_per_day, ours.pause_ms),
            (theirs.new_per_day, theirs.pause_ms)
        );
        // The words of the strictness drop-down are the ones the plugin reads.
        for (ours, word) in [
            (Strictness::Gentle, "gentle"),
            (Strictness::Normal, "normal"),
            (Strictness::Strict, "strict"),
        ] {
            assert_eq!(name_of(&ours).unwrap(), word);
            let text = format!("strictness = \"{word}\"");
            let theirs = emily_japanese::Config::from_value(toml::from_str(&text).unwrap());
            assert!(theirs.is_ok(), "{word}");
        }
        assert_eq!(
            emily_japanese::Strictness::default().margin(),
            emily_japanese::Config::default().strictness.margin()
        );
        assert_eq!(JapaneseSettings::default().strictness, Strictness::Normal);
    }

    #[test]
    fn the_japanese_speed_is_written_only_when_changed() {
        let form = form_of(ORIGINAL);
        assert!(close(form.japanese_speed, 1.0));
        let (text, cfg) = saved(ORIGINAL, |f| f.japanese_speed = 0.8);
        assert!(text.contains("japanese_speed = 0.8\n"), "{text}");
        assert!(close(cfg.tts.japanese_speed, 0.8));
        let (same, _) = saved(ORIGINAL, |_| {});
        assert!(!same.contains("japanese_speed"), "{same}");
    }

    #[test]
    fn saving_the_form_unchanged_leaves_the_file_byte_for_byte_alone() {
        let (text, _) = saved(ORIGINAL, |_| {});
        assert_eq!(text, ORIGINAL);
    }

    #[test]
    fn a_missing_file_stays_missing_until_something_changes() {
        let d = dir();
        let path = d.path().join("nested").join("config.toml");
        let form = read(&Config::default());
        assert!(!save(&path, &form).expect("save"));
        assert!(!path.exists());
        let mut form = form;
        form.name = "Ada".into();
        assert!(save(&path, &form).expect("save"));
        assert_eq!(Config::load_from(&path).expect("load").agent.name, "Ada");
    }

    #[test]
    fn one_change_touches_one_line_and_keeps_comments_and_unknown_keys() {
        let (text, cfg) = saved(ORIGINAL, |f| f.hotkey = "Cmd+Shift+K".into());
        assert_eq!(
            text,
            ORIGINAL.replace("key = \"Alt+Space\"   #", "key = \"Cmd+Shift+K\"   #")
        );
        assert_eq!(cfg.hotkey.key, "Cmd+Shift+K");
        assert_eq!(cfg.mcp.servers.len(), 1);
        assert_eq!(cfg.assistant.follow_up_secs, 9);
    }

    #[test]
    fn every_setting_is_written_and_read_back() {
        let (text, cfg) = saved("", |f| {
            f.name = "Ada".into();
            f.home_location = "Hanoi".into();
            f.workspace = "~/Work/Ada".into();
            f.mode = AssistantMode::Click;
            f.wake_sensitivity = 0.7;
            f.overlay = false;
            f.hotkey = "Cmd+Shift+K".into();
            f.hotkey_mode = HotkeyMode::Toggle;
            f.voice = "am_adam".into();
            f.speed = 1.25;
            f.input_device = "USB mic".into();
            f.only_my_voice = true;
            f.tools.weather = false;
            f.tools.stocks = false;
            f.tools.fetch_url = false;
            f.tools.files = false;
            f.tools.system_status = false;
            f.tools.mac_apps = false;
            f.tools.timers = false;
            f.tools.calculator = false;
            f.tools.exchange_rates = false;
            f.web_search = SearchProvider::Tavily;
            f.run_command = CommandMode::ReadOnly;
            f.trust = true;
            f.fast = ModelChoice {
                provider: "groq".into(),
                model: "openai/gpt-oss-120b".into(),
            };
            f.smart = ModelChoice {
                provider: "anthropic".into(),
                model: "claude-sonnet-5-5".into(),
            };
        });
        assert_eq!(cfg.agent.name, "Ada");
        assert_eq!(cfg.agent.home_location, "Hanoi");
        assert_eq!(cfg.agent.workspace, "~/Work/Ada");
        assert_eq!(cfg.assistant.mode, AssistantMode::Click);
        assert!((cfg.assistant.wake_sensitivity - 0.7).abs() < 1e-6);
        assert!(text.contains("wake_sensitivity = 0.7\n"), "{text}");
        assert!(!cfg.assistant.overlay);
        assert_eq!(cfg.hotkey.key, "Cmd+Shift+K");
        assert_eq!(cfg.hotkey.mode, HotkeyMode::Toggle);
        assert_eq!(cfg.tts.voice, "am_adam");
        assert!((cfg.tts.speed - 1.25).abs() < 1e-6);
        assert_eq!(cfg.audio.input_device, "USB mic");
        assert!(cfg.audio.only_my_voice);
        assert!(!cfg.tools.weather && !cfg.tools.stocks && !cfg.tools.fetch_url);
        assert!(!cfg.tools.files && !cfg.tools.system_status && !cfg.tools.mac_apps);
        assert!(!cfg.tools.timers && !cfg.tools.calculator && !cfg.tools.exchange_rates);
        assert_eq!(cfg.tools.web_search, SearchProvider::Tavily);
        assert_eq!(cfg.tools.run_command, CommandMode::ReadOnly);
        assert!(cfg.agent.trust);
        let (fast, smart) = (&cfg.llm.profiles["fast"], &cfg.llm.profiles["smart"]);
        assert_eq!(fast.provider, "groq");
        assert_eq!(fast.model, "openai/gpt-oss-120b");
        assert_eq!(smart.provider, "anthropic");
        assert_eq!(smart.model, "claude-sonnet-5-5");
        // Nothing else moved.
        assert_eq!(
            cfg.assistant.wake_phrase,
            Config::default().assistant.wake_phrase
        );
        assert_eq!(
            fast.max_tokens,
            Config::default().llm.profiles["fast"].max_tokens
        );
    }

    #[test]
    fn trust_mode_is_off_in_the_form_until_it_is_switched_on() {
        assert!(!form_of(ORIGINAL).trust);
        let (text, cfg) = saved(ORIGINAL, |f| f.trust = true);
        assert!(cfg.agent.trust);
        assert!(text.contains("trust = true"), "{text}");
        // The comments stay.
        assert!(text.contains("# what she is called"), "{text}");
        let (_, back) = saved(&text, |f| f.trust = false);
        assert!(!back.agent.trust);
    }

    #[test]
    fn changing_the_provider_keeps_limits_and_drops_the_old_effort() {
        let (text, cfg) = saved(ORIGINAL, |f| {
            f.fast = ModelChoice {
                provider: "openai".into(),
                model: "gpt-5-mini".into(),
            };
        });
        let fast = &cfg.llm.profiles["fast"];
        assert_eq!(
            (fast.provider.as_str(), fast.model.as_str()),
            ("openai", "gpt-5-mini")
        );
        assert_eq!(fast.max_tokens, 777, "limits survive");
        assert!(
            fast.reasoning_effort.is_none(),
            "effort belongs to DeepSeek"
        );
        assert!(!text.contains("reasoning_effort"), "{text}");
        assert!(text.contains("# my own settings, hand written"));
        assert!(text.contains("[[mcp.servers]]"));
    }

    #[test]
    fn changing_only_the_model_keeps_the_effort() {
        let (_, cfg) = saved(ORIGINAL, |f| f.fast.model = "deepseek-other".into());
        let fast = &cfg.llm.profiles["fast"];
        assert_eq!(fast.model, "deepseek-other");
        assert_eq!(fast.reasoning_effort.as_deref(), Some("high"));
    }

    #[test]
    fn a_profile_the_file_lacks_is_written_whole() {
        let (text, cfg) = saved("[tts]\nvoice = \"af_heart\"\n", |f| {
            f.smart.model = "my-model".into();
        });
        assert!(text.contains("[llm.profiles.smart]"), "{text}");
        assert!(!text.contains("[llm]\n"), "no empty parent tables: {text}");
        let smart = &cfg.llm.profiles["smart"];
        assert_eq!(smart.model, "my-model");
        assert_eq!(
            smart.max_tokens,
            Config::default().llm.profiles["smart"].max_tokens
        );
        assert!(
            cfg.llm.profiles.contains_key("fast"),
            "other profiles still exist"
        );
    }

    #[test]
    fn numbers_are_written_tidily() {
        let (text, _) = saved("", |f| f.speed = 0.85);
        assert!(text.contains("speed = 0.85\n"), "{text}");
    }

    #[test]
    fn bad_values_are_refused_and_nothing_is_written() {
        let d = dir();
        let path = d.path().join("config.toml");
        std::fs::write(&path, ORIGINAL).expect("write");
        let good = form_of(ORIGINAL);
        type Change = Box<dyn Fn(&mut SettingsForm)>;
        let cases: Vec<(&str, Change)> = vec![
            ("name", Box::new(|f| f.name = "  ".into())),
            ("long name", Box::new(|f| f.name = "x".repeat(41))),
            ("control", Box::new(|f| f.home_location = "a\nb".into())),
            ("workspace", Box::new(|f| f.workspace = String::new())),
            ("speed", Box::new(|f| f.speed = 3.0)),
            ("sensitivity", Box::new(|f| f.wake_sensitivity = 1.5)),
            ("hotkey", Box::new(|f| f.hotkey = "Banana+Pear".into())),
            (
                "provider",
                Box::new(|f| f.fast.provider = "nonesuch".into()),
            ),
            ("model", Box::new(|f| f.smart.model = String::new())),
        ];
        for (what, change) in cases {
            let mut form = good.clone();
            change(&mut form);
            assert!(save(&path, &form).is_err(), "{what} should be refused");
            assert_eq!(
                std::fs::read_to_string(&path).expect("read"),
                ORIGINAL,
                "{what}"
            );
        }
    }

    #[test]
    fn a_broken_config_file_is_reported_and_left_alone() {
        let d = dir();
        let path = d.path().join("config.toml");
        std::fs::write(&path, "this is [not toml").expect("write");
        let mut form = read(&Config::default());
        form.name = "Ada".into();
        assert!(save(&path, &form).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            "this is [not toml"
        );
    }

    #[test]
    fn a_config_that_does_not_validate_is_reported() {
        let d = dir();
        let path = d.path().join("config.toml");
        std::fs::write(&path, "[tts]\nspeed = 9.0\n").expect("write");
        let mut form = read(&Config::default());
        form.name = "Ada".into();
        assert!(save(&path, &form).is_err());
    }

    #[test]
    fn the_form_travels_as_json() {
        let form = read(&Config::default());
        let json = serde_json::to_string(&form).expect("json");
        let back: SettingsForm = serde_json::from_str(&json).expect("back");
        assert_eq!(back, form);
        assert!(json.contains("\"mode\":\"wake\""));
        // Unknown fields are refused.
        let extra = json.replacen('{', "{\"surprise\":1,", 1);
        assert!(serde_json::from_str::<SettingsForm>(&extra).is_err());
    }

    #[test]
    fn enum_names_are_what_the_pages_send() {
        assert_eq!(
            name_of(&SearchProvider::DuckDuckGo).unwrap(),
            "duck_duck_go"
        );
        assert_eq!(name_of(&SearchProvider::None).unwrap(), "none");
        assert_eq!(name_of(&CommandMode::ReadOnly).unwrap(), "read_only");
        assert_eq!(name_of(&HotkeyMode::Toggle).unwrap(), "toggle");
        assert_eq!(name_of(&AssistantMode::Click).unwrap(), "click");
    }

    #[test]
    fn the_microphone_has_its_own_writer() {
        let d = dir();
        let path = d.path().join("config.toml");
        assert!(save_input_device(&path, " USB mic ").expect("set"));
        assert!(!save_input_device(&path, "USB mic").expect("same"));
        assert_eq!(
            Config::load_from(&path).expect("load").audio.input_device,
            "USB mic"
        );
        assert!(save_input_device(&path, "").expect("default"));
        assert!(save_input_device(&path, "a\nb").is_err());
    }

    #[test]
    fn microsoft_id_and_only_my_voice_have_their_own_writers() {
        let d = dir();
        let path = d.path().join("config.toml");
        std::fs::write(&path, "# hi\n[audio]\nearcons = false # keep\n").expect("write");
        assert!(save_microsoft_client_id(&path, " 1234-abcd ").expect("id"));
        assert!(!save_microsoft_client_id(&path, "1234-abcd").expect("same"));
        assert!(save_only_my_voice(&path, true).expect("voice"));
        assert!(!save_only_my_voice(&path, true).expect("same"));
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(
            text.contains("# hi") && text.contains("earcons = false # keep"),
            "{text}"
        );
        let cfg = Config::load_from(&path).expect("load");
        assert_eq!(cfg.microsoft.client_id, "1234-abcd");
        assert!(cfg.audio.only_my_voice);
        assert!(save_microsoft_client_id(&path, "not valid!").is_err());
    }
}
