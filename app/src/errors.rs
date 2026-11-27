//! Turning errors into short, friendly sentences that Javis can say aloud.
//!
//! These are pure functions so the wording is unit-tested. Details (status codes, URLs, paths)
//! go to the log, never into speech. Every sentence exists in each language of [`Lang`] (English
//! and Vietnamese); the language is the one the user last spoke.

use javis_agent::AgentError;
use javis_audio::AudioError;
use javis_core::CoreError;
use javis_llm::LlmError;

use crate::lang::{Lang, Localized};

/// A fixed sentence Javis can say. Provider names are display names (see [`provider_name`]).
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

/// The sentence for `msg` in `lang`.
pub fn say(lang: Lang, msg: Msg<'_>) -> String {
    match lang {
        Lang::En => english(msg),
        Lang::Vi => vietnamese(msg),
    }
}

fn english(msg: Msg<'_>) -> String {
    match msg {
        Msg::Welcome => "You're welcome.".into(),
        Msg::DidntCatch => "Sorry, I didn't catch that. Could you say it again?".into(),
        Msg::StillWorking => "Still working on it.".into(),
        Msg::MicPermission => "I can't hear the microphone. Please allow Javis in System Settings, Privacy and Security, Microphone.".into(),
        Msg::NoMicrophone => "I can't find a microphone.".into(),
        Msg::MicTrouble => "Sorry, I couldn't use the microphone.".into(),
        Msg::SttFailure => "Sorry, speech recognition failed.".into(),
        Msg::SttMissing => "I need a speech model. Run javis setup.".into(),
        Msg::SttLoadFailed => "I couldn't load the speech model. Run javis doctor.".into(),
        Msg::Generic => "Sorry, something went wrong.".into(),
        Msg::MemoryTrouble => "Sorry, I had trouble with my memory.".into(),
        Msg::ToolFailed => "Sorry, one of my tools failed.".into(),
        Msg::KeyRejected(p) => format!("Your {p} key was rejected. Run javis setup to fix it."),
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
        Msg::BadSettings(p) => format!("The {p} settings look wrong. Run javis doctor."),
        Msg::NeedsKey(p) => format!("I need an API key for {p}. Run javis setup."),
        Msg::KeychainTrouble => "I couldn't read your keychain. Run javis doctor.".into(),
        Msg::TaskReady(t) => format!("Your {t} is ready."),
        Msg::TaskUnfinished(t) => format!("Your {t} isn't finished."),
        Msg::TaskFailed(t) => format!("Sorry, I couldn't finish your {t}."),
    }
}

fn vietnamese(msg: Msg<'_>) -> String {
    match msg {
        Msg::Welcome => "Không có gì.".into(),
        Msg::DidntCatch => "Xin lỗi, tôi nghe không rõ. Bạn nói lại được không?".into(),
        Msg::StillWorking => "Tôi vẫn đang làm.".into(),
        Msg::MicPermission => "Tôi không nghe được micro. Hãy cho phép Javis trong Cài đặt hệ thống, Quyền riêng tư và Bảo mật, Micro.".into(),
        Msg::NoMicrophone => "Tôi không tìm thấy micro.".into(),
        Msg::MicTrouble => "Xin lỗi, tôi không dùng được micro.".into(),
        Msg::SttFailure => "Xin lỗi, nhận dạng giọng nói bị lỗi.".into(),
        Msg::SttMissing => "Tôi cần một mô hình nhận dạng giọng nói. Hãy chạy javis setup.".into(),
        Msg::SttLoadFailed => "Tôi không tải được mô hình nhận dạng giọng nói. Hãy chạy javis doctor.".into(),
        Msg::Generic => "Xin lỗi, đã có lỗi xảy ra.".into(),
        Msg::MemoryTrouble => "Xin lỗi, bộ nhớ của tôi đang gặp trục trặc.".into(),
        Msg::ToolFailed => "Xin lỗi, một công cụ của tôi đã bị lỗi.".into(),
        Msg::KeyRejected(p) => format!("Khóa {p} của bạn bị từ chối. Hãy chạy javis setup để sửa."),
        Msg::OutOfCredit(p) => format!("Tài khoản {p} của bạn đã hết tín dụng. Hãy nạp thêm."),
        Msg::RateLimited(p) => format!("{p} đang giới hạn tốc độ của tôi. Hãy thử lại sau giây lát."),
        Msg::ProviderDown(p) => format!("{p} đang gặp sự cố."),
        Msg::Unreachable(p) => {
            format!("Tôi không kết nối được với {p} lúc này. Hãy kiểm tra kết nối mạng.")
        }
        Msg::UnknownModel(p) => {
            format!("{p} không nhận ra mô hình đó. Hãy kiểm tra tên mô hình trong cấu hình.")
        }
        Msg::Rejected(p) => format!("{p} đã từ chối yêu cầu."),
        Msg::NetworkError(p) => format!("Tôi gặp lỗi mạng khi nói chuyện với {p}."),
        Msg::Confusing(p) => format!("Tôi nhận được phản hồi khó hiểu từ {p}."),
        Msg::BadSettings(p) => format!("Cài đặt {p} có vẻ sai. Hãy chạy javis doctor."),
        Msg::NeedsKey(p) => format!("Tôi cần khóa API cho {p}. Hãy chạy javis setup."),
        Msg::KeychainTrouble => "Tôi không đọc được chuỗi khóa của bạn. Hãy chạy javis doctor.".into(),
        // Task announcements are English only.
        Msg::TaskReady(_) | Msg::TaskUnfinished(_) | Msg::TaskFailed(_) => english(msg),
    }
}

/// The sentence in every language, for messages that are decided before the user speaks.
pub fn localized(msg: Msg<'_>) -> Localized {
    Localized::build(|lang| say(lang, msg))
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

/// The tray status line for a denied microphone (the tray is English only).
pub const MIC_PERMISSION_STATUS: &str =
    "Microphone access denied: allow Javis in System Settings, Privacy and Security, Microphone.";

/// Spoken (or printed) message for a failed model call. `fallback_provider` names the provider
/// when the error itself does not (network and protocol errors).
pub fn spoken_llm_error(err: &LlmError, fallback_provider: &str, lang: Lang) -> String {
    let named = |id: &str| provider_name(id);
    match err {
        LlmError::Auth { provider, .. } => say(lang, Msg::KeyRejected(&named(provider))),
        LlmError::Api {
            provider, status, ..
        } => {
            let p = named(provider);
            say(
                lang,
                match *status {
                    402 => Msg::OutOfCredit(&p),
                    429 => Msg::RateLimited(&p),
                    408 => Msg::Unreachable(&p),
                    500..=599 => Msg::ProviderDown(&p),
                    404 => Msg::UnknownModel(&p),
                    _ => Msg::Rejected(&p),
                },
            )
        }
        LlmError::Timeout { provider } => say(lang, Msg::Unreachable(&named(provider))),
        LlmError::Http(e) => {
            let p = named(fallback_provider);
            say(
                lang,
                if e.is_timeout() || e.is_connect() {
                    Msg::Unreachable(&p)
                } else {
                    Msg::NetworkError(&p)
                },
            )
        }
        LlmError::Protocol(_) => say(lang, Msg::Confusing(&named(fallback_provider))),
        LlmError::Config(_) => say(lang, Msg::BadSettings(&named(fallback_provider))),
        LlmError::Core(core) => spoken_core_error(core, fallback_provider, lang),
    }
}

/// Spoken message for a configuration or key problem.
pub fn spoken_core_error(err: &CoreError, provider: &str, lang: Lang) -> String {
    match err {
        CoreError::MissingKey { id, .. } => say(lang, Msg::NeedsKey(&provider_name(id))),
        CoreError::Keychain(_) => say(lang, Msg::KeychainTrouble),
        CoreError::ConfigParse { .. } | CoreError::Invalid(_) => {
            say(lang, Msg::BadSettings(&provider_name(provider)))
        }
        CoreError::Io { .. } | CoreError::NoHome => say(lang, Msg::Generic),
    }
}

/// Spoken message for a failed agent turn, or `None` when the user cancelled (stay silent).
pub fn spoken_agent_error(err: &AgentError, provider: &str, lang: Lang) -> Option<String> {
    Some(match err {
        AgentError::Cancelled => return None,
        AgentError::Llm(e) => spoken_llm_error(e, provider, lang),
        AgentError::Core(e) => spoken_core_error(e, provider, lang),
        AgentError::Memory(_) => say(lang, Msg::MemoryTrouble),
        AgentError::Tool(_) => say(lang, Msg::ToolFailed),
        AgentError::Io(_) => say(lang, Msg::Generic),
    })
}

/// Spoken message when the microphone cannot be used.
pub fn spoken_audio_error(err: &AudioError, lang: Lang) -> String {
    say(
        lang,
        match err {
            AudioError::PermissionDenied => Msg::MicPermission,
            AudioError::NoInputDevice => Msg::NoMicrophone,
            _ => Msg::MicTrouble,
        },
    )
}

/// Why the wake word cannot be used, as a short phrase for the tray ("microphone access
/// denied"). Details go to the log.
pub fn wake_unavailable(err: &javis_wake::WakeError) -> String {
    use javis_wake::WakeError;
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

/// Every fixed sentence Javis may have to say in a hurry, in each of `langs`, so the voice can
/// synthesise them at start-up and the first (and most stressful) words of an error are
/// instant. The first language's phrases come first (the most common ones first within each).
/// The messages that name the model provider are listed for `fast_provider`, the one used for
/// conversation.
pub fn fixed_notices(fast_provider: &str, langs: &[Lang]) -> Vec<String> {
    let p = provider_name(fast_provider);
    let mut notices = Vec::new();
    for &lang in langs {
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
        notices.extend(msgs.into_iter().map(|m| say(lang, m)));
    }
    let mut seen = std::collections::HashSet::new();
    notices.retain(|n| seen.insert(n.clone()));
    notices
}

#[cfg(test)]
mod tests {
    use super::*;

    fn didnt_catch() -> String {
        say(Lang::En, Msg::DidntCatch)
    }

    fn mic_permission() -> String {
        say(Lang::En, Msg::MicPermission)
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
        use javis_wake::WakeError;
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
        let msg = spoken_llm_error(&e, "deepseek", Lang::En);
        assert!(
            msg.contains("Anthropic") && msg.contains("rejected"),
            "{msg}"
        );
    }

    #[test]
    fn api_status_mapping() {
        assert_eq!(
            spoken_llm_error(&api(402), "x", Lang::En),
            "Your DeepSeek account is out of credit. Please top it up."
        );
        assert_eq!(
            spoken_llm_error(&api(429), "x", Lang::En),
            "DeepSeek is rate-limiting me. Try again in a moment."
        );
        for status in [500, 502, 503, 529, 599] {
            assert_eq!(
                spoken_llm_error(&api(status), "x", Lang::En),
                "DeepSeek is having problems right now.",
                "{status}"
            );
        }
        assert_eq!(
            spoken_llm_error(&api(408), "x", Lang::En),
            "I can't reach DeepSeek right now. Check your internet connection."
        );
        assert!(spoken_llm_error(&api(404), "x", Lang::En).contains("model"));
        assert!(spoken_llm_error(&api(400), "x", Lang::En).contains("rejected the request"));
        for status in [400, 402, 404, 429, 503] {
            assert!(spoken_llm_error(&api(status), "x", Lang::En).contains("DeepSeek"));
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
            spoken_llm_error(&LlmError::Http(refused), "openrouter", Lang::En),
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
            spoken_llm_error(&LlmError::Http(slow), "deepseek", Lang::En),
            "I can't reach DeepSeek right now. Check your internet connection."
        );
    }

    #[test]
    fn timeouts_say_the_provider_cannot_be_reached() {
        let e = LlmError::Timeout {
            provider: "deepseek".into(),
        };
        assert_eq!(
            spoken_llm_error(&e, "x", Lang::En),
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
            spoken_llm_error(&e, "x", Lang::En),
            "Your OpenRouter key was rejected. Run javis setup to fix it."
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
            assert!(spoken_llm_error(&err, "x", Lang::En).starts_with(name));
        }
    }

    #[test]
    fn protocol_and_config_errors_use_the_fallback_provider() {
        let msg = spoken_llm_error(&LlmError::Protocol("bad".into()), "groq", Lang::En);
        assert!(msg.contains("Groq"), "{msg}");
        let msg = spoken_llm_error(&LlmError::Config("bad".into()), "ollama", Lang::En);
        assert!(
            msg.contains("Ollama") && msg.contains("javis doctor"),
            "{msg}"
        );
    }

    #[test]
    fn missing_key_points_at_setup() {
        let e = LlmError::Core(CoreError::MissingKey {
            id: "openai".into(),
            env: "OPENAI_API_KEY".into(),
        });
        let msg = spoken_llm_error(&e, "openai", Lang::En);
        assert!(
            msg.contains("OpenAI") && msg.contains("javis setup"),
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
        let msg = spoken_llm_error(&e, "openai", Lang::En);
        assert!(
            !msg.contains("secret") && !msg.contains("500") && !msg.contains("https"),
            "{msg}"
        );
    }

    #[test]
    fn cancelled_turns_are_silent() {
        assert_eq!(
            spoken_agent_error(&AgentError::Cancelled, "x", Lang::En),
            None
        );
        assert!(spoken_agent_error(&AgentError::Tool("boom".into()), "x", Lang::En).is_some());
        let llm = AgentError::Llm(LlmError::Auth {
            provider: "groq".into(),
            status: 403,
        });
        assert!(
            spoken_agent_error(&llm, "x", Lang::En)
                .expect("message")
                .contains("Groq")
        );
    }

    #[test]
    fn fixed_notices_are_unique_and_name_the_fast_provider() {
        let notices = fixed_notices("deepseek", &[Lang::En]);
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
        assert!(
            spoken_audio_error(&AudioError::PermissionDenied, Lang::En).contains("System Settings")
        );
        assert_eq!(
            spoken_audio_error(&AudioError::PermissionDenied, Lang::En),
            mic_permission()
        );
        assert!(spoken_audio_error(&AudioError::NoInputDevice, Lang::En).contains("microphone"));
        assert!(
            spoken_audio_error(&AudioError::Device("x".into()), Lang::En).contains("microphone")
        );
    }

    #[test]
    fn task_announcements_are_english_only() {
        assert_eq!(
            say(Lang::En, Msg::TaskReady("chess program")),
            "Your chess program is ready."
        );
        assert_eq!(
            say(Lang::Vi, Msg::TaskFailed("report")),
            say(Lang::En, Msg::TaskFailed("report"))
        );
    }

    #[test]
    fn vietnamese_phrases_have_full_diacritics() {
        assert_eq!(say(Lang::Vi, Msg::Welcome), "Không có gì.");
        assert_eq!(
            say(Lang::Vi, Msg::DidntCatch),
            "Xin lỗi, tôi nghe không rõ. Bạn nói lại được không?"
        );
        assert_eq!(say(Lang::Vi, Msg::StillWorking), "Tôi vẫn đang làm.");
        assert!(say(Lang::Vi, Msg::MicPermission).contains("Cài đặt hệ thống"));
    }

    #[test]
    fn every_message_exists_in_every_language_and_differs_from_english() {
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
            Msg::KeychainTrouble,
        ];
        for msg in all {
            let en = say(Lang::En, msg);
            let vi = say(Lang::Vi, msg);
            assert!(!en.is_empty() && !vi.is_empty());
            assert_ne!(en, vi, "{msg:?} is not translated");
            if matches!(
                msg,
                Msg::KeyRejected(_)
                    | Msg::OutOfCredit(_)
                    | Msg::RateLimited(_)
                    | Msg::ProviderDown(_)
                    | Msg::Unreachable(_)
                    | Msg::UnknownModel(_)
                    | Msg::Rejected(_)
                    | Msg::NetworkError(_)
                    | Msg::Confusing(_)
                    | Msg::BadSettings(_)
                    | Msg::NeedsKey(_)
            ) {
                assert!(vi.contains(p), "{vi}");
            }
        }
    }

    #[test]
    fn errors_follow_the_language() {
        let vi = spoken_llm_error(&api(429), "x", Lang::Vi);
        assert_eq!(
            vi,
            "DeepSeek đang giới hạn tốc độ của tôi. Hãy thử lại sau giây lát."
        );
        assert_eq!(
            spoken_audio_error(&AudioError::NoInputDevice, Lang::Vi),
            "Tôi không tìm thấy micro."
        );
        assert_eq!(
            spoken_agent_error(&AgentError::Tool("x".into()), "x", Lang::Vi).as_deref(),
            Some("Xin lỗi, một công cụ của tôi đã bị lỗi.")
        );
    }

    #[test]
    fn fixed_notices_cover_each_language_english_first() {
        let notices = fixed_notices("deepseek", &[Lang::En, Lang::Vi]);
        let unique: std::collections::HashSet<_> = notices.iter().collect();
        assert_eq!(unique.len(), notices.len());
        assert_eq!(notices[0], say(Lang::En, Msg::DidntCatch));
        let first_vi = notices
            .iter()
            .position(|n| *n == say(Lang::Vi, Msg::DidntCatch))
            .expect("vietnamese phrases are listed");
        assert!(first_vi >= fixed_notices("deepseek", &[Lang::En]).len());
        assert!(notices.contains(&say(Lang::En, Msg::Welcome)));
        assert!(notices.contains(&say(Lang::Vi, Msg::StillWorking)));
        assert!(
            notices.iter().all(|n| n.chars().count() < 140),
            "{notices:?}"
        );
    }

    #[test]
    fn a_localized_message_renders_for_every_language() {
        let l = localized(Msg::SttMissing);
        assert_eq!(l.get(Lang::En), say(Lang::En, Msg::SttMissing));
        assert_eq!(l.get(Lang::Vi), say(Lang::Vi, Msg::SttMissing));
    }
}
