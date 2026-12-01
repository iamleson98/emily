//! Fakes shared by the unit tests of the speak pipeline and the orchestrator.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use emily_agent::{Agent, AgentError, Tool, ToolContext, ToolRegistry};
use emily_audio::Cue;
use emily_core::Config;
use emily_llm::{
    ChatRequest, EventStream, LlmError, LlmProvider, StopReason, StreamEvent, ToolSpec, Usage,
};
use emily_tts::{Speech, TextToSpeech, TtsError};
use futures::StreamExt;
use futures::future::BoxFuture;
use serde_json::{Value, json};

use crate::speak::AudioOut;

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Records what was queued. `wait_idle` returns at once unless the fake was made to hang, which
/// stands in for audio that is still playing.
#[derive(Default)]
pub struct FakeOut {
    pub queued: Mutex<Vec<usize>>,
    pub stops: AtomicUsize,
    pub cues: Mutex<Vec<Cue>>,
    hang_when_waiting: bool,
}

impl FakeOut {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Playback never finishes by itself (until stopped).
    pub fn hanging() -> Arc<Self> {
        Arc::new(Self {
            hang_when_waiting: true,
            ..Self::default()
        })
    }
}

impl AudioOut for FakeOut {
    fn enqueue(&self, samples: Vec<f32>, _rate: u32) {
        lock(&self.queued).push(samples.len());
    }
    fn stop(&self) {
        self.stops.fetch_add(1, Ordering::SeqCst);
        lock(&self.queued).clear();
    }
    fn wait_idle(&self) -> BoxFuture<'_, ()> {
        if self.hang_when_waiting {
            Box::pin(std::future::pending())
        } else {
            Box::pin(async {})
        }
    }
    fn cue(&self, cue: Cue) {
        lock(&self.cues).push(cue);
    }
}

/// Synthesises `text.len() * samples_per_char` samples at 1 kHz (so a sentence of N characters
/// lasts N * `samples_per_char` ms), and remembers every text it was asked for.
#[derive(Default)]
pub struct LenTts {
    pub fail_on: Option<&'static str>,
    pub calls: Mutex<Vec<String>>,
    pub rate: u32,
    pub samples_per_char: usize,
}

impl LenTts {
    /// One sample per character at 24 kHz.
    pub fn new(fail_on: Option<&'static str>) -> Arc<Self> {
        Arc::new(Self {
            fail_on,
            calls: Mutex::new(Vec::new()),
            rate: 24_000,
            samples_per_char: 1,
        })
    }

    /// 1 kHz audio with `samples_per_char` samples per character: a sentence of N characters
    /// lasts N * `samples_per_char` milliseconds.
    pub fn scaled(samples_per_char: usize) -> Arc<Self> {
        Arc::new(Self {
            fail_on: None,
            calls: Mutex::new(Vec::new()),
            rate: 1000,
            samples_per_char,
        })
    }

    /// Every sentence lasts `secs` seconds, whatever its text.
    pub fn seconds_per_sentence(secs: usize) -> Arc<SecondsTts> {
        Arc::new(SecondsTts(secs))
    }
}

impl TextToSpeech for LenTts {
    fn synthesize(&self, text: &str) -> Result<Speech, TtsError> {
        lock(&self.calls).push(text.to_owned());
        if self.fail_on.is_some_and(|f| text.contains(f)) {
            return Err(TtsError::Synthesis("boom".into()));
        }
        Ok(Speech {
            samples: vec![0.1; text.len() * self.samples_per_char],
            sample_rate: self.rate,
        })
    }
}

/// Every sentence is `.0` seconds long.
pub struct SecondsTts(pub usize);

impl TextToSpeech for SecondsTts {
    fn synthesize(&self, _text: &str) -> Result<Speech, TtsError> {
        Ok(Speech {
            samples: vec![0.1; self.0 * 1000],
            sample_rate: 1000,
        })
    }
}

/// Streams the scripted responses in order, one per model call.
pub struct ScriptedProvider {
    rounds: Mutex<VecDeque<Vec<StreamEvent>>>,
}

impl ScriptedProvider {
    pub fn text(deltas: &[&str]) -> Arc<Self> {
        Self::rounds(vec![reply(deltas)])
    }

    pub fn rounds(rounds: Vec<Vec<StreamEvent>>) -> Arc<Self> {
        Arc::new(Self {
            rounds: Mutex::new(rounds.into()),
        })
    }
}

impl LlmProvider for ScriptedProvider {
    fn stream(&self, _request: ChatRequest) -> BoxFuture<'_, Result<EventStream, LlmError>> {
        let events = lock(&self.rounds).pop_front().unwrap_or_default();
        Box::pin(async move { Ok(futures::stream::iter(events.into_iter().map(Ok)).boxed()) })
    }
    fn id(&self) -> &str {
        "scripted"
    }
}

/// A model reply made of text deltas.
pub fn reply(deltas: &[&str]) -> Vec<StreamEvent> {
    let mut events: Vec<StreamEvent> = deltas
        .iter()
        .map(|d| StreamEvent::TextDelta((*d).to_owned()))
        .collect();
    events.push(StreamEvent::Done {
        stop_reason: StopReason::EndTurn,
        usage: Usage::default(),
    });
    events
}

/// A model reply that says `preamble` and then calls the `weather` tool.
pub fn tool_round(preamble: &[&str]) -> Vec<StreamEvent> {
    let mut events: Vec<StreamEvent> = preamble
        .iter()
        .map(|d| StreamEvent::TextDelta((*d).to_owned()))
        .collect();
    events.push(StreamEvent::ToolStart {
        id: "t1".into(),
        name: "weather".into(),
    });
    events.push(StreamEvent::ToolCall {
        id: "t1".into(),
        name: "weather".into(),
        input: json!({}),
    });
    events.push(StreamEvent::Done {
        stop_reason: StopReason::ToolUse,
        usage: Usage::default(),
    });
    events
}

/// A tool with a spoken hint that takes `.0` to run.
pub struct WeatherTool(pub Duration);

#[async_trait]
impl Tool for WeatherTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "weather".into(),
            description: "weather".into(),
            input_schema: json!({"type": "object", "properties": {}}),
        }
    }
    fn spoken_hint(&self, _input: &Value) -> Option<String> {
        Some("Checking the weather.".into())
    }
    async fn call(&self, _input: Value, _ctx: &ToolContext) -> Result<String, AgentError> {
        tokio::time::sleep(self.0).await;
        Ok("sunny, 24 degrees".into())
    }
}

/// An agent on the scripted provider, with the weather tool (taking this long) when asked.
pub fn agent_with(provider: Arc<ScriptedProvider>, tool_time: Option<Duration>) -> Agent {
    let mut tools = ToolRegistry::new();
    if let Some(time) = tool_time {
        tools.register(Arc::new(WeatherTool(time)));
    }
    Agent::new(Arc::new(Config::default()), provider, tools, None, None)
}

/// A model reply that says `preamble` and then calls `stage_it` with the description `desc`.
pub fn stage_round(preamble: &[&str], desc: &str) -> Vec<StreamEvent> {
    let mut events: Vec<StreamEvent> = preamble
        .iter()
        .map(|d| StreamEvent::TextDelta((*d).to_owned()))
        .collect();
    events.push(StreamEvent::ToolCall {
        id: "s1".into(),
        name: "stage_it".into(),
        input: json!({"desc": desc}),
    });
    events.push(StreamEvent::Done {
        stop_reason: StopReason::ToolUse,
        usage: Usage::default(),
    });
    events
}

/// A tool that stages an action described by its `desc` argument; running it bumps the counter.
pub struct StageTool(pub Arc<AtomicUsize>);

#[async_trait]
impl Tool for StageTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "stage_it".into(),
            description: "stages an action".into(),
            input_schema: json!({"type": "object"}),
        }
    }
    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let desc = input["desc"].as_str().unwrap_or("Do it").to_owned();
        let ran = Arc::clone(&self.0);
        ctx.stage(emily_agent::PendingAction::new(
            "stage_it",
            desc,
            move |_| async move {
                ran.fetch_add(1, Ordering::SeqCst);
                Ok("did it".to_owned())
            },
        ))
    }
}

/// An agent on the scripted provider with the staging tool; the counter says how often a
/// confirmed action ran.
pub fn staging_agent(provider: Arc<ScriptedProvider>) -> (Agent, Arc<AtomicUsize>) {
    let ran = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(StageTool(Arc::clone(&ran))));
    let agent = Agent::new(Arc::new(Config::default()), provider, tools, None, None);
    (agent, ran)
}
