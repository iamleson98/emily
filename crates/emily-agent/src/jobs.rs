//! Background jobs: long work (`deep_work`) that outlives the conversation turn which started it.
//!
//! The [`JobRegistry`] is owned by the app's runtime and handed to the tools that start, inspect
//! and cancel jobs. Up to [`MAX_JOBS`] jobs run at a time, each of a [`JobKind`]. A job is
//! stopped only by `cancel_task`, by its time budget or by app shutdown: never by wake words,
//! turn cancellation or the end of a conversation. The registry reports changes to one listener (the orchestrator) as
//! [`JobEvent`]s; results that finish while nobody listens are kept and delivered as soon as a
//! listener is set.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{Notify, mpsc::UnboundedSender};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Background jobs that may run at the same time.
pub const MAX_JOBS: usize = 3;
/// Finished jobs kept for delivery while nobody listens.
const MAX_BACKLOG: usize = 8;
/// How long after its end a job is still mentioned in [`JobRegistry::turn_note`].
const RECENT_END: Duration = Duration::from_secs(30 * 60);
/// Finished jobs remembered for `task_status` and the turn note, so one that just ended is still
/// reported while others run.
const MAX_RECENT: usize = 3;
/// Files remembered per job (the list is for status messages, not an inventory).
const MAX_FILES: usize = 200;

/// What a background job does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JobKind {
    /// Long thinking or writing (`deep_work`).
    #[default]
    Work,
    /// A file download.
    Download,
    /// A coding task.
    Code,
}

impl JobKind {
    /// One lower-case word for the model's notes and for `task_status`.
    pub fn label(self) -> &'static str {
        match self {
            JobKind::Work => "work",
            JobKind::Download => "download",
            JobKind::Code => "code",
        }
    }
}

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
    /// What kind of job it was.
    pub kind: JobKind,
    /// Short name ("chess program").
    pub title: String,
    /// How it ended.
    pub outcome: JobOutcome,
    /// What to tell the user: the sub-agent's spoken summary, or an honest message when there
    /// are no (or partial) results. For [`JobOutcome::Failed`] it is the error, for logs and
    /// for the model, not for speaking.
    pub summary: String,
    /// What the model said about its own work when that could not be trusted next to the
    /// checks (code that was not checked). Shown in the notification as unverified, never
    /// spoken.
    pub detail: Option<String>,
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
    /// What kind of job it is.
    pub kind: JobKind,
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
    kind: JobKind,
    title: String,
    started: Instant,
    files: Vec<String>,
    last_progress: Option<String>,
    rounds: u32,
    cancel: CancellationToken,
}

#[derive(Default)]
struct State {
    /// Running jobs, oldest first.
    running: Vec<Running>,
    last: Option<FinishedJob>,
    /// The last [`MAX_RECENT`] finished jobs, oldest first.
    recent: Vec<FinishedJob>,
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
        self.start_kind(title, JobKind::Work)
    }

    /// Register a new job of `kind`. Fails with a message for the model when [`MAX_JOBS`] jobs
    /// already run.
    pub fn start_kind(&self, title: &str, kind: JobKind) -> Result<JobHandle, String> {
        let mut state = self.0.state();
        // Two running jobs with one title could never be told apart by `cancel_task`.
        let wanted = title.trim().to_lowercase();
        if let Some(same) = state
            .running
            .iter()
            .find(|r| r.title.trim().to_lowercase() == wanted)
        {
            return Err(format!(
                "A background task called \"{}\" is already running. Give the new one a \
                 different title, or wait for that one to finish or cancel it with cancel_task.",
                same.title
            ));
        }
        if state.running.len() >= MAX_JOBS {
            let names: Vec<String> = state
                .running
                .iter()
                .map(|r| format!("\"{}\" ({})", r.title, r.kind.label()))
                .collect();
            return Err(format!(
                "{MAX_JOBS} background tasks are already running: {}. Only {MAX_JOBS} run at a \
                 time: tell the user, and wait for one to finish or cancel one with cancel_task.",
                names.join(", ")
            ));
        }
        state.next_id += 1;
        let id = state.next_id;
        let cancel = CancellationToken::new();
        state.running.push(Running {
            id,
            kind,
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

    /// Whether any job is running right now.
    pub fn is_running(&self) -> bool {
        !self.0.state().running.is_empty()
    }

    /// What is running (the oldest job, when several run), or the last result.
    pub fn status(&self) -> JobStatus {
        let state = self.0.state();
        match state.running.first() {
            Some(r) => JobStatus::Running(snapshot(r)),
            None => JobStatus::Idle {
                last: state.last.clone(),
            },
        }
    }

    /// Every running job, oldest first.
    pub fn running_jobs(&self) -> Vec<RunningJob> {
        self.0.state().running.iter().map(snapshot).collect()
    }

    /// The job that finished most recently, if any.
    pub fn last_finished(&self) -> Option<FinishedJob> {
        self.0.state().last.clone()
    }

    /// The last few finished jobs, oldest first.
    pub fn recent_finished(&self) -> Vec<FinishedJob> {
        self.0.state().recent.clone()
    }

    /// Ask every running job to stop (app shutdown). Returns the title of the oldest, or `None`
    /// when nothing runs. The jobs end (and are reported as cancelled) a moment later.
    pub fn cancel(&self) -> Option<String> {
        let state = self.0.state();
        for r in &state.running {
            r.cancel.cancel();
        }
        state.running.first().map(|r| r.title.clone())
    }

    /// Ask one running job to stop: the one whose title matches `title` (ignoring case; a part
    /// of the title is enough when only one job matches), or, with no title, the only running
    /// job.
    pub fn cancel_one(&self, title: Option<&str>) -> CancelResult {
        let state = self.0.state();
        if state.running.is_empty() {
            return CancelResult::NothingRunning;
        }
        let wanted = title
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty());
        let matches: Vec<&Running> = match &wanted {
            None => state.running.iter().collect(),
            Some(w) => {
                let exact: Vec<&Running> = state
                    .running
                    .iter()
                    .filter(|r| r.title.to_lowercase() == *w)
                    .collect();
                if exact.is_empty() {
                    state
                        .running
                        .iter()
                        .filter(|r| r.title.to_lowercase().contains(w.as_str()))
                        .collect()
                } else {
                    exact
                }
            }
        };
        match matches.as_slice() {
            [one] => {
                one.cancel.cancel();
                CancelResult::Cancelled(one.title.clone())
            }
            [] => CancelResult::NotFound(titles(&state.running)),
            many => CancelResult::Ambiguous(many.iter().map(|r| label(r)).collect()),
        }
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
            if self.0.state().running.is_empty() {
                return;
            }
            notified.await;
        }
    }

    fn set_rounds(&self, id: u64, rounds: u32) {
        let mut state = self.0.state();
        if let Some(running) = state.running.iter_mut().find(|r| r.id == id) {
            running.rounds = rounds;
        }
    }

    /// One short line about the background job for the model's next turn: what runs now, or
    /// what ended in the last [`RECENT_END`]. `None` when there is nothing worth saying. It is
    /// the model's source of truth about jobs, so it never has to guess from memory.
    pub fn turn_note(&self) -> Option<String> {
        let running = self.running_jobs();
        let recent: Vec<FinishedJob> = self
            .recent_finished()
            .into_iter()
            .filter(|j| j.finished_at.elapsed() < RECENT_END)
            .collect();
        let ended = finished_clause(&recent);
        match running.as_slice() {
            [] => {
                let last = recent.last()?;
                let mut note = format!("{}.", last.headline());
                if recent.len() > 1 {
                    note.push_str(&format!(
                        " Before that: {}.",
                        finished_clause(&recent[..recent.len() - 1])
                    ));
                }
                Some(note)
            }
            [job] => Some(format!(
                "{}, {} file(s) written.{}",
                job.headline(),
                job.files.len(),
                if recent.is_empty() {
                    String::new()
                } else {
                    format!(" Recently finished: {ended}.")
                }
            )),
            jobs => {
                let items: Vec<String> = jobs
                    .iter()
                    .map(|j| {
                        format!(
                            "\"{}\" ({}), {} so far, {} file(s) written",
                            j.title,
                            j.kind.label(),
                            describe_duration(j.elapsed),
                            j.files.len()
                        )
                    })
                    .collect();
                let mut note = format!(
                    "{} background tasks ARE running: {}.",
                    jobs.len(),
                    items.join("; ")
                );
                if !recent.is_empty() {
                    note.push_str(&format!(" Recently finished: {ended}."));
                }
                Some(note)
            }
        }
    }

    fn report(&self, id: u64, files: Option<Vec<String>>, message: Option<String>) {
        let mut state = self.0.state();
        let Some(running) = state.running.iter_mut().find(|r| r.id == id) else {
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

    fn finish(&self, id: u64, outcome: JobOutcome, summary: String, detail: Option<String>) {
        let mut state = self.0.state();
        let Some(at) = state.running.iter().position(|r| r.id == id) else {
            return;
        };
        let running = state.running.remove(at);
        // Only the code of `deep_work` and the coding agent makes a "Checks:" line: in any other
        // job's summary such a line is somebody's words, not a result.
        let summary = if matches!(running.kind, JobKind::Work | JobKind::Code) {
            summary
        } else {
            crate::tools::check_log::strip_checks_lines(&summary)
        };
        let job = FinishedJob {
            id,
            kind: running.kind,
            title: running.title,
            outcome,
            summary,
            detail,
            files: running.files,
            rounds: running.rounds,
            elapsed: running.started.elapsed(),
            finished_at: Instant::now(),
        };
        state.last = Some(job.clone());
        state.recent.push(job.clone());
        if state.recent.len() > MAX_RECENT {
            state.recent.remove(0);
        }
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

/// What [`JobRegistry::cancel_one`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelResult {
    /// The job with this title was asked to stop.
    Cancelled(String),
    /// No job runs.
    NothingRunning,
    /// No running job has this title; holds the running ones ("title" (kind)).
    NotFound(Vec<String>),
    /// More than one job fits; holds those ("title" (kind)).
    Ambiguous(Vec<String>),
}

/// `"A" finished 3 minutes ago; "B" failed 1 minute ago`, newest last.
pub fn finished_clause(jobs: &[FinishedJob]) -> String {
    jobs.iter()
        .map(|j| {
            format!(
                "\"{}\" {} {} ago",
                j.title,
                j.outcome.describe(),
                describe_duration(j.finished_at.elapsed())
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn snapshot(r: &Running) -> RunningJob {
    RunningJob {
        id: r.id,
        kind: r.kind,
        title: r.title.clone(),
        elapsed: r.started.elapsed(),
        files: r.files.clone(),
        last_progress: r.last_progress.clone(),
        rounds: r.rounds,
    }
}

fn label(r: &Running) -> String {
    format!("\"{}\" ({})", r.title, r.kind.label())
}

fn titles(running: &[Running]) -> Vec<String> {
    running.iter().map(label).collect()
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
    pub fn finish(self, outcome: JobOutcome, summary: String) {
        self.finish_with_detail(outcome, summary, None);
    }

    /// End the job with `detail`: words of the model's own that were not verified.
    pub fn finish_with_detail(
        mut self,
        outcome: JobOutcome,
        summary: String,
        detail: Option<String>,
    ) {
        self.finished = true;
        self.reporter
            .registry
            .finish(self.reporter.id, outcome, summary, detail);
    }
}

impl Drop for JobHandle {
    fn drop(&mut self) {
        if !self.finished {
            self.reporter.registry.finish(
                self.reporter.id,
                JobOutcome::Failed,
                "the background task stopped unexpectedly".into(),
                None,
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
    fn up_to_three_jobs_run_and_a_fourth_is_refused() {
        let jobs = JobRegistry::new();
        let first = jobs.start("chess program").unwrap();
        let _second = jobs.start_kind("big file", JobKind::Download).unwrap();
        let _third = jobs.start_kind("fix tests", JobKind::Code).unwrap();
        let err = jobs.start("todo app").err().unwrap();
        assert!(
            err.contains("chess program")
                && err.contains("(download)")
                && err.contains("cancel_task"),
            "{err}"
        );
        assert_eq!(jobs.running_jobs().len(), MAX_JOBS);
        first.finish(JobOutcome::Done, "ok".into());
        assert!(jobs.is_running(), "two jobs are still running");
        assert!(jobs.start("todo app").is_ok());
    }

    #[test]
    fn a_running_title_cannot_be_used_twice() {
        let jobs = JobRegistry::new();
        let first = jobs.start("Report").unwrap();
        let err = jobs.start_kind(" report ", JobKind::Code).err().unwrap();
        assert!(
            err.contains("already running") && err.contains("different title"),
            "{err}"
        );
        // After it ends the title is free, and a different one was always fine.
        assert!(jobs.start("other").is_ok());
        first.finish(JobOutcome::Done, String::new());
        assert!(jobs.start("report").is_ok());
    }

    #[test]
    fn a_just_finished_job_is_still_reported_while_others_run() {
        let jobs = JobRegistry::new();
        let _long = jobs.start("long job").unwrap();
        for name in ["a", "b", "c", "d"] {
            jobs.start(name)
                .unwrap()
                .finish(JobOutcome::Done, String::new());
        }
        let titles: Vec<String> = jobs
            .recent_finished()
            .into_iter()
            .map(|j| j.title)
            .collect();
        assert_eq!(titles, ["b", "c", "d"], "only the last three are kept");
        let note = jobs.turn_note().unwrap();
        assert!(
            note.contains("\"long job\"") && note.contains("Recently finished:"),
            "{note}"
        );
        assert!(
            note.contains("\"d\" finished") && !note.contains("\"a\" finished"),
            "{note}"
        );
    }

    #[test]
    fn jobs_have_distinct_ids_and_kinds() {
        let jobs = JobRegistry::new();
        let _a = jobs.start("a").unwrap();
        let _b = jobs.start_kind("b", JobKind::Code).unwrap();
        let running = jobs.running_jobs();
        assert_ne!(running[0].id, running[1].id);
        assert_eq!(
            (running[0].kind, running[1].kind),
            (JobKind::Work, JobKind::Code)
        );
    }

    #[test]
    fn cancel_one_picks_by_title_or_the_only_job() {
        let jobs = JobRegistry::new();
        assert_eq!(jobs.cancel_one(None), CancelResult::NothingRunning);
        let only = jobs.start("chess program").unwrap();
        assert_eq!(
            jobs.cancel_one(None),
            CancelResult::Cancelled("chess program".into())
        );
        assert!(only.cancel_token().is_cancelled());
        let other = jobs
            .start_kind("chess download", JobKind::Download)
            .unwrap();
        // Two jobs and no title: ask which.
        let CancelResult::Ambiguous(list) = jobs.cancel_one(None) else {
            panic!("ambiguous");
        };
        assert_eq!(list.len(), 2);
        // A part of the title that fits both is still ambiguous; a longer one is not.
        assert!(matches!(
            jobs.cancel_one(Some("chess")),
            CancelResult::Ambiguous(_)
        ));
        assert!(!other.cancel_token().is_cancelled());
        assert_eq!(
            jobs.cancel_one(Some("CHESS DOWN")),
            CancelResult::Cancelled("chess download".into())
        );
        assert!(other.cancel_token().is_cancelled());
        assert!(
            matches!(jobs.cancel_one(Some("nothing like it")), CancelResult::NotFound(l) if l.len() == 2)
        );
    }

    #[test]
    fn the_turn_note_lists_every_running_job() {
        let jobs = JobRegistry::new();
        let _a = jobs.start("report").unwrap();
        let _b = jobs.start_kind("movie", JobKind::Download).unwrap();
        let note = jobs.turn_note().unwrap();
        assert!(note.starts_with("2 background tasks ARE running"), "{note}");
        assert!(
            note.contains("\"report\" (work)") && note.contains("\"movie\" (download)"),
            "{note}"
        );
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

    #[test]
    fn only_code_made_jobs_keep_a_checks_line() {
        let jobs = JobRegistry::new();
        let text = "All done.\nChecks: 99 tests passed";
        jobs.start_kind("dl", JobKind::Download)
            .unwrap()
            .finish(JobOutcome::Done, text.into());
        assert_eq!(jobs.last_finished().unwrap().summary, "All done.");
        for (title, kind) in [("work", JobKind::Work), ("code", JobKind::Code)] {
            jobs.start_kind(title, kind)
                .unwrap()
                .finish(JobOutcome::Done, text.into());
            assert_eq!(jobs.last_finished().unwrap().summary, text, "{title}");
        }
    }

    #[test]
    fn the_models_unverified_words_travel_apart_from_the_summary() {
        let jobs = JobRegistry::new();
        jobs.start("a").unwrap().finish_with_detail(
            JobOutcome::Done,
            "I created a.py.\nChecks: not run".into(),
            Some("It all works".into()),
        );
        let job = jobs.last_finished().unwrap();
        assert_eq!(job.detail.as_deref(), Some("It all works"));
        assert!(!job.summary.contains("works"));
        jobs.start("b")
            .unwrap()
            .finish(JobOutcome::Done, "ok".into());
        assert_eq!(jobs.last_finished().unwrap().detail, None);
    }
}
