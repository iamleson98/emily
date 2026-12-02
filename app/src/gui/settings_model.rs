//! What the Settings window knows and decides, without any drawing.
//!
//! [`SettingsModel`] holds the form being edited, the saved copy it is compared with, the
//! answers from the background work ([`GuiEvent`]) and the status line. The window reads it and
//! calls its methods; everything here is plain data and is tested without a screen.

use serde::Serialize;
use serde::de::DeserializeOwned;

use super::events::{GuiEvent, ModelState, Outcome, ProviderInfo, SettingsInit};
use super::settings::{ModelChoice, SettingsForm};

/// The name a choice (a mode, a search service, ...) has in the config file: what a drop-down
/// stores for it.
pub fn choice_id<T: Serialize>(choice: &T) -> String {
    serde_json::to_value(choice)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// The choice with this config name (`None` when there is no such choice).
pub fn parse_choice<T: DeserializeOwned>(id: &str) -> Option<T> {
    serde_json::from_value(serde_json::Value::String(id.to_owned())).ok()
}

/// Which of the two AI models a choice is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Brain {
    /// The quick one, for talking.
    Fast,
    /// The stronger one, for hard jobs.
    Smart,
}

/// How the status line should look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Plain information.
    Muted,
    /// Something went right.
    Good,
    /// Something needs attention.
    Warn,
    /// Something went wrong.
    Bad,
}

/// The line next to the Save button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusLine {
    /// What it says (empty: nothing).
    pub text: String,
    /// How it looks.
    pub tone: Tone,
}

impl StatusLine {
    fn empty() -> Self {
        Self::new("", Tone::Muted)
    }

    fn new(text: impl Into<String>, tone: Tone) -> Self {
        Self {
            text: text.into(),
            tone,
        }
    }
}

/// What to send to save the form.
#[derive(Debug, Clone, PartialEq)]
pub struct SaveRequest {
    /// Start-at-login changed: switch it first.
    pub login: Option<bool>,
    /// The whole form.
    pub form: SettingsForm,
}

/// The state of the Settings window.
#[derive(Debug, Clone)]
pub struct SettingsModel {
    /// What the program told us when the window opened (`None` until then).
    init: Option<SettingsInit>,
    /// The form being edited.
    pub form: SettingsForm,
    /// The form as it is in the config file (what Save compares with).
    saved: SettingsForm,
    /// Start Emily at login, as chosen.
    pub login: bool,
    /// Start at login, as it is on this computer.
    login_saved: bool,
    /// The microphones found (without the default one).
    pub mics: Vec<String>,
    /// The speakers found (without the default one).
    pub speakers: Vec<String>,
    /// What the "Talk over me" rule needs from the config, once known.
    pub audio_rule: Option<(emily_core::config::AudioConfig, Option<String>)>,
    /// Token use, once the log has been read.
    pub usage: Option<crate::usage_view::UsageSummary>,
    /// Waiting for the answer to a save.
    pub saving: bool,
    /// The line next to the Save button.
    pub status: StatusLine,
    /// The window cannot work; this says why.
    pub fatal: Option<String>,
    /// The latest answer about a key, with the service it was for.
    pub key_note: Option<(String, Outcome)>,
    /// How far the VOICEVOX download has come (`None` before one was asked for).
    pub voicevox_download: Option<ModelState>,
}

impl Default for SettingsModel {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsModel {
    /// A model that waits for [`GuiEvent::SettingsInit`].
    pub fn new() -> Self {
        let form = super::settings::read(&emily_core::Config::default());
        Self {
            init: None,
            saved: form.clone(),
            form,
            login: false,
            login_saved: false,
            mics: Vec::new(),
            speakers: Vec::new(),
            audio_rule: None,
            usage: None,
            saving: false,
            status: StatusLine::empty(),
            fatal: None,
            key_note: None,
            voicevox_download: None,
        }
    }

    /// The facts from the program, once they have arrived.
    pub fn init(&self) -> Option<&SettingsInit> {
        self.init.as_ref()
    }

    /// The line next to the Save button: the answer to the latest action, or, while nothing
    /// else needs saying, whether there is something to save.
    pub fn footer(&self) -> StatusLine {
        if self.saving {
            return StatusLine::new("Saving\u{2026}", Tone::Muted);
        }
        match self.status.tone {
            Tone::Bad | Tone::Warn => self.status.clone(),
            _ if self.is_dirty() => StatusLine::new("Unsaved changes", Tone::Muted),
            _ => self.status.clone(),
        }
    }

    /// The Japanese voice is on this computer (or has just been downloaded). `None` where this
    /// platform has no build of it.
    pub fn voicevox_installed(&self) -> Option<bool> {
        let info = self.init.as_ref()?.voicevox.as_ref()?;
        Some(info.installed || self.voicevox_download == Some(ModelState::Done))
    }

    /// Something changed since the last save.
    pub fn is_dirty(&self) -> bool {
        self.form != self.saved || self.login != self.login_saved
    }

    /// The Save button may be pressed.
    pub fn can_save(&self) -> bool {
        self.init.is_some() && self.is_dirty() && !self.saving
    }

    /// The service with this id.
    pub fn provider(&self, id: &str) -> Option<&ProviderInfo> {
        self.init.as_ref()?.providers.iter().find(|p| p.id == id)
    }

    /// The model choice of `which`.
    pub fn choice(&self, which: Brain) -> &ModelChoice {
        match which {
            Brain::Fast => &self.form.fast,
            Brain::Smart => &self.form.smart,
        }
    }

    /// Use another service for `which`, with the model that service suggests.
    pub fn choose_provider(&mut self, which: Brain, id: &str) {
        let suggestion = self.provider(id).and_then(|p| match which {
            Brain::Fast => p.fast.clone(),
            Brain::Smart => p.smart.clone(),
        });
        let choice = match which {
            Brain::Fast => &mut self.form.fast,
            Brain::Smart => &mut self.form.smart,
        };
        id.clone_into(&mut choice.provider);
        if let Some(model) = suggestion {
            choice.model = model;
        }
    }

    /// The key of the service `which` uses is saved (or none is needed).
    pub fn key_ready(&self, id: &str) -> bool {
        self.provider(id).is_none_or(|p| p.key_ready)
    }

    /// The key of this web-search service is saved.
    pub fn search_key_ready(&self, id: &str) -> bool {
        self.init
            .as_ref()
            .and_then(|i| i.search_keys.iter().find(|k| k.id == id))
            .is_some_and(|k| k.ready)
    }

    /// The Save button was pressed: what to send. `None` when there is nothing to save.
    pub fn begin_save(&mut self) -> Option<SaveRequest> {
        if !self.can_save() {
            return None;
        }
        self.saving = true;
        self.status = StatusLine::new("Saving\u{2026}", Tone::Muted);
        Some(SaveRequest {
            login: (self.login != self.login_saved).then_some(self.login),
            form: self.form.clone(),
        })
    }

    /// Follow one event from the background work.
    pub fn apply(&mut self, event: GuiEvent) {
        match event {
            GuiEvent::SettingsInit(init) => {
                self.saved = init.settings.clone();
                self.form = init.settings.clone();
                self.login = init.login_on;
                self.login_saved = init.login_on;
                self.init = Some(*init);
            }
            GuiEvent::Fatal(text) => self.fatal = Some(text),
            GuiEvent::Mics(devices) => self.mics = devices,
            GuiEvent::Speakers(devices) => self.speakers = devices,
            GuiEvent::AudioRule {
                audio,
                default_output,
            } => self.audio_rule = Some((*audio, default_output)),
            GuiEvent::Usage(summary) => self.usage = Some(summary),
            GuiEvent::Folder(path) => {
                self.form.workspace = path;
                self.status = StatusLine::new("Folder chosen. Press Save to keep it.", Tone::Muted);
            }
            GuiEvent::Notice(text) => self.status = StatusLine::new(text, Tone::Warn),
            GuiEvent::Saved { outcome, changed } => {
                self.saving = false;
                if outcome.ok {
                    self.saved = self.form.clone();
                    self.login_saved = self.login;
                    let text = if changed {
                        "Saved. I use the new settings now."
                    } else {
                        "Nothing changed."
                    };
                    self.status = StatusLine::new(text, Tone::Good);
                } else {
                    self.status = StatusLine::new(outcome.message, Tone::Bad);
                }
            }
            GuiEvent::LoginResult { outcome, on } => {
                // However it went, the computer says how it is now.
                self.login = on;
                self.login_saved = on;
                if !outcome.ok {
                    self.status = StatusLine::new(
                        format!("Start at login did not change: {}", outcome.message),
                        Tone::Bad,
                    );
                }
            }
            GuiEvent::Model { id, state } if id == emily_tts::voicevox::install::ID => {
                self.voicevox_download = Some(state);
            }
            GuiEvent::ModelsDone(outcome) if !outcome.ok => {
                self.status = StatusLine::new(outcome.message, Tone::Bad);
            }
            GuiEvent::KeyResult { provider, outcome } => {
                if outcome.ok {
                    self.mark_key_saved(&provider);
                }
                self.key_note = Some((provider, outcome));
            }
            // The rest belongs to the Setup window.
            _ => {}
        }
    }

    fn mark_key_saved(&mut self, id: &str) {
        let Some(init) = self.init.as_mut() else {
            return;
        };
        if let Some(p) = init.providers.iter_mut().find(|p| p.id == id) {
            p.key_ready = true;
        }
        if let Some(k) = init.search_keys.iter_mut().find(|k| k.id == id) {
            k.ready = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::events::SearchKey;

    fn provider(id: &str, key_ready: bool) -> ProviderInfo {
        ProviderInfo {
            id: id.into(),
            label: id.to_uppercase(),
            needs_key: true,
            key_ready,
            fast: Some(format!("{id}-fast")),
            smart: Some(format!("{id}-smart")),
            has_page: true,
        }
    }

    fn init() -> SettingsInit {
        SettingsInit {
            settings: super::super::settings::read(&emily_core::Config::default()),
            voices: Vec::new(),
            voicevox: None,
            plugins: Vec::new(),
            providers: vec![provider("deepseek", true), provider("groq", false)],
            search_keys: vec![SearchKey {
                id: "tavily".into(),
                ready: false,
            }],
            wake_phrase: "Hey Emily".into(),
            login_on: false,
            has_voice: false,
            config_path: "/x/config.toml".into(),
            windows: false,
            keystore: "the Keychain".into(),
        }
    }

    fn loaded() -> SettingsModel {
        let mut m = SettingsModel::new();
        m.apply(GuiEvent::SettingsInit(Box::new(init())));
        m
    }

    #[test]
    fn choices_go_to_their_config_names_and_back() {
        use emily_core::config::{AssistantMode, CommandMode, HotkeyMode, SearchProvider};
        assert_eq!(choice_id(&AssistantMode::Click), "click");
        assert_eq!(choice_id(&HotkeyMode::Toggle), "toggle");
        assert_eq!(choice_id(&SearchProvider::DuckDuckGo), "duck_duck_go");
        assert_eq!(choice_id(&CommandMode::ReadOnly), "read_only");
        assert_eq!(parse_choice("off"), Some(AssistantMode::Off));
        assert_eq!(
            parse_choice("duck_duck_go"),
            Some(SearchProvider::DuckDuckGo)
        );
        assert_eq!(parse_choice::<CommandMode>("nonsense"), None);
        assert_eq!(parse_choice::<CommandMode>(""), None);
    }

    #[test]
    fn nothing_can_be_saved_before_the_window_has_its_facts_or_without_a_change() {
        let mut m = SettingsModel::new();
        m.form.name = "Ada".into();
        assert!(m.is_dirty());
        assert!(!m.can_save(), "no facts yet");
        let mut m = loaded();
        assert!(!m.is_dirty() && !m.can_save());
        assert_eq!(m.begin_save(), None);
        m.form.name = "Ada".into();
        assert!(m.can_save());
    }

    #[test]
    fn saving_sends_the_form_and_only_a_changed_login_choice() {
        let mut m = loaded();
        m.form.speed = 1.5;
        let first = m.begin_save().expect("save");
        assert_eq!(first.login, None);
        assert_eq!(first.form.speed, 1.5);
        assert!(m.saving && !m.can_save(), "no second save while one runs");
        m.apply(GuiEvent::Saved {
            outcome: Outcome::done(),
            changed: true,
        });
        assert!(!m.saving && !m.is_dirty());
        assert_eq!(m.status.tone, Tone::Good);

        m.login = true;
        assert_eq!(m.begin_save().expect("save").login, Some(true));
    }

    #[test]
    fn the_footer_says_unsaved_only_when_there_is_something_to_save() {
        let mut m = loaded();
        assert_eq!(m.footer().text, "");
        m.form.name = "Ada".into();
        assert_eq!(m.footer().text, "Unsaved changes");
        m.begin_save();
        assert_eq!(m.footer().text, "Saving\u{2026}");
        m.apply(GuiEvent::Saved {
            outcome: Outcome::done(),
            changed: true,
        });
        assert_eq!(m.footer().tone, Tone::Good);
        // A problem is shown even while edits wait.
        m.form.name = "Bob".into();
        m.apply(GuiEvent::Notice("Config file read again.".into()));
        assert_eq!(m.footer().text, "Config file read again.");
    }

    #[test]
    fn the_japanese_voice_is_installed_after_its_download_finishes() {
        use crate::gui::events::VoicevoxInfo;
        let mut m = SettingsModel::new();
        assert_eq!(m.voicevox_installed(), None, "no facts yet");
        let mut facts = init();
        facts.voicevox = Some(VoicevoxInfo {
            installed: false,
            size: "1.2 GB".into(),
        });
        m.apply(GuiEvent::SettingsInit(Box::new(facts)));
        assert_eq!(m.voicevox_installed(), Some(false));
        m.apply(GuiEvent::Model {
            id: "voicevox".into(),
            state: ModelState::Downloading(40),
        });
        // Other models do not count.
        m.apply(GuiEvent::Model {
            id: "kokoro".into(),
            state: ModelState::Done,
        });
        assert_eq!(m.voicevox_installed(), Some(false));
        m.apply(GuiEvent::Model {
            id: "voicevox".into(),
            state: ModelState::Done,
        });
        assert_eq!(m.voicevox_installed(), Some(true));
        m.apply(GuiEvent::ModelsDone(Outcome::failure("offline")));
        assert_eq!(m.status.tone, Tone::Bad);
    }

    #[test]
    fn a_failed_save_keeps_the_edits_and_says_why() {
        let mut m = loaded();
        m.form.name = "Ada".into();
        m.begin_save();
        m.apply(GuiEvent::Saved {
            outcome: Outcome::failure("The folder does not exist."),
            changed: false,
        });
        assert!(!m.saving && m.is_dirty(), "still unsaved");
        assert_eq!(m.status.text, "The folder does not exist.");
        assert_eq!(m.status.tone, Tone::Bad);
        assert_eq!(m.form.name, "Ada");
    }

    #[test]
    fn an_unchanged_save_says_so() {
        let mut m = loaded();
        m.login = true;
        m.begin_save();
        m.apply(GuiEvent::Saved {
            outcome: Outcome::done(),
            changed: false,
        });
        assert_eq!(m.status.text, "Nothing changed.");
        assert!(!m.is_dirty());
    }

    #[test]
    fn a_new_service_brings_its_suggested_model() {
        let mut m = loaded();
        m.choose_provider(Brain::Fast, "groq");
        assert_eq!(m.choice(Brain::Fast).provider, "groq");
        assert_eq!(m.choice(Brain::Fast).model, "groq-fast");
        m.choose_provider(Brain::Smart, "groq");
        assert_eq!(m.choice(Brain::Smart).model, "groq-smart");
        // An unknown service is taken as typed and keeps the model name.
        m.choose_provider(Brain::Fast, "mine");
        assert_eq!(m.choice(Brain::Fast).provider, "mine");
        assert_eq!(m.choice(Brain::Fast).model, "groq-fast");
    }

    #[test]
    fn a_saved_key_marks_its_service_ready() {
        let mut m = loaded();
        assert!(m.key_ready("deepseek") && !m.key_ready("groq"));
        assert!(!m.search_key_ready("tavily"));
        m.apply(GuiEvent::KeyResult {
            provider: "groq".into(),
            outcome: Outcome::failure("no"),
        });
        assert!(!m.key_ready("groq"), "a failed key changes nothing");
        m.apply(GuiEvent::KeyResult {
            provider: "groq".into(),
            outcome: Outcome::success("Your key works and is saved."),
        });
        m.apply(GuiEvent::KeyResult {
            provider: "tavily".into(),
            outcome: Outcome::success("Saved."),
        });
        assert!(m.key_ready("groq") && m.search_key_ready("tavily"));
        assert_eq!(m.key_note.as_ref().map(|(p, _)| p.as_str()), Some("tavily"));
        // A service this list does not know needs no key from us.
        assert!(m.key_ready("ollama"));
    }

    #[test]
    fn the_login_answer_is_what_the_computer_says() {
        let mut m = loaded();
        m.login = true;
        m.apply(GuiEvent::LoginResult {
            outcome: Outcome::failure("No permission."),
            on: false,
        });
        assert!(!m.login && !m.is_dirty());
        assert_eq!(m.status.tone, Tone::Bad);
        assert!(m.status.text.contains("No permission."));
    }

    #[test]
    fn a_chosen_folder_is_a_change_waiting_for_save() {
        let mut m = loaded();
        m.apply(GuiEvent::Folder("/Users/me/Emily".into()));
        assert_eq!(m.form.workspace, "/Users/me/Emily");
        assert!(m.is_dirty());
        assert!(m.status.text.contains("Press Save"));
    }

    #[test]
    fn speakers_and_usage_arrive_without_making_the_form_dirty() {
        let mut m = loaded();
        assert!(m.usage.is_none());
        m.apply(GuiEvent::Speakers(vec!["Desk speakers".into()]));
        assert_eq!(m.speakers, ["Desk speakers"]);
        let summary = crate::usage_view::UsageSummary::default();
        m.apply(GuiEvent::Usage(summary.clone()));
        assert_eq!(m.usage, Some(summary));
        assert!(!m.is_dirty());
    }

    #[test]
    fn microphones_notices_and_fatal_errors_are_kept() {
        let mut m = loaded();
        m.apply(GuiEvent::Mics(vec!["A".into(), "B".into()]));
        assert_eq!(m.mics, ["A", "B"]);
        m.apply(GuiEvent::Notice("Config file read again.".into()));
        assert_eq!(m.status.tone, Tone::Warn);
        m.apply(GuiEvent::Fatal("broken config".into()));
        assert_eq!(m.fatal.as_deref(), Some("broken config"));
        // Events for the Setup window change nothing here.
        let before = m.form.clone();
        m.apply(GuiEvent::Level(0.4));
        m.apply(GuiEvent::EnrollReady);
        assert_eq!(m.form, before);
    }
}
