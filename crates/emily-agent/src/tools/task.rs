//! `task_status` and `cancel_task`: ask about, or stop, the background jobs (up to three at a
//! time). Both are cheap and not sensitive.

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::{Tool, ToolContext};
use crate::error::AgentError;
use crate::jobs::{
    CancelResult, FinishedJob, JobOutcome, JobRegistry, RunningJob, describe_duration,
};

/// Files named individually in a status message.
const MAX_LISTED_FILES: usize = 8;

/// Tells what the background task is doing, or how the last one ended.
pub struct TaskStatus {
    jobs: JobRegistry,
}

/// Stops the background task.
pub struct CancelTask {
    jobs: JobRegistry,
}

impl TaskStatus {
    /// A tool reading `jobs`.
    pub fn new(jobs: JobRegistry) -> Self {
        Self { jobs }
    }
}

impl CancelTask {
    /// A tool cancelling the job in `jobs`.
    pub fn new(jobs: JobRegistry) -> Self {
        Self { jobs }
    }
}

fn list_files(files: &[String]) -> String {
    let shown: Vec<&str> = files
        .iter()
        .take(MAX_LISTED_FILES)
        .map(String::as_str)
        .collect();
    let mut text = shown.join(", ");
    if files.len() > shown.len() {
        text.push_str(&format!(", and {} more", files.len() - shown.len()));
    }
    text
}

fn describe_running(job: &RunningJob) -> String {
    let mut text = format!("{}.", job.headline());
    if job.kind != crate::jobs::JobKind::Work {
        text.push_str(&format!(" It is a {} job.", job.kind.label()));
    }
    if job.files.is_empty() {
        text.push_str(" No files written yet.");
    } else {
        text.push_str(&format!(
            " {} file{} written so far: {}.",
            job.files.len(),
            if job.files.len() == 1 { "" } else { "s" },
            list_files(&job.files)
        ));
    }
    if let Some(last) = &job.last_progress {
        text.push_str(&format!(" Latest: {last}."));
    }
    text.push_str(" The result will be announced when it is done.");
    text
}

fn describe_finished(job: &FinishedJob) -> String {
    let mut text = format!(
        "{} after {} and {} model rounds.",
        job.headline(),
        describe_duration(job.elapsed),
        job.rounds
    );
    if !job.files.is_empty() {
        text.push_str(&format!(" Files: {}.", list_files(&job.files)));
    }
    if !job.summary.trim().is_empty() {
        let label = if job.outcome == JobOutcome::Failed {
            "Error"
        } else {
            "Result"
        };
        text.push_str(&format!(" {label}: {}", job.summary.trim()));
    }
    text
}

#[async_trait]
impl Tool for TaskStatus {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "task_status".into(),
            description: "Check the background tasks (up to three run at once): what is running, \
                          for how many minutes, which files each has written so far, or the \
                          result of the last task that finished. Use it when the user asks how \
                          it is going, what was made, or after an announcement that a task is \
                          done."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, _input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let running = self.jobs.running_jobs();
        // Jobs that ended while others still run are reported too (their results were announced).
        let recent = self.jobs.recent_finished();
        let ended = if running.is_empty() || recent.is_empty() {
            String::new()
        } else {
            format!(
                "\nRecently finished: {}.",
                crate::jobs::finished_clause(&recent)
            )
        };
        let text = match running.as_slice() {
            [job] => describe_running(job),
            [] => match self.jobs.last_finished() {
                Some(job) => describe_finished(&job),
                None => "No background task is running, and none has finished yet.".into(),
            },
            many => {
                let mut text = format!("{} background tasks are running.", many.len());
                for job in many {
                    text.push_str(&format!(
                        "\n- \"{}\" ({}): {} so far, {} file(s) written{}.",
                        job.title,
                        job.kind.label(),
                        describe_duration(job.elapsed),
                        job.files.len(),
                        job.last_progress
                            .as_ref()
                            .map(|p| format!(", latest: {p}"))
                            .unwrap_or_default()
                    ));
                }
                text.push_str("\nEach result is announced when it is done.");
                text
            }
        };
        Ok(format!("{text}{ended}"))
    }
}

#[async_trait]
impl Tool for CancelTask {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "cancel_task".into(),
            description: "Stop a running background task. Files it already wrote stay in the \
                          workspace. With several tasks running, give the `title` of the one to \
                          stop; with one running, no title is needed. Use it when the user asks \
                          to cancel or stop a task, or wants to start another one right away."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "title": {
                        "type": "string",
                        "description": "Title (or part of it) of the task to stop."
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        let title = super::opt_str_field(&input, "title");
        Ok(match self.jobs.cancel_one(title) {
            CancelResult::Cancelled(title) => format!(
                "Cancelling the background task \"{title}\". Files it already wrote stay in the \
                 workspace. Tell the user it is stopped."
            ),
            CancelResult::NothingRunning => "No background task is running.".into(),
            CancelResult::NotFound(list) => format!(
                "No running task has that title. Running: {}. Ask the user which one to stop.",
                list.join(", ")
            ),
            CancelResult::Ambiguous(list) => format!(
                "More than one task fits: {}. Ask the user which one to stop, then call \
                 cancel_task again with its title.",
                list.join(", ")
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use crate::jobs::JobKind;

    #[test]
    fn unverified_words_are_not_given_to_the_main_model() {
        let job = FinishedJob {
            id: 1,
            kind: JobKind::Work,
            title: "calc".into(),
            outcome: JobOutcome::Done,
            summary: "I created calc.py.\nChecks: not run".into(),
            detail: Some("Everything works".into()),
            files: vec!["calc.py".into()],
            rounds: 2,
            elapsed: Duration::from_secs(5),
            finished_at: tokio::time::Instant::now(),
        };
        let text = describe_finished(&job);
        assert!(text.contains("Checks: not run"), "{text}");
        // The model's unverified words stay in the notification: the main model never sees them.
        assert!(!text.contains("Everything works"), "{text}");
    }

    use super::*;
    use crate::jobs::JobStatus;
    use crate::testutil::{Reply, ScriptedProvider, TempDir, test_ctx};
    use crate::tools::deep_work::DeepWork;
    use emily_llm::{StopReason, StreamEvent, Usage};

    #[tokio::test]
    async fn status_before_during_and_after_a_job() {
        let tmp = TempDir::new("task-status");
        let ws = tmp.path().join("ws");
        let ctx = test_ctx(&ws);
        let jobs = JobRegistry::new();
        let status = TaskStatus::new(jobs.clone());
        let cancel = CancelTask::new(jobs.clone());
        let idle = status.call(json!({}), &ctx).await.unwrap();
        assert!(idle.contains("none has finished yet"), "{idle}");
        assert_eq!(
            cancel.call(json!({}), &ctx).await.unwrap(),
            "No background task is running."
        );

        let provider = ScriptedProvider::sequence(vec![
            Reply::ok(vec![
                StreamEvent::ToolCall {
                    id: "w1".into(),
                    name: "write_file".into(),
                    input: json!({"path": "board.py", "content": "x"}),
                },
                StreamEvent::Done {
                    stop_reason: StopReason::ToolUse,
                    usage: Usage::default(),
                },
            ]),
            Reply::hanging(vec![]),
        ]);
        let profile = emily_core::Config::default().llm.profiles["smart"].clone();
        let deep = DeepWork::new(provider, &profile, jobs.clone(), Vec::new());
        deep.call(json!({"task": "chess", "title": "chess program"}), &ctx)
            .await
            .unwrap();
        // Wait until the first file is on record.
        for _ in 0..200 {
            if matches!(jobs.status(), JobStatus::Running(r) if !r.files.is_empty()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let running = status.call(json!({}), &ctx).await.unwrap();
        assert!(
            running.contains(
                "A background task IS running: \"chess program\", less than a minute so far"
            ),
            "{running}"
        );
        assert!(
            running.contains("1 file written so far: board.py"),
            "{running}"
        );
        assert!(running.contains("Latest: Wrote board.py"), "{running}");

        let out = cancel.call(json!({}), &ctx).await.unwrap();
        assert!(
            out.contains("Cancelling the background task \"chess program\""),
            "{out}"
        );
        jobs.wait_idle().await;
        let after = status.call(json!({}), &ctx).await.unwrap();
        assert!(
            after.contains("The last one, \"chess program\", was cancelled"),
            "{after}"
        );
        assert!(after.contains("Files: board.py"), "{after}");
    }

    #[tokio::test]
    async fn several_jobs_are_listed_and_cancelled_by_title() {
        let tmp = TempDir::new("task-multi");
        let ctx = test_ctx(tmp.path());
        let jobs = JobRegistry::new();
        let status = TaskStatus::new(jobs.clone());
        let cancel = CancelTask::new(jobs.clone());
        let report = jobs.start("report").unwrap();
        let movie = jobs
            .start_kind("movie", crate::jobs::JobKind::Download)
            .unwrap();
        let listed = status.call(json!({}), &ctx).await.unwrap();
        assert!(
            listed.starts_with("2 background tasks are running"),
            "{listed}"
        );
        assert!(listed.contains("\"report\" (work)") && listed.contains("\"movie\" (download)"));
        // No title with two running: a list to choose from, nothing cancelled.
        let ask = cancel.call(json!({}), &ctx).await.unwrap();
        assert!(ask.contains("Ask the user which one"), "{ask}");
        assert!(!report.cancel_token().is_cancelled() && !movie.cancel_token().is_cancelled());
        let wrong = cancel.call(json!({"title": "zzz"}), &ctx).await.unwrap();
        assert!(wrong.contains("No running task has that title"), "{wrong}");
        let ok = cancel.call(json!({"title": "movie"}), &ctx).await.unwrap();
        assert!(
            ok.contains("Cancelling the background task \"movie\""),
            "{ok}"
        );
        assert!(movie.cancel_token().is_cancelled() && !report.cancel_token().is_cancelled());
        movie.finish(JobOutcome::Cancelled, String::new());
        // One left: no title needed.
        let ok = cancel.call(json!({}), &ctx).await.unwrap();
        assert!(ok.contains("\"report\""), "{ok}");
    }

    #[tokio::test]
    async fn a_job_that_just_finished_is_listed_while_others_run() {
        let tmp = TempDir::new("task-recent");
        let jobs = JobRegistry::new();
        let _long = jobs.start("long job").unwrap();
        jobs.start("quick one")
            .unwrap()
            .finish(JobOutcome::Done, "ok".into());
        let out = TaskStatus::new(jobs)
            .call(json!({}), &test_ctx(tmp.path()))
            .await
            .unwrap();
        assert!(out.contains("\"long job\""), "{out}");
        assert!(
            out.contains("Recently finished: \"quick one\" finished"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn a_finished_job_reports_its_summary() {
        let jobs = JobRegistry::new();
        let handle = jobs.start("report").unwrap();
        handle.finish(JobOutcome::Done, "I wrote report dot md.".into());
        let tmp = TempDir::new("task-status2");
        let out = TaskStatus::new(jobs)
            .call(json!({}), &test_ctx(tmp.path()))
            .await
            .unwrap();
        assert!(out.contains("\"report\", finished"), "{out}");
        assert!(out.contains("Result: I wrote report dot md."), "{out}");
    }

    #[test]
    fn both_tools_are_cheap_and_not_sensitive() {
        let jobs = JobRegistry::new();
        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(TaskStatus::new(jobs.clone())),
            Arc::new(CancelTask::new(jobs)),
        ];
        for tool in tools {
            assert!(!tool.sensitive() && !tool.untrusted());
            assert!(tool.spec().description.len() > 20);
            assert_eq!(tool.spec().input_schema["type"], "object");
        }
    }
}
