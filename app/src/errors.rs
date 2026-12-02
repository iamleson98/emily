//! Turning errors into short, friendly sentences that Emily can say aloud.
//!
//! These are pure functions so the wording is unit-tested. Details (status codes, URLs, paths)
//! go to the log, never into speech.

use emily_agent::AgentError;
use emily_audio::AudioError;
use emily_core::CoreError;
use emily_llm::LlmError;

/// A fixed sentence Emily can say. Provider names are display names (see [`provider_name`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Msg<'a> {
    /// After a thank-you.
    Welcome,
    /// Nothing intelligible was heard.
    DidntCatch,
    /// A long tool is still running.
    StillWorking,
    /// The microphone delivers digital silence (permission denied).
    MicPermission,
    /// No input device.
    NoMicrophone,
    /// Any other microphone failure.
    MicTrouble,
    /// Speech recognition failed.
    SttFailure,
    /// The speech model is not installed.
    SttMissing,
    /// The speech model could not be loaded.
    SttLoadFailed,
    /// Something failed that has no better message.
    Generic,
    /// The memory store failed during a turn.
    MemoryTrouble,
    /// A tool failed in a way the model could not recover from.
    ToolFailed,
    /// HTTP 401/403.
    KeyRejected(&'a str),
    /// HTTP 402.
    OutOfCredit(&'a str),
    /// HTTP 429.
    RateLimited(&'a str),
    /// HTTP 5xx.
    ProviderDown(&'a str),
    /// Timeouts and connection failures.
    Unreachable(&'a str),
    /// HTTP 404: the model name is wrong.
    UnknownModel(&'a str),
    /// Any other HTTP rejection.
    Rejected(&'a str),
    /// A network error that is not a timeout.
    NetworkError(&'a str),
    /// A reply that could not be understood.
    Confusing(&'a str),
    /// The provider settings are wrong.
    BadSettings(&'a str),
    /// No API key stored for the provider.
    NeedsKey(&'a str),
    /// The keychain could not be read.
    KeychainTrouble,
    /// A background task finished: the opening of its announcement (the argument is its title).
    TaskReady(&'a str),
    /// A background task stopped before it was finished.
    TaskUnfinished(&'a str),
    /// A background task produced nothing.
    TaskFailed(&'a str),
}

/// The sentence for `msg`.
pub fn say(msg: Msg<'_>) -> String {
    match msg {
        Msg::Welcome => "You're welcome.".into(),
        Msg::DidntCatch => "Sorry, I didn't catch that. Could you say it again?".into(),
        Msg::StillWorking => "Still working on it.".into(),
        Msg::MicPermission => {
            format!("I can't hear the microphone. Please allow Emily in {MIC_SETTINGS}.")
        }
        Msg::NoMicrophone => "I can't find a microphone.".into(),
        Msg::MicTrouble => "Sorry, I couldn't use the microphone.".into(),
        Msg::SttFailure => "Sorry, speech recognition failed.".into(),
        Msg::SttMissing => "I need a speech model. Run emily setup.".into(),
        Msg::SttLoadFailed => "I couldn't load the speech model. Run emily doctor.".into(),
        Msg::Generic => "Sorry, something went wrong.".into(),
        Msg::MemoryTrouble => "Sorry, I had trouble with my memory.".into(),
        Msg::ToolFailed => "Sorry, one of my tools failed.".into(),
        Msg::KeyRejected(p) => format!("Your {p} key was rejected. Run emily setup to fix it."),
        Msg::OutOfCredit(p) => format!("Your {p} account is out of credit. Please top it up."),
        Msg::RateLimited(p) => format!("{p} is rate-limiting me. Try again in a moment."),
        Msg::ProviderDown(p) => format!("{p} is having problems right now."),
        Msg::Unreachable(p) => {
            format!("I can't reach {p} right now. Check your internet connection.")
        }
        Msg::UnknownModel(p) => {
            format!("{p} doesn't know that model. Check the model name in your config.")
        }
        Msg::Rejected(p) => format!("{p} rejected the request."),
        Msg::NetworkError(p) => format!("I hit a network error talking to {p}."),
        Msg::Confusing(p) => format!("I got a confusing reply from {p}."),
        Msg::BadSettings(p) => format!("The {p} settings look wrong. Run emily doctor."),
        Msg::NeedsKey(p) => format!("I need an API key for {p}. Run emily setup."),
        Msg::KeychainTrouble => "I couldn't read your keychain. Run emily doctor.".into(),
        Msg::TaskReady(t) => format!("Your {t} is ready."),
        Msg::TaskUnfinished(t) => format!("Your {t} isn't finished."),
        Msg::TaskFailed(t) => format!("Sorry, I couldn't finish your {t}."),
    }
}

/// Display name of a provider id: `deepseek` becomes `DeepSeek`.
pub fn provider_name(id: &str) -> String {
    match id {
        "deepseek" => "DeepSeek".into(),
        "openai" => "OpenAI".into(),
        "anthropic" => "Anthropic".into(),
        "gemini" => "Gemini".into(),
        "groq" => "Groq".into(),
        "openrouter" => "OpenRouter".into(),
        "meta" => "Meta".into(),
        "xai" => "xAI".into(),
        "mistral" => "Mistral".into(),
        "ollama" => "Ollama".into(),
        other => other.to_owned(),
    }
}

/// Where the user allows microphone access, in the words of the system.
#[cfg(target_os = "macos")]
pub const MIC_SETTINGS: &str = "System Settings, Privacy and Security, Microphone";
/// Where the user allows microphone access, in the words of the system. Windows never asks
/// about desktop apps: the switch for them is on that page. Kept short: it is spoken.
#[cfg(not(target_os = "macos"))]
pub const MIC_SETTINGS: &str =
    "Settings, Privacy and security, Microphone, and turn on desktop app access";

/// The tray status line for a denied microphone (the tray is English only).
#[cfg(target_os = "macos")]
pub const MIC_PERMISSION_STATUS: &str =
    "Microphone access denied: allow Emily in System Settings, Privacy and Security, Microphone.";
/// The tray status line for a denied microphone (the tray is English only).
#[cfg(not(target_os = "macos"))]
pub const MIC_PERMISSION_STATUS: &str = "Microphone access denied: in Settings, Privacy and \
security, Microphone, turn on \u{201C}Let desktop apps access your microphone\u{201D}.";

/// Spoken (or printed) message for a failed model call. `fallback_provider` names the provider
/// when the error itself does not (network and protocol errors).
pub fn spoken_llm_error(err: &LlmError, fallback_provider: &str) -> String {
    let named = |id: &str| provider_name(id);
    match err {
        LlmError::Auth { provider, .. } => say(Msg::KeyRejected(&named(provider))),
        LlmError::Api {
            provider, status, ..
        } => {
            let p = named(provider);
            say(match *status {
                402 => Msg::OutOfCredit(&p),
                429 => Msg::RateLimited(&p),
                408 => Msg::Unreachable(&p),
                500..=599 => Msg::ProviderDown(&p),
                404 => Msg::UnknownModel(&p),
                _ => Msg::Rejected(&p),
            })
        }
        LlmError::Timeout { provider } => say(Msg::Unreachable(&named(provider))),
        LlmError::Http(e) => {
            let p = named(fallback_provider);
            say(if e.is_timeout() || e.is_connect() {
                Msg::Unreachable(&p)
            } else {
                Msg::NetworkError(&p)
            })
        }
        LlmError::Protocol(_) => say(Msg::Confusing(&named(fallback_provider))),
        LlmError::Config(_) => say(Msg::BadSettings(&named(fallback_provider))),
        LlmError::Core(core) => spoken_core_error(core, fallback_provider),
    }
}

/// Spoken message for a configuration or key problem.
pub fn spoken_core_error(err: &CoreError, provider: &str) -> String {
    match err {
        CoreError::MissingKey { id, .. } => say(Msg::NeedsKey(&provider_name(id))),
        CoreError::Keychain(_) => say(Msg::KeychainTrouble),
        CoreError::ConfigParse { .. } | CoreError::Invalid(_) => {
            say(Msg::BadSettings(&provider_name(provider)))
        }
        CoreError::Io { .. } | CoreError::NoHome => say(Msg::Generic),
    }
}

/// Spoken message for a failed agent turn, or `None` when the user cancelled (stay silent).
pub fn spoken_agent_error(err: &AgentError, provider: &str) -> Option<String> {
    Some(match err {
        AgentError::Cancelled => return None,
        AgentError::Llm(e) => spoken_llm_error(e, provider),
        AgentError::Core(e) => spoken_core_error(e, provider),
        AgentError::Memory(_) => say(Msg::MemoryTrouble),
        AgentError::Tool(_) => say(Msg::ToolFailed),
        AgentError::Io(_) => say(Msg::Generic),
    })
}

/// Spoken message when the microphone cannot be used.
pub fn spoken_audio_error(err: &AudioError) -> String {
    say(match err {
        AudioError::PermissionDenied => Msg::MicPermission,
        AudioError::NoInputDevice => Msg::NoMicrophone,
        _ => Msg::MicTrouble,
    })
}

/// Why the wake word cannot be used, as a short phrase for the tray ("microphone access
/// denied"). Details go to the log.
pub fn wake_unavailable(err: &emily_wake::WakeError) -> String {
    use emily_wake::WakeError;
    match err {
        WakeError::Audio(AudioError::PermissionDenied) => "microphone access denied".into(),
        WakeError::Audio(AudioError::NoInputDevice) => "no microphone found".into(),
        WakeError::ModelMissing { .. } => "the wake-word model is missing".into(),
        WakeError::BadPhrase(phrase) => {
            format!("\"{phrase}\" can't be recognised; choose another wake phrase")
        }
        other => other.to_string(),
    }
}

/// Every fixed sentence Emily may have to say in a hurry, so the voice can synthesise them at
/// start-up and the first (and most stressful) words of an error are instant. The most common
/// ones come first.
/// The messages that name the model provider are listed for `fast_provider`, the one used for
/// conversation.
pub fn fixed_notices(fast_provider: &str) -> Vec<String> {
    let p = provider_name(fast_provider);
    let msgs = [
        Msg::DidntCatch,
        Msg::Welcome,
        Msg::StillWorking,
        Msg::MicPermission,
        Msg::Generic,
        Msg::SttFailure,
        Msg::SttMissing,
        Msg::NoMicrophone,
        Msg::MicTrouble,
        Msg::KeyRejected(&p),
        Msg::OutOfCredit(&p),
        Msg::RateLimited(&p),
        Msg::ProviderDown(&p),
        Msg::Unreachable(&p),
        Msg::Confusing(&p),
        Msg::MemoryTrouble,
        Msg::ToolFailed,
    ];
    let mut notices: Vec<String> = msgs.into_iter().map(say).collect();
    let mut seen = std::collections::HashSet::new();
    notices.retain(|n| seen.insert(n.clone()));
    notices
}

#[cfg(test)]
mod tests {
    use super::*;

    fn didnt_catch() -> String {
        say(Msg::DidntCatch)
    }

    fn mic_permission() -> String {
        say(Msg::MicPermission)
    }

    fn api(status: u16) -> LlmError {
        LlmError::Api {
            provider: "deepseek".into(),
            status,
            message: "x".into(),
        }
    }

    #[test]
    fn wake_problems_are_short_and_plain() {
        use emily_wake::WakeError;
        assert_eq!(
            wake_unavailable(&WakeError::Audio(AudioError::PermissionDenied)),
            "microphone access denied"
        );
        assert_eq!(
            wake_unavailable(&WakeError::Audio(AudioError::NoInputDevice)),
            "no microphone found"
        );
        assert!(wake_unavailable(&WakeError::BadPhrase("hey 🙂".into())).contains("hey 🙂"));
        assert_eq!(
            wake_unavailable(&WakeError::Thread("boom".into())),
            "wake-word thread error: boom"
        );
    }

    #[test]
    fn provider_names_are_pretty() {
        assert_eq!(provider_name("deepseek"), "DeepSeek");
        assert_eq!(provider_name("openai"), "OpenAI");
        assert_eq!(provider_name("my-llm"), "my-llm");
    }

    #[test]
    fn auth_errors_name_the_provider() {
        let e = LlmError::Auth {
            provider: "anthropic".into(),
            status: 401,
        };
        let msg = spoken_llm_error(&e, "deepseek");
        assert!(
            msg.contains("Anthropic") && msg.contains("rejected"),
            "{msg}"
        );
    }

    #[test]
    fn api_status_mapping() {
        assert_eq!(
            spoken_llm_error(&api(402), "x"),
            "Your DeepSeek account is out of credit. Please top it up."
        );
        assert_eq!(
            spoken_llm_error(&api(429), "x"),
            "DeepSeek is rate-limiting me. Try again in a moment."
        );
        for status in [500, 502, 503, 529, 599] {
            assert_eq!(
                spoken_llm_error(&api(status), "x"),
                "DeepSeek is having problems right now.",
                "{status}"
            );
        }
        assert_eq!(
            spoken_llm_error(&api(408), "x"),
            "I can't reach DeepSeek right now. Check your internet connection."
        );
        assert!(spoken_llm_error(&api(404), "x").contains("model"));
        assert!(spoken_llm_error(&api(400), "x").contains("rejected the request"));
        for status in [400, 402, 404, 429, 503] {
            assert!(spoken_llm_error(&api(status), "x").contains("DeepSeek"));
        }
    }

    #[tokio::test]
    async fn connection_failures_and_http_timeouts_say_the_provider_cannot_be_reached() {
        // Nothing listens on port 1: the connection is refused.
        let refused = reqwest::Client::new()
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .expect_err("refused");
        assert!(refused.is_connect());
        assert_eq!(
            spoken_llm_error(&LlmError::Http(refused), "openrouter"),
            "I can't reach OpenRouter right now. Check your internet connection."
        );

        // A listener that never answers: the request times out.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/", silent.local_addr().expect("addr"));
        let slow = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(100))
            .build()
            .expect("client")
            .get(url)
            .send()
            .await
            .expect_err("timeout");
        assert!(slow.is_timeout());
        assert_eq!(
            spoken_llm_error(&LlmError::Http(slow), "deepseek"),
            "I can't reach DeepSeek right now. Check your internet connection."
        );
    }

    #[test]
    fn timeouts_say_the_provider_cannot_be_reached() {
        let e = LlmError::Timeout {
            provider: "deepseek".into(),
        };
        assert_eq!(
            spoken_llm_error(&e, "x"),
            "I can't reach DeepSeek right now. Check your internet connection."
        );
    }

    #[test]
    fn auth_message_is_unchanged() {
        let e = LlmError::Auth {
            provider: "openrouter".into(),
            status: 401,
        };
        assert_eq!(
            spoken_llm_error(&e, "x"),
            "Your OpenRouter key was rejected. Run emily setup to fix it."
        );
    }

    #[test]
    fn friendly_provider_names_in_every_message() {
        for (id, name) in [("deepseek", "DeepSeek"), ("openrouter", "OpenRouter")] {
            let err = LlmError::Api {
                provider: id.into(),
                status: 429,
                message: String::new(),
            };
            assert!(spoken_llm_error(&err, "x").starts_with(name));
        }
    }

    #[test]
    fn protocol_and_config_errors_use_the_fallback_provider() {
        let msg = spoken_llm_error(&LlmError::Protocol("bad".into()), "groq");
        assert!(msg.contains("Groq"), "{msg}");
        let msg = spoken_llm_error(&LlmError::Config("bad".into()), "ollama");
        assert!(
            msg.contains("Ollama") && msg.contains("emily doctor"),
            "{msg}"
        );
    }

    #[test]
    fn missing_key_points_at_setup() {
        let e = LlmError::Core(CoreError::MissingKey {
            id: "openai".into(),
            env: "OPENAI_API_KEY".into(),
        });
        let msg = spoken_llm_error(&e, "openai");
        assert!(
            msg.contains("OpenAI") && msg.contains("emily setup"),
            "{msg}"
        );
    }

    #[test]
    fn spoken_errors_never_leak_details() {
        let e = LlmError::Api {
            provider: "openai".into(),
            status: 500,
            message: "secret-url https://x".into(),
        };
        let msg = spoken_llm_error(&e, "openai");
        assert!(
            !msg.contains("secret") && !msg.contains("500") && !msg.contains("https"),
            "{msg}"
        );
    }

    #[test]
    fn cancelled_turns_are_silent() {
        assert_eq!(spoken_agent_error(&AgentError::Cancelled, "x"), None);
        assert!(spoken_agent_error(&AgentError::Tool("boom".into()), "x").is_some());
        let llm = AgentError::Llm(LlmError::Auth {
            provider: "groq".into(),
            status: 403,
        });
        assert!(
            spoken_agent_error(&llm, "x")
                .expect("message")
                .contains("Groq")
        );
    }

    #[test]
    fn fixed_notices_are_unique_and_name_the_fast_provider() {
        let notices = fixed_notices("deepseek");
        let unique: std::collections::HashSet<_> = notices.iter().collect();
        assert_eq!(unique.len(), notices.len());
        // The phrase people hit most comes first, so it is cached first.
        assert_eq!(notices[0], didnt_catch());
        assert!(notices.contains(&mic_permission()));
        assert!(
            notices
                .iter()
                .any(|n| n.contains("out of credit") && n.contains("DeepSeek"))
        );
        assert!(notices.iter().any(|n| n.contains("can't reach DeepSeek")));
        // Every notice is short: they are cached as audio.
        assert!(notices.iter().all(|n| n.len() < 140), "{notices:?}");
    }

    #[test]
    fn microphone_errors() {
        assert!(spoken_audio_error(&AudioError::PermissionDenied).contains(MIC_SETTINGS));
        assert_eq!(
            spoken_audio_error(&AudioError::PermissionDenied),
            mic_permission()
        );
        assert!(spoken_audio_error(&AudioError::NoInputDevice).contains("microphone"));
        assert!(spoken_audio_error(&AudioError::Device("x".into())).contains("microphone"));
    }

    #[test]
    fn task_announcements() {
        assert_eq!(
            say(Msg::TaskReady("chess program")),
            "Your chess program is ready."
        );
    }

    #[test]
    fn every_message_is_spoken_and_names_the_provider() {
        let p = "DeepSeek";
        let all = [
            Msg::Welcome,
            Msg::DidntCatch,
            Msg::StillWorking,
            Msg::MicPermission,
            Msg::NoMicrophone,
            Msg::MicTrouble,
            Msg::SttFailure,
            Msg::SttMissing,
            Msg::SttLoadFailed,
            Msg::Generic,
            Msg::MemoryTrouble,
            Msg::ToolFailed,
            Msg::KeychainTrouble,
        ];
        for msg in all {
            assert!(!say(msg).is_empty(), "{msg:?}");
        }
        for msg in [
            Msg::KeyRejected(p),
            Msg::OutOfCredit(p),
            Msg::RateLimited(p),
            Msg::ProviderDown(p),
            Msg::Unreachable(p),
            Msg::UnknownModel(p),
            Msg::Rejected(p),
            Msg::NetworkError(p),
            Msg::Confusing(p),
            Msg::BadSettings(p),
            Msg::NeedsKey(p),
        ] {
            assert!(say(msg).contains(p), "{msg:?}");
        }
    }
}
