//! `run_check`: build, test, format and run a project for the `deep_work` sub-agent, and for the
//! coding agent's job summary, without ever running anything unsafe or claiming more than was
//! proven.
//!
//! - No shell. The command is split into words by code (`check_plan::split_command`) and only
//!   an allowlist of programs is accepted, in a working folder inside the workspace.
//! - macOS only: the program runs under `sandbox-exec` with no network, writes only to the
//!   workspace and a private temp folder, and no reading of the places that hold secrets (see
//!   `sandbox`). When the sandbox is missing or cannot be applied the check is refused, never
//!   run without it.
//! - Only a short list of environment variables is passed on.
//! - 180 seconds by default (600 at most); everything the program started is killed at the end.
//!
//! The result starts with one line made by code (`check_result::build_report`): "cargo test:
//! passed (54 tests)", "cargo build: failed to compile", "go run: ran (exit 0)". A test run with
//! no tests is never "passed", and counts are only given when a runner's summary was parsed.
//!
//! [`CheckLog`] remembers what a job wrote and what each check said, so the job summary can end
//! with a line made by code ([`seal_summary`]), not by the model.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{Tool, ToolContext, opt_str_field, str_field};
use crate::error::AgentError;

#[allow(unused_imports)]
pub(crate) use super::check_log::is_code_path;
pub use super::check_log::{
    CHECKS_PREFIX, CheckLog, CheckState, Sealed, seal_summary, split_checks_line,
    strip_checks_lines, strip_claims,
};
pub use super::check_plan::{
    CheckKind, DEFAULT_TIMEOUT_SECS, MAX_STDIN_BYTES, MAX_TIMEOUT_SECS, Plan, detect_check_command,
    plan_check,
};
#[allow(unused_imports)]
pub(crate) use super::check_plan::{Parser, split_command};
pub use super::check_result::{CheckOutcome, CheckReport, build_report};
#[allow(unused_imports)]
pub(crate) use super::check_result::{
    Counts, OUTPUT_TAIL_CHARS, failure_section, needs_fetch, parse_cargo, parse_go, parse_js,
    parse_pytest, parse_unittest, sandbox_blocked, shape_output, strip_ansi,
};
pub use super::sandbox::SandboxRunner;
#[allow(unused_imports)]
pub(crate) use super::sandbox::{
    SandboxPaths, check_env, descendants, is_kept_var, parse_ps, run_process, run_process_with,
    sandbox_profile, scrub_env,
};

/// Tool name.
pub const NAME: &str = "run_check";
/// The default time limit of one check.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(DEFAULT_TIMEOUT_SECS);
/// How long the sandbox probe may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// The program ended; `None` when a signal stopped it.
    Exit(Option<i32>),
    /// The time limit was reached and everything was killed.
    TimedOut,
    /// The user (or the job) cancelled it and everything was killed.
    Cancelled,
}

/// What a run produced.
#[derive(Debug, Clone, PartialEq)]
pub struct RunOutput {
    /// How it ended.
    pub end: End,
    /// stdout and stderr together, as far as kept (start and end of long output).
    pub output: String,
}

/// Runs a [`Plan`]. The real one is [`SandboxRunner`]; tests use a fake.
#[async_trait]
pub trait CheckRunner: Send + Sync {
    /// Run `plan`. An `Err` is a message for the model (or the log): the check did not run.
    async fn run(&self, plan: &Plan, cancel: &CancellationToken) -> Result<RunOutput, String>;
}

/// Builds, tests, formats and runs the workspace project: the sub-agent's way to prove its code
/// works.
pub struct RunCheck {
    runner: Arc<dyn CheckRunner>,
    log: CheckLog,
}

impl RunCheck {
    /// A tool that runs checks with `runner` and tells `log` what each one said.
    pub fn new(runner: Arc<dyn CheckRunner>, log: CheckLog) -> Self {
        Self { runner, log }
    }
}

#[async_trait]
impl Tool for RunCheck {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: NAME.into(),
            description: format!(
                "Build, test, format or run the project in the workspace, in a safe sandbox with \
                 no internet (dependencies must already be downloaded). One program with plain \
                 arguments, no shell, no pipes. {}. The result's first line says what happened \
                 (passed, failed, ran, timed out); read it, and never claim code works or tests \
                 pass without it.",
                super::check_plan::allowed_summary()
            ),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "For example `cargo test`, `pytest -q`, `python3 main.py 3`, `npm test`, `go test ./...`."},
                    "cwd": {"type": "string", "description": "Folder to run in, relative to the workspace (default: the workspace)."},
                    "stdin": {"type": "string", "description": "Input for the program, up to 64 KB (for a program that reads input)."},
                    "timeout_secs": {"type": "integer", "minimum": 10, "maximum": MAX_TIMEOUT_SECS, "description": "Time limit (default 180)."}
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        }
    }

    fn fixed_hint(&self) -> Option<String> {
        Some("Running the checks.".into())
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(MAX_TIMEOUT_SECS) + PROBE_TIMEOUT + Duration::from_secs(30)
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let command = str_field(&input, "command")?;
        let mut plan = plan_check(command, opt_str_field(&input, "cwd"), &ctx.workspace)
            .map_err(AgentError::tool)?;
        if let Some(secs) = input.get("timeout_secs").and_then(Value::as_u64) {
            plan.timeout = Duration::from_secs(secs.clamp(10, MAX_TIMEOUT_SECS));
        }
        if let Some(text) = input.get("stdin").and_then(Value::as_str) {
            if text.len() > MAX_STDIN_BYTES {
                return Err(AgentError::tool(format!(
                    "`stdin` is longer than {} KB; put the input in a file the program reads",
                    MAX_STDIN_BYTES / 1024
                )));
            }
            plan.stdin = Some(text.as_bytes().to_vec());
        }
        ctx.report_progress(NAME, format!("Running {}", plan.label));
        let run = self
            .runner
            .run(&plan, &ctx.cancel)
            .await
            .map_err(AgentError::tool)?;
        if run.end == End::Cancelled {
            return Err(AgentError::Cancelled);
        }
        let report = build_report(&plan, &run);
        if plan.kind == CheckKind::Fix {
            // A formatter or an automatic fix changed files, whatever else it said.
            self.log.note_code_write();
        }
        let folder = plan
            .cwd
            .strip_prefix(&plan.workspace)
            .unwrap_or(&plan.cwd)
            .to_string_lossy()
            .into_owned();
        let n = self
            .log
            .note_check(&format!("{} @ {folder}", plan.key), &report);
        let mut text = report.text;
        if report.cut {
            text.push_str(&format!(
                "\n[the output was cut: check_log with n={n} reads all of it]"
            ));
        }
        Ok(text)
    }
}

/// A runner that returns a canned result and remembers what it was asked to run.
#[cfg(test)]
pub(crate) struct FakeRunner {
    result: Result<RunOutput, String>,
    pub(crate) plans: std::sync::Mutex<Vec<Plan>>,
}

#[cfg(test)]
impl FakeRunner {
    /// A run that ended with `code` and printed `output`.
    pub(crate) fn exit(code: i32, output: &str) -> Arc<Self> {
        Arc::new(Self {
            result: Ok(RunOutput {
                end: End::Exit(Some(code)),
                output: output.to_owned(),
            }),
            plans: std::sync::Mutex::default(),
        })
    }

    /// A check that could not run.
    pub(crate) fn refusing(why: &str) -> Arc<Self> {
        Arc::new(Self {
            result: Err(why.to_owned()),
            plans: std::sync::Mutex::default(),
        })
    }
}

#[cfg(test)]
#[async_trait]
impl CheckRunner for FakeRunner {
    async fn run(&self, plan: &Plan, _cancel: &CancellationToken) -> Result<RunOutput, String> {
        self.plans
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(plan.clone());
        self.result.clone()
    }
}

#[cfg(test)]
#[path = "run_check_tests.rs"]
mod tests;
