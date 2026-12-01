//! Background jobs: long work (`deep_work`) that outlives the conversation turn which started it.
//!
//! The [`JobRegistry`] is owned by the app's runtime and handed to the tools that start, inspect
//! and cancel jobs. At most one job runs at a time. A job is stopped only by `cancel_task`, by
//! its time budget or by app shutdown: never by wake words, turn cancellation or the end of a
//! conversation. The registry reports changes to one listener (the orchestrator) as
//! [`JobEvent`]s; results that finish while nobody listens are kept and delivered as soon as a
//! listener is set.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{Notify, mpsc::UnboundedSender};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Finished jobs kept for delivery while nobody listens.
const MAX_BACKLOG: usize = 8;
/// How long after its end a job is still mentioned in [`JobRegistry::turn_note`].
const RECENT_END: Duration = Duration::from_secs(30 * 60);
/// Files remembered per job (the list is for status messages, not an inventory).
const MAX_FILES: usize = 200;

/// How a job ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobOutcome {
    /// The work finished and the sub-agent summarized it.
    Done,
    /// It stopped before finishing (time budget, or an error after some files were written).
    Unfinished,
    /// It produced nothing: an error, or an empty run.
    Failed,
    /// `cancel_task` (or app shutdown) stopped it.
    Cancelled,
}

impl JobOutcome {
    /// How the end reads after "the last one, ...": the one wording for the model's turn note and
    /// for `task_status`.
    pub fn describe(self) -> &'static str {
        match self {
            JobOutcome::Done => "finished",
            JobOutcome::Unfinished => "stopped before it was finished",
            JobOutcome::Failed => "failed",
            JobOutcome::Cancelled => "was cancelled",
        }
    }
}

/// A job that has ended.
#[derive(Debug, Clone, PartialEq)]
pub struct FinishedJob {
    /// Job number, unique within the app run.
    pub id: u64,
    /// Short name ("chess program").
    pub title: String,
    /// How it ended.
    pub outcome: JobOutcome,
    /// What to tell the user: the sub-agent's spoken summary, or an honest message when there
    /// are no (or partial) results. For [`JobOutcome::Failed`] it is the error, for logs and
    /// for the model, not for speaking.
    pub summary: String,
    /// Files written, in first-write order.
    pub files: Vec<String>,
    /// Model rounds the sub-agent used.
    pub rounds: u32,
    /// How long it ran.
    pub elapsed: Duration,
    /// How long ago it ended is `finished_at.elapsed()`.
    pub finished_at: Instant,
}

impl FinishedJob {
    /// "No background task is running. The last one, "T", finished 3 minutes ago" (no full stop).
    pub fn headline(&self) -> String {
        format!(
            "No background task is running. The last one, \"{}\", {} {} ago",
            self.title,
            self.outcome.describe(),
            describe_duration(self.finished_at.elapsed())
        )
    }
}

/// A snapshot of the running job.
#[derive(Debug, Clone, PartialEq)]
pub struct RunningJob {
    /// Job number.
    pub id: u64,
    /// Short name.
    pub title: String,
    /// Time since it started.
    pub elapsed: Duration,
    /// Files written so far.
    pub files: Vec<String>,
    /// The latest progress message ("Wrote board.py").
    pub last_progress: Option<String>,
    /// Model rounds finished so far.
    pub rounds: u32,
}

impl RunningJob {
    /// "A background task IS running: "T", 3 minutes so far, round 2" (no full stop).
    pub fn headline(&self) -> String {
        format!(
            "A background task IS running: \"{}\", {} so far, round {}",
            self.title,
            describe_duration(self.elapsed),
            self.rounds
        )
    }
}

/// What the registry holds right now.
#[derive(Debug, Clone, PartialEq)]
pub enum JobStatus {
    /// A job is running.
    Running(RunningJob),
    /// Nothing runs; `last` is the job that finished most recently, if any.
    Idle {
        /// The most recent finished job.
        last: Option<FinishedJob>,
    },
}

/// What the registry tells its listener.
#[derive(Debug, Clone, PartialEq)]
pub enum JobEvent {
    /// A job started or made progress: re-read [`JobRegistry::status`].
    Changed,
    /// A job ended.
    Finished(FinishedJob),
}

struct Running {
    id: u64,
    title: String,
    started: Instant,
    files: Vec<String>,
    last_progress: Option<String>,
    rounds: u32,
    cancel: CancellationToken,
}

#[derive(Default)]
struct State {
    running: Option<Running>,
    last: Option<FinishedJob>,
    next_id: u64,
    listener: Option<UnboundedSender<JobEvent>>,
    backlog: Vec<FinishedJob>,
}

#[derive(Default)]
struct Inner {
    state: Mutex<State>,
    idle: Notify,
}

impl Inner {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The shared record of the background job. Cheap to clone; all clones are the same registry.
#[derive(Clone, Default)]
pub struct JobRegistry(Arc<Inner>);

impl JobRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a new job. Fails with a message
    /// for the model when a job already runs.
    pub fn start(&self, title: &str) -> Result<JobHandle, String> {
        let mut state = self.0.state();
        if let Some(running) = &state.running {
            return Err(format!(
                "A background task is already running: \"{}\" (started {} ago). Only one runs at \
                 a time: tell the user, and wait for it to finish or cancel it with cancel_task.",
                running.title,
                describe_duration(running.started.elapsed())
            ));
        }
        state.next_id += 1;
        let id = state.next_id;
        let cancel = CancellationToken::new();
        state.running = Some(Running {
            id,
            title: title.to_owned(),
            started: Instant::now(),
            files: Vec::new(),
            last_progress: None,
            rounds: 0,
            cancel: cancel.clone(),
        });
        notify(&state, JobEvent::Changed);
        drop(state);
        Ok(JobHandle {
            reporter: JobReporter {
                registry: self.clone(),
                id,
            },
            cancel,
            finished: false,
        })
    }

    /// Whether a job is running right now.
    pub fn is_running(&self) -> bool {
        self.0.state().running.is_some()
    }

    /// What is running, or the last result.
    pub fn status(&self) -> JobStatus {
        let state = self.0.state();
        match &state.running {
            Some(r) => JobStatus::Running(RunningJob {
                id: r.id,
                title: r.title.clone(),
                elapsed: r.started.elapsed(),
                files: r.files.clone(),
                last_progress: r.last_progress.clone(),
                rounds: r.rounds,
            }),
            None => JobStatus::Idle {
                last: state.last.clone(),
            },
        }
    }

    /// Ask the running job to stop. Returns its title, or `None` when nothing runs. The job
    /// ends (and is reported as cancelled) a moment later.
    pub fn cancel(&self) -> Option<String> {
        let state = self.0.state();
        let running = state.running.as_ref()?;
        running.cancel.cancel();
        Some(running.title.clone())
    }

    /// Receive [`JobEvent`]s from now on (replacing any earlier listener). Results that
    /// finished while nobody listened are delivered first.
    pub fn set_listener(&self, tx: UnboundedSender<JobEvent>) {
        let mut state = self.0.state();
        for job in std::mem::take(&mut state.backlog) {
            let _ = tx.send(JobEvent::Finished(job));
        }
        state.listener = Some(tx);
    }

    /// Resolve once no job is running.
    pub async fn wait_idle(&self) {
        loop {
            let notified = self.0.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.0.state().running.is_none() {
                return;
            }
            notified.await;
        }
    }

    fn set_rounds(&self, id: u64, rounds: u32) {
        let mut state = self.0.state();
        if let Some(running) = state.running.as_mut().filter(|r| r.id == id) {
            running.rounds = rounds;
        }
    }

    /// One short line about the background job for the model's next turn: what runs now, or
    /// what ended in the last [`RECENT_END`]. `None` when there is nothing worth saying. It is
    /// the model's source of truth about jobs, so it never has to guess from memory.
    pub fn turn_note(&self) -> Option<String> {
        match self.status() {
            JobStatus::Running(job) => Some(format!(
                "{}, {} file(s) written.",
                job.headline(),
                job.files.len()
            )),
            JobStatus::Idle { last: Some(job) } if job.finished_at.elapsed() < RECENT_END => {
                Some(format!("{}.", job.headline()))
            }
            JobStatus::Idle { .. } => None,
        }
    }

    fn report(&self, id: u64, files: Option<Vec<String>>, message: Option<String>) {
        let mut state = self.0.state();
        let Some(running) = state.running.as_mut().filter(|r| r.id == id) else {
            return;
        };
        if let Some(mut files) = files {
            files.truncate(MAX_FILES);
            running.files = files;
        }
        if message.is_some() {
            running.last_progress = message;
        }
        notify(&state, JobEvent::Changed);
    }

    fn finish(&self, id: u64, outcome: JobOutcome, summary: String) {
        let mut state = self.0.state();
        if !state.running.as_ref().is_some_and(|r| r.id == id) {
            return;
        }
        let Some(running) = state.running.take() else {
            return;
        };
        let job = FinishedJob {
            id,
            title: running.title,
            outcome,
            summary,
            files: running.files,
            rounds: running.rounds,
            elapsed: running.started.elapsed(),
            finished_at: Instant::now(),
        };
        state.last = Some(job.clone());
        let delivered = state
            .listener
            .as_ref()
            .is_some_and(|tx| tx.send(JobEvent::Finished(job.clone())).is_ok());
        if !delivered {
            state.listener = None;
            state.backlog.push(job);
            if state.backlog.len() > MAX_BACKLOG {
                state.backlog.remove(0);
            }
        }
        drop(state);
        self.0.idle.notify_waiters();
    }
}

fn notify(state: &State, event: JobEvent) {
    if let Some(tx) = &state.listener {
        // A closed receiver only means nobody listens any more.
        let _ = tx.send(event);
    }
}

/// Reports progress of one job; cheap to clone and send to other tasks.
#[derive(Clone)]
pub struct JobReporter {
    registry: JobRegistry,
    id: u64,
}

impl JobReporter {
    /// Record how many model rounds the job has finished.
    pub fn rounds(&self, rounds: u32) {
        self.registry.set_rounds(self.id, rounds);
    }

    /// Record the files written so far and/or the latest progress message.
    pub fn progress(&self, files: Option<Vec<String>>, message: Option<String>) {
        self.registry.report(self.id, files, message);
    }
}

/// Ownership of the running job: its end must be reported with [`JobHandle::finish`]. A handle
/// dropped without that (the task panicked or was aborted) ends the job as failed, so the
/// registry can never stay "running" forever.
pub struct JobHandle {
    reporter: JobReporter,
    cancel: CancellationToken,
    finished: bool,
}

impl JobHandle {
    /// Cancelled by `cancel_task` / shutdown. Nothing else cancels it.
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// A progress reporter for this job.
    pub fn reporter(&self) -> JobReporter {
        self.reporter.clone()
    }

    /// End the job and tell the listener.
    pub fn finish(mut self, outcome: JobOutcome, summary: String) {
        self.finished = true;
        self.reporter
            .registry
            .finish(self.reporter.id, outcome, summary);
    }
}

impl Drop for JobHandle {
    fn drop(&mut self) {
        if !self.finished {
            self.reporter.registry.finish(
                self.reporter.id,
                JobOutcome::Failed,
                "the background task stopped unexpectedly".into(),
            );
        }
    }
}

/// "less than a minute", "1 minute", "7 minutes".
pub fn describe_duration(elapsed: Duration) -> String {
    let minutes = elapsed.as_secs() / 60;
    match minutes {
        0 => "less than a minute".into(),
        1 => "1 minute".into(),
        n => format!("{n} minutes"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_job_at_a_time() {
        let jobs = JobRegistry::new();
        let first = jobs.start("chess program").unwrap();
        let err = jobs.start("todo app").err().unwrap();
        assert!(
            err.contains("chess program") && err.contains("cancel_task"),
            "{err}"
        );
        first.finish(JobOutcome::Done, "ok".into());
        assert!(jobs.start("todo app").is_ok());
    }

    #[test]
    fn status_tracks_progress_and_the_last_result() {
        let jobs = JobRegistry::new();
        assert_eq!(jobs.status(), JobStatus::Idle { last: None });
        let handle = jobs.start("chess program").unwrap();
        handle
            .reporter()
            .progress(Some(vec!["a.py".into()]), Some("Wrote a.py".into()));
        let JobStatus::Running(r) = jobs.status() else {
            panic!("expected a running job");
        };
        assert_eq!(r.title, "chess program");
        assert_eq!(r.files, ["a.py"]);
        assert_eq!(r.last_progress.as_deref(), Some("Wrote a.py"));
        handle.finish(JobOutcome::Done, "Done.".into());
        let JobStatus::Idle { last: Some(last) } = jobs.status() else {
            panic!("expected a finished job");
        };
        assert_eq!(last.outcome, JobOutcome::Done);
        assert_eq!(last.files, ["a.py"]);
    }

    #[test]
    fn events_reach_the_listener_and_a_late_listener_gets_the_backlog() {
        let jobs = JobRegistry::new();
        // Finishes while nobody listens.
        jobs.start("one")
            .unwrap()
            .finish(JobOutcome::Done, "s1".into());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        jobs.set_listener(tx);
        let Ok(JobEvent::Finished(job)) = rx.try_recv() else {
            panic!("backlog first");
        };
        assert_eq!(job.title, "one");

        let handle = jobs.start("two").unwrap();
        assert_eq!(rx.try_recv().unwrap(), JobEvent::Changed);
        handle.reporter().progress(None, Some("x".into()));
        assert_eq!(rx.try_recv().unwrap(), JobEvent::Changed);
        handle.finish(JobOutcome::Failed, "boom".into());
        let Ok(JobEvent::Finished(job)) = rx.try_recv() else {
            panic!("finish event");
        };
        assert_eq!(
            (job.title.as_str(), job.outcome),
            ("two", JobOutcome::Failed)
        );
    }

    #[test]
    fn a_dropped_receiver_keeps_results_for_the_next_listener() {
        let jobs = JobRegistry::new();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        jobs.set_listener(tx);
        drop(rx);
        jobs.start("one")
            .unwrap()
            .finish(JobOutcome::Done, "s".into());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        jobs.set_listener(tx);
        assert!(matches!(rx.try_recv(), Ok(JobEvent::Finished(_))));
    }

    #[test]
    fn an_abandoned_handle_fails_the_job() {
        let jobs = JobRegistry::new();
        drop(jobs.start("one").unwrap());
        let JobStatus::Idle { last: Some(last) } = jobs.status() else {
            panic!("the job must have ended");
        };
        assert_eq!(last.outcome, JobOutcome::Failed);
        assert!(jobs.start("two").is_ok());
    }

    #[test]
    fn cancel_signals_the_token_but_leaves_the_end_to_the_job() {
        let jobs = JobRegistry::new();
        assert_eq!(jobs.cancel(), None);
        let handle = jobs.start("one").unwrap();
        let token = handle.cancel_token();
        assert_eq!(jobs.cancel().as_deref(), Some("one"));
        assert!(token.is_cancelled());
        assert!(matches!(jobs.status(), JobStatus::Running(_)));
        handle.finish(JobOutcome::Cancelled, String::new());
        assert_eq!(jobs.cancel(), None);
    }

    #[tokio::test]
    async fn wait_idle_resolves_when_the_job_ends() {
        let jobs = JobRegistry::new();
        jobs.wait_idle().await;
        let handle = jobs.start("one").unwrap();
        let waiter = {
            let jobs = jobs.clone();
            tokio::spawn(async move { jobs.wait_idle().await })
        };
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        handle.finish(JobOutcome::Done, String::new());
        waiter.await.unwrap();
    }

    #[test]
    fn durations_are_described_in_minutes() {
        assert_eq!(
            describe_duration(Duration::from_secs(59)),
            "less than a minute"
        );
        assert_eq!(describe_duration(Duration::from_secs(60)), "1 minute");
        assert_eq!(
            describe_duration(Duration::from_secs(7 * 60 + 5)),
            "7 minutes"
        );
    }

    #[test]
    fn the_turn_note_and_the_status_share_their_wording() {
        let jobs = JobRegistry::new();
        assert!(!jobs.is_running());
        assert_eq!(jobs.turn_note(), None);
        let handle = jobs.start("cv rewrite").unwrap();
        assert!(jobs.is_running());
        let JobStatus::Running(running) = jobs.status() else {
            panic!("running");
        };
        let note = jobs.turn_note().unwrap();
        assert!(note.starts_with(&running.headline()), "{note}");
        handle.finish(JobOutcome::Failed, "boom".into());
        assert!(!jobs.is_running());
        let JobStatus::Idle { last: Some(last) } = jobs.status() else {
            panic!("finished");
        };
        let note = jobs.turn_note().unwrap();
        assert_eq!(note, format!("{}.", last.headline()));
        assert!(note.contains("failed"), "{note}");
    }
}
