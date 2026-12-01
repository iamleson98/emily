//! What is missing before Emily can work, and the steps of the Setup window.
//!
//! Everything here is plain data in, plain data out: the real key store and models folder are
//! behind the [`Probe`] trait, so the rules are tested without touching the Keychain or the
//! disk.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use emily_core::Config;
use emily_core::secrets::SecretSource;
use serde::{Deserialize, Serialize};

use crate::cli::models::{self, Entry, ModelKind};

/// What the status check needs to know about the computer.
pub trait Probe {
    /// Is there an API key for this secret id (in the environment or the key store)?
    fn has_key(&self, id: &str, env_var: Option<&str>) -> bool;
    /// Is this model completely on disk?
    fn model_installed(&self, entry: &Entry) -> bool;
}

/// The real computer. Reading the key store may show the system's own prompt on a Mac.
pub struct RealProbe {
    models_dir: PathBuf,
}

impl RealProbe {
    /// The probe for the default models folder.
    pub fn new() -> Result<Self> {
        Ok(Self {
            models_dir: emily_core::paths::models_dir()?,
        })
    }
}

impl Probe for RealProbe {
    fn has_key(&self, id: &str, env_var: Option<&str>) -> bool {
        emily_core::secrets::source(id, env_var) != SecretSource::Missing
    }

    fn model_installed(&self, entry: &Entry) -> bool {
        models::is_installed(entry, &self.models_dir)
    }
}

/// One model Emily needs, in plain words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelRow {
    /// Catalog id.
    pub id: String,
    /// What it is for, such as "Understands your speech".
    pub label: String,
    /// Size in bytes.
    pub size_bytes: u64,
    /// Size for people, such as "574 MB".
    pub size: String,
    /// Already on this computer.
    pub installed: bool,
}

/// What a person calls a model.
pub fn model_label(kind: ModelKind) -> &'static str {
    match kind {
        ModelKind::Stt => "Understands your speech",
        ModelKind::Tts => "Emily's voice",
        ModelKind::Wake => "Hears \u{201C}Hey Emily\u{201D}",
        ModelKind::Embed => "Helps Emily remember",
    }
}

/// What is missing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    /// The provider of the talking model (`deepseek` by default).
    pub provider: String,
    /// That provider needs a key and there is none.
    pub needs_key: bool,
    /// The models the current settings use.
    pub models: Vec<ModelRow>,
}

impl Status {
    /// Models still to download.
    pub fn missing_models(&self) -> Vec<&ModelRow> {
        self.models.iter().filter(|m| !m.installed).collect()
    }

    /// Bytes still to download.
    pub fn missing_bytes(&self) -> u64 {
        self.missing_models().iter().map(|m| m.size_bytes).sum()
    }

    /// Emily can start talking: the key is there and no model is missing.
    pub fn is_complete(&self) -> bool {
        !self.needs_key && self.missing_models().is_empty()
    }
}

/// Look at the settings and the computer.
pub fn detect(cfg: &Config, probe: &dyn Probe) -> Status {
    let (provider, needs_key) = cfg
        .llm
        .profile(&cfg.llm.fast_profile)
        .map(|p| p.provider.clone())
        .ok()
        .map_or((String::new(), false), |provider| {
            let needs = cfg.llm.resolve_provider(&provider).is_ok_and(|p| {
                p.key_id
                    .as_deref()
                    .is_some_and(|id| !probe.has_key(id, p.key_env.as_deref()))
            });
            (provider, needs)
        });
    let catalog = models::catalog();
    let rows = models::default_ids(cfg)
        .iter()
        .filter_map(|id| catalog.iter().find(|e| e.id == id))
        .map(|entry| ModelRow {
            id: entry.id.to_owned(),
            label: model_label(entry.kind).to_owned(),
            size_bytes: entry.size_bytes,
            size: models::human_size(entry.size_bytes),
            installed: probe.model_installed(entry),
        })
        .collect();
    Status {
        provider,
        needs_key,
        models: rows,
    }
}

/// Should Emily open the Setup window by herself at start-up?
pub fn should_open_at_start(status: &Status, progress: &Progress) -> bool {
    !status.is_complete() && !progress.dismissed
}

/// One step of the Setup window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepId {
    /// What Emily is.
    Welcome,
    /// The API key.
    Key,
    /// Downloading the models.
    Models,
    /// Microphone test.
    Microphone,
    /// "Hey Emily" test and training.
    Wake,
    /// Learn the user's voice.
    Voice,
    /// Microsoft account (Windows).
    Microsoft,
    /// Start at login.
    Login,
    /// The end.
    Done,
}

impl StepId {
    /// The name used in the saved progress and by the page.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Welcome => "welcome",
            Self::Key => "key",
            Self::Models => "models",
            Self::Microphone => "microphone",
            Self::Wake => "wake",
            Self::Voice => "voice",
            Self::Microsoft => "microsoft",
            Self::Login => "login",
            Self::Done => "done",
        }
    }

    /// The name shown at the top of the window.
    fn title(self) -> &'static str {
        match self {
            Self::Welcome => "Welcome",
            Self::Key => "Your key",
            Self::Models => "Downloads",
            Self::Microphone => "Microphone",
            Self::Wake => "Hey Emily",
            Self::Voice => "Your voice",
            Self::Microsoft => "Microsoft",
            Self::Login => "Start at login",
            Self::Done => "Done",
        }
    }

    /// Steps the user may skip. The key and the downloads are needed; the first and last steps
    /// are not choices.
    fn skippable(self) -> bool {
        !matches!(self, Self::Welcome | Self::Key | Self::Models | Self::Done)
    }
}

/// A step as the page gets it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StepInfo {
    /// The id.
    pub id: StepId,
    /// The title.
    pub title: &'static str,
    /// May be skipped.
    pub skippable: bool,
    /// Finished (checked by looking at the computer, or finished by the user earlier).
    pub done: bool,
    /// Skipped by the user earlier.
    pub skipped: bool,
}

/// What the user already did in earlier runs. Saved in a small file next to the models, so
/// Setup can carry on where it stopped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Progress {
    /// The user went past the welcome page.
    pub started: bool,
    /// The user chose "Not now": do not open by itself again.
    pub dismissed: bool,
    /// The user reached the last page.
    pub finished: bool,
    /// Steps the user skipped.
    pub skipped: BTreeSet<String>,
    /// Steps the user completed (for those that cannot be checked from the computer).
    pub completed: BTreeSet<String>,
}

/// Where the progress is kept.
fn progress_file(dir: &Path) -> PathBuf {
    dir.join("setup-progress.json")
}

impl Progress {
    /// Read the progress in `dir` (nothing yet, or a damaged file, means a fresh start).
    pub fn load(dir: &Path) -> Self {
        std::fs::read_to_string(progress_file(dir))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Save the progress in `dir`.
    pub fn save(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("could not create {}", dir.display()))?;
        let path = progress_file(dir);
        std::fs::write(&path, serde_json::to_string_pretty(self)?)
            .with_context(|| format!("could not write {}", path.display()))
    }

    /// The user skipped `step`.
    pub fn skip(&mut self, step: StepId) {
        if step.skippable() {
            self.completed.remove(step.as_str());
            self.skipped.insert(step.as_str().to_owned());
        }
    }

    /// The user finished `step`.
    pub fn complete(&mut self, step: StepId) {
        self.skipped.remove(step.as_str());
        self.completed.insert(step.as_str().to_owned());
    }
}

/// What the computer says about the optional steps.
#[derive(Debug, Clone, Copy, Default)]
pub struct Facts {
    /// A voice profile is saved.
    pub has_voice: bool,
    /// Emily starts at login.
    pub login_on: bool,
    /// A Microsoft sign-in is saved.
    pub signed_in: bool,
}

/// The steps for this computer, with what is done. `windows` adds the Microsoft step.
pub fn plan(status: &Status, progress: &Progress, facts: Facts, windows: bool) -> Vec<StepInfo> {
    let mut ids = vec![
        StepId::Welcome,
        StepId::Key,
        StepId::Models,
        StepId::Microphone,
        StepId::Wake,
        StepId::Voice,
    ];
    if windows {
        ids.push(StepId::Microsoft);
    }
    ids.extend([StepId::Login, StepId::Done]);
    ids.into_iter()
        .map(|id| {
            let marked = progress.completed.contains(id.as_str());
            let done = match id {
                StepId::Key => !status.needs_key,
                StepId::Models => status.missing_models().is_empty(),
                StepId::Voice => facts.has_voice || marked,
                StepId::Microsoft => facts.signed_in || marked,
                StepId::Login => facts.login_on && marked,
                StepId::Welcome => progress.started,
                StepId::Done => progress.finished,
                StepId::Microphone | StepId::Wake => marked,
            };
            StepInfo {
                id,
                title: id.title(),
                skippable: id.skippable(),
                done,
                skipped: progress.skipped.contains(id.as_str()),
            }
        })
        .collect()
}

/// Which step to show first: the welcome page on a fresh start, otherwise the first step that
/// is neither done nor skipped, otherwise the last page.
pub fn start_index(steps: &[StepInfo], progress: &Progress) -> usize {
    if !progress.started {
        return 0;
    }
    steps
        .iter()
        .position(|s| !matches!(s.id, StepId::Welcome | StepId::Done) && !s.done && !s.skipped)
        .unwrap_or(steps.len().saturating_sub(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use emily_core::config::AssistantMode;

    /// A computer with what the test says it has.
    struct Fake {
        keys: Vec<&'static str>,
        models: Vec<&'static str>,
    }

    impl Probe for Fake {
        fn has_key(&self, id: &str, _env: Option<&str>) -> bool {
            self.keys.contains(&id)
        }
        fn model_installed(&self, entry: &Entry) -> bool {
            self.models.contains(&entry.id)
        }
    }

    fn all_models(cfg: &Config) -> Vec<&'static str> {
        let ids = models::default_ids(cfg);
        models::catalog()
            .into_iter()
            .filter(|e| ids.iter().any(|i| i == e.id))
            .map(|e| e.id)
            .collect()
    }

    #[test]
    fn a_fresh_computer_needs_the_key_and_every_model() {
        let cfg = Config::default();
        let status = detect(
            &cfg,
            &Fake {
                keys: vec![],
                models: vec![],
            },
        );
        assert_eq!(status.provider, "deepseek");
        assert!(status.needs_key);
        // Speech, voice, (the Japanese voice where VOICEVOX has a build), wake word.
        let n = 3 + usize::from(emily_tts::voicevox::install::build().is_some());
        assert_eq!(status.models.len(), n);
        assert_eq!(status.missing_models().len(), n);
        assert!(status.missing_bytes() > 500_000_000);
        assert!(!status.is_complete());
        assert!(
            status
                .models
                .iter()
                .any(|m| m.id == emily_core::config::default_kokoro_model()),
            "the voice follows the platform"
        );
    }

    #[test]
    fn a_complete_computer_needs_nothing() {
        let cfg = Config::default();
        let status = detect(
            &cfg,
            &Fake {
                keys: vec!["deepseek"],
                models: all_models(&cfg),
            },
        );
        assert!(!status.needs_key);
        assert!(status.missing_models().is_empty());
        assert!(status.is_complete());
        assert_eq!(status.missing_bytes(), 0);
        assert!(!should_open_at_start(&status, &Progress::default()));
    }

    #[test]
    fn some_models_present_means_only_the_rest_is_missing() {
        let cfg = Config::default();
        let mut have = all_models(&cfg);
        let gone = have.pop().expect("a model");
        let status = detect(
            &cfg,
            &Fake {
                keys: vec!["deepseek"],
                models: have,
            },
        );
        let missing = status.missing_models();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].id, gone);
        assert!(!status.is_complete());
    }

    #[test]
    fn a_provider_without_a_key_needs_no_key() {
        let mut cfg = Config::default();
        cfg.llm.profiles.get_mut("fast").expect("fast").provider = "ollama".into();
        let status = detect(
            &cfg,
            &Fake {
                keys: vec![],
                models: all_models(&cfg),
            },
        );
        assert!(!status.needs_key);
    }

    #[test]
    fn another_provider_asks_for_its_own_key() {
        let mut cfg = Config::default();
        cfg.llm.profiles.get_mut("fast").expect("fast").provider = "groq".into();
        let have_deepseek = Fake {
            keys: vec!["deepseek"],
            models: vec![],
        };
        assert!(detect(&cfg, &have_deepseek).needs_key);
        let have_groq = Fake {
            keys: vec!["groq"],
            models: vec![],
        };
        assert!(!detect(&cfg, &have_groq).needs_key);
    }

    #[test]
    fn with_emily_off_the_wake_model_is_not_required() {
        let mut cfg = Config::default();
        cfg.assistant.mode = AssistantMode::Off;
        let status = detect(
            &cfg,
            &Fake {
                keys: vec![],
                models: vec![],
            },
        );
        assert_eq!(
            status.models.len(),
            2 + usize::from(emily_tts::voicevox::install::build().is_some())
        );
    }

    #[test]
    fn setup_opens_by_itself_unless_the_user_said_not_now() {
        let status = detect(
            &Config::default(),
            &Fake {
                keys: vec![],
                models: vec![],
            },
        );
        assert!(should_open_at_start(&status, &Progress::default()));
        let dismissed = Progress {
            dismissed: true,
            ..Progress::default()
        };
        assert!(!should_open_at_start(&status, &dismissed));
    }

    fn missing_all() -> Status {
        detect(
            &Config::default(),
            &Fake {
                keys: vec![],
                models: vec![],
            },
        )
    }

    fn present_all() -> Status {
        let cfg = Config::default();
        detect(
            &cfg,
            &Fake {
                keys: vec!["deepseek"],
                models: all_models(&cfg),
            },
        )
    }

    fn ids(steps: &[StepInfo]) -> Vec<&'static str> {
        steps.iter().map(|s| s.id.as_str()).collect()
    }

    #[test]
    fn the_steps_follow_the_spec_and_windows_adds_microsoft() {
        let p = Progress::default();
        let mac = plan(&missing_all(), &p, Facts::default(), false);
        assert_eq!(
            ids(&mac),
            [
                "welcome",
                "key",
                "models",
                "microphone",
                "wake",
                "voice",
                "login",
                "done"
            ]
        );
        let win = plan(&missing_all(), &p, Facts::default(), true);
        assert_eq!(
            ids(&win),
            [
                "welcome",
                "key",
                "models",
                "microphone",
                "wake",
                "voice",
                "microsoft",
                "login",
                "done"
            ]
        );
    }

    #[test]
    fn only_the_optional_steps_can_be_skipped() {
        let steps = plan(&missing_all(), &Progress::default(), Facts::default(), true);
        for s in &steps {
            let optional = matches!(
                s.id,
                StepId::Microphone
                    | StepId::Wake
                    | StepId::Voice
                    | StepId::Microsoft
                    | StepId::Login
            );
            assert_eq!(s.skippable, optional, "{:?}", s.id);
        }
        let mut p = Progress::default();
        p.skip(StepId::Key);
        p.skip(StepId::Models);
        assert!(p.skipped.is_empty(), "the key and the downloads are needed");
        p.skip(StepId::Voice);
        assert!(p.skipped.contains("voice"));
    }

    #[test]
    fn a_fresh_start_begins_at_the_welcome_page() {
        let p = Progress::default();
        let steps = plan(&missing_all(), &p, Facts::default(), false);
        assert_eq!(start_index(&steps, &p), 0);
    }

    #[test]
    fn a_started_setup_resumes_at_the_first_missing_piece() {
        let mut p = Progress {
            started: true,
            ..Progress::default()
        };
        let steps = plan(&missing_all(), &p, Facts::default(), false);
        assert_eq!(steps[start_index(&steps, &p)].id, StepId::Key);

        // The key is in: the downloads come next.
        let mut status = missing_all();
        status.needs_key = false;
        let steps = plan(&status, &p, Facts::default(), false);
        assert_eq!(steps[start_index(&steps, &p)].id, StepId::Models);

        // Everything needed is in: the optional steps are offered, in order.
        let steps = plan(&present_all(), &p, Facts::default(), false);
        assert_eq!(steps[start_index(&steps, &p)].id, StepId::Microphone);
        p.complete(StepId::Microphone);
        p.skip(StepId::Wake);
        let steps = plan(&present_all(), &p, Facts::default(), false);
        assert_eq!(steps[start_index(&steps, &p)].id, StepId::Voice);
        p.skip(StepId::Voice);
        p.complete(StepId::Login);
        let facts = Facts {
            login_on: true,
            ..Facts::default()
        };
        let steps = plan(&present_all(), &p, facts, false);
        assert_eq!(steps[start_index(&steps, &p)].id, StepId::Done);
    }

    #[test]
    fn what_the_computer_shows_counts_as_done() {
        let p = Progress {
            started: true,
            ..Progress::default()
        };
        let facts = Facts {
            has_voice: true,
            login_on: false,
            signed_in: true,
        };
        let steps = plan(&present_all(), &p, facts, true);
        let done = |id: StepId| steps.iter().find(|s| s.id == id).expect("step").done;
        assert!(done(StepId::Key) && done(StepId::Models));
        assert!(done(StepId::Voice) && done(StepId::Microsoft));
        assert!(!done(StepId::Login) && !done(StepId::Microphone));
    }

    #[test]
    fn progress_is_saved_and_a_damaged_file_is_a_fresh_start() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(Progress::load(dir.path()), Progress::default());
        let mut p = Progress {
            started: true,
            dismissed: true,
            ..Progress::default()
        };
        p.skip(StepId::Voice);
        p.complete(StepId::Wake);
        p.save(dir.path()).expect("save");
        assert_eq!(Progress::load(dir.path()), p);
        std::fs::write(dir.path().join("setup-progress.json"), "{ not json").expect("write");
        assert_eq!(Progress::load(dir.path()), Progress::default());
        let nested = dir.path().join("a").join("b");
        p.save(&nested).expect("creates the folder");
        assert!(Progress::load(&nested).started);
    }

    #[test]
    fn completing_a_step_clears_an_earlier_skip_and_back() {
        let mut p = Progress::default();
        p.skip(StepId::Voice);
        p.complete(StepId::Voice);
        assert!(p.completed.contains("voice") && !p.skipped.contains("voice"));
        p.skip(StepId::Voice);
        assert!(!p.completed.contains("voice") && p.skipped.contains("voice"));
    }
}
