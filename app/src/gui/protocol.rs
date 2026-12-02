//! What the Setup and Settings windows ask of the program.
//!
//! A window asks with a typed [`Request`]; the work behind it answers with a
//! [`GuiEvent`](super::events::GuiEvent). A window never names an address or a file: it names a
//! link ([`Link`]) that this program knows. Secrets (API keys) travel one way only, from the
//! password field to the key store, inside a [`Secret`] that hides itself from logs.

use std::fmt;

use super::settings::SettingsForm;

/// The longest API key accepted.
pub const MAX_KEY_CHARS: usize = 512;
/// The shortest API key accepted (shorter ones are typing mistakes).
pub const MIN_KEY_CHARS: usize = 8;

/// A secret typed by the user. Its `Debug` output hides it, so it cannot reach a log by
/// accident.
#[derive(PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wrap what was typed.
    pub fn new(text: String) -> Self {
        Self(text)
    }

    /// The secret itself. Keep it out of messages and logs.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(\u{2022}\u{2022}\u{2022})")
    }
}

/// Which window a request comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuiKind {
    /// The first-run Setup window.
    Setup,
    /// The Settings window.
    Settings,
}

/// Windows Settings, Privacy and security, Microphone.
pub const MIC_SETTINGS_URI: &str = "ms-settings:privacy-microphone";

/// A page that Emily may open in the browser. A window names it; this program holds the
/// address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    /// Where to get a DeepSeek key.
    DeepseekKeys,
    /// Microsoft's "register an app" page.
    MicrosoftApps,
    /// The Microsoft sign-in page Emily got for this sign-in (checked before it is stored).
    MicrosoftDevice,
    /// The project's read-me on the Microsoft account.
    Help,
    /// Windows' microphone privacy settings (desktop apps are never asked; the switch is
    /// there).
    MicrophoneSettings,
}

impl Link {
    /// The fixed address, when there is one (not [`Link::MicrosoftDevice`]).
    pub fn fixed_url(self) -> Option<&'static str> {
        match self {
            Self::DeepseekKeys => Some("https://platform.deepseek.com/api_keys"),
            Self::MicrosoftApps => Some(
                "https://entra.microsoft.com/#view/Microsoft_AAD_RegisteredApps/ApplicationsListBlade",
            ),
            Self::Help => Some("https://github.com/iamleson98/javis-assistant#readme"),
            Self::MicrophoneSettings => Some(MIC_SETTINGS_URI),
            Self::MicrosoftDevice => None,
        }
    }
}

/// The page where a provider gives out keys.
pub fn provider_key_page(provider: &str) -> Option<&'static str> {
    Some(match provider {
        "deepseek" => "https://platform.deepseek.com/api_keys",
        "anthropic" => "https://console.anthropic.com/settings/keys",
        "openai" => "https://platform.openai.com/api-keys",
        "gemini" => "https://aistudio.google.com/apikey",
        "groq" => "https://console.groq.com/keys",
        "openrouter" => "https://openrouter.ai/keys",
        "xai" => "https://console.x.ai/",
        "mistral" => "https://console.mistral.ai/api-keys/",
        "meta" => "https://llama.developer.meta.com/",
        _ => return None,
    })
}

/// A request from a window.
#[derive(Debug, PartialEq)]
pub enum Request {
    /// The window is open: send what it needs to draw itself.
    Ready,
    /// Close this window.
    Close,
    /// Open one of the known pages in the browser.
    OpenLink {
        /// Which.
        link: Link,
    },
    /// Open the page where this provider gives out keys.
    OpenProviderPage {
        /// Provider id.
        provider: String,
    },
    /// Check a key with a tiny request, then store it in the system key store.
    SaveKey {
        /// Provider id.
        provider: String,
        /// The key, as typed.
        key: Secret,
    },
    /// Download every missing model.
    DownloadModels,
    /// The user went past the welcome page.
    Started,
    /// The user finished a step.
    StepDone {
        /// The step's id.
        step: String,
    },
    /// The user skipped a step.
    StepSkipped {
        /// The step's id.
        step: String,
    },
    /// "Not now": do not open Setup by itself again.
    Dismiss,
    /// The last page was reached: reload Emily's settings.
    Finish,
    /// The microphone names.
    ListMics,
    /// The speaker names.
    ListSpeakers,
    /// Read the usage log (for the Usage page).
    LoadUsage,
    /// Show the level of the microphone for a few seconds.
    MicStart {
        /// The device name; empty is the default.
        device: String,
    },
    /// Remember the microphone the user chose.
    SetInputDevice {
        /// The device name; empty is the default.
        device: String,
    },
    /// Stop the level meter (and any other recording).
    AudioStop,
    /// Wait for "Hey Emily" once.
    WakeTest,
    /// Learn how the user says the wake phrase.
    WakeTrain,
    /// Teach Emily the user's voice (six sentences).
    EnrollStart,
    /// The user is ready to read the next sentence.
    EnrollGo,
    /// Forget the saved voice.
    VoiceForget,
    /// Sign in to a Microsoft account.
    MicrosoftSignIn {
        /// The application (client) id.
        client_id: String,
    },
    /// Start Emily at login, or not.
    SetLogin {
        /// On or off.
        on: bool,
    },
    /// Settings window: save the form.
    SaveSettings {
        /// The form.
        settings: Box<SettingsForm>,
    },
    /// Settings window: choose the workspace folder in the system's dialog.
    PickFolder,
    /// Settings window: open the config file in a text editor.
    OpenConfig,
    /// Settings window: open the workspace folder.
    OpenWorkspace,
    /// Settings window: download the VOICEVOX Japanese voice.
    DownloadVoicevox,
    /// Settings window: open the folder where Emily keeps her memory.
    OpenMemory,
    /// Settings window: start spoken wake-word training (Emily asks for the phrase aloud).
    TrainWake,
    /// Settings window: read the config file again (after editing it by hand).
    ReloadConfig,
    /// Settings window: open Setup (at a step, such as `voice`).
    OpenSetup {
        /// The step to start at.
        step: Option<String>,
    },
}

/// Is `key` something that could be an API key? Letters, digits and ordinary symbols, no
/// spaces, between [`MIN_KEY_CHARS`] and [`MAX_KEY_CHARS`] long. (The text is trimmed first.)
pub fn plausible_key(key: &str) -> bool {
    let key = key.trim();
    (MIN_KEY_CHARS..=MAX_KEY_CHARS).contains(&key.chars().count())
        && key.chars().all(|c| c.is_ascii_graphic())
}

impl Request {
    /// May a page of this window send this request? (The Setup page cannot save settings;
    /// the Settings page cannot move the Setup progress.)
    pub fn allowed_in(&self, kind: GuiKind) -> bool {
        match self {
            Self::SaveSettings { .. }
            | Self::PickFolder
            | Self::OpenConfig
            | Self::OpenWorkspace
            | Self::OpenMemory
            | Self::DownloadVoicevox
            | Self::TrainWake
            | Self::ReloadConfig
            | Self::OpenSetup { .. } => kind == GuiKind::Settings,
            Self::Started
            | Self::StepDone { .. }
            | Self::StepSkipped { .. }
            | Self::Dismiss
            | Self::Finish
            | Self::DownloadModels
            | Self::WakeTest
            | Self::WakeTrain
            | Self::EnrollStart
            | Self::EnrollGo
            | Self::SetInputDevice { .. }
            | Self::MicrosoftSignIn { .. } => kind == GuiKind::Setup,
            _ => true,
        }
    }
}

/// A level for the meter, 0 to 1, from a block of samples (about 8 times the loudness, so
/// ordinary speech fills most of the bar).
pub fn level_of(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f32 = samples.iter().map(|s| s * s).sum();
    let rms = (sum / samples.len() as f32).sqrt();
    if rms.is_finite() {
        (rms * 8.0).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_checked_for_shape() {
        assert!(plausible_key("sk-abcdef123456"));
        // Surrounding whitespace from pasting is fine.
        assert!(plausible_key("  sk-abcdef123456\n"));
        for key in [
            "short",
            "has space inside 12345",
            "line\nbreak123456",
            "tab\there12345",
            "caf\u{e9}-key-123456",
            &"k".repeat(MAX_KEY_CHARS + 1),
        ] {
            assert!(!plausible_key(key), "{key:?}");
        }
    }

    #[test]
    fn a_key_never_shows_in_debug_output() {
        let request = Request::SaveKey {
            provider: "deepseek".into(),
            key: Secret::new("sk-supersecret999".into()),
        };
        let text = format!("{request:?}");
        assert!(!text.contains("supersecret"), "{text}");
        assert!(text.contains("deepseek"));
        assert_eq!(
            match &request {
                Request::SaveKey { key, .. } => key.expose(),
                _ => "",
            },
            "sk-supersecret999"
        );
    }

    #[test]
    fn levels_are_clamped_and_silence_is_zero() {
        assert_eq!(level_of(&[]), 0.0);
        assert_eq!(level_of(&[0.0; 100]), 0.0);
        assert_eq!(level_of(&[1.0; 100]), 1.0);
        assert_eq!(level_of(&[f32::NAN; 4]), 0.0);
        let quiet = level_of(&[0.01; 100]);
        assert!(quiet > 0.0 && quiet < 0.2, "{quiet}");
    }

    #[test]
    fn each_window_may_only_send_its_own_requests() {
        let save = Request::SaveSettings {
            settings: Box::new(super::super::settings::read(&emily_core::Config::default())),
        };
        assert!(save.allowed_in(GuiKind::Settings));
        assert!(!save.allowed_in(GuiKind::Setup));
        assert!(!Request::PickFolder.allowed_in(GuiKind::Setup));
        assert!(Request::DownloadVoicevox.allowed_in(GuiKind::Settings));
        assert!(!Request::DownloadVoicevox.allowed_in(GuiKind::Setup));
        assert!(Request::TrainWake.allowed_in(GuiKind::Settings));
        assert!(!Request::TrainWake.allowed_in(GuiKind::Setup));
        assert!(Request::OpenMemory.allowed_in(GuiKind::Settings));
        assert!(!Request::OpenMemory.allowed_in(GuiKind::Setup));
        assert!(Request::ReloadConfig.allowed_in(GuiKind::Settings));
        assert!(!Request::ReloadConfig.allowed_in(GuiKind::Setup));
        assert!(Request::Finish.allowed_in(GuiKind::Setup));
        assert!(!Request::Finish.allowed_in(GuiKind::Settings));
        assert!(!Request::EnrollStart.allowed_in(GuiKind::Settings));
        assert!(Request::Ready.allowed_in(GuiKind::Setup));
        assert!(Request::Ready.allowed_in(GuiKind::Settings));
        assert!(Request::AudioStop.allowed_in(GuiKind::Settings));
    }

    #[test]
    fn links_have_fixed_https_addresses() {
        for link in [Link::DeepseekKeys, Link::MicrosoftApps, Link::Help] {
            let url = link.fixed_url().expect("fixed");
            assert!(url.starts_with("https://"), "{url}");
        }
        assert_eq!(Link::MicrosoftDevice.fixed_url(), None);
        // The one page that is not on the web: Windows' own settings.
        assert_eq!(
            Link::MicrophoneSettings.fixed_url(),
            Some("ms-settings:privacy-microphone")
        );
        for id in [
            "deepseek",
            "anthropic",
            "openai",
            "gemini",
            "groq",
            "openrouter",
        ] {
            assert!(provider_key_page(id).expect("page").starts_with("https://"));
        }
        assert_eq!(provider_key_page("ollama"), None);
        assert_eq!(provider_key_page("evil"), None);
    }
}
