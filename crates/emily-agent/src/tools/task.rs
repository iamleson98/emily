//! `task_status` and `cancel_task`: ask about, or stop, the background job that `deep_work`
//! started. Both are cheap and not sensitive.

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::{Tool, ToolContext};
use crate::error::AgentError;
use crate::jobs::{FinishedJob, JobOutcome, JobRegistry, JobStatus, RunningJob, describe_duration};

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
    let mut text = format!(
        "Working on \"{}\" for {} (model round {}).",
        job.title,
        describe_duration(job.elapsed),
        job.rounds
    );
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
    let how = match job.outcome {
        JobOutcome::Done => "finished",
        JobOutcome::Unfinished => "stopped before it was finished",
        JobOutcome::Failed => "failed",
        JobOutcome::Cancelled => "was cancelled",
    };
    let mut text = format!(
        "No background task is running. The last one, \"{}\", {how} {} ago after {} and {} \
         model rounds.",
        job.title,
        describe_duration(job.finished_at.elapsed()),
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
            description: "Check the background task started by deep_work: what is running, for \
                          how many minutes, which files it has written so far, or the result of \
                          the last task that finished. Use it when the user asks how it is \
                          going, what was made, or after an announcement that a task is done."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, _input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        Ok(match self.jobs.status() {
            JobStatus::Running(job) => describe_running(&job),
            JobStatus::Idle { last: Some(job) } => describe_finished(&job),
            JobStatus::Idle { last: None } => {
                "No background task is running, and none has finished yet.".into()
            }
        })
    }
}

#[async_trait]
impl Tool for CancelTask {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "cancel_task".into(),
            description: "Stop the running background task (started by deep_work). Files it \
                          already wrote stay in the workspace. Use it when the user asks to \
                          cancel or stop the task, or wants to start a different one right away."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, _input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        Ok(match self.jobs.cancel() {
            Some(title) => format!(
                "Cancelling the background task \"{title}\". Files it already wrote stay in the \
                 workspace. Tell the user it is stopped."
            ),
            None => "No background task is running.".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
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
            running.contains("Working on \"chess program\" for less than a minute"),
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
