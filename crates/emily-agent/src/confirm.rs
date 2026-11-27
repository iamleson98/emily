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

use std::future::Future;
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use crate::error::AgentError;
use crate::tools::run_command::{CONFIRMATION_TTL, is_affirmation};

/// What running a confirmed action returns: the finished deed in the past tense, without a
/// full stop ("sent your message to Lan Nguyen").
pub type ActionResult = Result<String, AgentError>;

type ActionRun = Box<dyn FnOnce(CancellationToken) -> BoxFuture<'static, ActionResult> + Send>;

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
    /// An action that runs `run` after the user's yes. `run` must capture everything it needs,
    /// resolved now, and re-check anything that may have changed by then.
    pub fn new<F, Fut>(tool: &str, description: impl Into<String>, run: F) -> Self
    where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = ActionResult> + Send + 'static,
    {
        Self {
            tool: tool.to_owned(),
            description: description.into(),
            run: Box::new(move |cancel| Box::pin(run(cancel))),
        }
    }
}

struct Batch {
    /// The user turn whose tools staged these actions.
    turn: u64,
    created: Instant,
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
                    actions: vec![action],
                });
            }
        }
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
            let yes = is_affirmation(said);
            if b.created.elapsed() >= CONFIRMATION_TTL {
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
                *slot = None;
                return Resolution::Cancelled;
            }
            if confidence.is_some_and(|c| c < low_confidence) {
                // Keep it, and let the answer to the repeated question count as the next turn.
                b.turn = user_turn;
                return Resolution::NotHeard(format!(
                    "I didn't catch that clearly. {}",
                    question_for(&b.actions)
                ));
            }
            slot.take()
        };
        let Some(batch) = batch else {
            return Resolution::Idle;
        };
        Resolution::Ran(run_batch(batch.actions, cancel).await)
    }

    #[cfg(test)]
    pub(crate) fn age(&self, by: std::time::Duration) {
        if let Some(b) = self.lock().as_mut() {
            b.created = b.created.checked_sub(by).unwrap_or(b.created);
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

/// Remove a trailing full stop or similar, so descriptions can be put in a sentence.
fn trim_end(s: &str) -> &str {
    s.trim().trim_end_matches(['.', '!', ';', ' '])
}

/// The question for a batch.
fn question_for(actions: &[PendingAction]) -> String {
    match actions {
        [one] => format!(
            "Before I do this, please confirm: {}. Say yes to go ahead, or no.",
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
                "I'd like to do {} things: {}. Say yes to do {which}, or no.",
                many.len(),
                list.join("; ")
            )
        }
    }
}

/// Characters of an error kept in the spoken summary.
const ERROR_CHARS: usize = 160;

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

    async fn resolve(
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
            "Before I do this, please confirm: Send “ok” to Lan Nguyen (+84 90…). Say yes to go ahead, or no."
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
        assert!(q.starts_with("I'd like to do 3 things: 1) Move ~/a to ~/b; 2) Move ~/c"));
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
        reg.age(CONFIRMATION_TTL + Duration::from_secs(1));
        assert!(matches!(
            resolve(&reg, 2, "yes", None).await,
            Resolution::Expired(_)
        ));
        assert_eq!(n.load(Ordering::SeqCst), 0);
        reg.stage(5, counting("X", &n, "x"));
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
        let cancel = CancellationToken::new();
        cancel.cancel();
        match reg.resolve(2, "yes", None, 0.6, &cancel).await {
            Resolution::Ran(t) => assert_eq!(t, "I stopped before 2 steps."),
            other => panic!("{other:?}"),
        }
        assert_eq!(n.load(Ordering::SeqCst), 0);
    }
}
