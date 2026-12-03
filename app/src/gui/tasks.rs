//! The work behind the buttons: checking and storing a key, downloading models, the microphone
//! meter, the wake word, learning the user's voice, the Microsoft sign-in and saving settings.
//!
//! [`Backend::handle`] gets each parsed [`Request`] on the main thread and must not block: it
//! starts the work on the async runtime or a thread, and the work reports back with
//! [`Emitter::event`] (a script for the page). Pure helpers (the verdict on a key, the folder
//! dialog's output, voice names, the link check) are separate functions with tests; the parts
//! that need a microphone, the key store or the network are not run by the tests.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use emily_audio::{AudioError, MicHub};
use emily_core::Config;
use emily_core::config::{TtsBackend, builtin_provider};
use emily_core::secrets;
use emily_llm::{ChatRequest, LlmError, LlmProvider, Message};

use super::events::{
    DeviceCode, EnrollEnd, GuiEvent, ModelState, Outcome, PluginInfo, ProviderInfo, SearchKey,
    SettingsInit, SetupInit, VoiceInfo, VoicevoxInfo, WakeResult,
};
use super::protocol::{GuiKind, Link, Request, Secret, level_of, plausible_key, provider_key_page};
use super::settings::{self, SettingsForm};
use super::status::{self, Facts, Progress, RealProbe, StepId};
use super::{Emitter, GuiMsg};
use crate::cli::login_item;
use crate::cli::models;
use crate::cli::setup::{PROVIDERS, suggested_models};
use crate::cli::voiceid_cmd::{self, SENTENCES};
use crate::errors::{MIC_SETTINGS, provider_name, spoken_llm_error};
use crate::eval::record::{Studio, Take};
use crate::{calibrate, platform};

/// How long a key check may take.
const KEY_CHECK_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the level meter runs.
const METER_SECS: u64 = 8;
/// How long Emily waits for "Hey Emily" in the test.
const WAKE_TEST_SECS: u64 = 25;
/// How often the page gets a new microphone level.
const LEVEL_EVERY: Duration = Duration::from_millis(60);
/// How often the page gets a new download progress.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

/// What a key check found out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The service accepted the key.
    Valid,
    /// The service said the key is wrong.
    Invalid,
    /// The service answered with some other problem (no credit, busy, unknown model): the key
    /// itself was accepted.
    AcceptedWithProblem,
    /// There was no answer (offline, slow): nothing is known.
    Unknown,
}

/// What an error from the key check says about the key.
pub fn verdict_of(error: &LlmError) -> Verdict {
    match error {
        LlmError::Auth { .. } => Verdict::Invalid,
        LlmError::Api {
            status, message, ..
        } => {
            let lower = message.to_ascii_lowercase();
            if matches!(status, 401 | 403)
                || (*status == 400 && lower.contains("api key") && !lower.contains("quota"))
            {
                Verdict::Invalid
            } else {
                Verdict::AcceptedWithProblem
            }
        }
        _ => Verdict::Unknown,
    }
}

/// Make the provider the way [`emily_llm::provider_from_config`] does, but with the key that
/// was just typed (it is not stored yet).
fn provider_with_key(
    llm: &emily_core::config::LlmConfig,
    provider_id: &str,
    key: &str,
) -> Result<Arc<dyn LlmProvider>, LlmError> {
    use emily_core::config::ProviderKind;
    let cfg = llm.resolve_provider(provider_id)?;
    let timeout = Duration::from_secs(llm.connect_timeout_secs.max(1));
    Ok(match cfg.kind {
        ProviderKind::Anthropic => Arc::new(emily_llm::anthropic::AnthropicProvider::new(
            provider_id,
            &cfg.base_url,
            key.to_owned(),
            cfg.headers.clone(),
            timeout,
        )?),
        ProviderKind::OpenaiCompatible => Arc::new(emily_llm::openai::OpenAiCompatProvider::new(
            provider_id,
            &cfg.base_url,
            Some(key.to_owned()),
            cfg.headers.clone(),
            timeout,
        )?),
    })
}

/// The model to use for the one-word test: the one the settings use for this provider, or the
/// suggested fast one.
fn test_model(cfg: &Config, provider: &str) -> Option<String> {
    let in_use = [&cfg.llm.fast_profile, &cfg.llm.smart_profile]
        .into_iter()
        .filter_map(|name| cfg.llm.profile(name).ok())
        .find(|p| p.provider == provider)
        .map(|p| p.model.clone());
    in_use.or_else(|| suggested_models(provider).0.map(str::to_owned))
}

/// Ask the service for one word, with the typed key.
async fn check_key(cfg: &Config, provider: &str, key: &str) -> (Verdict, Option<String>) {
    let Some(model) = test_model(cfg, provider) else {
        return (Verdict::Unknown, None);
    };
    let provider_impl = match provider_with_key(&cfg.llm, provider, key) {
        Ok(p) => p,
        Err(_) => return (Verdict::Unknown, None),
    };
    let request = ChatRequest {
        core_tools: 0,
        tool_choice: emily_llm::ToolChoice::Auto,
        model,
        system: String::new(),
        messages: vec![Message::user_text("Reply with one word: OK")],
        tools: Vec::new(),
        max_tokens: 1,
        temperature: None,
        reasoning_effort: None,
    };
    match tokio::time::timeout(
        KEY_CHECK_TIMEOUT,
        emily_llm::complete(&*provider_impl, request),
    )
    .await
    {
        Ok(Ok(_)) => (Verdict::Valid, None),
        Ok(Err(e)) => {
            let verdict = verdict_of(&e);
            (verdict, Some(spoken_llm_error(&e, provider)))
        }
        Err(_) => (Verdict::Unknown, None),
    }
}

/// Take every copy of `secret` out of `text`, in case a service repeats a key in an error.
pub fn without_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        text.to_owned()
    } else {
        text.replace(secret, "\u{2022}\u{2022}\u{2022}")
    }
}

/// What a person sees for a failed microphone.
pub fn mic_message(error: &AudioError) -> String {
    match error {
        AudioError::PermissionDenied => {
            format!("Emily is not allowed to use the microphone. Allow it in {MIC_SETTINGS}.")
        }
        AudioError::NoInputDevice => {
            "No microphone was found. Plug one in, or choose another one.".to_owned()
        }
        other => format!("The microphone did not work: {other}"),
    }
}

/// How a Kokoro voice is shown: `af_heart` becomes `Heart (American, female)`.
pub fn voice_label(id: &str) -> String {
    let Some((prefix, name)) = id.split_once('_') else {
        return id.to_owned();
    };
    let mut letters = prefix.chars();
    let accent = match letters.next() {
        Some('a') => "American",
        Some('b') => "British",
        Some('e') => "Spanish",
        Some('f') => "French",
        Some('h') => "Hindi",
        Some('i') => "Italian",
        Some('j') => "Japanese",
        Some('p') => "Portuguese",
        Some('z') => "Chinese",
        _ => return id.to_owned(),
    };
    let sex = match letters.next() {
        Some('f') => "female",
        Some('m') => "male",
        _ => return id.to_owned(),
    };
    let mut name = name.replace('_', " ");
    if let Some(first) = name.get(..1) {
        name = first.to_uppercase() + &name[1..];
    }
    format!("{name} ({accent}, {sex})")
}

/// Is `url` a sign-in page that really belongs to Microsoft? Emily opens only such an address
/// for the device code sign-in, whatever the answer from the network said.
pub fn is_microsoft_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains(['@', '\\', ' ']) {
        return false;
    }
    let host = authority.split(':').next().unwrap_or_default();
    ["microsoft.com", "microsoftonline.com", "live.com", "aka.ms"]
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

/// The folder a folder dialog printed (its output, or nothing when it was cancelled).
pub fn parse_folder_output(stdout: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stdout);
    let path = text.lines().next()?.trim();
    if path.is_empty() {
        return None;
    }
    let trimmed = if path.len() > 1 {
        path.trim_end_matches(['/', '\\'])
    } else {
        path
    };
    Some(if trimmed.is_empty() { path } else { trimmed }.to_owned())
}

/// Show the system's folder dialog and return the choice. Blocks until the user decides.
fn choose_folder() -> Result<Option<String>> {
    #[cfg(target_os = "macos")]
    let output = std::process::Command::new("osascript")
        .args([
            "-e",
            "POSIX path of (choose folder with prompt \"Choose the folder Emily may use\")",
        ])
        .output();
    #[cfg(windows)]
    let output = {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console window flashes up behind the dialog.
        std::process::Command::new("powershell.exe")
            .creation_flags(0x0800_0000)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-STA",
                "-Command",
                "Add-Type -AssemblyName System.Windows.Forms; \
             $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
             $d.Description = 'Choose the folder Emily may use'; \
             if ($d.ShowDialog() -eq 'OK') { [Console]::Out.Write($d.SelectedPath) }",
            ])
            .output()
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let output: std::io::Result<std::process::Output> =
        Err(std::io::Error::other("no folder dialog on this system"));
    let output = output.context("could not open the folder dialog")?;
    // A cancelled dialog is not an error: it has no output.
    Ok(parse_folder_output(&output.stdout))
}

/// A running recording job (the level meter, the wake test, learning the voice).
struct AudioJob {
    stop: Arc<AtomicBool>,
    abort: Option<tokio::task::AbortHandle>,
    /// "Record the next sentence" presses, for the voice flow.
    go: Option<mpsc::Sender<()>>,
}

impl AudioJob {
    fn cancel(self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.abort {
            handle.abort();
        }
    }
}

/// The reader of the page's requests. Created once; cheap to share.
pub struct Backend {
    rt: tokio::runtime::Handle,
    config_path: PathBuf,
    state_dir: PathBuf,
    send: Arc<dyn Fn(GuiMsg) + Send + Sync>,
    job: Mutex<Option<AudioJob>>,
    microsoft_url: Arc<Mutex<Option<String>>>,
    downloading: Arc<AtomicBool>,
    /// The step the next Setup window should open at (from "Teach Emily my voice again").
    start_at: Mutex<Option<String>>,
    /// The smoke check: the start-at-login state is neither read nor changed.
    isolated: bool,
}

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Backend {
    /// A backend that runs work on `rt`, reads and writes `config_path`, keeps the Setup
    /// progress in `state_dir`, and sends messages for the main thread through `send`.
    pub fn new(
        rt: tokio::runtime::Handle,
        config_path: PathBuf,
        state_dir: PathBuf,
        send: Arc<dyn Fn(GuiMsg) + Send + Sync>,
    ) -> Self {
        Self {
            rt,
            config_path,
            state_dir,
            send,
            job: Mutex::new(None),
            microsoft_url: Arc::new(Mutex::new(None)),
            downloading: Arc::new(AtomicBool::new(false)),
            start_at: Mutex::new(None),
            isolated: false,
        }
    }

    /// For the smoke check (`emily run --smoke`): leave the real start-at-login state alone
    /// (it reads as off and cannot be changed).
    #[must_use]
    pub fn isolated(mut self) -> Self {
        self.isolated = true;
        self
    }

    /// Emily starts at login (always off for an isolated backend).
    fn login_on(&self) -> bool {
        !self.isolated && login_item::is_enabled()
    }

    /// At start-up: when Emily cannot work yet (no key, or models missing) and the user has
    /// not said "not now", ask for the Setup window. Runs on a thread: it asks the key store.
    pub fn check_first_run(self: &Arc<Self>) {
        let me = Arc::clone(self);
        self.rt.spawn_blocking(move || {
            let Ok(cfg) = me.load_config() else { return };
            let Ok(probe) = RealProbe::new() else { return };
            let status = status::detect(&cfg, &probe);
            if status::should_open_at_start(&status, &me.progress()) {
                (me.send)(GuiMsg::OpenSetup(None));
            }
        });
    }

    /// The next Setup window opens at this step.
    pub fn set_start_at(&self, step: Option<String>) {
        *locked(&self.start_at) = step;
    }

    /// The step the next Setup window should open at, if one was asked for (it is used up).
    pub fn take_start_at(&self) -> Option<String> {
        locked(&self.start_at).take()
    }

    /// A window closed: stop what it was doing.
    pub fn window_closed(&self) {
        self.stop_audio();
    }

    fn stop_audio(&self) {
        if let Some(job) = locked(&self.job).take() {
            job.cancel();
        }
    }

    fn load_config(&self) -> Result<Config> {
        Config::load_from(&self.config_path)
            .with_context(|| format!("could not read {}", self.config_path.display()))
    }

    fn progress(&self) -> Progress {
        Progress::load(&self.state_dir)
    }

    fn update_progress(&self, change: impl FnOnce(&mut Progress)) {
        let mut progress = self.progress();
        change(&mut progress);
        if let Err(e) = progress.save(&self.state_dir) {
            tracing::warn!("could not save the setup progress: {e:#}");
        }
    }

    /// Do what `request` asks. Never blocks.
    pub fn handle(self: &Arc<Self>, kind: GuiKind, request: Request) {
        let emit = Emitter::new(kind, Arc::clone(&self.send));
        match request {
            Request::Ready => {
                let me = Arc::clone(self);
                self.rt.spawn_blocking(move || me.send_init(&emit));
            }
            Request::Close => (self.send)(GuiMsg::Close(kind)),
            Request::OpenLink { link } => self.open_link(link),
            Request::OpenProviderPage { provider } => match provider_key_page(&provider) {
                Some(url) => platform::open_detached(Path::new(url), false),
                None => emit.send(GuiEvent::Notice("This service has no key page.".into())),
            },
            Request::SaveKey { provider, key } => {
                if plausible_key(key.expose()) {
                    self.save_key(emit, provider, key);
                } else {
                    emit.send(key_failed(
                        &provider,
                        "That does not look like a key. Paste all of it, with no spaces.",
                    ));
                }
            }
            Request::DownloadModels => self.download_models(emit, None),
            Request::DownloadVoicevox => {
                self.download_models(emit, Some(emily_tts::voicevox::install::ID.to_owned()))
            }
            Request::Started => self.update_progress(|p| p.started = true),
            Request::StepDone { step } => {
                if let Some(id) = step_by_name(&step) {
                    self.update_progress(|p| p.complete(id));
                }
            }
            Request::StepSkipped { step } => {
                if let Some(id) = step_by_name(&step) {
                    self.update_progress(|p| p.skip(id));
                }
            }
            Request::Dismiss => {
                self.update_progress(|p| p.dismissed = true);
                (self.send)(GuiMsg::Close(kind));
            }
            Request::Finish => {
                self.update_progress(|p| {
                    p.started = true;
                    p.finished = true;
                    p.dismissed = false;
                });
                (self.send)(GuiMsg::ConfigSaved);
            }
            Request::ListMics => self.list_mics(emit),
            Request::ListSpeakers => self.list_speakers(emit),
            Request::LoadUsage => self.load_usage(emit),
            Request::MicStart { device } => self.start_meter(emit, device),
            Request::SetInputDevice { device } => {
                let path = self.config_path.clone();
                self.rt.spawn_blocking(move || {
                    if let Err(e) = settings::save_input_device(&path, &device) {
                        emit.send(GuiEvent::Notice(format!("{e:#}")));
                    } else {
                        emit.config_changed();
                    }
                });
            }
            Request::AudioStop => self.stop_audio(),
            Request::WakeTest => self.start_wake_test(emit),
            Request::WakeTrain => self.start_wake_training(emit),
            Request::EnrollStart => self.start_enrollment(emit),
            Request::EnrollGo => {
                if let Some(go) = locked(&self.job).as_ref().and_then(|j| j.go.as_ref()) {
                    let _ = go.send(());
                }
            }
            Request::VoiceForget => self.forget_voice(emit),
            Request::MicrosoftSignIn { client_id } => self.microsoft_sign_in(emit, client_id),
            Request::SetLogin { on } => self.set_login(emit, on),
            Request::SaveSettings { settings } => self.save_settings(emit, *settings),
            Request::PickFolder => self.pick_folder(emit),
            Request::OpenConfig => {
                let path = self.config_path.clone();
                std::thread::spawn(move || {
                    if let Err(e) = crate::cli::config_cmd::ensure_exists(&path) {
                        tracing::warn!("{e:#}");
                        return;
                    }
                    platform::open_detached(&path, true);
                });
            }
            Request::OpenWorkspace => match self.load_config() {
                Ok(cfg) => open_folder(&emit, &cfg.workspace_dir()),
                Err(e) => emit.send(GuiEvent::Notice(format!("{e:#}"))),
            },
            Request::OpenMemory => match crate::runtime::memory_dir() {
                Ok(dir) => open_folder(&emit, &dir),
                Err(e) => emit.send(GuiEvent::Notice(format!("{e:#}"))),
            },
            Request::ReloadConfig => {
                // The tray reads the file again and applies it, like after a save.
                (self.send)(GuiMsg::ConfigSaved);
                emit.send(GuiEvent::Notice("Config file read again.".into()));
            }
            Request::TrainWake => (self.send)(GuiMsg::TrainWake),
            Request::OpenSetup { step } => (self.send)(GuiMsg::OpenSetup(step)),
        }
    }

    fn open_link(&self, link: Link) {
        match link_target(link, locked(&self.microsoft_url).as_deref()) {
            Some(url) => platform::open_detached(Path::new(&url), false),
            None => tracing::warn!("no page to open for {link:?}"),
        }
    }

    // ----- the first message: everything the page needs to draw itself -----

    fn send_init(&self, emit: &Emitter) {
        let payload = match emit.kind() {
            GuiKind::Setup => self.setup_init(),
            GuiKind::Settings => self.settings_init(),
        };
        match payload {
            Ok(event) => emit.send(event),
            Err(e) => emit.send(GuiEvent::Fatal(format!("{e:#}"))),
        }
    }

    fn voice_saved() -> bool {
        emily_voiceid::profile_path().is_ok_and(|p| p.exists())
    }

    fn setup_init(&self) -> Result<GuiEvent> {
        let cfg = self.load_config()?;
        let probe = RealProbe::new()?;
        let status = status::detect(&cfg, &probe);
        let progress = self.progress();
        let facts = Facts {
            has_voice: Self::voice_saved(),
            login_on: self.login_on(),
            signed_in: cfg!(windows)
                && emily_agent::tools::msgraph::auth::saved_refresh_token()
                    .ok()
                    .flatten()
                    .is_some(),
        };
        let steps = status::plan(&status, &progress, facts, cfg!(windows));
        let mut start = status::start_index(&steps, &progress);
        if let Some(wanted) = locked(&self.start_at).take()
            && let Some(i) = steps.iter().position(|s| s.id.as_str() == wanted)
        {
            start = i;
        }
        Ok(GuiEvent::SetupInit(Box::new(SetupInit {
            name: cfg.agent.display_name().to_owned(),
            wake_phrase: crate::tray::title_case(&cfg.assistant.wake_phrase),
            windows: cfg!(windows),
            provider_name: provider_name(&status.provider),
            has_key_page: provider_key_page(&status.provider).is_some(),
            missing_size: models::human_size(status.missing_bytes()),
            status,
            steps,
            start,
            has_voice: facts.has_voice,
            login_on: facts.login_on,
            signed_in: facts.signed_in,
            client_id: cfg.microsoft.client_id,
            input_device: cfg.audio.input_device,
            sentences: SENTENCES.len(),
            keystore: keystore_name().to_owned(),
            hotkey: crate::tray::pretty_hotkey(&cfg.hotkey.key),
        })))
    }

    fn settings_init(&self) -> Result<GuiEvent> {
        let cfg = self.load_config()?;
        let form = settings::read(&cfg);
        let voices: Vec<VoiceInfo> = if cfg.tts.backend == TtsBackend::Kokoro {
            emily_tts::models::find(&cfg.tts.kokoro_model)
                .map(|info| info.voices)
                .unwrap_or_default()
                .iter()
                .map(|v| VoiceInfo {
                    id: v.to_string(),
                    label: voice_label(v),
                })
                .collect()
        } else {
            Vec::new()
        };
        let providers: Vec<ProviderInfo> = PROVIDERS
            .iter()
            .map(|(id, _, _)| {
                let needs_key = builtin_provider(id).and_then(|p| p.key_id).is_some();
                let key_ready = !needs_key
                    || secrets::source(id, builtin_provider(id).and_then(|p| p.key_env).as_deref())
                        != secrets::SecretSource::Missing;
                let (fast, smart) = suggested_models(id);
                ProviderInfo {
                    id: (*id).to_owned(),
                    label: provider_name(id),
                    needs_key,
                    key_ready,
                    fast: fast.map(str::to_owned),
                    smart: smart.map(str::to_owned),
                    has_page: provider_key_page(id).is_some(),
                }
            })
            .collect();
        let search_keys: Vec<SearchKey> = ["tavily", "brave"]
            .iter()
            .map(|id| SearchKey {
                id: (*id).to_owned(),
                ready: secrets::source(id, None) != secrets::SecretSource::Missing,
            })
            .collect();
        Ok(GuiEvent::SettingsInit(Box::new(SettingsInit {
            settings: form,
            voices,
            voicevox: voicevox_info(),
            plugins: plugin_infos(&cfg),
            providers,
            search_keys,
            wake_phrase: crate::tray::title_case(&cfg.assistant.wake_phrase),
            login_on: self.login_on(),
            has_voice: Self::voice_saved(),
            config_path: self.config_path.display().to_string(),
            windows: cfg!(windows),
            keystore: keystore_name().to_owned(),
        })))
    }

    // ----- keys -----

    fn save_key(&self, emit: Emitter, provider: String, key: Secret) {
        let cfg = match self.load_config() {
            Ok(c) => c,
            Err(e) => return emit.send(key_failed(&provider, format!("{e:#}"))),
        };
        // Search services (Tavily, Brave) are keys without a provider.
        let key_id = match cfg.llm.resolve_provider(&provider) {
            Ok(p) => p.key_id,
            Err(_) if secrets::EXTRA_SECRET_IDS.contains(&provider.as_str()) => {
                Some(provider.clone())
            }
            Err(_) => return emit.send(key_failed(&provider, "I do not know that service.")),
        };
        let Some(key_id) = key_id else {
            return emit.send(key_failed(&provider, "That service does not need a key."));
        };
        let is_search = secrets::EXTRA_SECRET_IDS.contains(&provider.as_str())
            && cfg.llm.resolve_provider(&provider).is_err();
        self.rt.spawn(async move {
            let typed = key.expose().trim().to_owned();
            let (verdict, note) = if is_search {
                (Verdict::Unknown, None)
            } else {
                check_key(&cfg, &provider, &typed).await
            };
            if verdict == Verdict::Invalid {
                return emit.send(key_failed(
                    &provider,
                    "The service did not accept this key. Check that you copied all of it, with nothing before or after.",
                ));
            }
            let id = key_id.clone();
            let secret = typed.clone();
            let stored = tokio::task::spawn_blocking(move || secrets::set(&id, &secret)).await;
            let stored = match stored {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            match stored {
                Ok(()) => {
                    let message = match (verdict, note) {
                        (Verdict::Valid, _) => "Your key works and is saved.".to_owned(),
                        (Verdict::AcceptedWithProblem, Some(note)) => {
                            format!("Saved. The service accepted the key, but: {note}")
                        }
                        _ => "Saved. I could not check it right now (are you online?).".to_owned(),
                    };
                    emit.send(GuiEvent::KeyResult {
                        provider,
                        outcome: Outcome::success(without_secret(&message, &typed)),
                    });
                    emit.config_changed();
                }
                Err(e) => emit.send(key_failed(
                    &provider,
                    format!(
                        "I could not save the key in {}: {}",
                        keystore_name(),
                        without_secret(&e, &typed)
                    ),
                )),
            }
        });
    }

    // ----- models -----

    /// Download the models Emily needs, or just `only` (one catalog id).
    fn download_models(&self, emit: Emitter, only: Option<String>) {
        if self.downloading.swap(true, Ordering::SeqCst) {
            return;
        }
        let flag = Arc::clone(&self.downloading);
        let config_path = self.config_path.clone();
        self.rt.spawn(async move {
            let result = run_downloads(&emit, &config_path, only.as_deref()).await;
            flag.store(false, Ordering::SeqCst);
            match result {
                Ok(()) => {
                    emit.send(GuiEvent::ModelsDone(Outcome::done()));
                    emit.config_changed();
                }
                Err(e) => emit.send(GuiEvent::ModelsDone(Outcome::failure(format!("{e:#}")))),
            }
        });
    }

    // ----- microphone, wake word, voice -----

    fn list_mics(&self, emit: Emitter) {
        self.rt.spawn_blocking(move || {
            let devices = emily_audio::list_input_devices().unwrap_or_default();
            emit.send(GuiEvent::Mics(devices));
        });
    }

    fn list_speakers(&self, emit: Emitter) {
        let path = self.config_path.clone();
        self.rt.spawn_blocking(move || {
            let devices = emily_audio::list_output_devices().unwrap_or_default();
            emit.send(GuiEvent::Speakers(devices));
            if let Ok(cfg) = emily_core::Config::load_from(&path) {
                emit.send(GuiEvent::AudioRule {
                    audio: Box::new(cfg.audio),
                    default_output: emily_audio::default_output_name(),
                });
            }
        });
    }

    /// Sum the usage log for the Usage page.
    fn load_usage(&self, emit: Emitter) {
        self.rt.spawn_blocking(move || {
            let summary = emily_core::usage::default_path()
                .map(|path| crate::usage_view::load(&path, chrono::Local::now()))
                .unwrap_or_default();
            emit.send(GuiEvent::Usage(summary));
        });
    }

    /// Start a job, replacing the one that runs now.
    fn begin_job(&self, go: Option<mpsc::Sender<()>>) -> Arc<AtomicBool> {
        let stop = Arc::new(AtomicBool::new(false));
        let previous = locked(&self.job).replace(AudioJob {
            stop: Arc::clone(&stop),
            abort: None,
            go,
        });
        if let Some(previous) = previous {
            previous.cancel();
        }
        stop
    }

    fn attach_abort(&self, stop: &Arc<AtomicBool>, handle: tokio::task::AbortHandle) {
        if let Some(job) = locked(&self.job).as_mut()
            && Arc::ptr_eq(&job.stop, stop)
        {
            job.abort = Some(handle);
        }
    }

    fn hub_for(&self, device: Option<String>) -> MicHub {
        MicHub::new(device.filter(|d| !d.trim().is_empty()))
    }

    fn start_meter(&self, emit: Emitter, device: String) {
        let stop = self.begin_job(None);
        let hub = self.hub_for(Some(device));
        self.rt
            .spawn_blocking(move || meter_job(&emit, &hub, &stop));
    }

    fn start_wake_test(&self, emit: Emitter) {
        let stop = self.begin_job(None);
        let cfg = match self.load_config() {
            Ok(c) => c,
            Err(e) => {
                return emit.send(GuiEvent::WakeResult(WakeResult::Error(format!("{e:#}"))));
            }
        };
        let hub = self.hub_for(Some(cfg.audio.input_device.clone()));
        self.rt
            .spawn_blocking(move || wake_test_job(&emit, &cfg, &hub, &stop));
    }

    fn start_wake_training(&self, emit: Emitter) {
        let stop = self.begin_job(None);
        let cfg = match self.load_config() {
            Ok(c) => c,
            Err(e) => return emit.send(GuiEvent::TrainDone(Outcome::failure(format!("{e:#}")))),
        };
        let hub = self.hub_for(Some(cfg.audio.input_device.clone()));
        let config_path = self.config_path.clone();
        let handle = self.rt.spawn(async move {
            wake_training(&emit, &cfg, hub, &config_path).await;
        });
        self.attach_abort(&stop, handle.abort_handle());
    }

    fn start_enrollment(&self, emit: Emitter) {
        let (go_tx, go_rx) = mpsc::channel();
        let stop = self.begin_job(Some(go_tx));
        let cfg = match self.load_config() {
            Ok(c) => c,
            Err(e) => return emit.send(GuiEvent::EnrollDone(EnrollEnd::Failed(format!("{e:#}")))),
        };
        let config_path = self.config_path.clone();
        let handle = self.rt.spawn(async move {
            enrollment(&emit, cfg, &config_path, go_rx, stop).await;
        });
        // The blocking part checks the stop flag; aborting the task only matters while the
        // voice model downloads.
        let stop = locked(&self.job).as_ref().map(|j| Arc::clone(&j.stop));
        if let Some(stop) = stop {
            self.attach_abort(&stop, handle.abort_handle());
        }
    }

    fn forget_voice(&self, emit: Emitter) {
        let config_path = self.config_path.clone();
        self.rt.spawn_blocking(move || {
            let result = (|| -> Result<()> {
                let path = emily_voiceid::profile_path()?;
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(anyhow!(e).context("could not delete the saved voice")),
                }
                settings::save_only_my_voice(&config_path, false)?;
                Ok(())
            })();
            match result {
                Ok(()) => {
                    emit.send(GuiEvent::VoiceForgotten(Outcome::done()));
                    emit.config_changed();
                }
                Err(e) => emit.send(GuiEvent::VoiceForgotten(Outcome::failure(format!("{e:#}")))),
            }
        });
    }

    // ----- Microsoft account -----

    fn microsoft_sign_in(&self, emit: Emitter, client_id: String) {
        let config_path = self.config_path.clone();
        let url_slot = Arc::clone(&self.microsoft_url);
        self.rt.spawn(async move {
            match sign_in(&emit, &config_path, &client_id, &url_slot).await {
                Ok(who) => {
                    emit.send(GuiEvent::MicrosoftResult(Outcome::success(who)));
                    emit.config_changed();
                }
                Err(e) => emit.send(GuiEvent::MicrosoftResult(Outcome::failure(format!(
                    "{e:#}"
                )))),
            }
        });
    }

    // ----- login item, settings -----

    fn set_login(&self, emit: Emitter, on: bool) {
        if self.isolated {
            emit.send(GuiEvent::LoginResult {
                outcome: Outcome::failure("Not changed in this check run."),
                on: false,
            });
            return;
        }
        self.rt.spawn_blocking(move || {
            let outcome = match login_item::set_enabled(on) {
                Ok(()) => Outcome::done(),
                Err(e) => Outcome::failure(format!("{e:#}")),
            };
            emit.send(GuiEvent::LoginResult {
                outcome,
                on: login_item::is_enabled(),
            });
            emit.config_changed();
        });
    }

    fn save_settings(&self, emit: Emitter, form: SettingsForm) {
        let path = self.config_path.clone();
        self.rt
            .spawn_blocking(move || match settings::save(&path, &form) {
                Ok(changed) => {
                    emit.send(GuiEvent::Saved {
                        outcome: Outcome::done(),
                        changed,
                    });
                    if changed {
                        emit.config_changed();
                    }
                }
                Err(e) => emit.send(GuiEvent::Saved {
                    outcome: Outcome::failure(format!("{e:#}")),
                    changed: false,
                }),
            });
    }

    fn pick_folder(&self, emit: Emitter) {
        self.rt.spawn_blocking(move || match choose_folder() {
            Ok(Some(path)) => emit.send(GuiEvent::Folder(path)),
            Ok(None) => {}
            Err(e) => emit.send(GuiEvent::Notice(format!("{e:#}"))),
        });
    }
}

/// The VOICEVOX voice for the Settings window: `None` where there is no build of it.
fn voicevox_info() -> Option<VoicevoxInfo> {
    use emily_tts::voicevox::install;
    install::build()?;
    let installed = emily_core::paths::models_dir().is_ok_and(|dir| install::is_installed(&dir));
    Some(VoicevoxInfo {
        installed,
        size: models::human_size(install::total_size()),
    })
}

/// The plugins this build has, with their status lines.
fn plugin_infos(cfg: &Config) -> Vec<PluginInfo> {
    let mut statuses = emily_core::paths::models_dir()
        .map(|dir| crate::plugins::statuses(&dir))
        .unwrap_or_default();
    crate::plugins::compiled(cfg)
        .into_iter()
        .map(|(manifest, _)| PluginInfo {
            manifest,
            status: statuses
                .iter_mut()
                .find(|(id, _)| *id == manifest.id)
                .map(|(_, lines)| std::mem::take(lines))
                .unwrap_or_default(),
        })
        .collect()
}

/// What to open for `link`: its fixed address, or the Microsoft sign-in page Emily was given
/// (`microsoft`), which must be a web page.
fn link_target(link: Link, microsoft: Option<&str>) -> Option<String> {
    match link {
        Link::MicrosoftDevice => microsoft
            .filter(|url| url.starts_with("https://"))
            .map(str::to_owned),
        other => other.fixed_url().map(str::to_owned),
    }
}

fn keystore_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "the macOS Keychain"
    } else {
        "Windows Credential Manager"
    }
}

/// A key that could not be saved.
fn key_failed(provider: &str, message: impl Into<String>) -> GuiEvent {
    GuiEvent::KeyResult {
        provider: provider.to_owned(),
        outcome: Outcome::failure(message),
    }
}

/// `done` of `total` as a percentage, 0 to 100 (0 while the total is unknown).
fn percent(done: u64, total: u64) -> u8 {
    u8::try_from(
        done.saturating_mul(100)
            .checked_div(total)
            .unwrap_or(0)
            .min(100),
    )
    .unwrap_or(100)
}

fn step_by_name(name: &str) -> Option<StepId> {
    use StepId::*;
    [
        Welcome, Key, Models, Microphone, Wake, Voice, Microsoft, Login, Done,
    ]
    .into_iter()
    .find(|s| s.as_str() == name)
}

// ----- downloads -----

/// Show a folder in the file manager, making it first if it does not exist yet.
fn open_folder(emit: &Emitter, dir: &Path) {
    match std::fs::create_dir_all(dir) {
        Ok(()) => platform::open_detached(dir, false),
        Err(e) => emit.send(GuiEvent::Notice(format!(
            "Could not open {}: {e}",
            dir.display()
        ))),
    }
}

async fn run_downloads(emit: &Emitter, config_path: &Path, only: Option<&str>) -> Result<()> {
    let cfg = Config::load_from(config_path)?;
    let dir = emily_core::paths::models_dir()?;
    let catalog = models::catalog();
    for id in models::default_ids(&cfg)
        .into_iter()
        .filter(|id| only.is_none_or(|wanted| wanted == id))
    {
        let Some(entry) = catalog.iter().find(|e| e.id == id) else {
            continue;
        };
        if models::is_installed(entry, &dir) {
            emit.send(GuiEvent::Model {
                id,
                state: ModelState::Done,
            });
            continue;
        }
        emit.send(GuiEvent::Model {
            id: id.clone(),
            state: ModelState::Downloading(0),
        });
        let mut last = Instant::now();
        let mut last_pct = 0;
        let result = models::download_with(&id, &dir, |done, total| {
            let pct = percent(done, total);
            if pct != last_pct && last.elapsed() >= PROGRESS_EVERY {
                last = Instant::now();
                last_pct = pct;
                emit.send(GuiEvent::Model {
                    id: id.clone(),
                    state: ModelState::Downloading(pct),
                });
            }
        })
        .await;
        match result {
            Ok(_) => emit.send(GuiEvent::Model {
                id,
                state: ModelState::Done,
            }),
            Err(e) => {
                let message = format!("{e:#}");
                emit.send(GuiEvent::Model {
                    id,
                    state: ModelState::Failed(message),
                });
                return Err(anyhow!(
                    "{} did not download. Check your internet connection and try again.",
                    entry.id
                ));
            }
        }
    }
    Ok(())
}

// ----- microphone and wake word -----

fn meter_job(emit: &Emitter, hub: &MicHub, stop: &AtomicBool) {
    let sub = match hub.subscribe() {
        Ok(sub) => sub,
        Err(e) => {
            return emit.send(GuiEvent::MicResult {
                outcome: Outcome::failure(mic_message(&e)),
                peak: 0.0,
            });
        }
    };
    let (started, mut last, mut peak) = (Instant::now(), Instant::now(), 0.0f32);
    while started.elapsed() < Duration::from_secs(METER_SECS) && !stop.load(Ordering::SeqCst) {
        if let Some(chunk) = sub.recv_timeout(Duration::from_millis(100)) {
            let level = level_of(&chunk.samples);
            peak = peak.max(level);
            if last.elapsed() >= LEVEL_EVERY {
                last = Instant::now();
                emit.send(GuiEvent::Level(level));
            }
        }
    }
    if stop.load(Ordering::SeqCst) {
        return;
    }
    let silent = hub.silent_input() || peak <= 0.0;
    let message = if silent {
        format!(
            "Emily hears nothing from the microphone. Allow it in {MIC_SETTINGS}, or choose another microphone."
        )
    } else if peak < 0.05 {
        "Emily hears the microphone, but it is very quiet. Speak up or move closer.".to_owned()
    } else {
        "Emily can hear you.".to_owned()
    };
    emit.send(GuiEvent::MicResult {
        outcome: Outcome {
            ok: !silent,
            message,
        },
        peak,
    });
}

fn wake_test_job(emit: &Emitter, cfg: &Config, hub: &MicHub, stop: &AtomicBool) {
    let dir = match emily_core::paths::models_dir() {
        Ok(models) => emily_wake::models::resolve_dir(emily_wake::models::KWS_EN, &models),
        Err(e) => {
            return emit.send(GuiEvent::WakeResult(WakeResult::Error(e.to_string())));
        }
    };
    let detector = emily_wake::Detector::with_extra(
        &dir,
        &cfg.assistant.wake_phrase,
        cfg.assistant.wake_sensitivity,
        &cfg.assistant.wake_extra_keywords,
    );
    let mut detector = match detector {
        Ok(d) => d,
        Err(_) => return emit.send(GuiEvent::WakeResult(WakeResult::NoModel)),
    };
    let sub = match hub.subscribe() {
        Ok(sub) => sub,
        Err(e) => {
            return emit.send(GuiEvent::WakeResult(WakeResult::Error(mic_message(&e))));
        }
    };
    let (started, mut last) = (Instant::now(), Instant::now());
    while started.elapsed() < Duration::from_secs(WAKE_TEST_SECS) && !stop.load(Ordering::SeqCst) {
        let Some(chunk) = sub.recv_timeout(Duration::from_millis(100)) else {
            continue;
        };
        if last.elapsed() >= LEVEL_EVERY {
            last = Instant::now();
            emit.send(GuiEvent::Level(level_of(&chunk.samples)));
        }
        if let Some(hit) = detector.accept(&chunk.samples)
            && hit.label == emily_wake::WakeLabel::Wake
        {
            return emit.send(GuiEvent::WakeResult(WakeResult::Heard));
        }
    }
    if !stop.load(Ordering::SeqCst) {
        emit.send(GuiEvent::WakeResult(WakeResult::Timeout));
    }
}

async fn wake_training(emit: &Emitter, cfg: &Config, hub: MicHub, config_path: &Path) {
    let models = match emily_core::paths::models_dir() {
        Ok(m) => m,
        Err(e) => return emit.send(GuiEvent::TrainDone(Outcome::failure(e.to_string()))),
    };
    let dir = emily_wake::models::resolve_dir(emily_wake::models::KWS_EN, &models);
    let recorder = calibrate::Recorder {
        hub: Some(hub),
        device: None,
    };
    let outcome = calibrate::learn(
        &cfg.assistant.wake_phrase,
        &dir,
        config_path,
        |step| match step {
            calibrate::Step::Say(text) | calibrate::Step::SayAgain(text) => {
                emit.send(GuiEvent::TrainSay(text));
            }
            calibrate::Step::Learning => emit.send(GuiEvent::TrainLearning),
        },
        || {
            let recorder = recorder.clone();
            async move {
                // A moment to read the prompt before the recording starts.
                tokio::time::sleep(Duration::from_millis(900)).await;
                emit.send(GuiEvent::TrainRecording);
                recorder.clip().await
            }
        },
    )
    .await;
    match outcome {
        Ok(_) => {
            emit.send(GuiEvent::TrainDone(Outcome::success(
                "Done. Emily now knows how you say it.",
            )));
            emit.config_changed();
        }
        Err(e) => emit.send(GuiEvent::TrainDone(Outcome::failure(e.to_string()))),
    }
}

// ----- the user's voice -----

/// The voice flow's side of [`Studio`]: sentences go to the page, the page says when to record.
struct WebStudio {
    emit: Emitter,
    hub: MicHub,
    stop: Arc<AtomicBool>,
    go: mpsc::Receiver<()>,
}

impl Studio for WebStudio {
    fn show(&mut self, message: &str) {
        self.emit
            .send(GuiEvent::EnrollSay(message.trim().to_owned()));
    }

    fn ask(&mut self, _prompt: &str) -> Result<Option<String>> {
        self.emit.send(GuiEvent::EnrollReady);
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return Ok(None);
            }
            match self.go.recv_timeout(Duration::from_millis(100)) {
                Ok(()) => return Ok(Some(String::new())),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
            }
        }
    }

    fn capture(&mut self) -> Result<Take> {
        self.emit.send(GuiEvent::EnrollRecording);
        let mut last = Instant::now();
        let emit = self.emit.clone();
        let stop = Arc::clone(&self.stop);
        let take = voiceid_cmd::record_take(
            &self.hub,
            &mut |level| {
                if last.elapsed() >= LEVEL_EVERY {
                    last = Instant::now();
                    emit.send(GuiEvent::Level(level));
                }
            },
            &move || stop.load(Ordering::SeqCst),
        )?;
        self.emit.send(GuiEvent::EnrollCaptured);
        Ok(take)
    }
}

async fn enrollment(
    emit: &Emitter,
    cfg: Config,
    config_path: &Path,
    go: mpsc::Receiver<()>,
    stop: Arc<AtomicBool>,
) {
    let result = enroll_inner(emit, &cfg, config_path, go, stop).await;
    match result {
        Ok(Some(message)) => {
            emit.send(GuiEvent::EnrollDone(EnrollEnd::Done(message)));
            emit.config_changed();
        }
        Ok(None) => emit.send(GuiEvent::EnrollDone(EnrollEnd::Cancelled)),
        Err(e) => emit.send(GuiEvent::EnrollDone(EnrollEnd::Failed(format!("{e:#}")))),
    }
}

async fn enroll_inner(
    emit: &Emitter,
    cfg: &Config,
    config_path: &Path,
    go: mpsc::Receiver<()>,
    stop: Arc<AtomicBool>,
) -> Result<Option<String>> {
    let models_dir = emily_core::paths::models_dir()?;
    emit.send(GuiEvent::EnrollModel(0));
    let mut last = Instant::now();
    let model_path = emily_voiceid::models::ensure_model(&models_dir, |done, total| {
        if last.elapsed() >= PROGRESS_EVERY {
            last = Instant::now();
            emit.send(GuiEvent::EnrollModel(percent(done, total)));
        }
    })
    .await
    .context("could not download the voice model")?;
    emit.send(GuiEvent::EnrollModel(100));
    let hub = {
        let device = Some(cfg.audio.input_device.clone()).filter(|d| !d.trim().is_empty());
        let hub = MicHub::new(device);
        if cfg.audio.use_echo_cancel() {
            hub.set_echo_cancel(true);
        }
        hub
    };
    let emit_blocking = emit.clone();
    let enrolled = tokio::task::spawn_blocking(move || -> Result<_> {
        let model = emily_voiceid::VoiceModel::load(&model_path).map_err(|e| anyhow!(e))?;
        let mut studio = WebStudio {
            emit: emit_blocking,
            hub,
            stop,
            go,
        };
        voiceid_cmd::run_enrollment(&mut studio, &mut |samples| {
            model.embed(samples).map_err(|e| anyhow!(e))
        })
    })
    .await
    .context("the recording task failed")??;
    let Some(enrolled) = enrolled else {
        return Ok(None);
    };
    let profile_file = emily_voiceid::profile_path()?;
    enrolled.profile.save(&profile_file)?;
    settings::save_only_my_voice(config_path, true)?;
    let mut message = String::from(
        "Saved your voice. From now on Emily ignores voices that are not yours. You can switch this off in Settings.",
    );
    if !enrolled.odd.is_empty() {
        message.push_str(
            " Some recordings sounded different from the rest. If Emily often ignores you, learn your voice again in a quiet room.",
        );
    }
    Ok(Some(message))
}

// ----- Microsoft sign-in (Windows) -----

async fn sign_in(
    emit: &Emitter,
    config_path: &Path,
    client_id: &str,
    url_slot: &Arc<Mutex<Option<String>>>,
) -> Result<String> {
    use emily_agent::tools::msgraph::auth;
    settings::save_microsoft_client_id(config_path, client_id)
        .context("that does not look like an Application (client) ID")?;
    let cfg = Config::load_from(config_path)?;
    let settings = auth::Settings::from_config(&cfg.microsoft)
        .map_err(|_| anyhow!("Please type the Application (client) ID first."))?;
    let http = reqwest::Client::new();
    let code = auth::request_device_code(&http, &settings)
        .await
        .map_err(|e| anyhow!("{e}"))?;
    if !is_microsoft_url(&code.verification_uri) {
        return Err(anyhow!(
            "Microsoft sent an address that Emily does not trust, so she did not open it."
        ));
    }
    *locked(url_slot) = Some(code.verification_uri.clone());
    emit.send(GuiEvent::MicrosoftCode(DeviceCode {
        url: code.verification_uri.clone(),
        code: code.user_code.clone(),
        minutes: (code.expires_in / 60).max(1),
    }));
    let tokens = auth::wait_for_login(&http, &settings, &code)
        .await
        .map_err(|e| anyhow!("{e}"))?;
    let refresh = tokens.refresh_token.as_deref().context(
        "Microsoft did not let Emily stay signed in. Check that the app allows public client flows.",
    )?;
    auth::save_refresh_token(refresh).map_err(|e| anyhow!("{e}"))?;
    Ok(auth::account_name(&http, &tokens.access_token)
        .await
        .unwrap_or_else(|_| "your Microsoft account".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_is_clamped_and_safe_without_a_total() {
        assert_eq!(percent(0, 0), 0);
        assert_eq!(percent(5, 0), 0);
        assert_eq!(percent(50, 200), 25);
        assert_eq!(percent(200, 200), 100);
        assert_eq!(percent(900, 200), 100);
        assert_eq!(percent(u64::MAX, 1), 100);
    }

    #[test]
    fn a_failed_key_carries_its_service_and_reason() {
        assert_eq!(
            key_failed("groq", "nope"),
            GuiEvent::KeyResult {
                provider: "groq".into(),
                outcome: Outcome::failure("nope"),
            }
        );
    }

    fn api(status: u16, message: &str) -> LlmError {
        LlmError::Api {
            provider: "x".into(),
            status,
            message: message.into(),
        }
    }

    #[test]
    fn the_verdict_on_a_key() {
        let auth = LlmError::Auth {
            provider: "x".into(),
            status: 401,
        };
        assert_eq!(verdict_of(&auth), Verdict::Invalid);
        assert_eq!(verdict_of(&api(401, "no")), Verdict::Invalid);
        assert_eq!(verdict_of(&api(403, "no")), Verdict::Invalid);
        assert_eq!(
            verdict_of(&api(400, "API key not valid. Please pass a valid API key.")),
            Verdict::Invalid
        );
        assert_eq!(
            verdict_of(&api(402, "balance")),
            Verdict::AcceptedWithProblem
        );
        assert_eq!(
            verdict_of(&api(429, "slow down")),
            Verdict::AcceptedWithProblem
        );
        assert_eq!(
            verdict_of(&api(404, "no such model")),
            Verdict::AcceptedWithProblem
        );
        assert_eq!(
            verdict_of(&api(400, "max_tokens too small")),
            Verdict::AcceptedWithProblem
        );
        assert_eq!(verdict_of(&LlmError::Config("x".into())), Verdict::Unknown);
    }

    #[test]
    fn a_key_is_wiped_from_messages() {
        assert_eq!(
            without_secret("bad key sk-12345678 here sk-12345678", "sk-12345678"),
            "bad key \u{2022}\u{2022}\u{2022} here \u{2022}\u{2022}\u{2022}"
        );
        assert_eq!(without_secret("text", ""), "text");
    }

    #[test]
    fn voices_get_readable_names() {
        assert_eq!(voice_label("af_heart"), "Heart (American, female)");
        assert_eq!(voice_label("bm_george"), "George (British, male)");
        assert_eq!(voice_label("zf_xiaobei"), "Xiaobei (Chinese, female)");
        assert_eq!(
            voice_label("jf_gongitsune"),
            "Gongitsune (Japanese, female)"
        );
        assert_eq!(voice_label("Samantha"), "Samantha");
        assert_eq!(voice_label("xx_odd"), "xx_odd");
    }

    #[test]
    fn every_kokoro_voice_has_a_label_with_a_sex() {
        let info = emily_tts::models::find("kokoro-multi-lang").expect("model");
        for voice in info.voices {
            let label = voice_label(voice);
            assert!(
                label.contains('(') && label.ends_with(')'),
                "{voice} -> {label}"
            );
        }
    }

    #[test]
    fn only_microsoft_addresses_are_trusted() {
        for ok in [
            "https://microsoft.com/devicelogin",
            "https://www.microsoft.com/link",
            "https://login.microsoftonline.com/common/oauth2/deviceauth",
            "https://login.live.com/oauth20_remoteconnect.srf",
            "https://aka.ms/devicelogin",
        ] {
            assert!(is_microsoft_url(ok), "{ok}");
        }
        for bad in [
            "http://microsoft.com/devicelogin",
            "https://evil.example/devicelogin",
            "https://microsoft.com.evil.example/x",
            "https://evilmicrosoft.com/x",
            "https://microsoft.com@evil.example/x",
            "https://evil.example\\@microsoft.com/",
            "https://",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "",
        ] {
            assert!(!is_microsoft_url(bad), "{bad}");
        }
    }

    #[test]
    fn the_folder_dialog_output_is_read() {
        assert_eq!(
            parse_folder_output(b"/Users/me/Documents/Emily/\n"),
            Some("/Users/me/Documents/Emily".into())
        );
        assert_eq!(
            parse_folder_output(b"C:\\Users\\me\\Emily"),
            Some("C:\\Users\\me\\Emily".into())
        );
        assert_eq!(parse_folder_output(b"/\n"), Some("/".into()));
        assert_eq!(parse_folder_output(b""), None);
        assert_eq!(parse_folder_output(b"\n"), None);
    }

    #[test]
    fn the_test_model_is_the_one_in_use_or_the_suggestion() {
        let cfg = Config::default();
        assert_eq!(
            test_model(&cfg, "deepseek").as_deref(),
            Some("deepseek-flash")
        );
        assert_eq!(
            test_model(&cfg, "groq").as_deref(),
            Some("openai/gpt-oss-120b")
        );
        assert_eq!(test_model(&cfg, "xai"), None);
    }

    #[test]
    fn links_open_their_fixed_page_and_only_a_web_sign_in_page() {
        assert_eq!(
            link_target(Link::MicrophoneSettings, None).as_deref(),
            Some("ms-settings:privacy-microphone")
        );
        assert_eq!(
            link_target(
                Link::MicrosoftDevice,
                Some("https://microsoft.com/devicelogin")
            )
            .as_deref(),
            Some("https://microsoft.com/devicelogin")
        );
        assert_eq!(link_target(Link::MicrosoftDevice, Some("file:///x")), None);
        assert_eq!(link_target(Link::MicrosoftDevice, None), None);
    }

    #[test]
    fn microphone_messages_are_plain() {
        assert!(mic_message(&AudioError::PermissionDenied).contains("not allowed"));
        assert!(mic_message(&AudioError::NoInputDevice).contains("No microphone"));
    }

    #[test]
    fn step_names_round_trip() {
        for name in [
            "welcome",
            "key",
            "models",
            "microphone",
            "wake",
            "voice",
            "microsoft",
            "login",
            "done",
        ] {
            assert_eq!(step_by_name(name).map(StepId::as_str), Some(name));
        }
        assert_eq!(step_by_name("../x"), None);
    }
}
