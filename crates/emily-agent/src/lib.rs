//! The Emily agent: conversation state, the model↔tool loop, tools, and speech shaping.
//!
//! Entry point: [`Agent::run_turn`]. The caller (the voice orchestrator or the text CLI) feeds a
//! user utterance and receives [`AgentEvent`]s as the model streams; speakable sentences are
//! produced by [`speech::SentenceChunker`] + [`speech::sanitize_for_speech`].
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod agent;
mod claim_guard;
pub mod confirm;
pub mod error;
pub mod jobs;
pub mod mcp;
pub mod packs;
pub mod prompt;
pub mod schedule;
pub mod speech;
pub mod tools;

#[cfg(test)]
mod testutil;

pub use agent::{Agent, AgentEvent, TurnNotes, TurnOutcome, UserTurn};
pub use confirm::{ConfirmRegistry, MIN_HEARD_BEFORE_ANSWER, PendingAction, QuestionPlayed};
pub use error::AgentError;
pub use jobs::{
    CancelResult, FinishedJob, JobEvent, JobKind, JobOutcome, JobRegistry, JobStatus, MAX_JOBS,
};
pub use schedule::{
    Due, NewSchedule, Payload, SaidNote, Schedule, ScheduleEvent, ScheduleRegistry,
    runner::{RunOutcome, RunReport, ScheduleRunner},
};
pub use tools::timers::{TimerEvent, TimerKind, TimerRegistry};
pub use tools::{Registries, Tool, ToolContext, ToolProgress, ToolRegistry};
