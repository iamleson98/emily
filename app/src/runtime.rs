//! Construction of the long-lived components shared by `run`, `listen`, `chat` and `ask`.
//!
//! Everything that is independent is built concurrently: the speech model (about a second for
//! the turbo model), the voice, the audio output and the agent (providers, memory, tools, MCP
//! servers) all load at the same time, so start-up costs the slowest part, not the sum. What a
//! command does not need is not built at all ([`Needs`]).
//!
//! Missing models or keys do not abort start-up. They become [`Problem`]s: the app still comes
//! up, shows "Setup needed", and explains the fix out loud when you press the hotkey.
//!
//! A config reload builds the new [`Runtime`] from the old one's [`Reuse`] snapshot: every
//! component whose configuration did not change is shared, not rebuilt, so a reload does not
//! hold two speech models in memory or reconnect every MCP server.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use emily_agent::{
    Agent, JobRegistry, ScheduleRegistry, ScheduleRunner, TimerRegistry, Tool, ToolRegistry, mcp,
};
use emily_audio::{MicHub, Player};
use emily_core::Config;
use emily_core::config::{LlmConfig, ProviderConfig, ProviderKind, TtsBackend};
use emily_llm::anthropic::AnthropicProvider;
use emily_llm::openai::OpenAiCompatProvider;
use emily_llm::{ChatRequest, EventStream, LlmError, LlmProvider, Message};
use emily_memory::{ConversationLog, Memory, MemoryKind, MemoryStore};
use emily_plugin::PluginSet;
use emily_stt::{LazyStt, SpeechToText, TranscribeOptions};
use emily_tts::{SystemTts, TextToSpeech, TtsError};
use futures::future::BoxFuture;
use tokio::sync::Mutex;

use crate::errors::{self, Msg};
use crate::phrases::CachedTts;
use crate::plugins;
use crate::ui::CardRelay;

/// How long the conversational (`fast`) provider may take to produce its first event before the
/// turn fails with a friendly message instead of minutes of silence.
pub const FAST_FIRST_EVENT_TIMEOUT: Duration = Duration::from_secs(12);

/// Directory holding one markdown file per memory.
pub fn memory_dir() -> Result<PathBuf> {
    Ok(emily_core::paths::data_dir()?.join("memory"))
}

/// Path of the append-only conversation log.
pub fn conversation_log_path() -> Result<PathBuf> {
    Ok(emily_core::paths::data_dir()?.join("conversations.jsonl"))
}

/// Something that is not working but did not stop the app from starting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// Which component (`"speech model"`, `"language model"`, ...).
    pub component: &'static str,
    /// What is wrong and how to fix it, for logs, `doctor` and the tray.
    pub detail: String,
    /// What Emily says when the hotkey is pressed. `None` for warnings that leave the app usable.
    pub spoken: Option<String>,
}

impl Problem {
    fn blocking(component: &'static str, detail: String, spoken: String) -> Self {
        Self {
            component,
            detail,
            spoken: Some(spoken),
        }
    }

    fn warning(component: &'static str, detail: String) -> Self {
        Self {
            component,
            detail,
            spoken: None,
        }
    }
}

/// Which parts a command needs. Parts that are not needed are never constructed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Needs {
    /// Speech recognition.
    pub stt: bool,
    /// Speech synthesis.
    pub tts: bool,
    /// Audio output (required when `tts` is, unless the command never plays audio).
    pub player: bool,
    /// The shared microphone ([`MicHub`]) for the wake word and conversation recordings.
    pub mic: bool,
    /// The conversational agent.
    pub agent: bool,
    /// Folding finished sessions into long-term memory (needs an extra provider and a store).
    pub consolidator: bool,
}

impl Needs {
    /// Everything: the voice assistant.
    pub const VOICE: Self = Self {
        stt: true,
        tts: true,
        player: true,
        mic: true,
        agent: true,
        consolidator: true,
    };

    /// A text REPL (`chat`), optionally with spoken answers. Sessions are consolidated at the
    /// end.
    pub const fn chat(speak: bool) -> Self {
        Self {
            stt: false,
            tts: speak,
            player: speak,
            mic: false,
            agent: true,
            consolidator: true,
        }
    }

    /// A one-shot question (`ask`). No microphone model, no voice and no audio output unless
    /// `speak`, and no memory consolidation: one question is not a session worth summarising.
    pub const fn ask(speak: bool) -> Self {
        Self {
            consolidator: false,
            ..Self::chat(speak)
        }
    }
}

/// Folds finished sessions into long-term memory with the `extract` profile's provider.
#[derive(Clone)]
pub struct Consolidator {
    store: Arc<MemoryStore>,
    log: Option<Arc<ConversationLog>>,
    log_retention_days: u32,
    provider: Arc<dyn LlmProvider>,
    model: String,
    /// The extract profile's reasoning effort (see `emily_memory::extraction_effort`).
    reasoning_effort: Option<String>,
}

impl Consolidator {
    /// Run consolidation over a finished conversation. Errors are logged, never returned.
    pub async fn run(&self, history: Vec<Message>) {
        let started = Instant::now();
        match emily_memory::consolidate_with(
            &self.store,
            &*self.provider,
            &self.model,
            self.reasoning_effort.as_deref(),
            &history,
        )
        .await
        {
            Ok(report) => tracing::info!(
                added = report.added.len(),
                updated = report.updated.len(),
                deleted = report.deleted.len(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "memory consolidation finished"
            ),
            Err(e) => tracing::warn!("memory consolidation failed: {e}"),
        }
        // Weekly tidy (duplicate merge, stale retirement, log trim); at most once per 7 days.
        let step = emily_memory::tidy::LlmStep {
            provider: &*self.provider,
            model: &self.model,
            reasoning_effort: self.reasoning_effort.as_deref(),
        };
        match emily_memory::tidy::run_if_due(
            &self.store,
            self.log.as_deref(),
            Some(step),
            self.log_retention_days,
        )
        .await
        {
            Ok(Some(r)) => tracing::info!(
                clusters = r.clusters.len(),
                retired = r.retired.len(),
                pruned = r.pruned.len(),
                log_removed = r.log_removed,
                "memory tidy finished"
            ),
            Ok(None) => {}
            Err(e) => tracing::warn!("memory tidy failed: {e}"),
        }
    }
}

/// A provider that fails every request with a clear message. Stands in for the `smart`
/// provider when its key is missing, so `deep_work` reports the problem instead of the whole
/// agent being unavailable.
struct UnavailableProvider {
    id: String,
    reason: String,
}

impl LlmProvider for UnavailableProvider {
    fn stream(&self, _request: ChatRequest) -> BoxFuture<'_, Result<EventStream, LlmError>> {
        let err = LlmError::Config(format!(
            "provider `{}` is unavailable: {}",
            self.id, self.reason
        ));
        Box::pin(async move { Err(err) })
    }

    fn id(&self) -> &str {
        &self.id
    }
}

// ---------------------------------------------------------------------------------------------
// Providers
// ---------------------------------------------------------------------------------------------

/// Everything that decides how a provider behaves, so a reload can tell whether the one it
/// already has is still the right one. The API key is compared by hash: a key rotated with
/// `emily keys set` is noticed without keeping a second copy of the secret.
#[derive(Clone, PartialEq)]
struct Fingerprint {
    cfg: ProviderConfig,
    key_hash: Option<u64>,
    connect_timeout_secs: u64,
    first_event_timeout: Option<Duration>,
}

impl Fingerprint {
    fn new(
        cfg: &ProviderConfig,
        key: Option<&str>,
        connect_timeout_secs: u64,
        first_event_timeout: Option<Duration>,
    ) -> Self {
        let key_hash = key.map(|k| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            k.hash(&mut h);
            h.finish()
        });
        Self {
            cfg: cfg.clone(),
            key_hash,
            connect_timeout_secs,
            first_event_timeout,
        }
    }
}

#[derive(Clone)]
struct Pooled {
    fingerprint: Fingerprint,
    provider: Arc<dyn LlmProvider>,
}

/// The providers a runtime was built with, kept so the next one can share them.
#[derive(Clone, Default)]
pub struct ProviderPool {
    built: HashMap<String, Pooled>,
}

#[cfg(test)]
impl ProviderPool {
    /// Number of providers held.
    fn len(&self) -> usize {
        self.built.len()
    }
}

/// Build one provider. `first_event_timeout` makes a stalled or unreachable endpoint fail with
/// [`LlmError::Timeout`] instead of leaving the user waiting.
fn construct_provider(
    id: &str,
    cfg: &ProviderConfig,
    key: Option<String>,
    connect_timeout: Duration,
    first_event_timeout: Option<Duration>,
) -> Result<Arc<dyn LlmProvider>, LlmError> {
    Ok(match cfg.kind {
        ProviderKind::Anthropic => {
            let key = key
                .ok_or_else(|| LlmError::Config("anthropic provider requires an API key".into()))?;
            let mut p = AnthropicProvider::new(
                id,
                &cfg.base_url,
                key,
                cfg.headers.clone(),
                connect_timeout,
            )?;
            if let Some(t) = first_event_timeout {
                p = p.with_first_event_timeout(t);
            }
            Arc::new(p)
        }
        ProviderKind::OpenaiCompatible => {
            let mut p = OpenAiCompatProvider::new(
                id,
                &cfg.base_url,
                key,
                cfg.headers.clone(),
                connect_timeout,
            )?;
            if let Some(t) = first_event_timeout {
                p = p.with_first_event_timeout(t);
            }
            Arc::new(p)
        }
    })
}

/// Builds each provider once and shares it between the profiles that use it, reusing the one a
/// previous runtime built when nothing about it changed. A provider with a first-event timeout
/// is a separate instance from one without: the conversation wants an answer in seconds,
/// `deep_work` and memory extraction legitimately think for much longer.
struct ProviderCache<'a> {
    llm: &'a LlmConfig,
    previous: ProviderPool,
    built: ProviderPool,
}

impl<'a> ProviderCache<'a> {
    fn new(llm: &'a LlmConfig, previous: ProviderPool) -> Self {
        Self {
            llm,
            previous,
            built: ProviderPool::default(),
        }
    }

    fn get(
        &mut self,
        id: &str,
        first_event_timeout: Option<Duration>,
    ) -> Result<Arc<dyn LlmProvider>, LlmError> {
        let slot = format!("{id}/{}", first_event_timeout.map_or(0, |t| t.as_millis()));
        if let Some(p) = self.built.built.get(&slot) {
            return Ok(Arc::clone(&p.provider));
        }
        let cfg = self.llm.resolve_provider(id)?;
        let key = match &cfg.key_id {
            Some(key_id) => Some(emily_core::secrets::resolve(
                key_id,
                cfg.key_env.as_deref(),
            )?),
            None => None,
        };
        let fingerprint = Fingerprint::new(
            &cfg,
            key.as_deref(),
            self.llm.connect_timeout_secs,
            first_event_timeout,
        );
        let provider = match self.previous.built.get(&slot) {
            Some(old) if old.fingerprint == fingerprint => {
                tracing::debug!(provider = id, "reusing the provider from before the reload");
                Arc::clone(&old.provider)
            }
            _ => construct_provider(
                id,
                &cfg,
                key,
                Duration::from_secs(self.llm.connect_timeout_secs.max(1)),
                first_event_timeout,
            )?,
        };
        self.built.built.insert(
            slot,
            Pooled {
                fingerprint,
                provider: Arc::clone(&provider),
            },
        );
        Ok(provider)
    }

    fn into_pool(self) -> ProviderPool {
        self.built
    }
}

// ---------------------------------------------------------------------------------------------
// MCP
// ---------------------------------------------------------------------------------------------

/// Connected MCP servers and the tools they offer. Shared between runtimes across a reload;
/// the servers are disconnected when the last runtime using them is shut down.
pub struct McpSet {
    handles: mcp::McpHandles,
    tools: Vec<Arc<dyn Tool>>,
    /// How many servers the config asked for (some may have failed to connect).
    configured: usize,
}

impl McpSet {
    /// Every configured server connected, so a reload has nothing to retry.
    fn is_complete(&self) -> bool {
        self.handles.servers().count() == self.configured
    }

    /// Disconnect the servers, unless another runtime still shares them.
    pub async fn shutdown(self: Arc<Self>) {
        if let Ok(set) = Arc::try_unwrap(self) {
            set.handles.shutdown().await;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Reuse across a reload
// ---------------------------------------------------------------------------------------------

/// Which components of an existing runtime are still available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Have {
    /// A speech recogniser was loaded.
    pub stt: bool,
    /// The configured voice (not the fallback) was loaded.
    pub tts: bool,
    /// An audio output was opened.
    pub player: bool,
    /// The memory store was opened.
    pub memory: bool,
    /// Every configured MCP server connected.
    pub mcp: bool,
}

/// Which of those can be shared with a runtime built from a new config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// Keep the speech recogniser.
    pub stt: bool,
    /// Keep the voice (and the phrases already synthesised with it).
    pub tts: bool,
    /// Keep the audio output.
    pub player: bool,
    /// Keep the memory store and conversation log.
    pub memory: bool,
    /// Keep the MCP connections.
    pub mcp: bool,
}

/// Decide what a reload can share. A component is kept only if it exists and the settings that
/// shape *it* are unchanged; settings read at use time (languages, beam size, vocabulary, ...)
/// do not force a reload of the model.
pub fn plan_reuse(old: &Config, new: &Config, have: Have) -> Plan {
    Plan {
        stt: have.stt
            && old.stt.model == new.stt.model
            && old.stt.threads == new.stt.threads
            && old.stt.gpu == new.stt.gpu,
        tts: have.tts && old.tts == new.tts,
        player: have.player && old.audio.output_device == new.audio.output_device,
        memory: have.memory
            && old.memory.enabled == new.memory.enabled
            && old.memory.conversation_log == new.memory.conversation_log,
        mcp: have.mcp && old.mcp == new.mcp,
    }
}

/// A snapshot of a runtime's shareable components, taken before a reload builds its successor.
#[derive(Clone)]
pub struct Reuse {
    cfg: Arc<Config>,
    stt: Option<Arc<dyn SpeechToText>>,
    tts: Option<Arc<CachedTts>>,
    tts_is_fallback: bool,
    player: Option<Player>,
    hub: Option<MicHub>,
    memory: Option<Arc<MemoryStore>>,
    log: Option<Arc<ConversationLog>>,
    mcp: Option<Arc<McpSet>>,
    providers: ProviderPool,
    /// The background job's registry always survives a reload: a task that is running keeps
    /// running, and its result still reaches the orchestrator.
    jobs: JobRegistry,
    /// Timers and alarms likewise keep running (and are not duplicated) across a reload.
    timers: TimerRegistry,
    /// Schedules too: they are saved, and their one listener is the orchestrator.
    schedules: ScheduleRegistry,
    /// The plugins stay as they are, with their state, while the `[plugins]` config is the same.
    plugins: Arc<PluginSet>,
    /// Always kept: the plugins' cards must keep reaching the UI.
    card_relay: CardRelay,
}

impl Reuse {
    fn have(&self) -> Have {
        Have {
            stt: self.stt.is_some(),
            tts: self.tts.is_some() && !self.tts_is_fallback,
            player: self.player.is_some(),
            memory: self.memory.is_some(),
            mcp: self.mcp.as_ref().is_some_and(|m| m.is_complete()),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The runtime
// ---------------------------------------------------------------------------------------------

/// The agent and everything that hangs off it.
struct AgentParts {
    agent: Agent,
    fast: Arc<dyn LlmProvider>,
    memory: Option<Arc<MemoryStore>>,
    log: Option<Arc<ConversationLog>>,
    consolidator: Option<Consolidator>,
    mcp: Arc<McpSet>,
    providers: ProviderPool,
    tool_hints: Vec<String>,
    /// Runs `ask` schedules; only with a registry that rings.
    schedule_runner: Option<Arc<ScheduleRunner>>,
}

/// All long-lived components of a running app.
pub struct Runtime {
    /// The configuration these components were built from.
    pub cfg: Arc<Config>,
    /// Audio output, when requested.
    pub player: Option<Player>,
    /// The one microphone stream every listener shares, when requested. It opens when something
    /// subscribes and closes when nothing does, so holding it costs nothing.
    pub hub: Option<MicHub>,
    /// Speech recognition, when requested and loadable.
    pub stt: Option<Arc<dyn SpeechToText>>,
    /// Speech synthesis, when requested. Answers pre-synthesised phrases from memory.
    pub tts: Option<Arc<CachedTts>>,
    /// The agent, shared between the orchestrator and the turn task. One turn runs at a time.
    pub agent: Option<Arc<Mutex<Agent>>>,
    /// The `fast` provider, kept for connection warm-up.
    pub fast: Option<Arc<dyn LlmProvider>>,
    /// Id of the `fast` provider (for messages).
    pub fast_provider_id: String,
    /// Long-term memory.
    pub memory: Option<Arc<MemoryStore>>,
    log: Option<Arc<ConversationLog>>,
    /// Memory consolidation, when enabled and the extract provider is available.
    pub consolidator: Option<Consolidator>,
    /// Keeps MCP servers connected.
    pub mcp: Option<Arc<McpSet>>,
    /// What is not working.
    pub problems: Vec<Problem>,
    /// The background job (`deep_work`) and its result, shared with the tools. Owned here so it
    /// outlives the agent: a config reload rebuilds the tools but not the job.
    pub jobs: JobRegistry,
    /// Active timers and alarms, shared with the tools; owned here for the same reason.
    pub timers: TimerRegistry,
    /// Schedules and check-in bookkeeping, shared with the `schedule` tool.
    pub schedules: ScheduleRegistry,
    /// Runs `ask` schedules in the background (restricted tools, nothing staged ever runs).
    pub schedule_runner: Option<Arc<ScheduleRunner>>,
    /// The enabled plugins (empty unless the config turns some on), shared by the agent's tools
    /// and the orchestrator's turn claiming.
    pub plugins: Arc<PluginSet>,
    /// Where plugin cards go once the orchestrator has connected its UI.
    pub card_relay: CardRelay,
    providers: ProviderPool,
    /// Spoken hints of the registered tools, for the phrase cache.
    tool_hints: Vec<String>,
    /// Same for the recogniser.
    stt_is_new: bool,
    /// Loads and unloads the memory search model alongside the speech models.
    embed: Arc<EmbedSlot>,
}

/// Lifecycle of the memory search model (sentence embeddings). It is loaded with the speech
/// models when a conversation starts and dropped after the same idle period, so it costs
/// nothing while Emily waits for the wake word. Without the model file, memory search simply
/// stays keyword-only.
#[derive(Default)]
struct EmbedSlot {
    /// Bumped on every use; an unload timer only fires if no use happened after it was set.
    generation: std::sync::atomic::AtomicU64,
    /// Held while loading or embedding in the background, so an unload never races it.
    busy: std::sync::Mutex<()>,
}

impl Runtime {
    /// Build every requested component concurrently. Only a missing audio output (when needed)
    /// is an error; everything else is recorded in [`Runtime::problems`].
    pub async fn build(cfg: Arc<Config>, needs: Needs) -> Result<Self> {
        Self::build_from(cfg, needs, None).await
    }

    /// Like [`Runtime::build`], sharing whatever `reuse` holds that the new config does not
    /// change. This is what a config reload uses.
    pub async fn rebuild(cfg: Arc<Config>, needs: Needs, reuse: Reuse) -> Result<Self> {
        Self::build_from(cfg, needs, Some(reuse)).await
    }

    async fn build_from(cfg: Arc<Config>, needs: Needs, reuse: Option<Reuse>) -> Result<Self> {
        let models_dir = if needs.stt || needs.tts {
            emily_core::paths::models_dir()?
        } else {
            PathBuf::new()
        };
        let plan = reuse.as_ref().map(|r| plan_reuse(&r.cfg, &cfg, r.have()));
        let keep = |pick: fn(&Plan) -> bool| plan.as_ref().is_some_and(pick);
        let old = reuse.as_ref();
        let jobs = old.map(|r| r.jobs.clone()).unwrap_or_default();
        let timers = old
            .map(|r| r.timers.clone())
            .unwrap_or_else(|| open_timers(&cfg, needs));
        let schedules = old
            .map(|r| r.schedules.clone())
            .unwrap_or_else(|| open_schedules(&cfg, needs));

        let card_relay = old.map(|r| r.card_relay.clone()).unwrap_or_default();
        let (plugins, plugin_problems) = build_plugins(&cfg, needs, old, &card_relay);

        let (stt, tts, player, agent) = tokio::join!(
            async {
                if !needs.stt {
                    return None;
                }
                if keep(|p| p.stt)
                    && let Some(stt) = old.and_then(|r| r.stt.clone())
                {
                    stt.set_idle_unload(idle_unload(&cfg));
                    return Some(Ok((stt, false)));
                }
                Some(load_stt(&cfg, &models_dir).await.map(|s| (s, true)))
            },
            async {
                if !needs.tts {
                    return None;
                }
                if keep(|p| p.tts)
                    && let Some(tts) = old.and_then(|r| r.tts.clone())
                {
                    tts.set_idle_unload(idle_unload(&cfg));
                    return Some(Ok((tts, None)));
                }
                Some(
                    load_tts(&cfg, &models_dir, true).await.map(|(engine, warning)| {
                        // Fixed phrases are remembered between launches (see `phrases`).
                        let cache = emily_core::paths::cache_dir().ok().map(|d| d.join("phrases"));
                        (Arc::new(CachedTts::with_disk(engine, cache)), warning)
                    }),
                )
            },
            async {
                if !needs.player {
                    return None;
                }
                if keep(|p| p.player)
                    && let Some(player) = old.and_then(|r| r.player.clone())
                {
                    return Some(Ok(player));
                }
                Some(open_player(&cfg).await)
            },
            async {
                if needs.agent {
                    Some(
                        build_agent(
                            &cfg,
                            needs,
                            old,
                            plan,
                            emily_agent::Registries {
                                jobs: jobs.clone(),
                                timers: timers.clone(),
                                schedules: schedules.clone(),
                            },
                            &plugins,
                        )
                        .await,
                    )
                } else {
                    None
                }
            },
        );

        let mut problems: Vec<Problem> = plugin_problems;
        let (stt, stt_is_new) = match stt {
            Some(Ok((s, fresh))) => (Some(s), fresh),
            Some(Err(p)) => {
                problems.push(p);
                (None, false)
            }
            None => (None, false),
        };
        let tts = match tts {
            Some(Ok((engine, warning))) => {
                problems.extend(warning);
                Some(engine)
            }
            Some(Err(p)) => {
                problems.push(p);
                None
            }
            None => None,
        };
        let player = match player {
            Some(Ok(p)) => Some(p),
            Some(Err(e)) => return Err(e),
            None => None,
        };
        let hub = needs
            .mic
            .then(|| microphone_hub(&cfg, old.and_then(|r| r.hub.clone())));
        // Speech plays through the echo-cancelling stream while the hub runs it.
        if let (Some(player), Some(hub)) = (&player, &hub) {
            player.set_echo(Some(hub.echo_link()));
        }
        let fast_provider_id = cfg
            .llm
            .profile(&cfg.llm.fast_profile)
            .map(|p| p.provider.clone())
            .unwrap_or_default();
        let (agent, fast, memory, log, consolidator, mcp, providers, tool_hints, schedule_runner) = match agent {
            Some(Ok(parts)) => (
                Some(Arc::new(Mutex::new(parts.agent))),
                Some(parts.fast),
                parts.memory,
                parts.log,
                parts.consolidator,
                Some(parts.mcp),
                parts.providers,
                parts.tool_hints,
                parts.schedule_runner,
            ),
            Some(Err(p)) => {
                problems.push(p);
                (
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    ProviderPool::default(),
                    Vec::new(),
                    None,
                )
            }
            None => (
                None,
                None,
                None,
                None,
                None,
                None,
                ProviderPool::default(),
                Vec::new(),
                None,
            ),
        };
        for p in &problems {
            tracing::warn!(component = p.component, "{}", p.detail);
        }
        Ok(Self {
            cfg,
            player,
            hub,
            stt,
            tts,
            agent,
            fast,
            fast_provider_id,
            memory,
            log,
            consolidator,
            mcp,
            problems,
            jobs,
            timers,
            schedules,
            schedule_runner,
            plugins,
            card_relay,
            providers,
            tool_hints,
            stt_is_new,
            embed: Arc::new(EmbedSlot::default()),
        })
    }

    /// What a reload can share with the runtime it builds next.
    pub fn reuse(&self) -> Reuse {
        Reuse {
            cfg: Arc::clone(&self.cfg),
            stt: self.stt.clone(),
            tts: self.tts.clone(),
            tts_is_fallback: self.problems.iter().any(|p| p.component == "voice"),
            player: self.player.clone(),
            hub: self.hub.clone(),
            memory: self.memory.clone(),
            log: self.log.clone(),
            mcp: self.mcp.clone(),
            providers: self.providers.clone(),
            jobs: self.jobs.clone(),
            timers: self.timers.clone(),
            schedules: self.schedules.clone(),
            plugins: Arc::clone(&self.plugins),
            card_relay: self.card_relay.clone(),
        }
    }

    /// The message to speak when a hotkey press cannot start a conversation, if any component
    /// that the voice loop needs is missing.
    pub fn setup_hint(&self) -> Option<String> {
        self.problems.iter().find_map(|p| p.spoken.clone())
    }

    /// One-line description of the problems, for the tray status.
    pub fn problem_summary(&self) -> Option<String> {
        let first = self.problems.first()?;
        Some(format!(
            "Setup needed: {}",
            first.detail.lines().next().unwrap_or_default()
        ))
    }

    /// The agent, or an error explaining why there is none.
    pub fn require_agent(&self) -> Result<Arc<Mutex<Agent>>> {
        self.agent.clone().ok_or_else(|| {
            let why = self
                .problems
                .iter()
                .find(|p| p.component == "language model")
                .map_or_else(
                    || "the agent could not be built".to_owned(),
                    |p| p.detail.clone(),
                );
            anyhow!(why)
        })
    }

    /// The fixed sentences worth having ready as audio: the apologies and error notices first
    /// (they are said under stress), then the hints of the tools that exist, then whatever a
    /// missing component makes the hotkey say.
    pub fn fixed_phrases(&self) -> Vec<String> {
        // Including "You're welcome." and "Still working on it.": both must be instant.
        let mut phrases = errors::fixed_notices(&self.fast_provider_id);
        phrases.extend(self.tool_hints.iter().cloned());
        phrases.push(crate::speak::WORKING_HINT.to_owned());
        for problem in &self.problems {
            if let Some(spoken) = &problem.spoken {
                phrases.push(spoken.clone());
            }
        }
        let mut seen = HashSet::new();
        phrases.retain(|p| seen.insert(p.clone()));
        phrases
    }

    /// Disconnect MCP servers (waits for their child processes to exit), unless the runtime that
    /// replaced this one still uses them.
    pub async fn shutdown(self) {
        if let Some(tts) = &self.tts
            && Arc::strong_count(tts) == 1
        {
            tts.cancel_warming();
        }
        if let Some(mcp) = self.mcp {
            mcp.shutdown().await;
        }
    }

    /// Start loading the speech recogniser and the voice in the background, both at once. They
    /// are unloaded while idle; this runs when a conversation starts so they are ready by the
    /// time the user stops talking (recogniser) and the first sentence of the reply exists
    /// (voice). Returns at once; a model that is already loaded just has its idle timer reset.
    pub fn prewarm_models(&self) {
        if let Some(stt) = &self.stt {
            stt.prewarm();
        }
        if let Some(tts) = &self.tts {
            TextToSpeech::prewarm(&**tts);
        }
        self.prewarm_embedder();
    }

    /// Load the memory search model in the background (if it is downloaded and not loaded),
    /// embed any memories that have no vector yet, and schedule its unload after the idle
    /// period. Each call pushes the unload back.
    fn prewarm_embedder(&self) {
        use std::sync::atomic::Ordering;
        let Some(store) = self.memory.clone() else {
            return;
        };
        let slot = Arc::clone(&self.embed);
        let generation = slot.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let idle = idle_unload(&self.cfg);
        let load_slot = Arc::clone(&slot);
        let load_store = Arc::clone(&store);
        tokio::task::spawn_blocking(move || {
            let _busy = load_slot.busy.lock().unwrap_or_else(|e| e.into_inner());
            if load_store.embedder().is_none() {
                let Ok(dir) = emily_core::paths::models_dir() else {
                    return;
                };
                let started = Instant::now();
                let Some(embedder) = emily_memory::load_embedder(&dir) else {
                    return;
                };
                load_store.set_embedder(Some(embedder));
                tracing::info!(
                    model = "memory-search",
                    load_ms = started.elapsed().as_millis() as u64,
                    "models loaded"
                );
            }
            match load_store.embed_pending(8) {
                Ok(0) => {}
                Ok(n) => tracing::info!(memories = n, "embedded memories for search"),
                Err(e) => tracing::warn!("embedding memories failed: {e}"),
            }
        });
        if idle.is_zero() {
            return;
        }
        tokio::spawn(async move {
            tokio::time::sleep(idle).await;
            if slot.generation.load(Ordering::SeqCst) != generation {
                return;
            }
            let _ = tokio::task::spawn_blocking(move || {
                let _busy = slot.busy.lock().unwrap_or_else(|e| e.into_inner());
                if slot.generation.load(Ordering::SeqCst) == generation
                    && store.embedder().is_some()
                {
                    store.set_embedder(None);
                    tracing::info!(model = "memory-search", "models unloaded");
                }
            })
            .await;
        });
    }

    /// Run speech recognition and synthesis once, in the background, so the first real request
    /// does not pay for shader compilation and cold caches, and synthesise the fixed phrases so
    /// they play without delay.
    pub fn spawn_warmup(&self) {
        if self.stt_is_new
            && let Some(stt) = self.stt.clone()
        {
            let opts = TranscribeOptions {
                languages: self.cfg.stt.languages.clone(),
                vocabulary: Vec::new(),
                previous_text: None,
                prefer: None,
                beam_size: self.cfg.stt.beam_size,
                cancel: None,
            };
            tokio::task::spawn_blocking(move || {
                let started = Instant::now();
                let silence = vec![0.0f32; emily_audio::STT_SAMPLE_RATE as usize / 2];
                match stt.transcribe(&silence, &opts) {
                    Ok(_) => tracing::debug!(
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "stt warm-up done"
                    ),
                    Err(e) => tracing::debug!("stt warm-up failed: {e}"),
                }
            });
        }
        if let Some(tts) = self.tts.clone() {
            let kokoro = self.cfg.tts.backend == TtsBackend::Kokoro;
            let phrases = self.fixed_phrases();
            tokio::task::spawn_blocking(move || {
                let started = Instant::now();
                // Whatever the voice needs before its first sentence (the routed voice lists
                // the system voices and creates its backends).
                TextToSpeech::warm(&*tts);
                if !kokoro {
                    return;
                }
                // Phrases saved by an earlier launch need no synthesis, and then the voice
                // model is not loaded at all: it loads when a conversation starts.
                let (added, synthesised) = tts.warm_phrases_counted(&phrases);
                tracing::debug!(
                    added,
                    synthesised,
                    cached = tts.len(),
                    bytes = tts.bytes(),
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "fixed phrases ready"
                );
            });
        }
    }
}

/// The microphone hub for `cfg`: the previous runtime's (kept open across a reload, pointed at
/// the configured device) or a new one. Creating it opens nothing.
fn microphone_hub(cfg: &Config, previous: Option<MicHub>) -> MicHub {
    let device = Some(cfg.audio.input_device.clone()).filter(|d| !d.trim().is_empty());
    match previous {
        Some(hub) => {
            // Off the caller: reopening the microphone can block for seconds (see `hub_worker`).
            let h = hub.clone();
            drop(crate::hub_worker::submit(move || h.set_device(device)));
            hub
        }
        None => MicHub::new(device),
    }
}

/// How long the speech models may sit unused before they are unloaded (zero: never).
pub fn idle_unload(cfg: &Config) -> Duration {
    Duration::from_secs(u64::from(cfg.assistant.idle_unload_secs))
}

/// Prepare the speech recogniser. The model itself (about 600 MB) is not loaded here: it loads
/// on the first transcription or [`Runtime::prewarm_models`] and is unloaded after
/// `assistant.idle_unload_secs` without use. Only the file is checked, so a missing model is
/// still a start-up [`Problem`].
pub async fn load_stt(cfg: &Config, models_dir: &Path) -> Result<Arc<dyn SpeechToText>, Problem> {
    let path = emily_stt::models::resolve_path(&cfg.stt.model, models_dir);
    let (threads, gpu) = (cfg.stt.threads, cfg.stt.gpu);
    let loaded = LazyStt::new(&path, threads, gpu, idle_unload(cfg));
    match loaded {
        Ok(stt) => Ok(Arc::new(stt)),
        Err(e @ emily_stt::SttError::ModelMissing(_)) => Err(Problem::blocking(
            "speech model",
            e.to_string(),
            errors::say(Msg::SttMissing),
        )),
        Err(e) => Err(Problem::blocking(
            "speech model",
            format!("{e}; run `emily doctor`"),
            errors::say(Msg::SttLoadFailed),
        )),
    }
}

/// Load the configured voice. With `fall_back`, a missing or broken Kokoro model degrades to the
/// macOS system voice (plus a warning) instead of failing.
pub async fn load_tts(
    cfg: &Config,
    models_dir: &Path,
    fall_back: bool,
) -> Result<(Arc<dyn TextToSpeech>, Option<Problem>), Problem> {
    let tts_cfg = cfg.tts.clone();
    let dir = models_dir.to_owned();
    let idle = idle_unload(cfg);
    // Verifies the Kokoro files but does not load the model (see `Runtime::prewarm_models`).
    let built =
        tokio::task::spawn_blocking(move || emily_tts::from_config_lazy(&tts_cfg, &dir, idle))
            .await
            .map_err(|e| {
                Problem::blocking(
                    "voice",
                    format!("loading the voice failed: {e}"),
                    errors::say(Msg::Generic),
                )
            })?;
    match built {
        Ok(engine) => Ok((Arc::from(engine), None)),
        Err(e) if fall_back => {
            let hint = match &e {
                TtsError::ModelMissing { .. } | TtsError::UnknownModel(_) => e.to_string(),
                other => format!("{other}; run `emily doctor`"),
            };
            let system = SystemTts::new(None, cfg.tts.speed);
            Ok((
                Arc::new(system),
                Some(Problem::warning(
                    "voice",
                    format!("using the system voice instead: {hint}"),
                )),
            ))
        }
        Err(e) => Err(Problem::blocking(
            "voice",
            e.to_string(),
            errors::say(Msg::Generic),
        )),
    }
}

/// Open the audio output named in the config (or the system default).
pub async fn open_player(cfg: &Config) -> Result<Player> {
    let device = Some(cfg.audio.output_device.clone()).filter(|d| !d.trim().is_empty());
    tokio::task::spawn_blocking(move || Player::new(device))
        .await
        .context("audio output task failed")?
        .context("could not open the audio output")
}

/// Every phrase a registered tool may speak while it runs, in registration order, for the
/// phrase cache.
fn tool_hints(tools: &ToolRegistry) -> Vec<String> {
    // Also the tools of packs that are not loaded yet: their phrases must be ready when loaded.
    tools
        .every_tool()
        .iter()
        .flat_map(|tool| tool.cached_hints())
        .collect()
}

/// Whether finished sessions are folded into memory: the command wants it and the config
/// allows it.
fn wants_consolidation(cfg: &Config, needs: Needs) -> bool {
    needs.consolidator && cfg.memory.enabled && cfg.memory.auto_extract
}

/// The timer registry. Only the voice assistant keeps timers on disk (a one-shot command or a
/// test must not ring, or consume, the assistant's timers); everything else keeps them in memory.
fn open_timers(cfg: &Config, needs: Needs) -> TimerRegistry {
    if cfg.tools.timers
        && needs.mic
        && let Some(path) = TimerRegistry::default_path()
    {
        return TimerRegistry::open(path);
    }
    TimerRegistry::in_memory()
}

/// The schedule registry. Like the timers: only the voice assistant keeps schedules on disk and
/// fires them; a one-shot command or a test keeps them in memory, where nothing is offered.
fn open_schedules(cfg: &Config, needs: Needs) -> ScheduleRegistry {
    if cfg.tools.schedules
        && needs.mic
        && let Some(path) = ScheduleRegistry::default_path()
    {
        return ScheduleRegistry::open(path);
    }
    ScheduleRegistry::in_memory()
}

/// The plugins the config enables, built once and kept across reloads that do not change
/// `[plugins]`. Only a run with an agent needs them. A plugin that cannot be built is a
/// warning, not a failure: the other plugins and Emily still start.
fn build_plugins(
    cfg: &Config,
    needs: Needs,
    old: Option<&Reuse>,
    relay: &CardRelay,
) -> (Arc<PluginSet>, Vec<Problem>) {
    if !needs.agent {
        return (Arc::default(), Vec::new());
    }
    if let Some(old) = old.filter(|r| r.cfg.plugins == cfg.plugins) {
        return (Arc::clone(&old.plugins), Vec::new());
    }
    match plugins::build(cfg, relay.sink()) {
        Ok(built) => {
            let problems = built
                .failures
                .into_iter()
                .map(|message| Problem::warning("plugin", message))
                .collect();
            (Arc::new(built.set), problems)
        }
        Err(e) => (
            Arc::default(),
            vec![Problem::warning("plugin", format!("{e:#}"))],
        ),
    }
}

/// Providers, memory, tools and MCP servers, then the agent itself.
async fn build_agent(
    cfg: &Arc<Config>,
    needs: Needs,
    old: Option<&Reuse>,
    plan: Option<Plan>,
    registries: emily_agent::Registries,
    plugins: &Arc<PluginSet>,
) -> Result<AgentParts, Problem> {
    let rings = registries.schedules.rings();
    let keep = |pick: fn(&Plan) -> bool| plan.as_ref().is_some_and(pick);
    let fast_profile = cfg.llm.profile(&cfg.llm.fast_profile).map_err(|e| {
        Problem::blocking("language model", e.to_string(), errors::say(Msg::Generic))
    })?;
    let mut providers = ProviderCache::new(
        &cfg.llm,
        old.map(|r| r.providers.clone()).unwrap_or_default(),
    );
    let fast = providers
        .get(&fast_profile.provider, Some(FAST_FIRST_EVENT_TIMEOUT))
        .map_err(|e| {
            let spoken = errors::spoken_llm_error(&e, &fast_profile.provider);
            let name = errors::provider_name(&fast_profile.provider);
            Problem::blocking("language model", format!("{name}: {e}"), spoken)
        })?;

    let smart_id = cfg
        .llm
        .profile(&cfg.llm.smart_profile)
        .map(|p| p.provider.clone())
        .unwrap_or_default();
    let smart = providers.get(&smart_id, None).unwrap_or_else(|e| {
        tracing::warn!(
            "smart provider `{smart_id}` unavailable ({e}); deep_work will report an error"
        );
        Arc::new(UnavailableProvider {
            id: smart_id.clone(),
            reason: e.to_string(),
        })
    });

    let (memory, log) = match old {
        Some(r) if keep(|p| p.memory) => (r.memory.clone(), r.log.clone()),
        _ => open_memory(cfg).await,
    };
    let mut tools =
        ToolRegistry::with_builtins_and_registries(cfg, smart, memory.clone(), log.clone(), registries);
    // `ask` schedules run on the fast profile with the *built-in* tools minus the ones nobody
    // watching may use (see `emily_agent::schedule::runner`). Taken before MCP servers and
    // plugins add theirs: nothing third-party may act in a run nobody watches.
    let schedule_runner = if rings {
        match ScheduleRunner::new(cfg, Arc::clone(&fast), &tools) {
            Ok(runner) => Some(Arc::new(runner)),
            Err(e) => {
                tracing::warn!("scheduled ask runs are off: {e}");
                None
            }
        }
    } else {
        None
    };

    let mcp = match old.and_then(|r| r.mcp.clone()) {
        Some(set) if keep(|p| p.mcp) => {
            for tool in &set.tools {
                tools.register(Arc::clone(tool));
            }
            set
        }
        _ => {
            let builtin: HashSet<String> = tools.specs().into_iter().map(|s| s.name).collect();
            let handles = mcp::register_servers(&cfg.mcp, &mut tools).await;
            let remote = tools
                .specs()
                .into_iter()
                .filter(|s| !builtin.contains(&s.name))
                .filter_map(|s| tools.get(&s.name))
                .collect();
            Arc::new(McpSet {
                handles,
                tools: remote,
                configured: cfg.mcp.servers.iter().filter(|s| s.enabled).count(),
            })
        }
    };
    for tool in plugins.tools() {
        tools.register(tool);
    }
    let hints = tool_hints(&tools);
    let consolidator =
        match (&memory, wants_consolidation(cfg, needs)) {
            (Some(store), true) => cfg.llm.profile(&cfg.memory.extract_profile).ok().and_then(
                |profile| match providers.get(&profile.provider, None) {
                    Ok(provider) => Some(Consolidator {
                        store: Arc::clone(store),
                        log: log.clone(),
                        log_retention_days: cfg.memory.log_retention_days,
                        provider,
                        model: profile.model.clone(),
                        reasoning_effort: emily_memory::extraction_effort(
                            &profile.provider,
                            profile.reasoning_effort.as_deref(),
                        ),
                    }),
                    Err(e) => {
                        tracing::warn!("memory extraction disabled: {e}");
                        None
                    }
                },
            ),
            _ => None,
        };
    let mut agent = Agent::new(
        Arc::clone(cfg),
        Arc::clone(&fast),
        tools,
        memory.clone(),
        log.clone(),
    );
    if !plugins.is_empty() {
        agent.set_turn_notes(Arc::clone(plugins) as Arc<dyn emily_agent::TurnNotes>);
    }
    Ok(AgentParts {
        agent,
        fast,
        memory,
        log,
        consolidator,
        mcp,
        providers: providers.into_pool(),
        tool_hints: hints,
        schedule_runner,
    })
}

/// Open the memory store and conversation log. Failures disable memory with a warning: a broken
/// memory folder must never stop the assistant from answering.
async fn open_memory(cfg: &Config) -> (Option<Arc<MemoryStore>>, Option<Arc<ConversationLog>>) {
    if !cfg.memory.enabled {
        return (None, None);
    }
    let want_log = cfg.memory.conversation_log;
    let opened = tokio::task::spawn_blocking(move || -> Result<_> {
        let store = MemoryStore::open(&memory_dir()?)?;
        let log = if want_log {
            Some(ConversationLog::open(&conversation_log_path()?)?)
        } else {
            None
        };
        Ok((store, log))
    })
    .await;
    match opened {
        Ok(Ok((store, log))) => (Some(Arc::new(store)), log.map(Arc::new)),
        Ok(Err(e)) => {
            tracing::warn!("memory disabled: {e:#}");
            (None, None)
        }
        Err(e) => {
            tracing::warn!("memory disabled: {e}");
            (None, None)
        }
    }
}

/// The most proper nouns mined from memories for the recogniser's glossary.
pub const MAX_MEMORY_TERMS: usize = 15;
/// Shortest word worth putting in the glossary.
const MIN_TERM_CHARS: usize = 3;
/// How much of a memory's body is read for names.
const MAX_SCANNED_CHARS: usize = 1000;

/// Capitalised words that start sentences without being names.
const NOT_NAMES: &[&str] = &[
    "the", "this", "that", "these", "those", "there", "their", "they", "then", "than", "user",
    "users", "has", "had", "have", "his", "her", "its", "and", "but", "for", "with", "from",
    "into", "about", "also", "often", "always", "never", "when", "where", "what", "who", "which",
    "likes", "prefers", "wants", "uses", "works", "lives", "loves", "knows", "needs", "is", "was",
    "are", "were", "will", "would", "can", "could", "should", "not", "very", "some", "any", "all",
    "one", "two", "our", "your", "you", "she", "him", "them", "note", "remember",
];

/// A word that could be a name: at least three characters, starting with a letter, and either
/// capitalised or containing non-ASCII characters (accented names, other scripts).
fn is_name_like(word: &str) -> bool {
    let Some(first) = word.chars().next() else {
        return false;
    };
    word.chars().count() >= MIN_TERM_CHARS
        && first.is_alphabetic()
        && (first.is_uppercase() || !word.is_ascii())
        && !NOT_NAMES.contains(&word.to_lowercase().as_str())
}

/// The name-like words of `text` in order of appearance, deduplicated ignoring case.
pub fn proper_nouns(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    text.split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '’' || c == '-'))
        .map(|w| w.trim_matches(|c: char| c == '\'' || c == '’' || c == '-'))
        .filter(|w| is_name_like(w))
        .filter(|w| seen.insert(w.to_lowercase()))
        .map(str::to_owned)
        .collect()
}

/// Names from the titles and bodies of the memories that describe the user (pinned ones,
/// profile and project entries): at most [`MAX_MEMORY_TERMS`], capitalised words before plain
/// non-ASCII ones, titles before bodies, each once.
pub fn glossary_from_memories(memories: &[Memory]) -> Vec<String> {
    let relevant: Vec<&Memory> = memories
        .iter()
        .filter(|m| m.pinned || matches!(m.kind, MemoryKind::Profile | MemoryKind::Project))
        .collect();
    let titles = relevant.iter().map(|m| m.title.clone());
    let bodies = relevant.iter().map(|m| {
        m.content
            .chars()
            .take(MAX_SCANNED_CHARS)
            .collect::<String>()
    });

    let mut seen = HashSet::new();
    let (mut capitalised, mut other) = (Vec::new(), Vec::new());
    for text in titles.chain(bodies) {
        for word in proper_nouns(&text) {
            if !seen.insert(word.to_lowercase()) {
                continue;
            }
            if word.chars().next().is_some_and(char::is_uppercase) {
                capitalised.push(word);
            } else {
                other.push(word);
            }
        }
    }
    capitalised
        .into_iter()
        .chain(other)
        .take(MAX_MEMORY_TERMS)
        .collect()
}

/// Words to bias recognition toward: the configured vocabulary plus names found in the pinned
/// and profile memories (see [`glossary_from_memories`]).
pub fn stt_vocabulary(cfg: &Config, memory: Option<&MemoryStore>) -> Vec<String> {
    stt_vocabulary_with(cfg, &[], memory)
}

/// [`stt_vocabulary`] plus the active plugins' terms: configured words first, then the plugins'
/// words, then names from memory (the glossary is capped, so the order decides what survives).
pub fn stt_vocabulary_with(
    cfg: &Config,
    plugin_terms: &[String],
    memory: Option<&MemoryStore>,
) -> Vec<String> {
    let mut terms: Vec<String> = cfg.stt.vocabulary.clone();
    for word in plugin_terms {
        if !terms.iter().any(|t| t.eq_ignore_ascii_case(word)) {
            terms.push(word.clone());
        }
    }
    if let Some(store) = memory {
        for word in glossary_from_memories(&store.all()) {
            if !terms.iter().any(|t| t.eq_ignore_ascii_case(&word)) {
                terms.push(word);
            }
        }
    }
    terms
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use emily_agent::{AgentError, ToolContext};
    use emily_llm::ToolSpec;
    use emily_memory::MemoryDraft;
    use serde_json::{Value, json};

    use super::*;

    #[tokio::test]
    async fn missing_speech_model_is_a_problem_with_a_spoken_fix() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = Config::default();
        let err = load_stt(&cfg, dir.path()).await.err().expect("must fail");
        assert_eq!(err.component, "speech model");
        assert!(
            err.detail.contains("emily models download"),
            "{}",
            err.detail
        );
        let spoken = err.spoken.expect("a spoken fix");
        assert_eq!(spoken, errors::say(Msg::SttMissing));
    }

    #[tokio::test]
    async fn missing_kokoro_falls_back_to_the_system_voice() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = Config::default();
        let (_engine, warning) = load_tts(&cfg, dir.path(), true).await.expect("fallback");
        let warning = warning.expect("warning");
        assert!(
            warning.spoken.is_none(),
            "a warning must not block the hotkey"
        );
        assert!(
            warning.detail.contains("emily models download"),
            "{}",
            warning.detail
        );
        // Without fallback the real error surfaces.
        let err = load_tts(&cfg, dir.path(), false)
            .await
            .err()
            .expect("must fail");
        assert!(err.detail.contains("emily models download"));
    }

    #[tokio::test]
    async fn system_backend_loads_without_models() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default();
        cfg.tts.backend = TtsBackend::System;
        let (_engine, warning) = load_tts(&cfg, dir.path(), false).await.expect("system");
        assert!(warning.is_none());
    }

    #[tokio::test]
    async fn unavailable_provider_reports_why() {
        let p = UnavailableProvider {
            id: "anthropic".into(),
            reason: "no key".into(),
        };
        let req = ChatRequest {
            core_tools: 0,
            tool_choice: emily_llm::ToolChoice::Auto,
            model: "m".into(),
            system: String::new(),
            messages: vec![Message::user_text("hi")],
            tools: Vec::new(),
            max_tokens: 1,
            temperature: None,
            reasoning_effort: None,
        };
        let err = p.stream(req).await.err().expect("must fail");
        assert!(err.to_string().contains("anthropic") && err.to_string().contains("no key"));
        assert_eq!(p.id(), "anthropic");
    }

    // ---- what a command builds (X4) -------------------------------------------------------

    /// A config whose providers need no API key, so building the agent touches neither the
    /// Keychain nor the network, with memory off so nothing touches the data directory.
    fn offline_config() -> Config {
        let mut cfg = Config::default();
        cfg.memory.enabled = false;
        for profile in cfg.llm.profiles.values_mut() {
            profile.provider = "ollama".into();
        }
        cfg
    }

    #[test]
    fn needs_per_command() {
        let ask = Needs::ask(false);
        assert!(ask.agent && !ask.stt && !ask.tts && !ask.player && !ask.consolidator);
        let ask_speaking = Needs::ask(true);
        assert!(ask_speaking.tts && ask_speaking.player && !ask_speaking.stt);
        assert!(!ask_speaking.consolidator, "ask never consolidates");

        let chat = Needs::chat(false);
        assert!(chat.agent && chat.consolidator && !chat.tts && !chat.player && !chat.stt);
        assert!(Needs::chat(true).tts && Needs::chat(true).player);

        let voice = Needs::VOICE;
        assert!(voice.stt && voice.tts && voice.player && voice.agent && voice.consolidator);
    }

    #[test]
    fn consolidation_is_built_only_when_wanted() {
        let cfg = Config::default();
        assert!(wants_consolidation(&cfg, Needs::VOICE));
        assert!(wants_consolidation(&cfg, Needs::chat(false)));
        assert!(!wants_consolidation(&cfg, Needs::ask(false)));
        assert!(!wants_consolidation(&cfg, Needs::ask(true)));
        let mut off = Config::default();
        off.memory.auto_extract = false;
        assert!(!wants_consolidation(&off, Needs::VOICE));
        off.memory.auto_extract = true;
        off.memory.enabled = false;
        assert!(!wants_consolidation(&off, Needs::VOICE));
    }

    #[tokio::test]
    async fn ask_without_speak_constructs_no_voice_parts() {
        let rt = Runtime::build(Arc::new(offline_config()), Needs::ask(false))
            .await
            .expect("build");
        assert!(rt.agent.is_some(), "the agent is what ask is for");
        assert!(rt.stt.is_none(), "no speech model");
        assert!(rt.tts.is_none(), "no voice");
        assert!(rt.player.is_none(), "no audio output");
        assert!(rt.consolidator.is_none(), "no memory consolidation");
        assert!(rt.problems.is_empty(), "{:?}", rt.problems);
        rt.shutdown().await;
    }

    // ---- reuse across reloads (#9) ---------------------------------------------------------

    const ALL: Have = Have {
        stt: true,
        tts: true,
        player: true,
        memory: true,
        mcp: true,
    };

    #[test]
    fn an_unchanged_config_shares_everything() {
        let cfg = Config::default();
        let plan = plan_reuse(&cfg, &cfg, ALL);
        assert_eq!(
            plan,
            Plan {
                stt: true,
                tts: true,
                player: true,
                memory: true,
                mcp: true
            }
        );
    }

    #[test]
    fn only_the_changed_sections_are_rebuilt() {
        let old = Config::default();

        let mut new = old.clone();
        new.stt.model = "other".into();
        let plan = plan_reuse(&old, &new, ALL);
        assert!(!plan.stt && plan.tts && plan.player && plan.memory && plan.mcp);

        let mut new = old.clone();
        new.tts.speed = 1.3;
        let plan = plan_reuse(&old, &new, ALL);
        assert!(plan.stt && !plan.tts && plan.player);

        let mut new = old.clone();
        new.audio.output_device = "AirPods".into();
        let plan = plan_reuse(&old, &new, ALL);
        assert!(!plan.player && plan.stt && plan.tts);

        let mut new = old.clone();
        new.memory.conversation_log = !old.memory.conversation_log;
        assert!(!plan_reuse(&old, &new, ALL).memory);

        let mut new = old.clone();
        new.mcp.servers.push(emily_core::config::McpServerConfig {
            name: "x".into(),
            command: Some("true".into()),
            args: Vec::new(),
            env: Default::default(),
            url: None,
            enabled: true,
        });
        assert!(!plan_reuse(&old, &new, ALL).mcp);
    }

    #[test]
    fn settings_read_at_use_time_do_not_reload_models() {
        let old = Config::default();
        let mut new = old.clone();
        new.stt.languages = vec!["ja".into()];
        new.stt.beam_size = 5;
        new.stt.vocabulary = vec!["Emily".into()];
        new.audio.earcons = !old.audio.earcons;
        new.audio.input_device = "USB mic".into();
        new.hotkey.key = "Cmd+K".into();
        new.agent.name = "Ada".into();
        let plan = plan_reuse(&old, &new, ALL);
        assert!(plan.stt && plan.tts && plan.player && plan.memory && plan.mcp);
    }

    #[test]
    fn components_that_were_missing_or_degraded_are_retried() {
        let cfg = Config::default();
        let none = Have {
            stt: false,
            tts: false,
            player: false,
            memory: false,
            mcp: false,
        };
        let plan = plan_reuse(&cfg, &cfg, none);
        assert!(!plan.stt && !plan.tts && !plan.player && !plan.memory && !plan.mcp);
    }

    #[test]
    fn provider_fingerprints_notice_key_rotation_and_endpoint_changes() {
        let base = emily_core::config::builtin_provider("deepseek").expect("preset");
        let fp = |cfg: &ProviderConfig, key: Option<&str>, secs, first| {
            Fingerprint::new(cfg, key, secs, first)
        };
        let a = fp(&base, Some("sk-1"), 20, None);
        assert!(a == fp(&base, Some("sk-1"), 20, None));
        assert!(a != fp(&base, Some("sk-2"), 20, None), "rotated key");
        assert!(a != fp(&base, None, 20, None));
        assert!(a != fp(&base, Some("sk-1"), 30, None), "connect timeout");
        assert!(a != fp(&base, Some("sk-1"), 20, Some(FAST_FIRST_EVENT_TIMEOUT)));
        let mut moved = base.clone();
        moved.base_url = "https://example.test/v1".into();
        assert!(a != fp(&moved, Some("sk-1"), 20, None), "endpoint");
    }

    #[test]
    fn providers_are_shared_across_a_reload_when_nothing_changed() {
        let cfg = offline_config();
        let mut first = ProviderCache::new(&cfg.llm, ProviderPool::default());
        let fast = first
            .get("ollama", Some(FAST_FIRST_EVENT_TIMEOUT))
            .expect("fast");
        let smart = first.get("ollama", None).expect("smart");
        assert!(
            !Arc::ptr_eq(&fast, &smart),
            "the fast provider has its own first-event timeout"
        );
        // Asking again within one build returns the same instance.
        assert!(Arc::ptr_eq(
            &fast,
            &first
                .get("ollama", Some(FAST_FIRST_EVENT_TIMEOUT))
                .expect("again")
        ));
        let pool = first.into_pool();
        assert_eq!(pool.len(), 2);

        // Same config: both come back untouched.
        let mut second = ProviderCache::new(&cfg.llm, pool.clone());
        let fast2 = second
            .get("ollama", Some(FAST_FIRST_EVENT_TIMEOUT))
            .expect("fast");
        let smart2 = second.get("ollama", None).expect("smart");
        assert!(Arc::ptr_eq(&fast, &fast2));
        assert!(Arc::ptr_eq(&smart, &smart2));

        // A moved endpoint is rebuilt.
        let mut changed = cfg.clone();
        let mut preset = emily_core::config::builtin_provider("ollama").expect("preset");
        preset.base_url = "http://localhost:9999/v1".into();
        changed.llm.providers.insert("ollama".into(), preset);
        let mut third = ProviderCache::new(&changed.llm, pool);
        let fast3 = third
            .get("ollama", Some(FAST_FIRST_EVENT_TIMEOUT))
            .expect("fast");
        assert!(!Arc::ptr_eq(&fast, &fast3));
    }

    // ---- fixed phrases (X1) ----------------------------------------------------------------

    struct HintTool(&'static str, Option<&'static str>);

    #[async_trait]
    impl Tool for HintTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.0.into(),
                description: "t".into(),
                input_schema: json!({"type": "object"}),
            }
        }
        fn fixed_hint(&self) -> Option<String> {
            self.1.map(str::to_owned)
        }
        async fn call(&self, _input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
            Ok(String::new())
        }
    }

    #[test]
    fn tool_hints_are_enumerated_from_the_registry() {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(HintTool("weather", Some("Checking the weather."))));
        tools.register(Arc::new(HintTool("quiet", None)));
        tools.register(Arc::new(HintTool("search", Some("Searching the web."))));
        assert_eq!(
            tool_hints(&tools),
            vec!["Checking the weather.", "Searching the web."]
        );

        // The real built-ins all have sensible, short hints.
        let cfg = Config::default();
        let smart: Arc<dyn LlmProvider> = Arc::new(UnavailableProvider {
            id: "x".into(),
            reason: "test".into(),
        });
        let builtin = ToolRegistry::with_builtins(&cfg, smart, None, None);
        let hints = tool_hints(&builtin);
        assert!(!hints.is_empty());
        assert!(
            hints.iter().all(|h| !h.trim().is_empty() && h.len() < 60),
            "{hints:?}"
        );
    }

    #[tokio::test]
    async fn fixed_phrases_cover_notices_hints_and_the_setup_message() {
        let mut rt = Runtime::build(Arc::new(offline_config()), Needs::default())
            .await
            .expect("build");
        let didnt_catch = errors::say(Msg::DidntCatch);
        rt.tool_hints = vec!["Checking the weather.".into(), didnt_catch.clone()];
        rt.problems.push(Problem::blocking(
            "language model",
            "no key".into(),
            "I need an API key. Run emily setup.".into(),
        ));
        let phrases = rt.fixed_phrases();
        assert_eq!(phrases[0], didnt_catch);
        for expected in [
            &errors::say(Msg::MicPermission),
            &errors::say(Msg::Generic),
            &errors::say(Msg::Welcome),
            &errors::say(Msg::StillWorking),
            "Checking the weather.",
            crate::speak::WORKING_HINT,
            "I need an API key. Run emily setup.",
        ] {
            assert!(
                phrases.iter().any(|p| p == expected),
                "{expected}: {phrases:?}"
            );
        }
        let unique: HashSet<_> = phrases.iter().collect();
        assert_eq!(unique.len(), phrases.len(), "no duplicates");
    }

    // ---- the recogniser's glossary (#21) ---------------------------------------------------

    #[test]
    fn proper_nouns_are_capitalised_or_non_ascii_words_of_three_letters_or_more() {
        assert_eq!(
            proper_nouns("Lives in Da Nang with Maya and Ben, works at NVIDIA on CUDA 12."),
            vec!["Nang", "Maya", "Ben", "NVIDIA", "CUDA"]
        );
        // Non-ASCII words qualify even in lowercase; short words and numbers never do.
        assert_eq!(
            proper_nouns("café über Zoë 2024 an"),
            vec!["café", "über", "Zoë"]
        );
        // Deduplicated ignoring case, punctuation trimmed, apostrophes and hyphens kept inside.
        assert_eq!(
            proper_nouns("Emily, emily! O'Brien's Jean-Luc (Emily)"),
            vec!["Emily", "O'Brien's", "Jean-Luc"]
        );
        // Sentence-initial function words are not names.
        assert_eq!(
            proper_nouns("The user likes Rust. This is Atlas."),
            vec!["Rust", "Atlas"]
        );
        assert!(proper_nouns("").is_empty());
    }

    fn memory(title: &str, content: &str, kind: MemoryKind, pinned: bool) -> Memory {
        let now = chrono::Utc::now();
        Memory {
            id: title.to_lowercase().replace(' ', "-"),
            title: title.into(),
            kind,
            content: content.into(),
            pinned,
            created: now,
            updated: now,
            life: Default::default(),
        }
    }

    #[test]
    fn glossary_comes_from_titles_and_bodies_of_pinned_and_profile_memories() {
        let memories = vec![
            memory(
                "Lives in Da Nang",
                "Moved from Hue. Partner is called Maya.",
                MemoryKind::Profile,
                false,
            ),
            memory(
                "Pinned note",
                "Favourite editor is Helix.",
                MemoryKind::Fact,
                true,
            ),
            memory(
                "Random fact",
                "Likes Zanzibar and Quokka.",
                MemoryKind::Fact,
                false,
            ),
            memory("Wine", "Prefers Riesling.", MemoryKind::Preference, false),
        ];
        let terms = glossary_from_memories(&memories);
        for expected in ["Nang", "Hue", "Maya", "Helix"] {
            assert!(
                terms.contains(&expected.to_owned()),
                "{expected}: {terms:?}"
            );
        }
        for unexpected in ["Zanzibar", "Quokka", "Riesling"] {
            assert!(
                !terms.contains(&unexpected.to_owned()),
                "{unexpected}: {terms:?}"
            );
        }
        // Titles come before bodies.
        let pos = |w: &str| terms.iter().position(|t| t == w).expect(w);
        assert!(pos("Nang") < pos("Hue"));
    }

    #[test]
    fn glossary_is_capped_deduplicated_and_prefers_capitalised_words() {
        let many: Vec<String> = (0..40)
            .map(|i| format!("Name{}", "x".repeat(i % 5 + 1) + &i.to_string()))
            .collect();
        let mut memories = vec![memory(
            "Big profile",
            &format!("café {} über", many.join(" ")),
            MemoryKind::Profile,
            false,
        )];
        memories.push(memory(
            "Again",
            "Namex0 namex0 Namex0",
            MemoryKind::Profile,
            false,
        ));
        let terms = glossary_from_memories(&memories);
        assert_eq!(terms.len(), MAX_MEMORY_TERMS);
        let lower: HashSet<String> = terms.iter().map(|t| t.to_lowercase()).collect();
        assert_eq!(lower.len(), terms.len(), "each once");
        // The lowercase non-ASCII word loses out to capitalised names once the cap is reached.
        assert!(!terms.iter().any(|t| t == "café"), "{terms:?}");

        // With room to spare, plain non-ASCII words follow the capitalised ones.
        let few = glossary_from_memories(&[memory("Zoë", "café über", MemoryKind::Profile, false)]);
        assert_eq!(few, vec!["Zoë", "café", "über"]);
    }

    #[test]
    fn vocabulary_merges_config_terms_with_memory_names_without_duplicates() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = MemoryStore::open(dir.path()).expect("store");
        let draft = |title: &str, content: &str, kind, pinned| MemoryDraft {
            id: None,
            title: title.into(),
            kind,
            content: content.into(),
            pinned,
        };
        store
            .upsert(draft(
                "Lives in Da Nang",
                "Works on Project Emily.",
                MemoryKind::Profile,
                false,
            ))
            .expect("a");
        store
            .upsert(draft(
                "Pinned fact",
                "Fan of Ghibli.",
                MemoryKind::Fact,
                true,
            ))
            .expect("b");
        store
            .upsert(draft(
                "Random fact",
                "Knows Quokka.",
                MemoryKind::Fact,
                false,
            ))
            .expect("c");

        let mut cfg = Config::default();
        cfg.stt.vocabulary = vec!["NVIDIA".into(), "emily".into()];
        let terms = stt_vocabulary(&cfg, Some(&store));
        assert_eq!(&terms[..2], ["NVIDIA", "emily"], "config terms come first");
        for expected in ["Nang", "Ghibli"] {
            assert!(
                terms.contains(&expected.to_owned()),
                "{expected}: {terms:?}"
            );
        }
        assert!(!terms.contains(&"Quokka".to_owned()));
        // "Emily" duplicates the configured "emily" (case-insensitively).
        assert_eq!(
            terms
                .iter()
                .filter(|t| t.eq_ignore_ascii_case("emily"))
                .count(),
            1
        );
        assert_eq!(stt_vocabulary(&cfg, None), cfg.stt.vocabulary);

        // Plugin terms follow the configured words and come before memory names.
        let plugin: Vec<String> = ["Kanji", "Hiragana", "emily"].map(String::from).to_vec();
        let with = stt_vocabulary_with(&cfg, &plugin, Some(&store));
        assert_eq!(&with[..4], ["NVIDIA", "emily", "Kanji", "Hiragana"]);
        assert!(with.contains(&"Ghibli".to_owned()));
        assert!(
            with.iter().position(|t| t == "Hiragana") < with.iter().position(|t| t == "Ghibli")
        );
        // Plugin off: no terms, no Kanji.
        assert!(!stt_vocabulary_with(&cfg, &[], Some(&store)).contains(&"Kanji".to_owned()));
    }
}
