//! What the Setup and Settings pages and Rust say to each other.
//!
//! Page to Rust: one JSON message per `window.ipc.postMessage`, parsed into the typed
//! [`Request`] below. Anything that is too big, not JSON, has an unknown or extra field, or
//! carries values that are too long is refused ([`parse_request`]); the page never sends a URL
//! or a file name, only the *name* of a link ([`Link`]) that Rust knows.
//!
//! Rust to page: JavaScript source for `evaluate_script`, always built with the data encoded
//! as JSON ([`event_script`]), never spliced in as text. Secrets (API keys) never travel in
//! this direction: the page is told only whether a key is set.

use std::fmt;

use serde::Deserialize;
use serde_json::Value;

use super::settings::SettingsForm;

/// The biggest message accepted from a page (a whole settings form is about 1 KB).
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;
/// The longest API key accepted.
pub const MAX_KEY_CHARS: usize = 512;
/// The shortest API key accepted (shorter ones are typing mistakes).
pub const MIN_KEY_CHARS: usize = 8;
/// The longest accepted short text (provider ids, device names, client ids).
pub const MAX_SHORT: usize = 200;

/// A secret typed by the user. Its `Debug` output hides it, so it cannot reach a log by
/// accident.
#[derive(Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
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

/// Which window a page belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuiKind {
    /// The first-run Setup window.
    Setup,
    /// The Settings window.
    Settings,
}

/// A page that Emily may open in the browser. The page names it; Rust holds the address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Link {
    /// Where to get a DeepSeek key.
    DeepseekKeys,
    /// Microsoft's "register an app" page.
    MicrosoftApps,
    /// The Microsoft sign-in page Emily got for this sign-in (checked before it is stored).
    MicrosoftDevice,
    /// The project's read-me on the Microsoft account.
    Help,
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

/// A request from a page.
#[derive(Debug, PartialEq, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// The page has loaded: send the state.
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
    /// Settings window: open the folder where Emily keeps her memory.
    OpenMemory,
    /// Settings window: read the config file again (after editing it by hand).
    ReloadConfig,
    /// Settings window: open Setup (at a step, such as `voice`).
    OpenSetup {
        /// The step to start at.
        step: Option<String>,
    },
}

/// Why a message was refused (for the log; never shown with the message text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// Bigger than [`MAX_MESSAGE_BYTES`].
    TooBig,
    /// Not a message this program knows.
    Unknown,
    /// A value is too long, too short or has a control character.
    BadValue(&'static str),
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooBig => f.write_str("message too big"),
            Self::Unknown => f.write_str("unknown message"),
            Self::BadValue(what) => write!(f, "bad value: {what}"),
        }
    }
}

fn short(what: &'static str, value: &str, max: usize) -> Result<(), Refused> {
    if value.chars().count() > max || value.chars().any(char::is_control) {
        return Err(Refused::BadValue(what));
    }
    Ok(())
}

/// Is `key` something that could be an API key? Letters, digits and ordinary symbols, no
/// spaces, between [`MIN_KEY_CHARS`] and [`MAX_KEY_CHARS`] long. (The text is trimmed first.)
pub fn plausible_key(key: &str) -> bool {
    let key = key.trim();
    (MIN_KEY_CHARS..=MAX_KEY_CHARS).contains(&key.chars().count())
        && key.chars().all(|c| c.is_ascii_graphic())
}

/// Is `id` the id of a provider or search service (letters, digits, `-`, `_`)?
pub fn plausible_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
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

    /// Does this request carry anything besides its name?
    fn takes_fields(&self) -> bool {
        matches!(
            self,
            Self::OpenLink { .. }
                | Self::OpenProviderPage { .. }
                | Self::SaveKey { .. }
                | Self::StepDone { .. }
                | Self::StepSkipped { .. }
                | Self::MicStart { .. }
                | Self::SetInputDevice { .. }
                | Self::MicrosoftSignIn { .. }
                | Self::SetLogin { .. }
                | Self::SaveSettings { .. }
                | Self::OpenSetup { .. }
        )
    }

    /// Check the values inside a parsed request.
    fn validate(&self) -> Result<(), Refused> {
        match self {
            Self::OpenProviderPage { provider } => {
                if !plausible_id(provider) {
                    return Err(Refused::BadValue("provider"));
                }
            }
            Self::SaveKey { provider, key } => {
                if !plausible_id(provider) {
                    return Err(Refused::BadValue("provider"));
                }
                if !plausible_key(key.expose()) {
                    return Err(Refused::BadValue("key"));
                }
            }
            Self::OpenSetup { step: Some(step) } => {
                if !plausible_id(step) {
                    return Err(Refused::BadValue("step"));
                }
            }
            Self::StepDone { step } | Self::StepSkipped { step } => {
                if !plausible_id(step) {
                    return Err(Refused::BadValue("step"));
                }
            }
            Self::MicStart { device } | Self::SetInputDevice { device } => {
                short("device", device, MAX_SHORT)?;
            }
            Self::MicrosoftSignIn { client_id } => short("client id", client_id, MAX_SHORT)?,
            _ => {}
        }
        Ok(())
    }
}

/// Parse and check a message from a page.
pub fn parse_request(body: &str) -> Result<Request, Refused> {
    if body.len() > MAX_MESSAGE_BYTES {
        return Err(Refused::TooBig);
    }
    let value: Value = serde_json::from_str(body).map_err(|_| Refused::Unknown)?;
    let fields = value.as_object().map_or(0, serde_json::Map::len);
    let request = Request::deserialize(&value).map_err(|_| Refused::Unknown)?;
    // `serde` lets a request without fields carry extra ones; this program does not.
    if !request.takes_fields() && fields != 1 {
        return Err(Refused::Unknown);
    }
    request.validate()?;
    Ok(request)
}

/// The script that hands an event to the page: `window.emily.on(name, payload)`. The name and
/// the payload are JSON, so nothing in them can end the string and run as code.
pub fn event_script(name: &str, payload: &Value) -> String {
    let name = Value::from(name);
    format!(
        "window.emily&&window.emily.on({},{})",
        js_literal(&name),
        js_literal(payload)
    )
}

/// JSON as a JavaScript expression. JSON is almost a subset of JavaScript; the line and
/// paragraph separators are the exceptions, and `</` is kept apart so nothing can look like a
/// closing tag.
fn js_literal(value: &Value) -> String {
    value
        .to_string()
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
        .replace("</", "<\\/")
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
    use serde_json::json;

    fn parse(value: Value) -> Result<Request, Refused> {
        parse_request(&value.to_string())
    }

    #[test]
    fn simple_messages_parse() {
        assert_eq!(parse(json!({"t":"ready"})), Ok(Request::Ready));
        assert_eq!(parse(json!({"t":"close"})), Ok(Request::Close));
        assert_eq!(
            parse(json!({"t":"download_models"})),
            Ok(Request::DownloadModels)
        );
        assert_eq!(
            parse(json!({"t":"open_link","link":"deepseek_keys"})),
            Ok(Request::OpenLink {
                link: Link::DeepseekKeys
            })
        );
        assert_eq!(
            parse(json!({"t":"set_login","on":true})),
            Ok(Request::SetLogin { on: true })
        );
        assert_eq!(
            parse(json!({"t":"step_skipped","step":"voice"})),
            Ok(Request::StepSkipped {
                step: "voice".into()
            })
        );
    }

    #[test]
    fn unknown_messages_extra_fields_and_wrong_types_are_refused() {
        for body in [
            json!({"t":"format_disk"}),
            json!({"t":"ready","extra":1}),
            json!({"t":"download_models","extra":1}),
            json!({"t":"close","t2":"ready"}),
            json!({"t":"set_login","on":"yes"}),
            json!({"t":"open_link","link":"https://evil.example/"}),
            json!({"t":"open_link"}),
            json!({"no_tag":1}),
            json!([1, 2]),
            json!("ready"),
        ] {
            assert_eq!(parse(body.clone()), Err(Refused::Unknown), "{body}");
        }
        assert_eq!(parse_request("not json"), Err(Refused::Unknown));
        assert_eq!(parse_request(""), Err(Refused::Unknown));
    }

    #[test]
    fn big_messages_are_refused_before_parsing() {
        let big = format!(
            "{{\"t\":\"mic_start\",\"device\":\"{}\"}}",
            "a".repeat(MAX_MESSAGE_BYTES)
        );
        assert_eq!(parse_request(&big), Err(Refused::TooBig));
    }

    #[test]
    fn keys_are_checked_for_shape() {
        let ok = parse(json!({"t":"save_key","provider":"deepseek","key":"sk-abcdef123456"}));
        assert!(matches!(ok, Ok(Request::SaveKey { .. })));
        for key in [
            "short",
            "has space inside 12345",
            "line\nbreak123456",
            "tab\there12345",
            "caf\u{e9}-key-123456",
            &"k".repeat(MAX_KEY_CHARS + 1),
        ] {
            assert_eq!(
                parse(json!({"t":"save_key","provider":"deepseek","key":key})),
                Err(Refused::BadValue("key")),
                "{key:?}"
            );
        }
        assert_eq!(
            parse(json!({"t":"save_key","provider":"../etc","key":"sk-abcdef123456"})),
            Err(Refused::BadValue("provider"))
        );
        // Surrounding whitespace from pasting is fine.
        assert!(
            parse(json!({"t":"save_key","provider":"groq","key":"  sk-abcdef123456\n"})).is_ok()
        );
    }

    #[test]
    fn a_key_never_shows_in_debug_output() {
        let request =
            parse(json!({"t":"save_key","provider":"deepseek","key":"sk-supersecret999"}))
                .expect("parse");
        let text = format!("{request:?}");
        assert!(!text.contains("supersecret"), "{text}");
        assert!(text.contains("deepseek"));
    }

    #[test]
    fn short_text_fields_are_limited() {
        assert_eq!(
            parse(json!({"t":"mic_start","device":"x".repeat(MAX_SHORT + 1)})),
            Err(Refused::BadValue("device"))
        );
        assert_eq!(
            parse(json!({"t":"microsoft_sign_in","client_id":"a\u{0}b"})),
            Err(Refused::BadValue("client id"))
        );
        assert!(parse(json!({"t":"mic_start","device":"MacBook Pro Microphone"})).is_ok());
        assert!(parse(json!({"t":"mic_start","device":""})).is_ok());
    }

    #[test]
    fn a_settings_message_carries_the_whole_form() {
        let form = super::super::settings::read(&emily_core::Config::default());
        let body = json!({"t":"save_settings","settings":form}).to_string();
        let Ok(Request::SaveSettings { settings }) = parse_request(&body) else {
            panic!("did not parse");
        };
        assert_eq!(*settings, form);
        // A form with a field too many is refused.
        let mut value = json!({"t":"save_settings","settings":form});
        value["settings"]["rm_rf"] = json!(true);
        assert_eq!(parse(value), Err(Refused::Unknown));
    }

    #[test]
    fn links_have_fixed_https_addresses() {
        for link in [Link::DeepseekKeys, Link::MicrosoftApps, Link::Help] {
            let url = link.fixed_url().expect("fixed");
            assert!(url.starts_with("https://"), "{url}");
        }
        assert_eq!(Link::MicrosoftDevice.fixed_url(), None);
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

    #[test]
    fn events_are_json_encoded_and_cannot_break_out() {
        let nasty = "\"); alert(1); (\"</script>\u{2028}";
        let script = event_script("x\"y", &json!({"text": nasty}));
        assert!(script.starts_with("window.emily&&window.emily.on(\"x\\\"y\","));
        assert!(!script.contains("</script>"));
        assert!(!script.contains('\u{2028}'));
        // The payload decodes back to the original text.
        let payload = script
            .strip_prefix("window.emily&&window.emily.on(\"x\\\"y\",")
            .and_then(|s| s.strip_suffix(')'))
            .expect("shape")
            .replace("<\\/", "</")
            .replace("\\u2028", "\u{2028}");
        let back: Value = serde_json::from_str(&payload).expect("json");
        assert_eq!(back["text"], nasty);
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
        assert!(
            parse(json!({"t":"open_setup","step":"../x"})).is_err(),
            "step names are plain"
        );
        assert!(parse(json!({"t":"open_setup","step":"voice"})).is_ok());
        assert!(parse(json!({"t":"open_setup","step":null})).is_ok());
    }

    #[test]
    fn plausible_ids() {
        assert!(plausible_id("deepseek") && plausible_id("my-llm_2"));
        assert!(!plausible_id("") && !plausible_id("a b") && !plausible_id("../x"));
        assert!(!plausible_id(&"a".repeat(65)));
    }
}
