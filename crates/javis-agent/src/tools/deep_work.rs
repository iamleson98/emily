//! `deep_work`: hand a big task to a stronger model that works in the workspace.
//!
//! The run has a time budget. When it elapses the loop is stopped and a summary of the files
//! written so far is returned; the same summary is synthesized if the model ends without text.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use javis_core::config::ProfileConfig;
use javis_llm::{LlmProvider, Message, ToolSpec};
use serde_json::{Value, json};

use super::files::file_tools;
use super::{Tool, ToolContext, ToolRegistry, str_field};
use crate::agent::{LoopConfig, LoopEnd, RoundReport, run_loop};
use crate::error::AgentError;
use crate::prompt;

/// Maximum model rounds the sub-agent may take.
pub const MAX_ROUNDS: u32 = 20;
/// Default time budget of one run, in seconds.
pub const DEFAULT_BUDGET_SECS: u64 = 600;
/// Largest budget the `budget_secs` argument may request, in seconds.
pub const MAX_BUDGET_SECS: u64 = 900;
/// Smallest budget honored, in seconds.
const MIN_BUDGET_SECS: u64 = 5;
/// Safety net above the budget (the budget itself ends the run cleanly).
const TIMEOUT: Duration = Duration::from_secs(MAX_BUDGET_SECS + 60);
/// File names listed individually in a synthesized summary.
const MAX_LISTED_FILES: usize = 5;

/// A sub-agent on the smart provider that has only the workspace file tools.
pub struct DeepWork {
    provider: Arc<dyn LlmProvider>,
    model: String,
    max_tokens: u32,
    temperature: Option<f32>,
}

/// Paths successfully written by `write_file` during one run, in first-write order.
#[derive(Clone, Default)]
struct WrittenFiles(Arc<Mutex<Vec<String>>>);

impl WrittenFiles {
    /// Record a write; returns whether the path is new.
    fn record(&self, path: &str) -> bool {
        let mut files = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if files.iter().any(|f| f == path) {
            return false;
        }
        files.push(path.to_owned());
        true
    }

    fn list(&self) -> Vec<String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Delegates to a file tool and records the paths `write_file` writes successfully.
struct Recording {
    inner: Arc<dyn Tool>,
    written: WrittenFiles,
}

#[async_trait]
impl Tool for Recording {
    fn spec(&self) -> ToolSpec {
        self.inner.spec()
    }
    fn spoken_hint(&self, input: &Value) -> Option<String> {
        self.inner.spoken_hint(input)
    }
    fn timeout(&self) -> Duration {
        self.inner.timeout()
    }
    fn untrusted(&self) -> bool {
        self.inner.untrusted()
    }
    fn sensitive(&self) -> bool {
        self.inner.sensitive()
    }
    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let out = self.inner.call(input.clone(), ctx).await?;
        if let Some(path) = input.get("path").and_then(Value::as_str) {
            let path = path.trim();
            if self.written.record(path) {
                let name = path.rsplit('/').next().unwrap_or(path);
                ctx.report_progress("deep_work", format!("Wrote {name}"));
            }
        }
        Ok(out)
    }
}

/// The sub-agent's tools: the file tools minus `open_file` (it has no business opening apps on
/// the user's desktop), with `write_file` calls recorded into `written`.
fn sub_agent_registry(written: &WrittenFiles) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    for tool in file_tools() {
        match tool.spec().name.as_str() {
            "open_file" => {}
            "write_file" => registry.register(Arc::new(Recording {
                inner: tool,
                written: written.clone(),
            })),
            _ => registry.register(tool),
        }
    }
    registry
}

impl DeepWork {
    /// Build the sub-agent from the `smart` profile.
    pub fn new(provider: Arc<dyn LlmProvider>, profile: &ProfileConfig) -> Self {
        Self {
            provider,
            model: profile.model.clone(),
            max_tokens: profile.max_tokens,
            temperature: profile.temperature,
        }
    }
}

/// The time budget requested by `input`: `budget_secs` clamped to the allowed range, or the
/// default.
fn budget_from(input: &Value) -> Duration {
    let secs = input
        .get("budget_secs")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_BUDGET_SECS)
        .clamp(MIN_BUDGET_SECS, MAX_BUDGET_SECS);
    Duration::from_secs(secs)
}

/// "a.py", "a.py and b.md", "a, b, and c", "a, b, c, d, e, and 2 more files".
fn describe_files(files: &[String]) -> String {
    let shown = &files[..files.len().min(MAX_LISTED_FILES)];
    let mut items: Vec<String> = shown.to_vec();
    let hidden = files.len() - shown.len();
    if hidden > 0 {
        items.push(format!(
            "{hidden} more file{}",
            if hidden == 1 { "" } else { "s" }
        ));
    }
    match items.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [a, b] => format!("{a} and {b}"),
        [init @ .., last] => format!("{}, and {last}", init.join(", ")),
    }
}

/// Spoken summary built from the files written, used when the model gave none.
fn synthesize_summary(files: &[String], suffix: &str) -> String {
    format!(
        "I created {} in your Javis folder{suffix}",
        describe_files(files)
    )
}

#[async_trait]
impl Tool for DeepWork {
    fn sensitive(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "deep_work".into(),
            description: "Hand a substantial task to a stronger model that works in the user's \
                          workspace folder and writes files: code, scripts, documents, reports, \
                          plans, research write-ups, multi-step analysis. It returns a short \
                          summary of what it made and where. It cannot hear the conversation, so \
                          the task must be complete and explicit: goal, requirements, language, \
                          file names, and any facts it needs. Takes several minutes and stops at \
                          a time budget (10 minutes by default). Confirm the task with the user \
                          first."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "task": {"type": "string", "description": "Complete, self-contained task description."},
                    "budget_secs": {
                        "type": "integer",
                        "minimum": MIN_BUDGET_SECS,
                        "maximum": MAX_BUDGET_SECS,
                        "description": "Optional time budget in seconds (default 600, max 900). Raise it only for clearly large tasks."
                    }
                },
                "required": ["task"],
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, _input: &Value) -> Option<String> {
        Some("On it. This may take a minute.".into())
    }

    fn timeout(&self) -> Duration {
        TIMEOUT
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let task = str_field(&input, "task")?;
        let budget = budget_from(&input);
        std::fs::create_dir_all(&ctx.workspace)?;
        let system = prompt::deep_work_prompt(&ctx.workspace);
        let written = WrittenFiles::default();
        let registry = sub_agent_registry(&written);
        let started = std::time::Instant::now();
        let log_round = |r: &RoundReport| {
            tracing::info!(
                round = r.round,
                elapsed_secs = started.elapsed().as_secs(),
                tools = %r.tool_names.join(","),
                files_written = written.list().len(),
                output_tokens = r.output_tokens,
                "deep_work round finished"
            );
        };
        let cfg = LoopConfig {
            provider: self.provider.as_ref(),
            model: &self.model,
            system: &system,
            max_tokens: self.max_tokens,
            temperature: self.temperature,
            registry: &registry,
            offer_tools: true,
            max_rounds: MAX_ROUNDS,
            events: None,
            on_round: Some(&log_round),
        };
        // The sub-agent works on its own history and does not see the conversation.
        let mut history = vec![Message::user_text(task)];
        let sub_ctx = ToolContext {
            recent_history: Arc::new(Vec::new()),
            ..ctx.clone()
        };
        // `run_loop` streams, so dropping it at the budget (or on cancellation inside it) stops
        // the model call and any running tool at once.
        let outcome = tokio::select! {
            biased;
            _ = tokio::time::sleep(budget) => None,
            r = run_loop(&cfg, &mut history, &sub_ctx) => Some(r),
        };
        let files = written.list();
        match outcome {
            None => {
                tracing::info!(files = files.len(), "deep_work reached its time budget");
                let minutes = budget.as_secs().div_ceil(60);
                let unit = if minutes == 1 { "minute" } else { "minutes" };
                Ok(if files.is_empty() {
                    format!(
                        "I ran out of time after {minutes} {unit} before writing any files. \
                         Try a smaller task."
                    )
                } else {
                    synthesize_summary(
                        &files,
                        &format!(
                            ", but I stopped at the {minutes} {unit} time limit, so it may be unfinished."
                        ),
                    )
                })
            }
            Some(Ok(LoopEnd::Completed { text, .. })) if !text.trim().is_empty() => Ok(text),
            Some(Ok(LoopEnd::Completed { .. })) if !files.is_empty() => {
                Ok(synthesize_summary(&files, "."))
            }
            Some(Ok(LoopEnd::Completed { .. })) => Err(AgentError::tool(
                "the sub-agent finished without a summary or any files",
            )),
            Some(Ok(LoopEnd::Cancelled { .. })) => Err(AgentError::Cancelled),
            Some(Err(AgentError::Cancelled)) => Err(AgentError::Cancelled),
            Some(Err(e)) if !files.is_empty() => {
                tracing::warn!("deep_work failed after writing files: {e}");
                Ok(synthesize_summary(
                    &files,
                    ", but then I hit an error, so it may be unfinished.",
                ))
            }
            Some(Err(e)) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{Reply, ScriptedProvider, TempDir, test_ctx};
    use javis_llm::{StopReason, StreamEvent, Usage};

    fn done(reason: StopReason) -> StreamEvent {
        StreamEvent::Done {
            stop_reason: reason,
            usage: Usage::default(),
        }
    }

    fn profile() -> ProfileConfig {
        javis_core::Config::default().llm.profiles["smart"].clone()
    }

    #[tokio::test]
    async fn sub_agent_writes_files_and_returns_the_summary() {
        let tmp = TempDir::new("deepwork");
        let ws = tmp.path().join("ws");
        let provider = ScriptedProvider::sequence(vec![
            Reply::ok(vec![
                StreamEvent::ToolCall {
                    id: "w1".into(),
                    name: "write_file".into(),
                    input: json!({"path": "src/parser.py", "content": "print('hi')\n"}),
                },
                done(StopReason::ToolUse),
            ]),
            Reply::ok(vec![
                StreamEvent::TextDelta("I wrote parser dot py.".into()),
                done(StopReason::EndTurn),
            ]),
        ]);
        let tool = DeepWork::new(provider.clone(), &profile());
        let out = tool
            .call(json!({"task": "write a parser"}), &test_ctx(&ws))
            .await
            .unwrap();
        assert_eq!(out, "I wrote parser dot py.");
        assert_eq!(
            std::fs::read_to_string(ws.join("src/parser.py")).unwrap(),
            "print('hi')\n"
        );

        let reqs = provider.requests();
        assert_eq!(reqs[0].model, profile().model);
        assert!(reqs[0].system.contains("sandboxed workspace folder"));
        assert_eq!(reqs[0].messages[0].text(), "write a parser");
        let names: Vec<_> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["read_file", "write_file", "list_files"]);
        assert_eq!(reqs[1].messages.len(), 3);
    }

    #[tokio::test]
    async fn cancellation_and_empty_run_are_errors() {
        let tmp = TempDir::new("deepwork2");
        let ctx = test_ctx(&tmp.path().join("ws"));
        let provider = ScriptedProvider::sequence(vec![Reply::ok(vec![done(StopReason::EndTurn)])]);
        let tool = DeepWork::new(provider, &profile());
        assert!(tool.call(json!({"task": "x"}), &ctx).await.is_err());

        let provider = ScriptedProvider::sequence(vec![Reply::hanging(vec![])]);
        let tool = DeepWork::new(provider, &profile());
        let cancel = ctx.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            cancel.cancel();
        });
        assert!(matches!(
            tool.call(json!({"task": "x"}), &ctx).await,
            Err(AgentError::Cancelled)
        ));
        assert_eq!(tool.timeout(), Duration::from_secs(960));
    }

    fn write_call(id: &str, path: &str) -> Reply {
        Reply::ok(vec![
            StreamEvent::ToolCall {
                id: id.into(),
                name: "write_file".into(),
                input: json!({"path": path, "content": "x\n"}),
            },
            done(StopReason::ToolUse),
        ])
    }

    fn files(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn budget_is_defaulted_and_clamped() {
        assert_eq!(budget_from(&json!({"task": "x"})), Duration::from_secs(600));
        assert_eq!(
            budget_from(&json!({"budget_secs": 90})),
            Duration::from_secs(90)
        );
        assert_eq!(
            budget_from(&json!({"budget_secs": 99999})),
            Duration::from_secs(900)
        );
        assert_eq!(
            budget_from(&json!({"budget_secs": 0})),
            Duration::from_secs(MIN_BUDGET_SECS)
        );
        assert_eq!(
            budget_from(&json!({"budget_secs": "soon"})),
            Duration::from_secs(600)
        );
    }

    #[test]
    fn file_lists_are_spoken_naturally() {
        assert_eq!(describe_files(&files(&["a.py"])), "a.py");
        assert_eq!(
            describe_files(&files(&["a.py", "README.md"])),
            "a.py and README.md"
        );
        assert_eq!(describe_files(&files(&["a", "b", "c"])), "a, b, and c");
        assert_eq!(
            describe_files(&files(&["a", "b", "c", "d", "e", "f", "g"])),
            "a, b, c, d, e, and 2 more files"
        );
        assert_eq!(
            describe_files(&files(&["a", "b", "c", "d", "e", "f"])),
            "a, b, c, d, e, and 1 more file"
        );
        assert_eq!(
            synthesize_summary(&files(&["a.py", "README.md"]), "."),
            "I created a.py and README.md in your Javis folder."
        );
    }

    #[tokio::test]
    async fn empty_final_text_is_replaced_by_a_summary_of_the_files() {
        let tmp = TempDir::new("deepwork3");
        let ws = tmp.path().join("ws");
        let provider = ScriptedProvider::sequence(vec![
            write_call("w1", "a.py"),
            // A failed write must not be listed.
            Reply::ok(vec![
                StreamEvent::ToolCall {
                    id: "w2".into(),
                    name: "write_file".into(),
                    input: json!({"path": "../escape.txt", "content": "no"}),
                },
                StreamEvent::ToolCall {
                    id: "w3".into(),
                    name: "write_file".into(),
                    input: json!({"path": "README.md", "content": "hi"}),
                },
                done(StopReason::ToolUse),
            ]),
            write_call("w4", "a.py"), // rewriting a file lists it once
            Reply::ok(vec![done(StopReason::EndTurn)]),
        ]);
        let tool = DeepWork::new(provider, &profile());
        let out = tool
            .call(json!({"task": "make a thing"}), &test_ctx(&ws))
            .await
            .unwrap();
        assert_eq!(out, "I created a.py and README.md in your Javis folder.");
        assert!(!tmp.path().join("escape.txt").exists());
    }

    #[tokio::test]
    async fn open_file_is_not_offered_and_last_round_forbids_tools() {
        let tmp = TempDir::new("deepwork4");
        let provider =
            ScriptedProvider::new(|n, _| write_call(&format!("w{n}"), &format!("f{n}.txt")));
        let tool = DeepWork::new(provider.clone(), &profile());
        let out = tool
            .call(
                json!({"task": "loop forever"}),
                &test_ctx(&tmp.path().join("ws")),
            )
            .await
            .unwrap();
        // The final round's tool call is ignored; the summary comes from the files.
        assert!(
            out.starts_with("I created f0.txt, f1.txt, f2.txt, f3.txt, f4.txt, and "),
            "{out}"
        );
        let reqs = provider.requests();
        assert_eq!(reqs.len(), MAX_ROUNDS as usize);
        let (last, earlier) = reqs.split_last().unwrap();
        assert_eq!(last.tool_choice, javis_llm::ToolChoice::None);
        assert!(
            !last.tools.is_empty(),
            "tools stay defined for tool_use history"
        );
        assert!(
            earlier
                .iter()
                .all(|r| r.tool_choice == javis_llm::ToolChoice::Auto)
        );
        assert!(
            reqs.iter()
                .all(|r| r.tools.iter().all(|t| t.name != "open_file"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stops_at_the_budget_and_summarizes_what_exists() {
        let tmp = TempDir::new("deepwork5");
        let ws = tmp.path().join("ws");
        let provider = ScriptedProvider::sequence(vec![
            write_call("w1", "draft.md"),
            Reply::hanging(vec![StreamEvent::TextDelta("thinking about".into())]),
        ]);
        let tool = DeepWork::new(provider.clone(), &profile());
        let started = tokio::time::Instant::now();
        let out = tool
            .call(json!({"task": "write a long report"}), &test_ctx(&ws))
            .await
            .unwrap();
        assert_eq!(started.elapsed(), Duration::from_secs(600));
        assert!(
            out.starts_with("I created draft.md in your Javis folder"),
            "{out}"
        );
        assert!(out.contains("10 minutes"), "{out}");
        assert!(out.contains("unfinished"), "{out}");
        assert_eq!(provider.requests().len(), 2);
    }

    #[test]
    fn budget_constants_follow_the_spec() {
        assert_eq!(DEFAULT_BUDGET_SECS, 600);
        assert_eq!(MAX_BUDGET_SECS, 900);
        let spec = DeepWork::new(ScriptedProvider::sequence(vec![]), &profile()).spec();
        assert_eq!(
            spec.input_schema["properties"]["budget_secs"]["maximum"],
            900
        );
        assert!(spec.description.contains("10 minutes"));
    }

    #[tokio::test]
    async fn each_new_file_reports_progress() {
        let tmp = TempDir::new("deepwork-progress");
        let ws = tmp.path().join("ws");
        let provider = ScriptedProvider::sequence(vec![
            write_call("w1", "src/parser.py"),
            Reply::ok(vec![
                StreamEvent::ToolCall {
                    id: "w2".into(),
                    name: "write_file".into(),
                    input: json!({"path": "../escape.txt", "content": "no"}),
                },
                StreamEvent::ToolCall {
                    id: "w3".into(),
                    name: "write_file".into(),
                    input: json!({"path": "README.md", "content": "hi"}),
                },
                done(StopReason::ToolUse),
            ]),
            write_call("w4", "src/parser.py"), // a rewrite is not a new file
            Reply::ok(vec![
                StreamEvent::TextDelta("Done.".into()),
                done(StopReason::EndTurn),
            ]),
        ]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = ToolContext {
            progress: Some(tx),
            ..test_ctx(&ws)
        };
        let tool = DeepWork::new(provider, &profile());
        let out = tool.call(json!({"task": "write"}), &ctx).await.unwrap();
        assert_eq!(out, "Done.");
        drop(ctx);
        let mut got = Vec::new();
        while let Ok(p) = rx.try_recv() {
            got.push((p.tool, p.message));
        }
        assert_eq!(
            got,
            [
                ("deep_work".to_owned(), "Wrote parser.py".to_owned()),
                ("deep_work".to_owned(), "Wrote README.md".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn a_closed_progress_receiver_is_harmless() {
        let tmp = TempDir::new("deepwork-progress2");
        let provider = ScriptedProvider::sequence(vec![
            write_call("w1", "a.py"),
            Reply::ok(vec![
                StreamEvent::TextDelta("ok".into()),
                done(StopReason::EndTurn),
            ]),
        ]);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        drop(rx);
        let ctx = ToolContext {
            progress: Some(tx),
            ..test_ctx(&tmp.path().join("ws"))
        };
        let out = DeepWork::new(provider, &profile())
            .call(json!({"task": "x"}), &ctx)
            .await
            .unwrap();
        assert_eq!(out, "ok");
    }

    #[tokio::test(start_paused = true)]
    async fn budget_argument_applies_and_no_files_means_an_honest_message() {
        let tmp = TempDir::new("deepwork6");
        let provider = ScriptedProvider::sequence(vec![Reply::hanging(vec![])]);
        let tool = DeepWork::new(provider, &profile());
        let started = tokio::time::Instant::now();
        let out = tool
            .call(
                json!({"task": "x", "budget_secs": 60}),
                &test_ctx(&tmp.path().join("ws")),
            )
            .await
            .unwrap();
        assert_eq!(started.elapsed(), Duration::from_secs(60));
        assert!(out.contains("1 minute"), "{out}");
        assert!(out.contains("before writing any files"), "{out}");
    }

    #[tokio::test(start_paused = true)]
    async fn user_cancellation_beats_the_budget() {
        let tmp = TempDir::new("deepwork7");
        let ctx = test_ctx(&tmp.path().join("ws"));
        let provider =
            ScriptedProvider::sequence(vec![write_call("w1", "a.py"), Reply::hanging(vec![])]);
        let tool = DeepWork::new(provider, &profile());
        let cancel = ctx.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            cancel.cancel();
        });
        let started = tokio::time::Instant::now();
        let res = tool.call(json!({"task": "x"}), &ctx).await;
        assert!(matches!(res, Err(AgentError::Cancelled)));
        assert_eq!(started.elapsed(), Duration::from_secs(10));
    }
}
