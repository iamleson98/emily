//! The one place where the user's "yes" is asked for and acted on.
//!
//! Tools that must not act without the user's agreement (`run_command`, `send_message`, file
//! changes outside the workspace and deletes, risky `ui_act` steps) do not ask the model to ask.
//! They *stage* a [`PendingAction`]: a description written by code and a closure holding
//! everything that was resolved at staging time (the recipient's handle, canonical paths, what
//! was on screen). Then:
//!
//! 1. Everything staged in one turn (parallel calls included) forms one batch. Staging in a
//!    later turn replaces the old batch.
//! 2. After a tool round in which something was staged, the agent ends the turn without another
//!    model call and says the question built by [`ConfirmRegistry::question`]. The model cannot
//!    soften it, drop an item or ask about something else.
//! 3. At the start of the next turn the agent calls [`ConfirmRegistry::resolve`]: a clear "yes"
//!    from the very next turn, heard clearly and within [`CONFIRMATION_TTL`], runs the batch in
//!    order; the reply is built by code from the results. Anything else drops the batch.
//!
//! So the model never has to repeat a call with identical input, and one "yes" can only confirm
//! what the user was just told.
//!
//! "Just told" is enforced, not assumed. The question is delivered as `AgentEvent::Confirmation`
//! (never through the markdown/speech sanitiser, which would hide `<...>` and links), and the
//! app reports whether it was played to the end ([`ConfirmRegistry::mark_played`]). A yes only
//! runs the batch when the latest question was heard completely: after a failed sentence, an
//! announcement that was spoken in between, or an interruption in the first moments of the
//! question, the next yes asks again instead of acting.
//!
//! Two exceptions keep this from becoming nagging. A user who talks over the question *after*
//! it had been playing for [`MIN_HEARD_BEFORE_ANSWER`] ("yes" in the middle of "Say yes to go
//! ahead") has heard what is being asked: that yes counts. And one pending action is asked again
//! at most once in a row: after that, a clear yes runs it.

use std::fmt::Write as _;
use std::future::Future;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;

use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use crate::error::AgentError;
use crate::tools::run_command::{
    CONFIRMATION_TTL, VOICE_CONFIRMATION_TTL, is_affirmation, is_batch_affirmation,
};

/// What running a confirmed action returns: the finished deed in the past tense, without a
/// full stop ("sent your message to Lan Nguyen").
pub type ActionResult = Result<String, AgentError>;

type ActionRun = Box<dyn FnOnce(CancellationToken) -> BoxFuture<'static, ActionResult> + Send>;

/// How long the question must have been playing before a yes spoken over it counts. Shorter than
/// this, the user cannot have heard what is being asked (every question starts with the same
/// words, so the first second says nothing about the action).
pub const MIN_HEARD_BEFORE_ANSWER: Duration = Duration::from_millis(1000);

/// How a confirmation question was delivered, as the app reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionPlayed {
    /// All of it was heard (or typed output was shown).
    Complete,
    /// The user talked over it (or stopped it) after it had been audible for this long, and
    /// nothing else went wrong.
    CutByUser {
        /// How long the question was audible before it was cut.
        heard: Duration,
    },
    /// A sentence failed, or something else went wrong: the user cannot be assumed to have
    /// heard it.
    Incomplete,
}

/// One action waiting for the user's yes.
pub struct PendingAction {
    /// The tool that staged it (for logs).
    pub tool: String,
    /// A short, speakable, complete description, starting with a capital and without a final
    /// full stop: `Send “ok” to Lan Nguyen (+84 90…)`.
    pub description: String,
    run: ActionRun,
}

impl PendingAction {
    /// Run the action now, without asking (trust mode, see `ToolContext::stage_or_run`).
    /// Returns the finished deed in the past tense, as the closure given to
    /// [`PendingAction::new`] does.
    pub async fn run_now(self, cancel: CancellationToken) -> ActionResult {
        tracing::info!(tool = %self.tool, action = %self.description, "running action without asking (trust mode)");
        (self.run)(cancel).await
    }

    /// An action that runs `run` after the user's yes. `run` must capture everything it needs,
    /// resolved now, and re-check anything that may have changed by then.
    pub fn new<F, Fut>(tool: &str, description: impl Into<String>, run: F) -> Self
    where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = ActionResult> + Send + 'static,
    {
        Self {
            tool: tool.to_owned(),
            description: sanitize_description(&description.into()),
            run: Box::new(move |cancel| Box::pin(run(cancel))),
        }
    }
}

/// Characters that are invisible or reorder text: bidi controls, zero-width characters, soft
/// hyphen, line/paragraph separators, invisible operators and the Unicode "tag" block.
fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{061C}' | '\u{180E}'
        | '\u{200B}'..='\u{200F}'
        | '\u{2028}'..='\u{202E}'
        | '\u{2060}'..='\u{2064}'
        | '\u{2066}'..='\u{2069}'
        | '\u{FEFF}'
        | '\u{E0000}'..='\u{E007F}')
}

#[allow(clippy::expect_used)] // a literal pattern, exercised by the tests
fn url_pattern() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Ends at whitespace or a shell metacharacter, so `https://a.b/x;rm -rf ~` leaves the
        // `;rm -rf ~` visible.
        Regex::new(r#"(?i)\b(?:https?|ftp)://[^\s;|&<>()$"'`\\]+"#).expect("static regex")
    })
}

/// "a link to evil.example" for `https://user@evil.example:8080/path?x`.
fn spoken_link(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    let host = if let Some(inner) = host_port.strip_prefix('[') {
        inner.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        "a link".to_owned()
    } else {
        format!("a link to {host}")
    }
}

/// Make a description safe to show and to speak, once, when the action is staged: control,
/// bidi, zero-width and other invisible characters are shown as `\u{...}` (so nothing can hide
/// or reorder text), tabs become spaces, and URLs are spoken with their host.
pub fn sanitize_description(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\t' {
            escaped.push(' ');
        } else if c.is_control() || is_invisible(c) {
            let _ = write!(escaped, "\\u{{{:x}}}", c as u32);
        } else {
            escaped.push(c);
        }
    }
    url_pattern()
        .replace_all(&escaped, |caps: &regex::Captures<'_>| spoken_link(&caps[0]))
        .into_owned()
}

struct Batch {
    /// The user turn whose tools staged these actions (or that last asked about them again).
    turn: u64,
    created: Instant,
    /// When the latest question was played to the end; `None` while it was not (yet) heard
    /// completely, in which case a yes does not run the batch.
    asked: Option<Instant>,
    /// How long the latest question was audible when the user talked over it; `None` unless it
    /// was cut by the user (see [`QuestionPlayed::CutByUser`]).
    cut_after: Option<Duration>,
    /// How many times in a row this batch was asked again because the question was not heard.
    reasks: u32,
    actions: Vec<PendingAction>,
}

/// What [`ConfirmRegistry::resolve`] found at the start of a user turn.
#[derive(Debug, PartialEq, Eq)]
pub enum Resolution {
    /// Nothing pending for this turn: run the turn normally.
    Idle,
    /// Something was pending and the user did not say a plain yes: it was dropped. Run the turn
    /// normally, telling the model.
    Cancelled,
    /// A yes was given for an action that had expired; say this text, do nothing else.
    Expired(String),
    /// A yes the recogniser was not sure about: the batch is kept; say this text.
    NotHeard(String),
    /// A yes, but the question was never heard completely (interrupted, a failed sentence, an
    /// announcement in between): nothing ran, the batch is kept; say this text, which asks the
    /// whole question again.
    Reask(String),
    /// The batch ran; say this summary.
    Ran(String),
}

/// The pending batch of one agent session.
#[derive(Default)]
pub struct ConfirmRegistry {
    batch: Mutex<Option<Batch>>,
}

impl ConfirmRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Option<Batch>> {
        self.batch.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stage `action` in user turn `user_turn`. Joins the batch of the same turn; otherwise
    /// replaces whatever was pending.
    pub fn stage(&self, user_turn: u64, action: PendingAction) {
        tracing::info!(tool = %action.tool, action = %action.description, "action staged for confirmation");
        let mut slot = self.lock();
        match slot.as_mut() {
            Some(b) if b.turn == user_turn => b.actions.push(action),
            _ => {
                *slot = Some(Batch {
                    turn: user_turn,
                    created: Instant::now(),
                    asked: None,
                    cut_after: None,
                    reasks: 0,
                    actions: vec![action],
                });
            }
        }
    }

    /// Take everything staged, dropping the actions without running them, and return what they
    /// would have done. A background run that cannot ask the user (`schedule::runner`) uses a
    /// registry of its own and reads it this way: nothing staged there can ever execute.
    pub fn take_descriptions(&self) -> Vec<String> {
        self.lock()
            .take()
            .map(|b| b.actions.into_iter().map(|a| a.description).collect())
            .unwrap_or_default()
    }

    /// Whether something was staged by turn `user_turn`.
    pub fn staged_in(&self, user_turn: u64) -> bool {
        self.lock()
            .as_ref()
            .is_some_and(|b| b.turn == user_turn && !b.actions.is_empty())
    }

    /// Drop whatever is pending (reset, cancelled turn).
    pub fn clear(&self) {
        *self.lock() = None;
    }

    /// Whether a batch is waiting for an answer (and has not expired).
    pub fn has_pending(&self) -> bool {
        self.lock().as_ref().is_some_and(|b| {
            !b.actions.is_empty() && b.asked.unwrap_or(b.created).elapsed() < CONFIRMATION_TTL
        })
    }

    /// The app reports how the question asked in user turn `user_turn` was played: `true` only
    /// when all of it was heard (no interruption, no failed sentence). A complete question
    /// starts the time limit; an incomplete one makes the next yes ask again.
    pub fn mark_played(&self, user_turn: u64, complete: bool) {
        self.mark_delivered(
            user_turn,
            if complete {
                QuestionPlayed::Complete
            } else {
                QuestionPlayed::Incomplete
            },
        );
    }

    /// Like [`mark_played`](Self::mark_played), with the detail the app has: a question the user
    /// talked over after it had played for a while ([`QuestionPlayed::CutByUser`]) can still be
    /// answered by that very interruption.
    pub fn mark_delivered(&self, user_turn: u64, played: QuestionPlayed) {
        if let Some(b) = self.lock().as_mut()
            && b.turn == user_turn
        {
            b.asked = matches!(played, QuestionPlayed::Complete).then(Instant::now);
            b.cut_after = match played {
                QuestionPlayed::CutByUser { heard } => Some(heard),
                _ => None,
            };
        }
    }

    /// Something else was spoken after the question (an announcement): it no longer counts as
    /// the latest thing the user heard. Returns the question to ask again, `None` when nothing
    /// is pending. The app speaks it right after the announcement and reports it with
    /// [`mark_played`](Self::mark_played).
    pub fn invalidate_question(&self) -> Option<String> {
        let mut slot = self.lock();
        let b = slot.as_mut().filter(|b| !b.actions.is_empty())?;
        b.asked = None;
        b.cut_after = None;
        Some(question_for(&b.actions))
    }

    /// The user turn that last asked about the pending batch.
    pub fn pending_turn(&self) -> Option<u64> {
        self.lock().as_ref().map(|b| b.turn)
    }

    /// The question to ask the user about the pending batch, `None` when nothing is pending.
    pub fn question(&self) -> Option<String> {
        let slot = self.lock();
        let batch = slot.as_ref().filter(|b| !b.actions.is_empty())?;
        Some(question_for(&batch.actions))
    }

    /// Decide what the user's words in turn `user_turn` do to a pending batch. Runs it when the
    /// user said a plain, clearly heard yes in the turn right after the question.
    pub async fn resolve(
        &self,
        user_turn: u64,
        said: &str,
        confidence: Option<f32>,
        low_confidence: f32,
        cancel: &CancellationToken,
    ) -> Resolution {
        let batch = {
            let mut slot = self.lock();
            let Some(b) = slot.as_mut() else {
                return Resolution::Idle;
            };
            // Only the very next turn can answer the question.
            if b.turn.wrapping_add(1) != user_turn {
                *slot = None;
                return Resolution::Idle;
            }
            let yes = if b.actions.len() >= 2 {
                is_batch_affirmation(said)
            } else {
                is_affirmation(said)
            } || (all_commands(&b.actions) && is_ok_to_run(said));
            // Spoken answers are valid for a shorter time than typed ones, counted from when
            // the question was last heard completely.
            let ttl = if confidence.is_some() {
                VOICE_CONFIRMATION_TTL
            } else {
                CONFIRMATION_TTL
            };
            if b.asked.unwrap_or(b.created).elapsed() >= ttl {
                *slot = None;
                return if yes {
                    Resolution::Expired(
                        "That confirmation has expired, so I did not do it. Ask me again if you \
                         still want it."
                            .to_owned(),
                    )
                } else {
                    Resolution::Idle
                };
            }
            if !yes {
                // The user cut the question off and only asks to hear it again ("what?"):
                // that is not an answer, and not a no. Ask once more.
                if b.asked.is_none()
                    && b.cut_after.is_some()
                    && b.reasks == 0
                    && is_repeat_request(said)
                {
                    return reask(b, user_turn);
                }
                *slot = None;
                return Resolution::Cancelled;
            }
            if confidence.is_some_and(|c| c < low_confidence) {
                // Keep it, and let the answer to the repeated question count as the next turn.
                b.turn = user_turn;
                b.asked = None;
                b.cut_after = None;
                b.created = Instant::now();
                return Resolution::NotHeard(format!(
                    "I didn't catch that clearly. {}",
                    question_for(&b.actions)
                ));
            }
            if b.asked.is_none() && !heard_enough_to_answer(b) {
                // The user cannot have heard what was asked: a yes to it is not a yes to the
                // action. Ask the whole question again, but only once in a row, so an answer
                // that keeps coming early is not met with the same question for ever.
                return reask(b, user_turn);
            }
            slot.take()
        };
        let Some(batch) = batch else {
            return Resolution::Idle;
        };
        Resolution::Ran(run_batch(batch.actions, cancel).await)
    }

    #[cfg(test)]
    pub(crate) fn reasks(&self) -> u32 {
        self.lock().as_ref().map_or(0, |b| b.reasks)
    }

    #[cfg(test)]
    pub(crate) fn age(&self, by: std::time::Duration) {
        if let Some(b) = self.lock().as_mut() {
            b.created = b.created.checked_sub(by).unwrap_or(b.created);
            b.asked = b.asked.map(|t| t.checked_sub(by).unwrap_or(t));
        }
    }

    /// Tests: the app reported the pending question as completely played, unless it already
    /// said so.
    #[cfg(test)]
    pub(crate) fn hear_question(&self) {
        if let Some(b) = self.lock().as_mut() {
            b.asked.get_or_insert_with(Instant::now);
        }
    }

    /// Descriptions of the pending actions, in order.
    #[cfg(test)]
    pub(crate) fn descriptions(&self) -> Vec<String> {
        self.lock()
            .as_ref()
            .map(|b| b.actions.iter().map(|a| a.description.clone()).collect())
            .unwrap_or_default()
    }
}

/// Whether a yes may run the batch although the question was not played to the end: the user
/// talked over it after it had played for a while, or it was already asked again once.
fn heard_enough_to_answer(b: &Batch) -> bool {
    b.reasks >= 1 || b.cut_after.is_some_and(|d| d >= MIN_HEARD_BEFORE_ANSWER)
}

/// Keep the batch and ask the whole question again.
fn reask(b: &mut Batch, user_turn: u64) -> Resolution {
    b.turn = user_turn;
    b.created = Instant::now();
    b.asked = None;
    b.cut_after = None;
    b.reasks += 1;
    Resolution::Reask(format!(
        "I can't be sure you heard all of that, so I haven't done anything. {}",
        question_for(&b.actions)
    ))
}

/// "What?", "say that again": the user asks to hear the question, which is neither yes nor no.
fn is_repeat_request(said: &str) -> bool {
    const PHRASES: &[&str] = &[
        "what",
        "what was that",
        "what did you say",
        "say that again",
        "say again",
        "again",
        "repeat",
        "repeat that",
        "repeat it",
        "sorry",
        "pardon",
        "huh",
        "come again",
    ];
    let norm = said
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let core = norm
        .strip_prefix("emily ")
        .or_else(|| norm.strip_prefix("please "))
        .unwrap_or(&norm);
    PHRASES.contains(&core)
}

/// Remove a trailing full stop or similar, so descriptions can be put in a sentence.
fn trim_end(s: &str) -> &str {
    s.trim().trim_end_matches(['.', '!', ';', ' '])
}

/// How every question starts, so it is recognisable as written by code, not by the model.
pub const QUESTION_LEAD: &str = "Emily needs your OK";

/// Whether every action is a command (the question that asks "Say OK to run").
fn all_commands(actions: &[PendingAction]) -> bool {
    !actions.is_empty()
        && actions
            .iter()
            .all(|a| a.tool == crate::tools::run_command::NAME)
}

/// "OK", "okay", "OK, run it": the answer the command question asks for. Elsewhere "OK" only
/// acknowledges something and is not a yes.
fn is_ok_to_run(said: &str) -> bool {
    let norm: String = said
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    let words: Vec<&str> = norm
        .split_whitespace()
        .filter(|w| !matches!(*w, "please" | "emily" | "now" | "thanks"))
        .collect();
    matches!(
        words.as_slice(),
        ["ok" | "okay"]
            | ["ok" | "okay", "run" | "go"]
            | ["ok" | "okay", "run", "it"]
            | ["run", "it"]
    )
}

/// The question for a batch.
fn question_for(actions: &[PendingAction]) -> String {
    if all_commands(actions) {
        // Commands are not read aloud: the short question is spoken and the commands follow
        // on screen only (see `SCREEN_ONLY`).
        let (spoken, shown) = match actions {
            [one] => (
                "I need your OK to run this command. Say OK to run.".to_owned(),
                trim_end(&one.description).to_owned(),
            ),
            many => (
                format!(
                    "I need your OK to run these {} commands. Say OK to run them.",
                    many.len()
                ),
                many.iter()
                    .enumerate()
                    .map(|(i, a)| format!("{}) {}", i + 1, trim_end(&a.description)))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
        };
        return format!("{spoken}{}\n{shown}", crate::speech::SCREEN_ONLY);
    }
    match actions {
        [one] => format!(
            "{QUESTION_LEAD}: {}. Say yes to go ahead, or no.",
            trim_end(&one.description)
        ),
        many => {
            let list: Vec<String> = many
                .iter()
                .enumerate()
                .map(|(i, a)| format!("{}) {}", i + 1, trim_end(&a.description)))
                .collect();
            let which = if many.len() == 2 { "both" } else { "all" };
            format!(
                "{QUESTION_LEAD} for {} things: {}. Say yes to do {which}, or no.",
                many.len(),
                list.join("; ")
            )
        }
    }
}

/// Characters of an error kept in the spoken summary. Enough for a message that says what to
/// do next (a Trash that needs a password).
const ERROR_CHARS: usize = 240;

fn short(s: &str) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > ERROR_CHARS {
        let cut: String = flat.chars().take(ERROR_CHARS).collect();
        format!("{cut}…")
    } else {
        flat
    }
}

/// Run the actions in order and build the reply from their results. Never calls a model.
async fn run_batch(actions: Vec<PendingAction>, cancel: &CancellationToken) -> String {
    let total = actions.len();
    let mut parts = Vec::new();
    let mut skipped = 0usize;
    for action in actions {
        if cancel.is_cancelled() {
            skipped += 1;
            continue;
        }
        let PendingAction {
            tool,
            description,
            run,
        } = action;
        tracing::info!(tool = %tool, action = %description, "running confirmed action");
        match run(cancel.clone()).await {
            Ok(done) => parts.push(format!("Done: {}.", trim_end(&done))),
            Err(AgentError::Cancelled) => skipped += 1,
            Err(e) => {
                tracing::warn!(tool = %tool, error = %e, "confirmed action failed");
                let why = short(&e.to_string());
                if total == 1 {
                    parts.push(format!("I couldn't do that: {}.", trim_end(&why)));
                } else {
                    parts.push(format!(
                        "I couldn't do “{}”: {}.",
                        trim_end(&description),
                        trim_end(&why)
                    ));
                }
            }
        }
    }
    if skipped > 0 {
        parts.push(format!(
            "I stopped before {}.",
            if skipped == 1 {
                "one step".to_owned()
            } else {
                format!("{skipped} steps")
            }
        ));
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    fn counting(desc: &str, counter: &Arc<AtomicUsize>, done: &str) -> PendingAction {
        let counter = Arc::clone(counter);
        let done = done.to_owned();
        PendingAction::new("test", desc, move |_| async move {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(done)
        })
    }

    fn failing(desc: &str) -> PendingAction {
        PendingAction::new("test", desc, |_| async {
            Err(AgentError::tool("it broke"))
        })
    }

    /// The user answers after the app reported the whole question as played.
    async fn resolve(
        reg: &ConfirmRegistry,
        turn: u64,
        said: &str,
        conf: Option<f32>,
    ) -> Resolution {
        reg.hear_question();
        resolve_unheard(reg, turn, said, conf).await
    }

    async fn resolve_unheard(
        reg: &ConfirmRegistry,
        turn: u64,
        said: &str,
        conf: Option<f32>,
    ) -> Resolution {
        reg.resolve(turn, said, conf, 0.6, &CancellationToken::new())
            .await
    }

    #[test]
    fn one_action_one_question() {
        let reg = ConfirmRegistry::new();
        assert_eq!(reg.question(), None);
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(1, counting("Send “ok” to Lan Nguyen (+84 90…)", &n, "sent"));
        assert_eq!(
            reg.question().unwrap(),
            "Emily needs your OK: Send “ok” to Lan Nguyen (+84 90…). Say yes to go ahead, or no."
        );
        assert!(reg.staged_in(1) && !reg.staged_in(2));
    }

    #[test]
    fn parallel_stages_form_one_batch_with_one_question() {
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(4, counting("Move ~/a to ~/b", &n, "moved"));
        reg.stage(4, counting("Move ~/c to ~/d", &n, "moved"));
        reg.stage(4, counting("Move ~/e to ~/f", &n, "moved"));
        let q = reg.question().unwrap();
        assert!(q.starts_with("Emily needs your OK for 3 things: 1) Move ~/a to ~/b; 2) Move ~/c"));
        assert!(
            q.ends_with("3) Move ~/e to ~/f. Say yes to do all, or no."),
            "{q}"
        );
        // Two items say "both".
        let reg = ConfirmRegistry::new();
        reg.stage(1, counting("A", &n, "a"));
        reg.stage(1, counting("B", &n, "b"));
        assert!(
            reg.question()
                .unwrap()
                .ends_with("Say yes to do both, or no.")
        );
    }

    #[test]
    fn staging_in_a_new_turn_replaces_the_old_batch() {
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(1, counting("Old", &n, "old"));
        reg.stage(1, counting("Old two", &n, "old"));
        reg.stage(3, counting("New", &n, "new"));
        assert_eq!(reg.descriptions(), ["New"]);
    }

    #[tokio::test]
    async fn a_yes_runs_everything_in_order_and_reports() {
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        let order = Arc::new(Mutex::new(Vec::new()));
        for name in ["one", "two", "three"] {
            let order = Arc::clone(&order);
            reg.stage(
                1,
                PendingAction::new("t", name, move |_| async move {
                    order.lock().unwrap().push(name);
                    Ok(format!("did {name}."))
                }),
            );
        }
        let out = resolve(&reg, 2, "Yes please", None).await;
        assert_eq!(
            out,
            Resolution::Ran("Done: did one. Done: did two. Done: did three.".into())
        );
        assert_eq!(*order.lock().unwrap(), ["one", "two", "three"]);
        // Consumed.
        assert_eq!(resolve(&reg, 3, "yes", None).await, Resolution::Idle);
        assert_eq!(n.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn failures_are_reported_per_item() {
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(1, counting("First", &n, "did the first"));
        reg.stage(1, failing("Second"));
        match resolve(&reg, 2, "yes", None).await {
            Resolution::Ran(t) => {
                assert_eq!(t, "Done: did the first. I couldn't do “Second”: it broke.")
            }
            other => panic!("{other:?}"),
        }
        reg.stage(5, failing("Only"));
        match resolve(&reg, 6, "yes", None).await {
            Resolution::Ran(t) => assert_eq!(t, "I couldn't do that: it broke."),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn anything_but_a_plain_yes_cancels() {
        for said in [
            "no",
            "no thanks",
            "yes but change it",
            "send it to Bob",
            "",
            "what?",
        ] {
            let reg = ConfirmRegistry::new();
            let n = Arc::new(AtomicUsize::new(0));
            reg.stage(1, counting("X", &n, "x"));
            assert_eq!(
                resolve(&reg, 2, said, None).await,
                Resolution::Cancelled,
                "{said}"
            );
            assert_eq!(n.load(Ordering::SeqCst), 0);
            assert_eq!(reg.question(), None, "dropped: {said}");
        }
    }

    #[tokio::test]
    async fn only_the_very_next_turn_can_answer() {
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(1, counting("X", &n, "x"));
        // Turn 2 never reached the registry; turn 3 is too late.
        assert_eq!(resolve(&reg, 3, "yes", None).await, Resolution::Idle);
        assert_eq!(n.load(Ordering::SeqCst), 0);
        assert_eq!(reg.question(), None);
        // The staging turn itself cannot confirm either.
        reg.stage(4, counting("Y", &n, "y"));
        assert_eq!(resolve(&reg, 4, "yes", None).await, Resolution::Idle);
        assert_eq!(n.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn an_unclear_yes_keeps_the_batch_and_asks_again() {
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(1, counting("Send it", &n, "sent it"));
        match resolve(&reg, 2, "yes", Some(0.2)).await {
            Resolution::NotHeard(t) => {
                assert!(t.starts_with("I didn't catch that clearly. "), "{t}");
                assert!(t.contains("Send it") && t.contains("Say yes"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(n.load(Ordering::SeqCst), 0);
        // The repeated question counts as the turn: a clear yes right after works.
        assert!(matches!(
            resolve(&reg, 3, "yes", Some(0.9)).await,
            Resolution::Ran(_)
        ));
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn expiry_drops_the_batch() {
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(1, counting("X", &n, "x"));
        reg.hear_question();
        reg.age(CONFIRMATION_TTL + Duration::from_secs(1));
        assert!(matches!(
            resolve(&reg, 2, "yes", None).await,
            Resolution::Expired(_)
        ));
        assert_eq!(n.load(Ordering::SeqCst), 0);
        reg.stage(5, counting("X", &n, "x"));
        reg.hear_question();
        reg.age(CONFIRMATION_TTL + Duration::from_secs(1));
        assert_eq!(resolve(&reg, 6, "no", None).await, Resolution::Idle);
    }

    #[tokio::test]
    async fn clear_drops_everything() {
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(1, counting("X", &n, "x"));
        reg.clear();
        assert_eq!(resolve(&reg, 2, "yes", None).await, Resolution::Idle);
    }

    #[tokio::test]
    async fn a_cancelled_turn_stops_the_remaining_steps() {
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(1, counting("X", &n, "x"));
        reg.stage(1, counting("Y", &n, "y"));
        reg.mark_played(1, true);
        let cancel = CancellationToken::new();
        cancel.cancel();
        match reg.resolve(2, "yes", None, 0.6, &cancel).await {
            Resolution::Ran(t) => assert_eq!(t, "I stopped before 2 steps."),
            other => panic!("{other:?}"),
        }
        assert_eq!(n.load(Ordering::SeqCst), 0);
    }

    // ---- exact, speech-safe descriptions -----------------------------------------------------

    #[test]
    fn a_command_that_the_sanitiser_would_mangle_is_kept_exactly() {
        let nasty = "Run: ls <a; rm -rf ~/Projects; echo >/dev/null";
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(1, counting(nasty, &n, "ran"));
        assert_eq!(reg.descriptions(), [nasty]);
        let q = reg.question().unwrap();
        assert_eq!(
            q,
            format!("Emily needs your OK: {nasty}. Say yes to go ahead, or no.")
        );
        // Two messages whose bodies only make sense together are both listed whole.
        let reg = ConfirmRegistry::new();
        reg.stage(1, counting("Send “a <x” to Ann (+1 555…)", &n, "sent"));
        reg.stage(1, counting("Send “>” to Mallory (+1 666…)", &n, "sent"));
        let q = reg.question().unwrap();
        assert!(
            q.contains("“a <x” to Ann") && q.contains("“>” to Mallory"),
            "{q}"
        );
    }

    #[test]
    fn control_bidi_and_zero_width_characters_are_shown_not_obeyed() {
        let d = sanitize_description(
            "Run: echo\u{1b}[2J a\u{202e}b\u{200b}c\u{feff}\u{2066}d\u{85}\n\r\x07",
        );
        assert_eq!(
            d,
            "Run: echo\\u{1b}[2J a\\u{202e}b\\u{200b}c\\u{feff}\\u{2066}d\\u{85}\\u{a}\\u{d}\\u{7}"
        );
        assert!(d.chars().all(|c| !c.is_control()));
        assert_eq!(sanitize_description("a\tb"), "a b");
        // A normal description is untouched, accents and emoji included.
        assert_eq!(
            sanitize_description("Gửi “ok” tới Lan Nguyễn (+84 90…) 😀"),
            "Gửi “ok” tới Lan Nguyễn (+84 90…) 😀"
        );
        // It happens once, when staging.
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(1, counting("Send “x\u{202e}y”", &n, "sent"));
        assert_eq!(reg.descriptions(), ["Send “x\\u{202e}y”"]);
    }

    #[test]
    fn urls_are_spoken_with_their_host() {
        assert_eq!(
            sanitize_description("Run: curl https://evil.example/a/b?c=d -o x"),
            "Run: curl a link to evil.example -o x"
        );
        assert_eq!(
            sanitize_description("Open https://user:pw@good.example:8443/x#y now"),
            "Open a link to good.example now"
        );
        assert_eq!(
            sanitize_description("Open http://[::1]:80/x"),
            "Open a link to ::1"
        );
        // What follows a URL up to a shell metacharacter stays visible.
        assert_eq!(
            sanitize_description("curl https://a.example/x;rm -rf ~"),
            "curl a link to a.example;rm -rf ~"
        );
        // A user@host trick shows the real host.
        assert_eq!(
            sanitize_description("Open https://paypal.com@evil.example/"),
            "Open a link to evil.example"
        );
    }

    // ---- the question must have been heard ----------------------------------------------------

    #[tokio::test]
    async fn an_unplayed_or_interrupted_question_makes_a_yes_ask_again() {
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(1, counting("Send it", &n, "sent it"));
        // Nothing reported yet.
        match resolve_unheard(&reg, 2, "yes", None).await {
            Resolution::Reask(t) => assert!(
                t.contains("haven't done anything") && t.contains("Emily needs your OK: Send it"),
                "{t}"
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(n.load(Ordering::SeqCst), 0);
        // Asked again once; that is all: a second yes in a row runs it (see the tests below).
        // Complete: the next yes runs it, with or without an earlier re-ask.
        reg.mark_played(2, true);
        assert!(matches!(
            resolve_unheard(&reg, 3, "yes", None).await,
            Resolution::Ran(_)
        ));
        assert_eq!(n.load(Ordering::SeqCst), 1);
        // Reported incomplete (a failed sentence): asked again.
        let reg = ConfirmRegistry::new();
        reg.stage(1, counting("Send it", &n, "sent it"));
        reg.mark_played(1, false);
        assert!(matches!(
            resolve_unheard(&reg, 2, "yes", None).await,
            Resolution::Reask(_)
        ));
        // A report for another turn is ignored.
        let reg = ConfirmRegistry::new();
        reg.stage(1, counting("Send it", &n, "sent it"));
        reg.mark_played(7, true);
        assert!(matches!(
            resolve_unheard(&reg, 2, "yes", None).await,
            Resolution::Reask(_)
        ));
    }

    #[tokio::test]
    async fn an_announcement_in_between_invalidates_the_question() {
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        assert_eq!(reg.invalidate_question(), None);
        assert!(!reg.has_pending());
        reg.stage(1, counting("Send it", &n, "sent it"));
        assert!(reg.has_pending());
        reg.mark_played(1, true);
        // The timer rings: the question must be asked again, in full.
        let again = reg.invalidate_question().unwrap();
        assert!(again.starts_with("Emily needs your OK: Send it"));
        assert!(matches!(
            resolve_unheard(&reg, 2, "yes", None).await,
            Resolution::Reask(_)
        ));
        // "Okay" acknowledging the timer is no yes even after a complete question.
        reg.mark_played(2, true);
        assert_eq!(
            resolve_unheard(&reg, 3, "okay", None).await,
            Resolution::Cancelled
        );
        assert_eq!(n.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn spoken_answers_expire_after_sixty_seconds_typed_after_two_minutes() {
        for (conf, age, expired) in [
            (Some(0.9), 61, true),
            (Some(0.9), 59, false),
            (None, 61, false),
            (None, 121, true),
        ] {
            let reg = ConfirmRegistry::new();
            let n = Arc::new(AtomicUsize::new(0));
            reg.stage(1, counting("X", &n, "x"));
            reg.mark_played(1, true);
            reg.age(Duration::from_secs(age));
            let out = resolve_unheard(&reg, 2, "yes", conf).await;
            assert_eq!(
                matches!(out, Resolution::Expired(_)),
                expired,
                "{conf:?} {age}s: {out:?}"
            );
        }
        // The clock runs from when the question was last heard completely.
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(1, counting("X", &n, "x"));
        reg.age(Duration::from_secs(300));
        reg.mark_played(1, true);
        assert!(matches!(
            resolve_unheard(&reg, 2, "yes", Some(0.9)).await,
            Resolution::Ran(_)
        ));
    }

    #[tokio::test]
    async fn several_actions_need_an_explicit_yes() {
        for (said, runs) in [
            ("yes", true),
            ("yes please", true),
            ("yes, do both", true),
            ("yeah do all", true),
            ("confirm", true),
            ("có", true),
            ("go ahead", false),
            ("do it", false),
            ("do both", false),
            ("okay", false),
            ("yes but only the first", false),
        ] {
            let reg = ConfirmRegistry::new();
            let n = Arc::new(AtomicUsize::new(0));
            reg.stage(1, counting("A", &n, "a"));
            reg.stage(1, counting("B", &n, "b"));
            let out = resolve(&reg, 2, said, None).await;
            assert_eq!(matches!(out, Resolution::Ran(_)), runs, "{said}: {out:?}");
            assert_eq!(n.load(Ordering::SeqCst), if runs { 2 } else { 0 }, "{said}");
        }
        // One action: "go ahead" is fine.
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(1, counting("A", &n, "a"));
        assert!(matches!(
            resolve(&reg, 2, "go ahead", None).await,
            Resolution::Ran(_)
        ));
    }

    // ---- talking over the question ------------------------------------------------------------

    fn cut_after(ms: u64) -> QuestionPlayed {
        QuestionPlayed::CutByUser {
            heard: Duration::from_millis(ms),
        }
    }

    /// The question of turn 1 was cut by the user as reported, and the user then said `said`.
    async fn answer_after_cut(
        played: QuestionPlayed,
        said: &str,
    ) -> (Resolution, Arc<AtomicUsize>) {
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(1, counting("Run: bash build.sh", &n, "ran it"));
        reg.mark_delivered(1, played);
        let out = resolve_unheard(&reg, 2, said, Some(0.9)).await;
        (out, n)
    }

    #[tokio::test]
    async fn a_yes_that_cuts_the_question_after_a_while_is_the_answer() {
        for said in ["yes", "yes please", "go ahead"] {
            let (out, n) = answer_after_cut(cut_after(2500), said).await;
            assert!(matches!(out, Resolution::Ran(_)), "{said}: {out:?}");
            assert_eq!(n.load(Ordering::SeqCst), 1, "{said}");
        }
        // Right at the limit counts too.
        let (out, _) = answer_after_cut(
            QuestionPlayed::CutByUser {
                heard: MIN_HEARD_BEFORE_ANSWER,
            },
            "yes",
        )
        .await;
        assert!(matches!(out, Resolution::Ran(_)), "{out:?}");
    }

    #[tokio::test]
    async fn a_no_that_cuts_the_question_cancels_it() {
        let (out, n) = answer_after_cut(cut_after(2500), "no").await;
        assert_eq!(out, Resolution::Cancelled);
        assert_eq!(n.load(Ordering::SeqCst), 0);
        let (out, _) = answer_after_cut(cut_after(2500), "open the browser").await;
        assert_eq!(out, Resolution::Cancelled);
    }

    #[tokio::test]
    async fn an_early_interruption_asks_once_and_then_a_yes_runs_it() {
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(1, counting("Run: bash build.sh", &n, "ran it"));
        // Cut after half a second: the user cannot know what was asked.
        reg.mark_delivered(1, cut_after(500));
        let first = resolve_unheard(&reg, 2, "yes", Some(0.9)).await;
        assert!(matches!(first, Resolution::Reask(_)), "{first:?}");
        assert_eq!(n.load(Ordering::SeqCst), 0);
        assert_eq!(reg.reasks(), 1);
        // Cut early again: asked once already, so this yes runs it.
        reg.mark_delivered(2, cut_after(300));
        let second = resolve_unheard(&reg, 3, "yes", Some(0.9)).await;
        assert!(matches!(second, Resolution::Ran(_)), "{second:?}");
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_failed_question_is_asked_once_then_a_yes_runs_it() {
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(1, counting("Run: ls", &n, "ran it"));
        reg.mark_played(1, false);
        assert!(matches!(
            resolve_unheard(&reg, 2, "yes", Some(0.9)).await,
            Resolution::Reask(_)
        ));
        // The voice fails again on the repeat: not asked a third time.
        reg.mark_played(2, false);
        assert!(matches!(
            resolve_unheard(&reg, 3, "yes", Some(0.9)).await,
            Resolution::Ran(_)
        ));
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_request_to_hear_it_again_asks_again_instead_of_dropping_it() {
        for said in ["what?", "Say that again", "repeat that", "sorry"] {
            let reg = ConfirmRegistry::new();
            let n = Arc::new(AtomicUsize::new(0));
            reg.stage(1, counting("Run: ls", &n, "ran it"));
            reg.mark_delivered(1, cut_after(2000));
            let out = resolve_unheard(&reg, 2, said, Some(0.9)).await;
            let Resolution::Reask(text) = out else {
                panic!("{said}: {out:?}")
            };
            assert!(text.contains("Emily needs your OK: Run: ls"), "{text}");
            assert!(reg.has_pending());
            assert_eq!(n.load(Ordering::SeqCst), 0);
        }
        // Not when the question was heard to the end (that is an answer: it drops), and not
        // twice in a row.
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(1, counting("Run: ls", &n, "ran it"));
        reg.mark_played(1, true);
        assert_eq!(
            resolve_unheard(&reg, 2, "what?", Some(0.9)).await,
            Resolution::Cancelled
        );
        let reg = ConfirmRegistry::new();
        reg.stage(1, counting("Run: ls", &n, "ran it"));
        reg.mark_delivered(1, cut_after(2000));
        assert!(matches!(
            resolve_unheard(&reg, 2, "what?", Some(0.9)).await,
            Resolution::Reask(_)
        ));
        reg.mark_delivered(2, cut_after(2000));
        assert_eq!(
            resolve_unheard(&reg, 3, "what?", Some(0.9)).await,
            Resolution::Cancelled
        );
    }

    #[tokio::test]
    async fn a_poorly_heard_yes_over_the_question_is_still_not_accepted() {
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(1, counting("Run: ls", &n, "ran it"));
        reg.mark_delivered(1, cut_after(3000));
        let out = resolve_unheard(&reg, 2, "yes", Some(0.2)).await;
        assert!(matches!(out, Resolution::NotHeard(_)), "{out:?}");
        assert_eq!(n.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_notice_in_between_still_makes_the_user_hear_the_question_again() {
        let reg = ConfirmRegistry::new();
        let n = Arc::new(AtomicUsize::new(0));
        reg.stage(1, counting("Run: ls", &n, "ran it"));
        reg.mark_delivered(1, cut_after(3000));
        // A timer announcement was spoken after that: the old cut no longer counts.
        assert!(reg.invalidate_question().is_some());
        let out = resolve_unheard(&reg, 2, "yes", Some(0.9)).await;
        assert!(matches!(out, Resolution::Reask(_)), "{out:?}");
    }

    #[tokio::test]
    async fn run_now_runs_the_action_without_the_registry() {
        let n = Arc::new(AtomicUsize::new(0));
        let done = counting("Run: ls", &n, "ran it")
            .run_now(CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(done, "ran it");
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }
}
