//! `emily doctor`: health checks with a clear verdict and a fix hint for every failure.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use emily_audio::{Capture, CaptureOptions};
use emily_core::Config;
use emily_core::config::{AssistantMode, ProviderConfig, SearchProvider, TtsBackend};
use emily_core::secrets::{self, SecretSource};
use emily_llm::{ChatRequest, LlmError, Message};

use super::Ctx;
use crate::errors::provider_name;
use crate::runtime::{memory_dir, open_player};

/// How long the model test request may take.
const LLM_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the microphone is open during the signal check.
const MIC_PROBE: Duration = Duration::from_millis(300);

/// Outcome of one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Works.
    Pass,
    /// Broken: counts against the exit code.
    Fail,
    /// Informational only (optional features).
    Info,
    /// Not run because a prerequisite failed.
    Skip,
}

/// One line of the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// What was checked.
    pub name: String,
    /// Outcome.
    pub status: Status,
    /// Details (path, latency, error).
    pub detail: String,
    /// How to fix it, for failures.
    pub hint: Option<String>,
}

impl Check {
    fn pass(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            status: Status::Pass,
            detail: detail.into(),
            hint: None,
        }
    }

    fn fail(name: impl Into<String>, detail: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            status: Status::Fail,
            detail: detail.into(),
            hint: Some(hint.into()),
        }
    }

    fn info(name: impl Into<String>, detail: impl Into<String>, hint: Option<String>) -> Self {
        Self {
            name: name.into(),
            status: Status::Info,
            detail: detail.into(),
            hint,
        }
    }

    fn skip(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            status: Status::Skip,
            detail: detail.into(),
            hint: None,
        }
    }
}

/// Format a check for the terminal.
pub fn render(check: &Check) -> String {
    let mark = match check.status {
        Status::Pass => "✓",
        Status::Fail => "✗",
        Status::Info => "i",
        Status::Skip => "-",
    };
    let mut line = format!("{mark} {}", check.name);
    if !check.detail.is_empty() {
        line.push_str(": ");
        line.push_str(&check.detail);
    }
    if let Some(hint) = &check.hint {
        line.push_str("\n    ");
        line.push_str(if check.status == Status::Fail {
            "fix: "
        } else {
            "tip: "
        });
        line.push_str(hint);
    }
    line
}

fn emit(check: Check, all: &mut Vec<Check>) {
    println!("{}", render(&check));
    all.push(check);
}

/// Where to allow the microphone, in the words of the system.
#[cfg(target_os = "macos")]
const SETTINGS_MIC: &str = "System Settings > Privacy & Security > Microphone";
/// Where to choose the sound output, in the words of the system.
#[cfg(target_os = "macos")]
const SETTINGS_SOUND: &str = "System Settings > Sound > Output";
/// Where to allow the microphone, in the words of the system.
#[cfg(not(target_os = "macos"))]
const SETTINGS_MIC: &str = "Settings > Privacy & security > Microphone";
/// Where to choose the sound output, in the words of the system.
#[cfg(not(target_os = "macos"))]
const SETTINGS_SOUND: &str = "Settings > System > Sound > Output";

/// Run every check, printing as it goes. Returns `true` when nothing failed.
pub async fn run(ctx: &Ctx) -> Result<bool> {
    let mut all = Vec::new();
    println!("Emily doctor ({})\n", ctx.config_path.display());
    // First: on a processor that is too old, chat and voice do not start at all.
    #[cfg(all(windows, target_arch = "x86_64"))]
    emit(check_cpu(&crate::cpu::missing_here()), &mut all);

    let cfg = match ctx.load_config() {
        Ok(cfg) => {
            emit(
                Check::pass("config", ctx.config_path.display().to_string()),
                &mut all,
            );
            cfg
        }
        Err(e) => {
            emit(
                Check::fail(
                    "config",
                    format!("{e:#}"),
                    format!(
                        "fix the TOML (`emily config edit`): {}",
                        ctx.config_path.display()
                    ),
                ),
                &mut all,
            );
            println!("\nStopping: nothing else can be checked until the config loads.");
            return Ok(false);
        }
    };

    let models_dir = emily_core::paths::models_dir()?;
    let keys_ok = check_provider_keys(&cfg, &mut all);
    emit(check_model_request(&cfg, keys_ok).await, &mut all);
    emit(check_stt_model(&cfg, &models_dir), &mut all);
    emit(check_tts(&cfg, &models_dir), &mut all);
    emit(check_wake_word(&cfg, &models_dir), &mut all);
    emit(check_microphone(&cfg).await, &mut all);
    emit(check_output(&cfg).await, &mut all);
    emit(check_mcp(&cfg).await, &mut all);
    emit(
        check_dir_writable("workspace", &cfg.workspace_dir()),
        &mut all,
    );
    match memory_dir() {
        Ok(dir) => emit(check_dir_writable("memory folder", &dir), &mut all),
        Err(e) => emit(
            Check::fail("memory folder", format!("{e:#}"), "set HOME"),
            &mut all,
        ),
    }
    #[cfg(target_os = "macos")]
    emit(check_say(), &mut all);
    emit(check_search_key(&cfg), &mut all);
    emit(check_finnhub(), &mut all);

    let failed = all.iter().filter(|c| c.status == Status::Fail).count();
    println!();
    if failed == 0 {
        println!("All checks passed.");
    } else {
        println!(
            "{failed} check{} failed.",
            if failed == 1 { "" } else { "s" }
        );
    }
    Ok(failed == 0)
}

/// Is the processor new enough for the speech engine (Windows on x86-64, see `cpu.rs`)?
/// `missing` names the features it lacks.
#[cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]
fn check_cpu(missing: &[&str]) -> Check {
    match crate::cpu::message(missing) {
        None => Check::pass(
            "processor",
            "has AVX2, FMA, F16C and BMI2 for the speech engine",
        ),
        Some(text) => Check::fail(
            "processor",
            text,
            "Emily's chat and voice cannot run on this PC; they need a newer processor",
        ),
    }
}

/// The model/provider pairs the config uses, with the roles that share each provider.
fn provider_roles(cfg: &Config) -> Vec<(String, Vec<&'static str>)> {
    let roles = [
        (
            "fast",
            cfg.llm
                .profile(&cfg.llm.fast_profile)
                .ok()
                .map(|p| p.provider.clone()),
        ),
        (
            "smart",
            cfg.llm
                .profile(&cfg.llm.smart_profile)
                .ok()
                .map(|p| p.provider.clone()),
        ),
        (
            "memory",
            cfg.llm
                .profile(&cfg.memory.extract_profile)
                .ok()
                .map(|p| p.provider.clone()),
        ),
    ];
    let mut grouped: Vec<(String, Vec<&'static str>)> = Vec::new();
    for (role, provider) in roles {
        let Some(provider) = provider else { continue };
        if role == "memory" && !(cfg.memory.enabled && cfg.memory.auto_extract) {
            continue;
        }
        match grouped.iter_mut().find(|(p, _)| *p == provider) {
            Some((_, rs)) => rs.push(role),
            None => grouped.push((provider, vec![role])),
        }
    }
    grouped
}

/// The state of the API key a provider needs.
fn key_status(provider: &ProviderConfig) -> Option<(String, SecretSource)> {
    let key_id = provider.key_id.as_deref()?;
    Some((
        key_id.to_owned(),
        secrets::source(key_id, provider.key_env.as_deref()),
    ))
}

/// One check per provider the config uses, without printing; the flag says the provider
/// serves the fast role.
fn provider_key_checks(cfg: &Config) -> Vec<(Check, bool)> {
    let mut out = Vec::new();
    for (provider_id, roles) in provider_roles(cfg) {
        let name = format!(
            "API key: {} ({})",
            provider_name(&provider_id),
            roles.join(", ")
        );
        let check = match cfg.llm.resolve_provider(&provider_id) {
            Err(e) => Check::fail(
                name,
                e.to_string(),
                "fix `provider` in [llm.profiles] (`emily config edit`)",
            ),
            Ok(p) => match key_status(&p) {
                None => Check::pass(name, "no key needed"),
                Some((_, SecretSource::Env)) => Check::pass(
                    name,
                    format!("from ${}", p.key_env.as_deref().unwrap_or("env")),
                ),
                Some((_, SecretSource::Keychain)) => Check::pass(name, "stored in the Keychain"),
                Some((id, SecretSource::Missing)) => Check::fail(
                    name,
                    "missing",
                    format!(
                        "run `emily keys set {id}` (or export {})",
                        p.key_env.as_deref().unwrap_or("the key")
                    ),
                ),
            },
        };
        out.push((check, roles.contains(&"fast")));
    }
    out
}

fn check_provider_keys(cfg: &Config, all: &mut Vec<Check>) -> bool {
    let mut fast_ok = true;
    for (check, fast) in provider_key_checks(cfg) {
        if check.status == Status::Fail && fast {
            fast_ok = false;
        }
        emit(check, all);
    }
    fast_ok
}

/// The checks that need no microphone, speaker or network: keys, models, folders. The menu's
/// "Something wrong?" runs these (the full `emily doctor` also makes a paid model request).
pub fn quick_checks(cfg: &Config) -> Vec<Check> {
    let mut all: Vec<Check> = provider_key_checks(cfg)
        .into_iter()
        .map(|(c, _)| c)
        .collect();
    if let Ok(models_dir) = emily_core::paths::models_dir() {
        all.push(check_stt_model(cfg, &models_dir));
        all.push(check_tts(cfg, &models_dir));
        all.push(check_wake_word(cfg, &models_dir));
    }
    all.push(check_dir_writable("workspace", &cfg.workspace_dir()));
    all
}

/// Where to fix a failed check, in words for someone who never opens a terminal.
fn friendly_fix(check: &Check) -> &'static str {
    let name = check.name.as_str();
    if name.starts_with("API key") {
        "Open Settings > My brain and add the key."
    } else if name.starts_with("workspace") {
        "Open Settings > General and choose another workspace folder."
    } else {
        // Models and voices come from Setup.
        "Open Settings > This computer > Run Setup again."
    }
}

/// The one most important problem, for a notification (which is cut at a couple of hundred
/// letters): the first thing Emily already knows about, else the first failed check. When
/// there is nothing wrong it is the same "No problems found" line as [`report`].
pub fn headline(checks: &[Check], known: &[String]) -> String {
    match known.first() {
        Some(first) => first.clone(),
        None => report(checks, &[]),
    }
}

/// What the "Something wrong?" menu item says: the problems Emily already knows about (the
/// wake word is down, setup is unfinished), then the first failed check and how to fix it.
/// Plain words, no commands.
pub fn report(checks: &[Check], known: &[String]) -> String {
    let failed: Vec<&Check> = checks.iter().filter(|c| c.status == Status::Fail).collect();
    let mut parts: Vec<String> = known.to_vec();
    if let Some(first) = failed.first() {
        let more = if failed.len() > 1 {
            format!(" (and {} more)", failed.len() - 1)
        } else {
            String::new()
        };
        parts.push(format!(
            "Problem: {}{more}. {}",
            first.name,
            friendly_fix(first)
        ));
    }
    if parts.is_empty() {
        "No problems found. The log folder is open if you need it.".to_owned()
    } else {
        parts.join(" ")
    }
}

async fn check_model_request(cfg: &Config, keys_ok: bool) -> Check {
    let name = "language model request";
    if !keys_ok {
        return Check::skip(name, "skipped: the fast provider has no key");
    }
    let profile = match cfg.llm.profile(&cfg.llm.fast_profile) {
        Ok(p) => p,
        Err(e) => return Check::fail(name, e.to_string(), "define the profile in [llm.profiles]"),
    };
    let provider = match emily_llm::provider_from_config(&cfg.llm, &profile.provider) {
        Ok(p) => p,
        Err(e) => {
            return Check::fail(
                name,
                e.to_string(),
                "run `emily keys set <provider>` or fix [llm.providers]",
            );
        }
    };
    let request = ChatRequest {
        core_tools: 0,
        tool_choice: emily_llm::ToolChoice::Auto,
        model: profile.model.clone(),
        system: String::new(),
        messages: vec![Message::user_text("Reply with one word: OK")],
        tools: Vec::new(),
        max_tokens: 1,
        temperature: None,
        reasoning_effort: None,
    };
    let started = Instant::now();
    let label = format!("{} / {}", provider_name(&profile.provider), profile.model);
    match tokio::time::timeout(LLM_TIMEOUT, emily_llm::complete(&*provider, request)).await {
        Ok(Ok(_)) => Check::pass(
            name,
            format!("{label} answered in {} ms", started.elapsed().as_millis()),
        ),
        Ok(Err(e)) => {
            let hint = match &e {
                LlmError::Auth { provider, .. } => {
                    format!("run `emily keys set {provider}` with a valid key")
                }
                LlmError::Http(_) => {
                    "check your internet connection (or the base_url / Ollama server)".to_owned()
                }
                LlmError::Api { status: 404, .. } => {
                    "the model name is probably wrong: edit `model` in [llm.profiles.fast]"
                        .to_owned()
                }
                _ => "see the message above; `emily -v ask hi` shows more".to_owned(),
            };
            Check::fail(name, format!("{label}: {e}"), hint)
        }
        Err(_) => Check::fail(
            name,
            format!("{label}: no answer within {}s", LLM_TIMEOUT.as_secs()),
            "check your internet connection or try another provider",
        ),
    }
}

/// Is the configured speech model present (and, for catalog models, complete)?
pub fn check_stt_model(cfg: &Config, models_dir: &Path) -> Check {
    let name = "speech model";
    let path = emily_stt::models::resolve_path(&cfg.stt.model, models_dir);
    let fix = match emily_stt::models::find(&cfg.stt.model) {
        Some(info) => format!("run `emily models download {}`", info.id),
        None => format!(
            "put a ggml model at {} or pick a catalog id with `emily models list`",
            path.display()
        ),
    };
    match std::fs::metadata(&path) {
        Err(_) => Check::fail(name, format!("{} not found", path.display()), fix),
        Ok(meta) => match emily_stt::models::find(&cfg.stt.model) {
            Some(info) if meta.len() != info.size_bytes => Check::fail(
                name,
                format!(
                    "{} is {} bytes, expected {} (incomplete download?)",
                    path.display(),
                    meta.len(),
                    info.size_bytes
                ),
                fix,
            ),
            _ if meta.len() == 0 => Check::fail(name, format!("{} is empty", path.display()), fix),
            _ => Check::pass(
                name,
                format!(
                    "{} ({})",
                    cfg.stt.model,
                    super::models::human_size(meta.len())
                ),
            ),
        },
    }
}

/// Is the configured voice usable?
pub fn check_tts(cfg: &Config, models_dir: &Path) -> Check {
    let name = "voice";
    match cfg.tts.backend {
        TtsBackend::Kokoro => {
            let dir = emily_tts::models::resolve_dir(&cfg.tts.kokoro_model, models_dir);
            let info = emily_tts::models::find(&cfg.tts.kokoro_model)
                .unwrap_or_else(|| emily_tts::models::infer(&dir));
            let missing = emily_tts::models::missing_files(info, &dir);
            if missing.is_empty() {
                Check::pass(name, format!("Kokoro {} ({})", info.id, cfg.tts.voice))
            } else {
                Check::fail(
                    name,
                    format!(
                        "Kokoro files missing in {}: {}",
                        dir.display(),
                        missing.join(", ")
                    ),
                    format!(
                        "run `emily models download {}` (or set tts.backend = \"system\")",
                        info.id
                    ),
                )
            }
        }
        TtsBackend::System => system_voice_check(name),
        TtsBackend::Voicevox => {
            let missing = emily_tts::voicevox::install::missing_files(
                &emily_tts::voicevox::install::dir(models_dir),
            );
            if missing.is_empty() {
                Check::pass(name, format!("VOICEVOX ({})", cfg.tts.voice))
            } else {
                Check::fail(
                    name,
                    format!("VOICEVOX files missing: {}", missing.join(", ")),
                    "run `emily models download voicevox` (or set tts.backend = \"system\")",
                )
            }
        }
        TtsBackend::Openai => match secrets::source("openai", None) {
            SecretSource::Missing => Check::fail(
                name,
                "OpenAI TTS needs an `openai` key",
                "run `emily keys set openai`",
            ),
            _ => Check::pass(name, format!("OpenAI {}", cfg.tts.openai_model)),
        },
    }
}

/// Is the wake word ready (or not needed)? A missing model is not a failure: Emily fetches it
/// by itself when it starts in wake mode, and works in click mode until then.
pub fn check_wake_word(cfg: &Config, models_dir: &Path) -> Check {
    let name = "wake word";
    let mode = cfg.assistant.mode;
    if mode != AssistantMode::Wake {
        return Check::info(
            name,
            format!("not used in {mode:?} mode").to_lowercase(),
            None,
        );
    }
    let id = emily_wake::models::KWS_EN;
    let dir = emily_wake::models::resolve_dir(id, models_dir);
    let missing = emily_wake::models::find(id)
        .map(|info| emily_wake::models::missing_files(info, &dir))
        .unwrap_or_default();
    if missing.is_empty() {
        Check::pass(name, format!("\"{}\" ({id})", cfg.assistant.wake_phrase))
    } else {
        Check::info(
            name,
            format!("model missing in {}", dir.display()),
            Some(format!(
                "it downloads by itself on the next start, or run `emily models download {id}`"
            )),
        )
    }
}

async fn check_microphone(cfg: &Config) -> Check {
    let name = "microphone";
    let opts = CaptureOptions {
        device: Some(cfg.audio.input_device.clone()).filter(|d| !d.trim().is_empty()),
        max_duration: Duration::from_secs(2),
        end_silence: Duration::from_millis(u64::from(cfg.audio.end_silence_ms)),
        min_speech: Duration::from_millis(u64::from(cfg.audio.min_speech_ms)),
        pause_after: None,
        voice: None,
    };
    let probe = tokio::task::spawn_blocking(move || -> Result<f32, emily_audio::AudioError> {
        let (capture, _events) = Capture::start(opts)?;
        std::thread::sleep(MIC_PROBE);
        let utterance = capture.finish()?;
        Ok(utterance
            .samples
            .iter()
            .fold(0.0f32, |peak, s| peak.max(s.abs())))
    })
    .await;
    match probe {
        Ok(Ok(peak)) if peak > 0.0 => {
            Check::pass(name, format!("receiving audio (peak {peak:.3})"))
        }
        Ok(Ok(_)) => Check::fail(
            name,
            "the microphone delivers only silence",
            format!(
                "allow microphone access for your terminal or Emily in {SETTINGS_MIC}, then run again"
            ),
        ),
        Ok(Err(e)) => Check::fail(
            name,
            e.to_string(),
            format!("{SETTINGS_MIC}, or choose `audio.input_device`"),
        ),
        Err(e) => Check::fail(
            name,
            format!("probe failed: {e}"),
            "run again with `emily -v doctor`",
        ),
    }
}

async fn check_output(cfg: &Config) -> Check {
    let name = "audio output";
    match open_player(cfg).await {
        Ok(_) => Check::pass(
            name,
            if cfg.audio.output_device.is_empty() {
                "default device".to_owned()
            } else {
                cfg.audio.output_device.clone()
            },
        ),
        Err(e) => Check::fail(
            name,
            format!("{e:#}"),
            format!("check {SETTINGS_SOUND}, or `audio.output_device`"),
        ),
    }
}

async fn check_mcp(cfg: &Config) -> Check {
    let name = "MCP servers";
    let enabled: Vec<&str> = cfg
        .mcp
        .servers
        .iter()
        .filter(|s| s.enabled)
        .map(|s| s.name.as_str())
        .collect();
    if enabled.is_empty() {
        return Check::info(name, "none configured", None);
    }
    let mut registry = emily_agent::ToolRegistry::new();
    let handles = emily_agent::mcp::register_servers(&cfg.mcp, &mut registry).await;
    let connected: Vec<&str> = handles.servers().collect();
    let failed: Vec<&&str> = enabled.iter().filter(|n| !connected.contains(n)).collect();
    let check = if failed.is_empty() {
        Check::pass(
            name,
            format!("{} connected, {} tools", connected.len(), registry.len()),
        )
    } else {
        let names = failed
            .iter()
            .map(|n| (**n).to_owned())
            .collect::<Vec<_>>()
            .join(", ");
        Check::fail(
            name,
            format!("could not connect: {names}"),
            "check `command`/`url` in [[mcp.servers]]; `emily -v doctor` logs the reason",
        )
    };
    handles.shutdown().await;
    check
}

/// Can files be created in `dir` (creating it if needed)?
pub fn check_dir_writable(name: &str, dir: &Path) -> Check {
    let probe = dir.join(format!(".emily-write-test-{}", std::process::id()));
    let result = std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&probe, b"ok"))
        .and_then(|()| std::fs::remove_file(&probe));
    match result {
        Ok(()) => Check::pass(name, dir.display().to_string()),
        Err(e) => Check::fail(
            name,
            format!("{}: {e}", dir.display()),
            "check the folder's permissions or change it in the config",
        ),
    }
}

/// The system voice: `say` on macOS, SAPI through PowerShell on Windows.
#[cfg(target_os = "macos")]
fn system_voice_check(name: &str) -> Check {
    if Path::new("/usr/bin/say").exists() {
        Check::pass(name, "macOS system voice (`say`)")
    } else {
        Check::fail(
            name,
            "/usr/bin/say not found",
            "use tts.backend = \"kokoro\"",
        )
    }
}

/// The system voice on Windows speaks through PowerShell and `System.Speech`.
#[cfg(windows)]
fn system_voice_check(name: &str) -> Check {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let powershell = Path::new(&root)
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    if powershell.is_file() {
        Check::pass(name, "Windows system voice (SAPI through PowerShell)")
    } else {
        Check::fail(
            name,
            format!("{} not found", powershell.display()),
            "use tts.backend = \"kokoro\"",
        )
    }
}

/// `say` is a macOS command; Windows has no counterpart to check.
#[cfg(target_os = "macos")]
fn check_say() -> Check {
    if Path::new("/usr/bin/say").exists() {
        Check::pass("`say` command", "available (system voice and fallback)")
    } else {
        Check::fail(
            "`say` command",
            "/usr/bin/say not found",
            "Emily's spoken setup hints need macOS `say`",
        )
    }
}

fn check_search_key(cfg: &Config) -> Check {
    let (name, id) = match cfg.tools.web_search {
        SearchProvider::None => {
            return Check::info(
                "web search",
                "disabled",
                Some("`emily setup` can enable DuckDuckGo, Tavily or Brave search".into()),
            );
        }
        SearchProvider::DuckDuckGo => {
            return Check::pass("web search (DuckDuckGo)", "free, no key needed");
        }
        SearchProvider::Tavily => ("web search (Tavily)", "tavily"),
        SearchProvider::Brave => ("web search (Brave)", "brave"),
    };
    match secrets::source(id, None) {
        SecretSource::Missing => Check::fail(name, "no key", format!("run `emily keys set {id}`")),
        _ => Check::pass(name, "key found"),
    }
}

/// Finnhub is optional: stock prices work without it, but Yahoo rate-limits keyless requests.
fn check_finnhub() -> Check {
    let name = "stock prices (Finnhub key)";
    match secrets::source("finnhub", None) {
        SecretSource::Missing => Check::info(
            name,
            "not set (optional)",
            Some(
                "get a free key at https://finnhub.io/register, then run `emily keys set finnhub`"
                    .into(),
            ),
        ),
        _ => Check::info(name, "key found", None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_names_known_problems_and_the_first_failed_check_in_plain_words() {
        let ok = [Check::pass("config", "x")];
        assert!(report(&ok, &[]).starts_with("No problems found"));
        let bad = [
            Check::pass("config", "x"),
            Check::fail("speech model", "missing", "run `emily models download x`"),
            Check::fail("workspace", "read-only", "check permissions"),
        ];
        let text = report(&bad, &["Wake word off: no microphone found.".to_owned()]);
        assert!(text.starts_with("Wake word off: no microphone found. Problem: speech model"));
        assert!(text.contains("(and 1 more)") && text.contains("Run Setup again"));
        assert!(!text.contains("emily models"), "no commands: {text}");
        let key = [Check::fail(
            "API key: X (fast)",
            "missing",
            "run `emily keys`",
        )];
        assert!(report(&key, &[]).contains("Settings > My brain"));
        assert!(report(&ok, &["Setup needed: a key".to_owned()]).starts_with("Setup needed"));
        // A notification carries one problem: the known one first, else the failed check.
        let known = ["Wake word is off.".to_owned()];
        assert_eq!(headline(&bad, &known), "Wake word is off.");
        assert!(headline(&bad, &[]).starts_with("Problem: speech model"));
        assert!(headline(&ok, &[]).starts_with("No problems found"));
    }

    #[test]
    fn rendering_marks_and_hints() {
        let pass = render(&Check::pass("config", "/x/config.toml"));
        assert_eq!(pass, "✓ config: /x/config.toml");
        let fail = render(&Check::fail(
            "speech model",
            "missing",
            "run `emily models download x`",
        ));
        assert!(fail.starts_with("✗ speech model: missing"));
        assert!(fail.contains("\n    fix: run `emily models download x`"));
        let info = render(&Check::info(
            "stock prices",
            "not set",
            Some("get a key".into()),
        ));
        assert!(info.starts_with("i stock prices") && info.contains("tip: get a key"));
        assert!(render(&Check::skip("model request", "skipped")).starts_with("- "));
    }

    #[test]
    fn the_wake_word_is_informational_and_only_needed_in_wake_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        let missing = check_wake_word(&cfg, dir.path());
        assert_eq!(
            missing.status,
            Status::Info,
            "a missing model downloads itself"
        );
        assert!(
            missing
                .hint
                .expect("hint")
                .contains("emily models download kws-en")
        );

        cfg.assistant.mode = AssistantMode::Click;
        let click = check_wake_word(&cfg, dir.path());
        assert_eq!(click.status, Status::Info);
        assert!(click.detail.contains("click"), "{}", click.detail);
        assert!(click.hint.is_none());

        cfg.assistant.mode = AssistantMode::Wake;
        let model = dir.path().join("kws-en");
        std::fs::create_dir_all(&model).expect("mkdir");
        for file in [
            "tokens.txt",
            "encoder-x.onnx",
            "decoder-x.onnx",
            "joiner-x.onnx",
        ] {
            std::fs::write(model.join(file), b"x").expect("write");
        }
        let ready = check_wake_word(&cfg, dir.path());
        assert_eq!(ready.status, Status::Pass);
        assert!(ready.detail.contains("hey emily"));
    }

    #[test]
    fn missing_speech_model_fails_with_download_hint() {
        let dir = tempfile::tempdir().expect("tempdir");
        let check = check_stt_model(&Config::default(), dir.path());
        assert_eq!(check.status, Status::Fail);
        assert!(
            check
                .hint
                .expect("hint")
                .contains("emily models download large-v3-turbo-q5_0")
        );
    }

    #[test]
    fn truncated_speech_model_is_reported_as_incomplete() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = Config::default();
        let info = emily_stt::models::find(&cfg.stt.model).expect("catalog");
        std::fs::write(dir.path().join(info.file), b"short").expect("write");
        let check = check_stt_model(&cfg, dir.path());
        assert_eq!(check.status, Status::Fail);
        assert!(check.detail.contains("incomplete"), "{}", check.detail);
    }

    #[test]
    fn custom_speech_model_path_only_needs_to_exist() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("custom.bin");
        std::fs::write(&file, b"data").expect("write");
        let mut cfg = Config::default();
        cfg.stt.model = file.display().to_string();
        assert_eq!(check_stt_model(&cfg, dir.path()).status, Status::Pass);
    }

    #[test]
    fn kokoro_check_lists_missing_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let check = check_tts(&Config::default(), dir.path());
        assert_eq!(check.status, Status::Fail);
        // model.onnx, or model.int8.onnx where the int8 model is the default (x86-64).
        assert!(check.detail.contains(".onnx"), "{}", check.detail);
        let want = format!(
            "emily models download {}",
            emily_core::config::default_kokoro_model()
        );
        assert!(check.hint.expect("hint").contains(&want));
    }

    #[test]
    fn writable_directory_check() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ok = check_dir_writable("workspace", &dir.path().join("new").join("sub"));
        assert_eq!(ok.status, Status::Pass);
        let file = dir.path().join("a-file");
        std::fs::write(&file, b"x").expect("write");
        let bad = check_dir_writable("workspace", &file.join("impossible"));
        assert_eq!(bad.status, Status::Fail);
    }

    #[test]
    fn providers_are_grouped_by_role() {
        let cfg = Config::default();
        // fast, smart and memory all use deepseek by default.
        let grouped = provider_roles(&cfg);
        assert_eq!(grouped.len(), 1);
        assert_eq!(grouped[0].0, "deepseek");
        assert_eq!(grouped[0].1, vec!["fast", "smart", "memory"]);

        let mut cfg = Config::default();
        cfg.memory.auto_extract = false;
        assert_eq!(provider_roles(&cfg)[0].1, vec!["fast", "smart"]);
    }

    #[test]
    fn an_old_processor_fails_the_processor_check_and_says_why() {
        let ok = check_cpu(&[]);
        assert_eq!(ok.status, Status::Pass);
        let old = check_cpu(&["AVX2", "FMA"]);
        assert_eq!(old.status, Status::Fail);
        assert!(old.detail.contains("too old"), "{}", old.detail);
        assert!(old.detail.ends_with("lacks: AVX2, FMA."), "{}", old.detail);
        assert!(old.hint.is_some());
    }

    #[test]
    fn finnhub_is_informational_never_a_failure() {
        assert_ne!(check_finnhub().status, Status::Fail);
    }
}
