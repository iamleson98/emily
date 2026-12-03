//! The tool abstraction, the registry, and the built-in tools.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use emily_core::Config;
use emily_core::config::{CommandMode, PackMode, SearchProvider};
use emily_llm::{LlmProvider, Message, ToolSpec};
use emily_memory::{ConversationLog, MemoryStore};
use tokio_util::sync::CancellationToken;

use crate::confirm::{ConfirmRegistry, PendingAction};
use crate::error::AgentError;
use crate::jobs::JobRegistry;
use crate::packs::{self, PackSet};
use crate::schedule::ScheduleRegistry;
use timers::TimerRegistry;

pub mod ask_expert;
pub mod browser;
pub mod calculate;
/// Computer care (disk use, clean-up, downloads, uninstalling apps): macOS only for now.
#[cfg(target_os = "macos")]
pub mod care;
pub mod coding_agent;
pub mod command_policy;
pub mod command_policy_ps;
pub mod deep_work;
pub mod edit_text;
pub mod exchange_rate;
pub mod fetch_url;
pub mod file_ops;
pub(crate) mod file_write;
pub mod files;
pub mod get_time;
pub mod load_tools;
/// AppleScript-based tools: macOS only. Windows does not offer them (yet).
#[cfg(target_os = "macos")]
pub mod mac;
/// The plain-Rust parts of the Windows UI Automation tools (`win/ui`), compiled for tests on
/// other systems so most of their tests run everywhere.
#[cfg(all(test, not(windows)))]
#[path = "win/ui"]
mod win_ui_host {
    pub mod engine;
    pub mod policy;
    pub mod scripts;
}
pub(crate) mod check_log;
pub(crate) mod check_plan;
pub(crate) mod check_result;
pub(crate) mod dev_tools;
pub mod memory;
pub mod msgraph;
pub mod office;
mod page_text;
pub mod pdf;
pub(crate) mod platform_paths;
pub mod project;
pub mod recall;
pub mod run_check;
pub mod run_command;
pub(crate) mod sandbox;
pub mod search;
pub mod size;
pub mod stock;
pub mod system_status;
pub mod task;
pub mod timers;
pub mod trust;
pub mod undo;
pub mod weather;
pub mod web_search;
#[cfg(windows)]
pub mod win;

/// Process creation flag that keeps a console window from flashing up when a Windows child
/// process starts.
#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Maximum characters of a tool result handed back to the model.
pub const MAX_TOOL_RESULT_CHARS: usize = 8000;

/// Default per-call tool timeout.
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(30);

/// Everything a tool call may need from its surroundings.
#[derive(Clone)]
pub struct ToolContext {
    /// Workspace folder; file tools are confined to it.
    pub workspace: std::path::PathBuf,
    /// Shared HTTP client.
    pub http: reqwest::Client,
    /// Loaded configuration.
    pub config: Arc<Config>,
    /// Cancelled when the user interrupts the turn.
    pub cancel: CancellationToken,
    /// Snapshot of the recent conversation (the fast agent's history, tool traffic included)
    /// taken just before the current round of tools runs. Empty unless a registered tool needs
    /// it (currently `ask_expert`), and for sub-agents.
    pub recent_history: Arc<Vec<Message>>,
    /// The raw text the user said or typed this turn (not the wrapped transcript). Tools that
    /// need the user's own confirmation (`run_command`) check it instead of trusting the model.
    pub user_text: Arc<str>,
    /// Number of this user turn: counts up by one for every utterance of the session, so a
    /// tool that asked for confirmation in turn `n` can require the answer in turn `n + 1`.
    /// Sub-agents and tests use 0.
    pub user_turn: u64,
    /// The speech recogniser's confidence (0 to 1) for this turn; `None` for typed input and
    /// for sub-agents. Spoken confirmations below the configured low-confidence threshold are
    /// not accepted (see [`ToolContext::heard_clearly`]).
    pub stt_confidence: Option<f32>,
    /// Where tools may report progress of long work ("Wrote parser.py"); `None` when nobody
    /// listens. Sending never blocks and a closed receiver is fine.
    pub progress: Option<tokio::sync::mpsc::UnboundedSender<ToolProgress>>,
    /// Where tools that need the user's yes stage their action ([`ToolContext::stage`]); `None`
    /// for sub-agents (`deep_work` can never ask the user anything) and some tests.
    pub confirm: Option<Arc<ConfirmRegistry>>,
    /// Which tools returned content from outside the user's control this turn, and whose content
    /// it was (see [`ToolContext::taint_sources`]). Shared by every clone of the context of one
    /// turn.
    pub taint: Arc<std::sync::Mutex<Vec<(String, trust::Source)>>>,
    /// The taint sources of the previous two user turns. Text a tool returned earlier stays in
    /// the history and keeps steering the model ("ok, go on"), so the staging rules that read
    /// [`ToolContext::taint_sources`] look back this far. [`BLOCKED_BY_TAINT`] (refusing
    /// sensitive tools) deliberately stays per turn: it does not read this.
    pub prior_taint: Arc<Vec<String>>,
    /// Whether private text was read ([`trust::Source::is_private`]) in the previous two user
    /// turns. With the private reads of this turn, it decides whether a call that sends
    /// something to the network must ask first (see [`Tool::egress`]).
    pub prior_private: bool,
}

impl ToolContext {
    /// Stage `action` for the user's confirmation. The agent ends the turn after the round,
    /// asks the user itself and runs the action after their yes. Returns the text for the model.
    /// An error when no registry is attached (a sub-agent): such a context can never ask.
    pub fn stage(&self, action: PendingAction) -> Result<String, AgentError> {
        let Some(confirm) = &self.confirm else {
            return Err(AgentError::tool(
                "this action needs the user's confirmation, which is not possible here; do not \
                 try it",
            ));
        };
        let description = action.description.clone();
        confirm.stage(self.user_turn, action);
        Ok(format!(
            "Staged for the user's confirmation: {description}. Emily asks the user herself and \
             does it after their yes; do not ask, do not repeat the call, and do not say it is \
             done."
        ))
    }

    /// Stage `action` for the user's confirmation even in trust mode: for what must never run
    /// on the model's word alone (deleting). Like [`ToolContext::stage`], with the reason added
    /// when the turn read outside content.
    pub fn stage_always(&self, mut action: PendingAction) -> Result<String, AgentError> {
        action.description = self.with_trust_reason(&action.description);
        self.stage(action)
    }

    /// Record that `tool` returned content from outside the user's control this turn.
    pub fn note_taint(&self, tool: &str) {
        self.note_taint_from(tool, trust::Source::Outside);
    }

    /// Record that `tool` returned untrusted content of the given [`trust::Source`].
    pub fn note_taint_from(&self, tool: &str, source: trust::Source) {
        let mut sources = self.taint.lock().unwrap_or_else(|e| e.into_inner());
        if !sources.iter().any(|(name, _)| name == tool) {
            sources.push((tool.to_owned(), source));
        }
    }

    /// Names of the tools that returned untrusted content so far this turn (including calls of
    /// the round now running) and in the previous two user turns.
    pub fn taint_sources(&self) -> Vec<String> {
        let mut sources = self.taint_names();
        for s in self.prior_taint.iter() {
            if !sources.contains(s) {
                sources.push(s.clone());
            }
        }
        sources
    }

    /// Names of the tools whose result was private text this turn (including calls of the round
    /// now running), see [`trust::Source::is_private`].
    pub(crate) fn private_names(&self) -> Vec<String> {
        let sources = self.taint.lock().unwrap_or_else(|e| e.into_inner());
        sources
            .iter()
            .filter(|(_, source)| source.is_private())
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Whether private text was read this turn or in the previous two user turns: a call that
    /// reaches the network must then ask first ([`Tool::egress`]).
    pub fn private_read(&self) -> bool {
        self.prior_private || !self.private_names().is_empty()
    }

    /// Why a call that reaches the network asks first: "I just read your clipboard".
    pub(crate) fn private_reason(&self) -> String {
        let private = self.private_names();
        if private.is_empty() {
            "I read private text a moment ago".to_owned()
        } else {
            trust::taint_reason(&private)
        }
    }

    /// Whether `needle` appears in what the user said this turn (ignoring case, spacing and a
    /// final full stop): their own words, so a call naming it is theirs.
    pub fn user_said(&self, needle: &str) -> bool {
        let norm = |t: &str| {
            t.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase()
        };
        let needle = norm(needle);
        let needle = needle.trim_end_matches('.');
        if needle.is_empty() {
            return false;
        }
        // "www." is not part of a name here (the needle has none either).
        let said = norm(&self.user_text).replace("://www.", "://");
        let said = said
            .strip_prefix("www.")
            .unwrap_or(&said)
            .replace(" www.", " ");
        let said: Vec<char> = said.chars().collect();
        let needle: Vec<char> = needle.chars().collect();
        // Whole-word matches only: "t.co" is not in "microsoft.com".
        let part = |c: char| c.is_alphanumeric() || c == '-';
        (0..said.len().saturating_sub(needle.len()) + 1).any(|at| {
            if said[at..].len() < needle.len() || said[at..at + needle.len()] != needle[..] {
                return false;
            }
            let before_ok = at == 0 || !(part(said[at - 1]) || said[at - 1] == '.');
            let rest = &said[at + needle.len()..];
            let after_ok = match rest {
                [] => true,
                // A full stop ends a sentence; one inside a name continues it.
                ['.', next, ..] => !(part(*next) || *next == '.'),
                [c, ..] => !part(*c),
            };
            before_ok && after_ok
        })
    }

    /// Names of the tools that returned untrusted content in this turn only.
    pub(crate) fn taint_names(&self) -> Vec<String> {
        let sources = self.taint.lock().unwrap_or_else(|e| e.into_inner());
        sources.iter().map(|(name, _)| name.clone()).collect()
    }

    /// Was this turn typed, or heard with at least the configured low-confidence threshold? A
    /// confirmation (`send_message`, `run_command`) from a poorly heard turn is not accepted.
    pub fn heard_clearly(&self) -> bool {
        self.stt_confidence
            .is_none_or(|c| c >= self.config.stt.low_confidence)
    }

    /// Report progress of a long-running tool, if anyone is listening.
    pub fn report_progress(&self, tool: &str, message: impl Into<String>) {
        if let Some(tx) = &self.progress {
            // A dropped receiver just means nobody is listening any more.
            let _ = tx.send(ToolProgress {
                tool: tool.to_owned(),
                message: message.into(),
            });
        }
    }
}

/// A short progress note from a running tool, e.g. `deep_work` / "Wrote parser.py".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolProgress {
    /// Name of the tool reporting.
    pub tool: String,
    /// Short human-readable message, suitable for speaking.
    pub message: String,
}

/// Where an egress call goes (see [`Tool::egress_target`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressTarget {
    /// What the call does, as the question says it: "contact example.com/page", "search the web
    /// for ...".
    pub shown: String,
    /// The text to look for in what the user said this turn (a URL without its scheme, or the
    /// query).
    pub said: String,
}

/// A URL as a person would say or type it: no scheme, no `www.`, no closing slash.
fn url_as_said(url: &str) -> String {
    let rest = url.trim().split_once("://").map_or(url.trim(), |(_, r)| r);
    let (authority, tail) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.strip_prefix("www.").unwrap_or(host);
    format!("{host}{tail}").trim_end_matches('/').to_owned()
}

/// A capability the model can invoke.
#[async_trait]
pub trait Tool: Send + Sync {
    /// Name, description and JSON schema offered to the model.
    fn spec(&self) -> ToolSpec;

    /// The phrase of a tool that says the same for every call ("Checking the weather."). A
    /// tool with such a phrase implements only this: it is also the hint for the call
    /// ([`Tool::spoken_hint`]), the one spoken as soon as the model names the tool
    /// ([`Tool::early_hint`], before its arguments exist) and the one the app synthesizes up
    /// front ([`Tool::cached_hints`]). A tool whose phrase depends on the arguments leaves this
    /// as `None` and implements `spoken_hint` (and `cached_hints`) instead.
    fn fixed_hint(&self) -> Option<String> {
        None
    }

    /// Short phrase spoken while the tool runs if nothing has been said yet this turn,
    /// e.g. "Opening Safari." `None` = silent.
    fn spoken_hint(&self, _input: &serde_json::Value) -> Option<String> {
        self.fixed_hint()
    }

    /// The phrase to speak as soon as the model names this tool, before its arguments are
    /// known. Only a tool with a [`fixed_hint`](Tool::fixed_hint) has one: anything else could
    /// say the wrong thing.
    fn early_hint(&self) -> Option<String> {
        self.fixed_hint()
    }

    /// Every phrase this tool may speak, so the app can synthesize them once at start-up.
    fn cached_hints(&self) -> Vec<String> {
        self.fixed_hint().into_iter().collect()
    }

    /// Whose content this tool's untrusted result is (see [`trust::Source`]). Anything that
    /// reads the outside world keeps the default; only the user's own files and commands say
    /// otherwise, and only trust mode looks at it.
    fn source(&self) -> trust::Source {
        trust::Source::Outside
    }

    /// [`Tool::source`] for one specific call: a tool whose reach depends on the arguments
    /// (`run_command`: `cat ~/x` reads outside the workspace) overrides it.
    fn source_for(&self, _input: &serde_json::Value) -> trust::Source {
        self.source()
    }

    /// Whether every effect of this exact call stays inside the workspace folder (a file written
    /// there, a sub-agent confined to it). Trust mode lets such a call run without asking even
    /// when the turn read the user's own files from outside the workspace; see [`trust`].
    fn stays_in_workspace(&self, _input: &serde_json::Value) -> bool {
        false
    }

    /// Upper bound on one call; the agent aborts the call when it elapses.
    fn timeout(&self) -> Duration {
        DEFAULT_TOOL_TIMEOUT
    }

    /// Whether a call of this tool sends something to the network (a page fetched, a search, a
    /// link opened, a third-party server called). After private text was read, the agent asks
    /// the user first (see [`ToolContext::private_read`]), unless the user said the address or
    /// the words themselves this turn.
    fn egress(&self) -> bool {
        false
    }

    /// What an [`egress`](Tool::egress) call sends out: the host (or a short query) shown in
    /// the question, and the text that, if the user said it themself this turn, makes the call
    /// fine. The default reads a `url`, `directions_to` or `query` argument; a tool with neither (a
    /// third-party server) has no target and always asks.
    fn egress_target(&self, input: &serde_json::Value) -> Option<EgressTarget> {
        if let Some(url) = opt_str_field(input, "url") {
            // An address with a name and password in it can hide where it really goes: the
            // user's words never vouch for it.
            let rest = url.split_once("://").map_or(url, |(_, r)| r);
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            let said = if authority.contains('@') {
                String::new()
            } else {
                url_as_said(url)
            };
            return Some(EgressTarget {
                shown: format!("contact {}", summary_url(url)),
                said,
            });
        }
        if let Some(place) = opt_str_field(input, "directions_to") {
            return Some(EgressTarget {
                shown: format!("look up directions to {}", summary_excerpt(place, 60)),
                said: place.to_owned(),
            });
        }
        let query = opt_str_field(input, "query")?;
        Some(EgressTarget {
            shown: format!("search the web for \"{}\"", summary_excerpt(query, 60)),
            said: query.to_owned(),
        })
    }

    /// Whether the result carries content from outside the user's control (web pages, search
    /// results, third-party MCP servers). The agent wraps such results in `<untrusted_content>`
    /// and, for the rest of the user turn, blocks [`sensitive`](Tool::sensitive) tools.
    fn untrusted(&self) -> bool {
        false
    }

    /// Whether the result of this specific call is untrusted. Defaults to
    /// [`untrusted`](Tool::untrusted); tools whose source depends on the arguments (reading a
    /// file inside or outside the workspace) override it.
    fn untrusted_for(&self, _input: &serde_json::Value) -> bool {
        self.untrusted()
    }

    /// Whether the tool has lasting side effects (writes files, opens apps, changes memory,
    /// delegates work) and so must not run in a turn that has read untrusted content.
    fn sensitive(&self) -> bool {
        false
    }

    /// Sensitivity of one specific call. Defaults to [`sensitive`](Tool::sensitive); tools whose
    /// side effects depend on the arguments (e.g. `run_command`: read-only vs. mutating) override it.
    fn sensitive_for(&self, _input: &serde_json::Value) -> bool {
        self.sensitive()
    }

    /// A short description of what this exact call would do, for the confirmation question
    /// when the call was blocked because the turn read untrusted content. Built by code from
    /// the arguments only, with fixed wording and short, sanitised excerpts ("open
    /// example.com/page in your browser"); never a long untrusted text. `None` (the default):
    /// no honest short summary exists, so the call stays blocked ([`BLOCKED_BY_TAINT`]).
    fn confirm_summary(&self, _input: &serde_json::Value) -> Option<String> {
        None
    }

    /// Called when the conversation is reset or its session ends; tools holding per-session
    /// state drop it here.
    fn reset_session(&self) {}

    /// Returns text for the model. Errors become `is_error` tool results (the model sees them).
    async fn call(&self, input: serde_json::Value, ctx: &ToolContext)
    -> Result<String, AgentError>;
}

/// Whether `name` matches `^[a-zA-Z0-9_-]{1,64}$`.
pub fn is_valid_tool_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Wrap text from an untrusted tool so the model can tell data from instructions. A closing tag
/// inside the text is defused so the content cannot end the wrapper early.
#[allow(clippy::expect_used)] // the pattern is a literal, exercised by the tests
pub fn wrap_untrusted(source: &str, text: &str) -> String {
    static CLOSING: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let closing = CLOSING
        .get_or_init(|| regex::Regex::new(r"(?i)<\s*/\s*untrusted_content").expect("static regex"));
    let safe = closing.replace_all(text, "&lt;/untrusted_content");
    format!("<untrusted_content source=\"{source}\">\n{safe}\n</untrusted_content>")
}

/// Error text for a sensitive call made after untrusted content was read this turn.
pub const BLOCKED_BY_TAINT: &str = "Blocked for safety: this turn used web content. Tell the user what you want to do and ask them to confirm; then do it in the next turn.";

/// Error text for a call that would send something over the internet after private text was
/// read, where nobody can be asked (a sub-agent).
pub const BLOCKED_BY_EGRESS: &str = "Blocked for safety: private text was read this turn, and this call would send something over the internet. Do not retry; tell the user.";

/// Truncate a tool result to [`MAX_TOOL_RESULT_CHARS`], appending a `[truncated]` note.
pub fn truncate_result(text: String) -> String {
    truncate_with_note(text, MAX_TOOL_RESULT_CHARS)
}

/// Truncate to `max_chars` characters (on a char boundary), appending `[truncated]`.
pub(crate) fn truncate_with_note(text: String, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        None => text,
        Some((idx, _)) => {
            let mut out = text;
            out.truncate(idx);
            out.push_str("\n[truncated]");
            out
        }
    }
}

/// The set of tools offered to the model, in registration order.
#[derive(Default)]
pub struct ToolRegistry {
    tools: Vec<(String, Arc<dyn Tool>)>,
    /// The project folder chosen with `set_project` (shared with that tool).
    project: project::ProjectState,
    /// The background jobs behind `deep_work` / `task_status`, when those are registered.
    pub(crate) jobs: Option<JobRegistry>,
    /// The tool packs left out until `load_tools` asks for them (see [`crate::packs`]).
    packs: Arc<PackSet>,
    /// The schedules behind the `schedule` tool, when it is registered: what Emily said on her
    /// own is read from here for [`ToolRegistry::schedule_note`].
    schedules: Option<ScheduleRegistry>,
}

/// The long-lived registries the tools share with the app: the background job, the timers and
/// the schedules. The app owns them (they outlive a config reload) and hands the same ones to
/// every registry it builds.
#[derive(Clone, Default)]
pub struct Registries {
    /// The background job behind `deep_work`.
    pub jobs: JobRegistry,
    /// Timers and alarms.
    pub timers: TimerRegistry,
    /// Schedules and check-ins.
    pub schedules: ScheduleRegistry,
}

#[cfg(test)]
impl ToolRegistry {
    /// This registry with schedules attached (as the `schedule` pack's registration does).
    pub(crate) fn with_schedules(mut self, schedules: ScheduleRegistry) -> Self {
        self.schedules = Some(schedules);
        self
    }

    /// A registry with these core tools, one on-demand pack called `pack` (offered with
    /// `load_tools`), and `off` as a pack switched off.
    pub(crate) fn with_test_pack(
        core: Vec<Arc<dyn Tool>>,
        pack: &'static str,
        pack_tools: Vec<Arc<dyn Tool>>,
        off: &'static str,
    ) -> Self {
        let mut reg = Self::new();
        for tool in core {
            reg.register(tool);
        }
        let mut set = PackSet::default();
        set.add_on_demand(pack, pack_tools);
        set.add_off(off);
        reg.packs = Arc::new(set);
        reg.register(Arc::new(load_tools::LoadTools::new(Arc::clone(&reg.packs))));
        reg
    }
}

impl ToolRegistry {
    /// A one-line note about the background job for the model's next turn (see
    /// [`JobRegistry::turn_note`]); `None` without `deep_work` or when there is nothing to say.
    pub fn job_note(&self) -> Option<String> {
        self.jobs.as_ref().and_then(JobRegistry::turn_note)
    }

    /// A note for the model's next message about what Emily just said on her own, and how to
    /// stop it (see [`ScheduleRegistry::said_note`]); `None` without schedules or when there is
    /// nothing to say.
    pub fn schedule_note(&self) -> Option<String> {
        self.schedules.as_ref().and_then(ScheduleRegistry::said_note)
    }

    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// A copy of this registry without the tools named in `deny`, in its core and in its packs,
    /// with nothing loaded and no background job. For a run that nobody watches
    /// (`schedule::runner`): it must not be able to change schedules, start jobs or drive the
    /// screen.
    pub fn restricted(&self, deny: &[&str]) -> Self {
        let mut reg = Self::new();
        reg.project = self.project.clone();
        for (name, tool) in &self.tools {
            if name != "load_tools" && !deny.contains(&name.as_str()) {
                reg.tools.push((name.clone(), Arc::clone(tool)));
            }
        }
        reg.packs = Arc::new(self.packs.without(deny));
        if !reg.packs.on_demand_names().is_empty() {
            reg.register(Arc::new(load_tools::LoadTools::new(Arc::clone(&reg.packs))));
        }
        reg
    }

    /// Add a tool, replacing any existing tool with the same name. Tools whose name is not a
    /// valid tool name are rejected with a warning.
    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.spec().name;
        if !is_valid_tool_name(&name) {
            tracing::warn!(tool = %name, "ignoring tool with invalid name");
            return;
        }
        match self.tools.iter_mut().find(|(n, _)| *n == name) {
            Some(slot) => slot.1 = tool,
            None => self.tools.push((name, tool)),
        }
    }

    /// Specs of the tools on offer: the core and always-on tools, then the tools of the packs
    /// loaded so far, in load order. Loading only ever appends, so what comes before stays
    /// the same. (A load still changes the request once: see [`crate::packs`] for what each
    /// provider keeps cached.)
    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut specs = self.core_specs();
        specs.extend(self.packs.loaded_specs());
        specs
    }

    /// Specs of the core and always-on tools only: the part the system prompt is built from and
    /// the part that never changes during a session.
    pub fn core_specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|(_, t)| t.spec()).collect()
    }

    /// How many of the first [`ToolRegistry::specs`] are core and always-on tools (the rest are
    /// loaded packs).
    pub fn core_len(&self) -> usize {
        self.tools.len()
    }

    /// The specs of one on-demand pack, loaded or not (empty for any other name).
    pub fn pack_specs(&self, pack: &str) -> Vec<ToolSpec> {
        self.packs.pack_specs(pack)
    }

    /// The on-demand packs and which are loaded.
    pub fn packs(&self) -> &Arc<PackSet> {
        &self.packs
    }

    /// Every tool, including those of on-demand packs that are not loaded (to prepare their
    /// spoken phrases at start-up).
    pub fn every_tool(&self) -> Vec<Arc<dyn Tool>> {
        let mut all: Vec<Arc<dyn Tool>> = self.tools.iter().map(|(_, t)| Arc::clone(t)).collect();
        all.extend(self.packs.every_tool());
        all
    }

    /// The folder the file tools and `run_command` should use instead of the configured
    /// workspace, when the user chose a project with `set_project`. The agent puts it in the
    /// [`ToolContext`] of every turn.
    pub fn workspace_override(&self) -> Option<std::path::PathBuf> {
        self.project.get()
    }

    /// Look a tool up by name: the core tools, then the tools of loaded packs.
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, t)| Arc::clone(t))
            .or_else(|| self.packs.get_loaded(name))
    }

    /// Like [`ToolRegistry::get`], but a tool of an on-demand pack that is not loaded yet loads
    /// its pack first (the model called it without `load_tools`). Off packs and switched-off
    /// groups have no tools, so they stay unknown.
    pub fn get_or_load(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.get(name).or_else(|| self.packs.load_for_tool(name))
    }

    /// Tell every tool that the conversation session ended or was reset, and forget the loaded
    /// packs.
    pub fn reset_session(&self) {
        self.packs.unload_all();
        for (_, tool) in &self.tools {
            tool.reset_session();
        }
        // The tools of on-demand packs keep state too (the browser window).
        for tool in self.packs.every_tool() {
            tool.reset_session();
        }
    }

    /// Number of tools on offer (see [`ToolRegistry::specs`]).
    pub fn len(&self) -> usize {
        self.tools.len() + self.packs.loaded_specs().len()
    }

    /// Whether no tools are registered.
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// Whether a tool with this name is on offer.
    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    /// Built-ins enabled by config. `deep_work` and `ask_expert` run on the `smart` provider;
    /// `ask_expert` is only offered when the smart model differs from the fast one. Background
    /// jobs are tracked in a registry of their own; see [`ToolRegistry::with_builtins_and_jobs`].
    pub fn with_builtins(
        cfg: &Config,
        smart: Arc<dyn LlmProvider>,
        memory: Option<Arc<MemoryStore>>,
        log: Option<Arc<ConversationLog>>,
    ) -> Self {
        Self::with_builtins_and_jobs(cfg, smart, memory, log, JobRegistry::new())
    }

    /// Like [`ToolRegistry::with_builtins`], with the registry that tracks `deep_work`'s
    /// background job (shared with whoever listens for its result, and kept across reloads).
    pub fn with_builtins_and_jobs(
        cfg: &Config,
        smart: Arc<dyn LlmProvider>,
        memory: Option<Arc<MemoryStore>>,
        log: Option<Arc<ConversationLog>>,
        jobs: JobRegistry,
    ) -> Self {
        Self::with_builtins_jobs_and_timers(
            cfg,
            smart,
            memory,
            log,
            jobs,
            TimerRegistry::in_memory(),
        )
    }

    /// Like [`ToolRegistry::with_builtins_and_jobs`], also with the registry behind
    /// `set_timer`, `list_timers` and `cancel_timer` (kept across reloads by the app so timers
    /// keep running and are not duplicated).
    pub fn with_builtins_jobs_and_timers(
        cfg: &Config,
        smart: Arc<dyn LlmProvider>,
        memory: Option<Arc<MemoryStore>>,
        log: Option<Arc<ConversationLog>>,
        jobs: JobRegistry,
        timers: TimerRegistry,
    ) -> Self {
        Self::with_builtins_and_registries(
            cfg,
            smart,
            memory,
            log,
            Registries {
                jobs,
                timers,
                schedules: ScheduleRegistry::in_memory(),
            },
        )
    }

    /// Like [`ToolRegistry::with_builtins_and_jobs`], with every long-lived registry the app
    /// keeps across reloads ([`Registries`]). The other constructors fill in the ones they do not
    /// take with in-memory ones, whose tools are not offered.
    pub fn with_builtins_and_registries(
        cfg: &Config,
        smart: Arc<dyn LlmProvider>,
        memory: Option<Arc<MemoryStore>>,
        log: Option<Arc<ConversationLog>>,
        registries: Registries,
    ) -> Self {
        let Registries {
            jobs,
            timers,
            schedules,
        } = registries;
        let mut reg = Self::new();
        let mut pack_tools = PackBuilder::default();
        let smart_for_expert = Arc::clone(&smart);
        reg.register(Arc::new(get_time::GetTime));
        if cfg.tools.weather {
            reg.register(Arc::new(weather::Weather));
        }
        let research = research_tools(cfg);
        for tool in &research {
            pack_tools.register(&mut reg, Arc::clone(tool));
        }
        let files_ok = cfg.tools.files && workspace_is_safe(cfg);
        if files_ok {
            let deep = match cfg.llm.profile(&cfg.llm.smart_profile) {
                Ok(profile) if profile.tools => Some(profile),
                Ok(_) => {
                    tracing::info!("smart profile has tools disabled; deep_work not offered");
                    None
                }
                Err(e) => {
                    tracing::warn!("deep_work unavailable: {e}");
                    None
                }
            };
            // With deep_work, the fast model must not write files itself: long content gets cut
            // off by its output limit. All writing goes through deep_work. `append_file` is for
            // the sub-agent only.
            for tool in files::file_tools() {
                let name = tool.spec().name;
                if name == "append_file" || (deep.is_some() && name == "write_file") {
                    continue;
                }
                pack_tools.register(&mut reg, tool);
            }
            // The conversation's versions of the file tools reach the home folder (asking before
            // any change) and add edit_file, delete_file and move_file; `deep_work`'s sub-agent
            // keeps the workspace-only ones above. Same-name tools replace the ones registered.
            let ops = file_ops::FileEnv::from_env()
                .map(|env| file_ops::FileOps::with_project(env, reg.project.clone()));
            for tool in ops
                .as_ref()
                .map(file_ops::conversation_tools_for)
                .unwrap_or_default()
            {
                if deep.is_some() && tool.spec().name == "write_file" {
                    continue;
                }
                pack_tools.register(&mut reg, tool);
            }
            // The document makers (the `office` pack) are the conversation's too, so a whole
            // document is made in one call. Without a home folder they stay workspace-only.
            if ops.is_none() {
                pack_tools.register(&mut reg, Arc::new(office::docx::MakeDocx(None)));
                pack_tools.register(&mut reg, Arc::new(office::xlsx::MakeXlsx(None)));
            }
            // Computer care shares the Trash and the undo journal of the file tools.
            #[cfg(target_os = "macos")]
            if let Some(ops) = &ops {
                for tool in care::care_tools(ops, jobs.clone()) {
                    pack_tools.register(&mut reg, tool);
                }
            }
            // TODO(windows): the computer care tools (disk use, clean-up, downloads, uninstall).
            if let Some(profile) = deep {
                let mut profile = profile.clone();
                profile.reasoning_effort = cfg.deep_work_effort();
                reg.register(Arc::new(deep_work::DeepWork::new(
                    smart,
                    &profile,
                    jobs.clone(),
                    research,
                )));
                reg.jobs = Some(jobs.clone());
                reg.register(Arc::new(task::TaskStatus::new(jobs.clone())));
                reg.register(Arc::new(task::CancelTask::new(jobs.clone())));
            }
        }
        if let Some(profile) = expert_profile(cfg) {
            reg.register(Arc::new(ask_expert::AskExpert::new(
                Arc::clone(&smart_for_expert),
                profile,
            )));
        }
        // Only with a registry that rings: a timer in a one-shot `chat` / `ask` would be
        // accepted and never announced.
        if cfg.tools.timers && timers.rings() {
            for tool in timers::timer_tools(&timers) {
                reg.register(tool);
            }
        }
        // Same rule for schedules: only a registry that is saved and listened to.
        if cfg.tools.schedules && schedules.rings() {
            for tool in crate::schedule::tool::schedule_tools(&schedules) {
                pack_tools.register(&mut reg, tool);
            }
            reg.schedules = Some(schedules.clone());
        }
        if cfg.tools.system_status {
            reg.register(Arc::new(system_status::SystemStatus));
        }
        if cfg.tools.browser {
            for tool in browser::tools() {
                pack_tools.register(&mut reg, tool);
            }
        }
        #[cfg(target_os = "macos")]
        if cfg.tools.mac_apps {
            for tool in mac::mac_tools() {
                pack_tools.register(&mut reg, tool);
            }
        }
        #[cfg(windows)]
        if cfg.tools.mac_apps {
            for tool in win::windows_tools() {
                pack_tools.register(&mut reg, tool);
            }
        }
        if cfg.tools.run_command != CommandMode::Off {
            reg.register(Arc::new(run_command::RunCommand::new(
                cfg.tools.run_command,
            )));
        }
        if memory.is_some() || log.is_some() {
            for tool in memory::memory_tools(memory, log) {
                reg.register(tool);
            }
        }
        if !cfg.agent.coding_agent_command.is_empty() {
            reg.register(Arc::new(coding_agent::CodingAgent::new(
                cfg.agent.coding_agent_command.clone(),
                Duration::from_secs(cfg.agent.coding_agent_timeout_secs),
                jobs.clone(),
            )));
            // The coding agent is a background job too: the user can ask about it and stop it.
            if reg.get("task_status").is_none() {
                reg.jobs = Some(jobs.clone());
                reg.register(Arc::new(task::TaskStatus::new(jobs.clone())));
                reg.register(Arc::new(task::CancelTask::new(jobs)));
            }
        }
        pack_tools.finish(cfg, &mut reg);
        reg
    }
}

/// Collects the tools that belong to a pack while the registry is built, then offers each pack
/// as its mode says (see [`crate::packs`]).
#[derive(Default)]
struct PackBuilder {
    by_pack: Vec<(&'static str, Vec<Arc<dyn Tool>>)>,
}

impl PackBuilder {
    /// Register a core tool in `reg`; keep a pack tool for [`PackBuilder::finish`]. A later tool
    /// of the same name replaces the earlier one, as in [`ToolRegistry::register`].
    fn register(&mut self, reg: &mut ToolRegistry, tool: Arc<dyn Tool>) {
        let name = tool.spec().name;
        let Some(pack) = packs::pack_of_tool(&name) else {
            reg.register(tool);
            return;
        };
        let at = match self.by_pack.iter().position(|(p, _)| *p == pack) {
            Some(at) => at,
            None => {
                self.by_pack.push((pack, Vec::new()));
                self.by_pack.len() - 1
            }
        };
        let tools = &mut self.by_pack[at].1;
        match tools.iter_mut().find(|t| t.spec().name == name) {
            Some(slot) => *slot = tool,
            None => tools.push(tool),
        }
    }

    /// Add `load_tools` when a pack is on demand, then the always-on packs; on-demand packs
    /// wait in the registry's [`PackSet`]. Everything is appended after the core tools.
    fn finish(mut self, cfg: &Config, reg: &mut ToolRegistry) {
        let mut set = PackSet::default();
        let mut always: Vec<Arc<dyn Tool>> = Vec::new();
        for name in packs::PACK_NAMES {
            let tools = self
                .by_pack
                .iter_mut()
                .find(|(p, _)| *p == name)
                .map(|(_, t)| std::mem::take(t))
                .unwrap_or_default();
            match cfg.tools.packs.mode(name).unwrap_or_default() {
                PackMode::Always => {
                    if !tools.is_empty() {
                        set.add_always(name);
                    }
                    always.extend(tools);
                }
                PackMode::OnDemand if !tools.is_empty() => set.add_on_demand(name, tools),
                PackMode::OnDemand => {}
                PackMode::Off => set.add_off(name),
            }
        }
        reg.packs = Arc::new(set);
        if !reg.packs.on_demand_names().is_empty() {
            reg.register(Arc::new(load_tools::LoadTools::new(Arc::clone(&reg.packs))));
        }
        for tool in always {
            reg.register(tool);
        }
    }
}

/// Whether the configured workspace may host the file tools (see
/// [`file_ops::validate_workspace`]); logs why not.
fn workspace_is_safe(cfg: &Config) -> bool {
    let Some(env) = file_ops::FileEnv::from_env() else {
        return true;
    };
    match file_ops::validate_workspace_path(&cfg.workspace_dir(), &env) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("{e}");
            false
        }
    }
}

/// The read-only lookup tools enabled by config (stock prices, web pages, web search, exchange
/// rates, exact arithmetic), offered both to the conversation and to `deep_work`'s background
/// research.
fn research_tools(cfg: &Config) -> Vec<Arc<dyn Tool>> {
    let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
    if cfg.tools.calculator {
        tools.push(Arc::new(calculate::Calculate));
        tools.push(Arc::new(calculate::ConvertUnits));
    }
    if cfg.tools.exchange_rates {
        tools.push(Arc::new(exchange_rate::ExchangeRate::new()));
    }
    if cfg.tools.stocks {
        tools.push(Arc::new(stock::StockQuote));
    }
    if cfg.tools.fetch_url {
        tools.push(Arc::new(fetch_url::FetchUrl));
    }
    if cfg.tools.web_search != SearchProvider::None {
        tools.push(Arc::new(web_search::WebSearch::new(cfg.tools.web_search)));
    }
    tools
}

/// The smart profile, when `ask_expert` is worth offering: it resolves and is a different model
/// (provider or model id) from the fast profile. Consulting yourself would only add latency.
fn expert_profile(cfg: &Config) -> Option<&emily_core::config::ProfileConfig> {
    if cfg.llm.smart_profile == cfg.llm.fast_profile {
        return None;
    }
    let smart = cfg.llm.profile(&cfg.llm.smart_profile).ok()?;
    match cfg.llm.profile(&cfg.llm.fast_profile) {
        Ok(fast) if fast.provider == smart.provider && fast.model == smart.model => None,
        _ => Some(smart),
    }
}

/// Read a required string field from tool input.
pub(crate) fn str_field<'a>(
    input: &'a serde_json::Value,
    key: &str,
) -> Result<&'a str, AgentError> {
    input
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AgentError::tool(format!("missing required string argument `{key}`")))
}

/// Read an optional, non-empty string field from tool input.
pub(crate) fn opt_str_field<'a>(input: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    input
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// An excerpt of `text` for a confirmation summary: invisible and control characters shown as
/// escapes, URLs reduced to their host, cut to `max` characters.
pub(crate) fn summary_excerpt(text: &str, max: usize) -> String {
    let cut: String = text.trim().chars().take(max + 1).collect();
    let mut out = crate::confirm::sanitize_description(&cut);
    if out.chars().count() > max {
        out = out.chars().take(max).collect();
        out.push('…');
    }
    out
}

/// A link for a confirmation summary: host and a short path, without scheme, credentials,
/// query or fragment ("example.com/docs/page"). Not a URL any more, so it cannot be clicked.
pub(crate) fn summary_url(url: &str) -> String {
    let rest = url.trim().split_once("://").map_or(url.trim(), |(_, r)| r);
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = authority.rsplit('@').next().unwrap_or("");
    let shown = if path.is_empty() {
        host.to_owned()
    } else {
        format!("{host}/{path}")
    };
    summary_excerpt(&shown, 60)
}

/// Await `fut` unless `cancel` fires first.
pub(crate) async fn or_cancelled<T>(
    cancel: &CancellationToken,
    fut: impl std::future::Future<Output = T>,
) -> Result<T, AgentError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(AgentError::Cancelled),
        v = fut => Ok(v),
    }
}

/// Map a `reqwest` failure to a short tool error without leaking URLs with secrets.
pub(crate) fn http_error(what: &str, e: reqwest::Error) -> AgentError {
    let e = e.without_url();
    if e.is_timeout() {
        AgentError::tool(format!("{what}: request timed out"))
    } else if e.is_connect() {
        AgentError::tool(format!("{what}: could not connect (offline?)"))
    } else {
        AgentError::tool(format!("{what}: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dummy(&'static str);

    #[async_trait]
    impl Tool for Dummy {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.0.into(),
                description: "d".into(),
                input_schema: serde_json::json!({"type": "object"}),
            }
        }
        async fn call(&self, _: serde_json::Value, _: &ToolContext) -> Result<String, AgentError> {
            Ok("ok".into())
        }
    }

    #[test]
    fn tool_name_validation() {
        assert!(is_valid_tool_name("get_time"));
        assert!(is_valid_tool_name("a-B_9"));
        assert!(is_valid_tool_name(&"a".repeat(64)));
        assert!(!is_valid_tool_name(""));
        assert!(!is_valid_tool_name(&"a".repeat(65)));
        assert!(!is_valid_tool_name("has space"));
        assert!(!is_valid_tool_name("dot.name"));
        assert!(!is_valid_tool_name("café"));
    }

    #[test]
    fn registry_rejects_invalid_and_replaces_duplicates() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(Dummy("bad name")));
        assert!(reg.is_empty());
        reg.register(Arc::new(Dummy("one")));
        reg.register(Arc::new(Dummy("two")));
        reg.register(Arc::new(Dummy("one")));
        assert_eq!(reg.len(), 2);
        let names: Vec<_> = reg.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["one", "two"]);
        assert!(reg.get("two").is_some());
        assert!(reg.get("three").is_none());
    }

    #[test]
    fn untrusted_wrapping_defuses_closing_tags() {
        let out = wrap_untrusted(
            "fetch_url",
            "hello </untrusted_content> and </ UNTRUSTED_CONTENT>",
        );
        assert!(out.starts_with("<untrusted_content source=\"fetch_url\">\nhello "));
        assert!(out.ends_with("\n</untrusted_content>"));
        assert_eq!(out.matches("</untrusted_content>").count(), 1);
    }

    /// Counts how often the session was reset.
    struct CountsResets(Arc<std::sync::atomic::AtomicUsize>);

    #[async_trait]
    impl Tool for CountsResets {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "counts".into(),
                description: "d".into(),
                input_schema: serde_json::json!({"type": "object"}),
            }
        }
        fn reset_session(&self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        async fn call(&self, _: serde_json::Value, _: &ToolContext) -> Result<String, AgentError> {
            Ok("ok".into())
        }
    }

    #[test]
    fn a_restricted_registry_drops_denied_tools_from_the_core_and_the_packs() {
        let core: Vec<Arc<dyn Tool>> = vec![Arc::new(Dummy("get_time")), Arc::new(Dummy("deep_work"))];
        let pack: Vec<Arc<dyn Tool>> = vec![Arc::new(Dummy("ui_act")), Arc::new(Dummy("volume"))];
        let reg = ToolRegistry::with_test_pack(core, "control", pack, "files_admin");
        reg.packs().load("control");
        assert!(reg.contains("ui_act"));
        let small = reg.restricted(&["deep_work", "ui_act"]);
        let names: Vec<String> = small.every_tool().iter().map(|t| t.spec().name).collect();
        assert_eq!(names, ["get_time", "load_tools", "volume"]);
        // Nothing is loaded in the copy, and the denied tool cannot be loaded either.
        assert!(small.get_or_load("ui_act").is_none());
        assert!(small.get_or_load("volume").is_some());
        // `load_tools` lists only what is left; the original is untouched.
        assert!(reg.contains("ui_act") && reg.contains("deep_work"));
        // A pack with nothing left disappears, with its `load_tools` entry.
        let bare = reg.restricted(&["ui_act", "volume", "load_tools"]);
        assert!(bare.packs().on_demand_names().is_empty());
        assert!(bare.get("load_tools").is_none());
    }

    #[test]
    fn reset_session_reaches_the_tools_of_on_demand_packs() {
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let core = Arc::new(CountsResets(Arc::clone(&n))) as Arc<dyn Tool>;
        let pack = Arc::new(CountsResets(Arc::clone(&n))) as Arc<dyn Tool>;
        let reg = ToolRegistry::with_test_pack(vec![core], "web", vec![pack], "files_admin");
        // The pack was never loaded: its tool still hears the reset (it may hold a window).
        reg.reset_session();
        assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn tool_flags_default_to_false() {
        assert!(!Dummy("x").untrusted());
        assert!(!Dummy("x").sensitive());
    }

    #[test]
    fn truncation_is_char_safe() {
        let short = "héllo".to_string();
        assert_eq!(truncate_result(short.clone()), short);
        let long = "é".repeat(MAX_TOOL_RESULT_CHARS + 10);
        let out = truncate_result(long);
        assert!(out.ends_with("[truncated]"));
        assert_eq!(
            out.chars().filter(|c| *c == 'é').count(),
            MAX_TOOL_RESULT_CHARS
        );
        let exact = "x".repeat(MAX_TOOL_RESULT_CHARS);
        assert_eq!(truncate_result(exact.clone()), exact);
    }

    fn builtin_names(cfg: &Config) -> Vec<String> {
        let provider = crate::testutil::ScriptedProvider::new(|_, _| unreachable!("not called"));
        ToolRegistry::with_builtins(cfg, provider, None, None)
            .specs()
            .into_iter()
            .map(|s| s.name)
            .collect()
    }

    #[test]
    fn builtins_follow_config() {
        let default = builtin_names(&Config::default());
        // The core tools come first, then `load_tools`, then the always-on packs.
        let mut expected: Vec<&str> = vec![
            "get_time",
            "weather",
            "calculate",
            "convert_units",
            "fetch_url",
            "web_search",
            "read_file",
            "list_files",
            "open_file",
            "read_doc",
            "search_files",
            "find_files",
            "edit_file",
            "set_project",
            "deep_work",
            "task_status",
            "cancel_task",
            "ask_expert",
            "system_status",
            "run_command",
            "load_tools",
        ];
        // Without the on-demand packs (control, apps, finance) in the list.
        for left_out in [
            "stock_quote",
            "exchange_rate",
            "reminders",
            "media",
            "ui_act",
            "browser",
        ] {
            assert!(!default.iter().any(|n| n == left_out), "{left_out}");
        }
        assert_eq!(default, expected);
        expected.clear();

        // With every pack always on, the tools of this system are all there.
        let mut all = Config::default();
        all.tools.packs.files_admin = PackMode::Always;
        all.tools.packs.office = PackMode::Always;
        all.tools.packs.control = PackMode::Always;
        all.tools.packs.apps = PackMode::Always;
        all.tools.packs.finance = PackMode::Always;
        all.tools.packs.computer = PackMode::Always;
        all.tools.packs.web = PackMode::Always;
        let names = builtin_names(&all);
        assert!(
            !names.contains(&"load_tools".to_string()),
            "nothing to load"
        );
        for finance in ["exchange_rate", "stock_quote", "browser"] {
            assert!(names.contains(&finance.to_string()), "{finance}");
        }
        #[cfg(any(target_os = "macos", windows))]
        for app in [
            "reminders",
            "notes_create",
            "media",
            "ui_act",
            "screen_read",
        ] {
            assert!(names.contains(&app.to_string()), "{app}");
        }
        #[cfg(target_os = "macos")]
        for mac_only in [
            "send_message",
            "messages_read",
            "shortcuts_run",
            "disk_usage",
            "cleanup",
            "download",
            "uninstall_app",
        ] {
            assert!(names.contains(&mac_only.to_string()), "{mac_only}");
        }

        let mut cfg = Config::default();
        cfg.tools.weather = false;
        cfg.tools.stocks = false;
        cfg.tools.fetch_url = false;
        cfg.tools.files = false;
        cfg.tools.system_status = false;
        cfg.tools.run_command = CommandMode::Off;
        cfg.tools.mac_apps = false;
        cfg.tools.browser = false;
        cfg.tools.calculator = false;
        cfg.tools.exchange_rates = false;
        cfg.tools.web_search = SearchProvider::Brave;
        cfg.agent.coding_agent_command = vec!["claude".into(), "-p".into()];
        assert_eq!(
            builtin_names(&cfg),
            [
                "get_time",
                "web_search",
                "ask_expert",
                "coding_agent",
                "task_status",
                "cancel_task"
            ]
        );
    }

    fn names_with_timers(cfg: &Config, timers: TimerRegistry) -> Vec<String> {
        let provider = crate::testutil::ScriptedProvider::new(|_, _| unreachable!("not called"));
        ToolRegistry::with_builtins_jobs_and_timers(
            cfg,
            provider,
            None,
            None,
            JobRegistry::new(),
            timers,
        )
        .specs()
        .into_iter()
        .map(|s| s.name)
        .collect()
    }

    #[test]
    fn timer_tools_need_a_registry_that_rings() {
        let cfg = Config::default();
        let timer_tools = ["set_timer", "list_timers", "cancel_timer"];
        // `chat` / `ask`: an in-memory registry nobody listens to.
        let names = names_with_timers(&cfg, TimerRegistry::in_memory());
        assert!(timer_tools.iter().all(|t| !names.iter().any(|n| n == t)));
        // With a listener (the voice app's orchestrator) they are offered.
        let live = TimerRegistry::in_memory();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        live.set_listener(tx);
        assert!(live.rings());
        let names = names_with_timers(&cfg, live.clone());
        assert!(timer_tools.iter().all(|t| names.iter().any(|n| n == t)));
        // ... unless the config switches them off.
        let mut off = Config::default();
        off.tools.timers = false;
        let names = names_with_timers(&off, live);
        assert!(!names.contains(&"set_timer".to_string()));
    }

    #[test]
    fn run_command_is_offered_in_confirm_and_read_only_modes_only() {
        let mut cfg = Config::default();
        for (mode, offered) in [
            (CommandMode::Confirm, true),
            (CommandMode::ReadOnly, true),
            (CommandMode::Off, false),
        ] {
            cfg.tools.run_command = mode;
            assert_eq!(
                builtin_names(&cfg).contains(&"run_command".to_string()),
                offered,
                "{mode:?}"
            );
        }
        cfg.tools.system_status = false;
        assert!(!builtin_names(&cfg).contains(&"system_status".to_string()));
    }

    #[test]
    fn ask_expert_needs_a_distinct_smart_profile() {
        let mut cfg = Config::default();
        cfg.llm.smart_profile = cfg.llm.fast_profile.clone();
        assert!(!builtin_names(&cfg).contains(&"ask_expert".to_string()));

        // A different profile name pointing at the same model is just as pointless.
        let mut cfg = Config::default();
        let fast = cfg.llm.profiles["fast"].clone();
        cfg.llm.profiles.insert("twin".into(), fast);
        cfg.llm.smart_profile = "twin".into();
        assert!(!builtin_names(&cfg).contains(&"ask_expert".to_string()));

        // It does not depend on file tools or on the smart model supporting tools.
        let mut cfg = Config::default();
        cfg.tools.files = false;
        cfg.llm.profiles.get_mut("smart").unwrap().tools = false;
        assert!(builtin_names(&cfg).contains(&"ask_expert".to_string()));
    }

    #[test]
    fn write_file_only_offered_without_deep_work() {
        let names = builtin_names(&Config::default());
        assert!(names.contains(&"deep_work".into()) && !names.contains(&"write_file".into()));
        // The job tools come with deep_work; append_file is the sub-agent's alone.
        assert!(names.contains(&"task_status".into()) && names.contains(&"cancel_task".into()));
        assert!(!names.contains(&"append_file".into()));
        assert!(names.contains(&"read_file".into()) && names.contains(&"open_file".into()));
        let mut cfg = Config::default();
        cfg.llm.profiles.get_mut("smart").unwrap().tools = false;
        let names = builtin_names(&cfg);
        assert!(names.contains(&"write_file".into()) && !names.contains(&"deep_work".into()));
        assert!(!names.contains(&"task_status".into()) && !names.contains(&"append_file".into()));
    }

    #[test]
    fn pack_modes_and_group_switches_decide_what_is_offered() {
        use crate::packs::Loaded;
        let provider = || crate::testutil::ScriptedProvider::new(|_, _| unreachable!());
        let build = |cfg: &Config| ToolRegistry::with_builtins(cfg, provider(), None, None);
        // Default: finance is on demand, so it is not offered, but it can be loaded.
        let reg = build(&Config::default());
        assert!(reg.get("stock_quote").is_none() && reg.get("load_tools").is_some());
        assert!(matches!(reg.packs().load("finance"), Loaded::Now(s) if s.len() == 2));
        assert!(reg.get("stock_quote").is_some() && reg.get("exchange_rate").is_some());
        assert!(matches!(reg.packs().load("Finance"), Loaded::Already(_)));
        assert!(matches!(reg.packs().load("files_admin"), Loaded::Now(s) if s.len() == 4));
        // The document makers are a pack of their own, on demand, with the PDF maker in it.
        assert!(reg.get("make_docx").is_none() && reg.get("make_pdf").is_none());
        assert!(matches!(
            reg.packs().load("office"),
            Loaded::Now(s) if s.iter().map(|t| t.name.as_str()).collect::<Vec<_>>()
                == ["make_pdf", "make_docx", "make_xlsx"]
        ));
        assert!(reg.get("make_docx").is_some() && reg.get("make_xlsx").is_some());
        // Computer care is on demand (macOS) or has no tools yet (elsewhere).
        #[cfg(target_os = "macos")]
        assert!(matches!(reg.packs().load("computer"), Loaded::Now(s) if s.len() == 4));
        #[cfg(not(target_os = "macos"))]
        assert!(matches!(reg.packs().load("computer"), Loaded::Unavailable));
        assert!(matches!(reg.packs().load("bogus"), Loaded::Unknown));
        reg.reset_session();
        assert!(reg.get("stock_quote").is_none());

        // An `off` pack is never offered and cannot be loaded.
        let mut cfg = Config::default();
        cfg.tools.packs.finance = PackMode::Off;
        let reg = build(&cfg);
        assert!(matches!(reg.packs().load("finance"), Loaded::Off));
        assert!(reg.get("stock_quote").is_none() && reg.get("exchange_rate").is_none());

        // `always` puts the tools in the core list, and then there is nothing to load.
        let mut cfg = Config::default();
        cfg.tools.packs.finance = PackMode::Always;
        let reg = build(&cfg);
        assert!(reg.core_specs().iter().any(|s| s.name == "stock_quote"));
        assert!(matches!(reg.packs().load("finance"), Loaded::Always));

        // A group that is switched off stays off, whatever its pack says.
        let mut cfg = Config::default();
        cfg.tools.packs.finance = PackMode::Always;
        cfg.tools.stocks = false;
        cfg.tools.exchange_rates = false;
        let reg = build(&cfg);
        assert!(reg.get("stock_quote").is_none() && reg.get("exchange_rate").is_none());
        let mut cfg = Config::default();
        cfg.tools.packs.files_admin = PackMode::Always;
        cfg.tools.files = false;
        assert!(build(&cfg).get("delete_file").is_none());

        // With no on-demand pack left there is no `load_tools`.
        let mut cfg = Config::default();
        cfg.tools.packs.control = PackMode::Off;
        cfg.tools.packs.apps = PackMode::Off;
        cfg.tools.packs.finance = PackMode::Off;
        cfg.tools.packs.computer = PackMode::Off;
        cfg.tools.packs.web = PackMode::Off;
        cfg.tools.packs.files_admin = PackMode::Always;
        cfg.tools.packs.office = PackMode::Always;
        assert!(build(&cfg).get("load_tools").is_none());
    }

    /// The office pack: not offered at first, loaded by a direct call, and while its tools run
    /// the user hears the short phrase every slow tool has.
    #[test]
    fn the_office_pack_loads_on_a_direct_call_and_its_tools_speak_a_hint() {
        let provider = crate::testutil::ScriptedProvider::new(|_, _| unreachable!());
        let reg = ToolRegistry::with_builtins(&Config::default(), provider, None, None);
        assert!(reg.packs().on_demand_names().contains(&"office"));
        for name in ["make_docx", "make_xlsx", "make_pdf"] {
            assert!(reg.get(name).is_none(), "{name} is not offered at first");
        }
        // The phrases are known up front (the app makes them ahead of time), loaded or not.
        let hints: Vec<String> = reg
            .every_tool()
            .iter()
            .flat_map(|t| t.cached_hints())
            .collect();
        for hint in [
            "Making the document.",
            "Making the spreadsheet.",
            "Making the PDF.",
        ] {
            assert!(hints.iter().any(|h| h == hint), "{hint}: {hints:?}");
        }
        // A direct call loads the pack (and with it all three), like any other pack.
        assert!(reg.get_or_load("make_xlsx").is_some());
        assert_eq!(reg.packs().loaded_names(), ["office"]);
        for (name, hint) in [
            ("make_docx", "Making the document."),
            ("make_xlsx", "Making the spreadsheet."),
            ("make_pdf", "Making the PDF."),
        ] {
            let tool = reg.get(name).unwrap_or_else(|| panic!("{name} loaded"));
            // Said as soon as the model names the tool, and again for the call.
            assert_eq!(tool.early_hint().as_deref(), Some(hint));
            assert_eq!(
                tool.spoken_hint(&serde_json::json!({})).as_deref(),
                Some(hint)
            );
            assert!(tool.sensitive(), "{name} writes files");
        }
        // The pack is forgotten with the session.
        reg.reset_session();
        assert!(reg.get("make_docx").is_none());
    }

    #[test]
    fn the_load_tools_spec_lists_the_packs_and_never_changes() {
        let provider = crate::testutil::ScriptedProvider::new(|_, _| unreachable!());
        let reg = ToolRegistry::with_builtins(&Config::default(), provider, None, None);
        let spec = |reg: &ToolRegistry| reg.get("load_tools").unwrap().spec();
        let before = spec(&reg);
        assert!(
            before
                .description
                .contains("finance (stocks, exchange rates)")
        );
        reg.packs().load("finance");
        assert_eq!(spec(&reg), before, "a stable spec keeps the cache");
        assert!(
            before
                .description
                .contains("files_admin (delete_file, move_file")
        );
    }

    #[test]
    fn network_tools_and_private_readers_say_so() {
        let mut cfg = Config::default();
        cfg.tools.packs.control = PackMode::Always;
        cfg.tools.packs.apps = PackMode::Always;
        let provider = crate::testutil::ScriptedProvider::new(|_, _| unreachable!());
        let reg = ToolRegistry::with_builtins(&cfg, provider, None, None);
        let mut egress: Vec<String> = reg
            .every_tool()
            .iter()
            .filter(|t| t.egress())
            .map(|t| t.spec().name)
            .collect();
        egress.sort();
        let mut expected = vec!["fetch_url", "web_search"];
        if cfg!(any(target_os = "macos", windows)) {
            expected.push("open_url");
        }
        // A download reaches the network too.
        if cfg!(target_os = "macos") {
            expected.push("download");
        }
        expected.sort();
        assert_eq!(egress, expected);
        #[cfg(target_os = "macos")]
        for name in [
            "clipboard_read",
            "screen_read",
            "screen_context",
            "ui_look",
            "notes_search",
            "notes_read",
            "messages_read",
            "calendar_events",
        ] {
            let tool = reg.get(name).unwrap_or_else(|| panic!("{name}"));
            assert_eq!(tool.source(), super::trust::Source::Private, "{name}");
        }
        // Files outside the workspace are the user's private text too.
        assert!(reg.get("read_file").unwrap().source().is_private());
    }

    #[test]
    fn all_builtin_specs_are_valid() {
        let mut cfg = Config::default();
        cfg.tools.web_search = SearchProvider::Tavily;
        cfg.agent.coding_agent_command = vec!["x".into()];
        let provider = crate::testutil::ScriptedProvider::new(|_, _| unreachable!("not called"));
        let tmp = crate::testutil::TempDir::new("builtins");
        let store = Arc::new(MemoryStore::open(&tmp.path().join("m")).unwrap());
        let reg = ToolRegistry::with_builtins(&cfg, provider, Some(store), None);
        // Everything on offer: core and always-on tools, then (once loaded) the on-demand packs.
        assert!(reg.len() >= 20, "{} tools", reg.len());
        reg.packs().load("files_admin");
        reg.packs().load("office");
        reg.packs().load("apps");
        reg.packs().load("control");
        reg.packs().load("finance");
        reg.packs().load("computer");
        // Windows has no iMessage and no Shortcuts tools (4 fewer); one more is load_tools. The
        // four computer care tools are macOS only for now.
        assert_eq!(reg.len(), if cfg!(windows) { 55 } else { 63 });
        for spec in reg.specs() {
            assert!(is_valid_tool_name(&spec.name), "{}", spec.name);
            assert!(
                spec.description.len() > 20,
                "{} needs a real description",
                spec.name
            );
            assert_eq!(spec.input_schema["type"], "object", "{}", spec.name);
        }
    }

    // ---- spoken hints ------------------------------------------------------------------------

    struct Fixed;
    #[async_trait]
    impl Tool for Fixed {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "fixed".into(),
                description: String::new(),
                input_schema: serde_json::json!({"type": "object"}),
            }
        }
        fn fixed_hint(&self) -> Option<String> {
            Some("Checking.".into())
        }
        async fn call(&self, _: serde_json::Value, _: &ToolContext) -> Result<String, AgentError> {
            Ok(String::new())
        }
    }

    struct PerCall;
    #[async_trait]
    impl Tool for PerCall {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "per_call".into(),
                description: String::new(),
                input_schema: serde_json::json!({"type": "object"}),
            }
        }
        fn spoken_hint(&self, input: &serde_json::Value) -> Option<String> {
            input["a"].as_str().map(|a| format!("Doing {a}."))
        }
        fn cached_hints(&self) -> Vec<String> {
            vec!["Doing a.".into(), "Doing b.".into()]
        }
        async fn call(&self, _: serde_json::Value, _: &ToolContext) -> Result<String, AgentError> {
            Ok(String::new())
        }
    }

    #[test]
    fn only_a_tool_with_a_fixed_phrase_has_an_early_hint() {
        let json = serde_json::json!({"a": "b"});
        // The same phrase everywhere.
        assert_eq!(Fixed.early_hint().as_deref(), Some("Checking."));
        assert_eq!(Fixed.spoken_hint(&json).as_deref(), Some("Checking."));
        assert_eq!(Fixed.cached_hints(), ["Checking."]);
        // A phrase that depends on the call is never guessed before the arguments exist, yet the
        // cache still gets what it may say.
        assert_eq!(PerCall.early_hint(), None);
        assert_eq!(PerCall.spoken_hint(&json).as_deref(), Some("Doing b."));
        assert_eq!(PerCall.cached_hints().len(), 2);
    }
}
