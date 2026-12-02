//! What the background work tells a window.
//!
//! The windows ask for things with [`Request`](super::protocol::Request); the work behind them
//! (key checks, downloads, the microphone, the voice) answers and reports progress with these
//! typed events. They carry plain data, never markup, and each window picks the ones it needs.

use emily_plugin::{Manifest, Status as PluginStatus};

use super::settings::SettingsForm;
use super::status::{Status, StepInfo};

/// How a job ended: it worked, or it did not and the message says why in plain words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// It worked.
    pub ok: bool,
    /// What to tell the person (may be empty when there is nothing to add).
    pub message: String,
}

impl Outcome {
    /// It worked, with nothing to add.
    pub fn done() -> Self {
        Self::success("")
    }

    /// It worked; `message` says what happened.
    pub fn success(message: impl Into<String>) -> Self {
        Self {
            ok: true,
            message: message.into(),
        }
    }

    /// It did not work; `message` says why.
    pub fn failure(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: message.into(),
        }
    }
}

/// How far a model download has come.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelState {
    /// Downloading; percent done.
    Downloading(u8),
    /// Present and ready.
    Done,
    /// The download failed.
    Failed(String),
}

/// The result of listening for the wake phrase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeResult {
    /// The phrase was heard.
    Heard,
    /// Nothing was heard in time.
    Timeout,
    /// The wake-word model is not downloaded yet.
    NoModel,
    /// The microphone or the detector failed.
    Error(String),
}

/// How voice enrollment ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnrollEnd {
    /// The voice is saved; the message says so.
    Done(String),
    /// The person stopped it.
    Cancelled,
    /// It failed.
    Failed(String),
}

/// A Microsoft sign-in code the person types on Microsoft's page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCode {
    /// Where to type it.
    pub url: String,
    /// The code.
    pub code: String,
    /// How long it stays valid.
    pub minutes: u64,
}

/// One AI service the person can pick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderInfo {
    /// Its id in the config.
    pub id: String,
    /// Its name in plain words.
    pub label: String,
    /// It needs an API key.
    pub needs_key: bool,
    /// A key is saved (or none is needed).
    pub key_ready: bool,
    /// The model suggested for quick talking.
    pub fast: Option<String>,
    /// The model suggested for hard jobs.
    pub smart: Option<String>,
    /// There is a page where keys are given out.
    pub has_page: bool,
}

/// A voice to choose from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceInfo {
    /// Its id in the config.
    pub id: String,
    /// Its name in plain words.
    pub label: String,
}

/// Whether the key of a web-search service is saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchKey {
    /// `tavily` or `brave`.
    pub id: String,
    /// A key is saved.
    pub ready: bool,
}

/// The VOICEVOX Japanese voice, on platforms that have a build of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoicevoxInfo {
    /// It is downloaded.
    pub installed: bool,
    /// Its download size, in plain words.
    pub size: String,
}

/// A plugin this build has, as the Settings window shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInfo {
    /// What the plugin says about itself: name, blurb and settings.
    pub manifest: &'static Manifest,
    /// Its read-only status lines.
    pub status: Vec<PluginStatus>,
}

/// Everything the Settings window needs to draw itself.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsInit {
    /// The settings as they are in the config.
    pub settings: SettingsForm,
    /// Voices of the speech engine (empty when it has no list).
    pub voices: Vec<VoiceInfo>,
    /// The Japanese voice (VOICEVOX), when this platform has it.
    pub voicevox: Option<VoicevoxInfo>,
    /// The plugins this build has.
    pub plugins: Vec<PluginInfo>,
    /// The AI services.
    pub providers: Vec<ProviderInfo>,
    /// The web-search keys.
    pub search_keys: Vec<SearchKey>,
    /// The wake phrase, for display.
    pub wake_phrase: String,
    /// Emily starts when the person logs in.
    pub login_on: bool,
    /// A voice is saved for "only listen to my voice".
    pub has_voice: bool,
    /// Where the config file is.
    pub config_path: String,
    /// This is Windows.
    pub windows: bool,
    /// What the key store is called here ("Keychain", "Credential Manager").
    pub keystore: String,
}

/// Everything the Setup window needs to draw itself.
#[derive(Debug, Clone, PartialEq)]
pub struct SetupInit {
    /// Her name.
    pub name: String,
    /// The wake phrase, for display.
    pub wake_phrase: String,
    /// This is Windows.
    pub windows: bool,
    /// What is missing: the AI service in use, whether it needs a key, and the models.
    pub status: Status,
    /// The AI service's name in plain words.
    pub provider_name: String,
    /// There is a page where its keys are given out.
    pub has_key_page: bool,
    /// How much the missing models weigh, in plain words.
    pub missing_size: String,
    /// The steps to show, in order.
    pub steps: Vec<StepInfo>,
    /// Which step to start at.
    pub start: usize,
    /// A voice is saved.
    pub has_voice: bool,
    /// Emily starts when the person logs in.
    pub login_on: bool,
    /// A Microsoft account is signed in.
    pub signed_in: bool,
    /// The Microsoft application id, if one was entered.
    pub client_id: String,
    /// The chosen microphone ("" for the default).
    pub input_device: String,
    /// How many sentences voice enrollment asks for.
    pub sentences: usize,
    /// What the key store is called here.
    pub keystore: String,
    /// The hotkey, for display.
    pub hotkey: String,
}

/// One thing the background work tells a window.
#[derive(Debug, Clone, PartialEq)]
pub enum GuiEvent {
    /// The first message of the Settings window.
    SettingsInit(Box<SettingsInit>),
    /// The first message of the Setup window.
    SetupInit(Box<SetupInit>),
    /// The window cannot work; show this where the window would be.
    Fatal(String),
    /// A one-line message.
    Notice(String),
    /// A key was checked and stored, or not. `provider` is the service it was for.
    KeyResult {
        /// The service.
        provider: String,
        /// How it went.
        outcome: Outcome,
    },
    /// Progress of one model download.
    Model {
        /// Which model.
        id: String,
        /// How far.
        state: ModelState,
    },
    /// All downloads ended.
    ModelsDone(Outcome),
    /// The microphones of this computer.
    Mics(Vec<String>),
    /// The speakers (output devices) of this computer.
    Speakers(Vec<String>),
    /// The audio settings and the system speaker's name, for the "Talk over me" rule.
    AudioRule {
        /// The config's audio section.
        audio: Box<emily_core::config::AudioConfig>,
        /// The default speaker, when it could be found.
        default_output: Option<String>,
    },
    /// Token use from the usage log, for the Usage page.
    Usage(crate::usage_view::UsageSummary),
    /// Microphone level, 0 to 1, a few times a second.
    Level(f32),
    /// The microphone check ended.
    MicResult {
        /// How it went (`ok` is false for silence).
        outcome: Outcome,
        /// The loudest level heard.
        peak: f32,
    },
    /// The wake-phrase test ended.
    WakeResult(WakeResult),
    /// Wake-word training: say this now.
    TrainSay(String),
    /// Wake-word training: recording.
    TrainRecording,
    /// Wake-word training: learning from the recordings.
    TrainLearning,
    /// Wake-word training ended.
    TrainDone(Outcome),
    /// Voice enrollment: the speaker model is downloading; percent done.
    EnrollModel(u8),
    /// Voice enrollment: read this sentence.
    EnrollSay(String),
    /// Voice enrollment: waiting for the person to press go.
    EnrollReady,
    /// Voice enrollment: recording.
    EnrollRecording,
    /// Voice enrollment: one sentence captured.
    EnrollCaptured,
    /// Voice enrollment ended.
    EnrollDone(EnrollEnd),
    /// The saved voice was forgotten, or that failed.
    VoiceForgotten(Outcome),
    /// Sign in to Microsoft by typing this code.
    MicrosoftCode(DeviceCode),
    /// The Microsoft sign-in ended; the message names the account on success.
    MicrosoftResult(Outcome),
    /// "Start at login" was changed, or not; `on` is how it is now.
    LoginResult {
        /// How it went.
        outcome: Outcome,
        /// Emily starts at login now.
        on: bool,
    },
    /// Settings were saved, or not.
    Saved {
        /// How it went.
        outcome: Outcome,
        /// The config file changed.
        changed: bool,
    },
    /// The person chose a workspace folder.
    Folder(String),
    /// Go to this Setup step.
    Goto(String),
}
