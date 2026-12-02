//! Shared test helpers: temp dirs, a tool context and a scripted fake provider.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use emily_llm::{ChatRequest, EventStream, LlmError, LlmProvider, StreamEvent};
use futures::StreamExt;
use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use crate::tools::ToolContext;

/// A temp directory removed on drop.
pub(crate) struct TempDir(PathBuf);

impl TempDir {
    pub(crate) fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        // `EMILY_TEST_TMP` overrides the base: on Windows the system temp folder is inside
        // `~\AppData`, a protected place, so tests whose tools check the real home folder rules
        // (deep_work, task) need a base outside it. CI sets it.
        let base = std::env::var_os("EMILY_TEST_TMP")
            .filter(|b| !b.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join(format!(
            "emily-agent-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A tool context rooted at `workspace` with default config.
pub(crate) fn test_ctx(workspace: &Path) -> ToolContext {
    ToolContext {
        workspace: workspace.to_path_buf(),
        http: reqwest::Client::new(),
        config: Arc::new(emily_core::Config::default()),
        cancel: CancellationToken::new(),
        recent_history: Arc::new(Vec::new()),
        user_text: Arc::from(""),
        user_turn: 0,
        stt_confidence: None,
        progress: None,
        confirm: Some(Arc::new(crate::confirm::ConfirmRegistry::new())),
        taint: Arc::default(),
        prior_taint: Arc::default(),
        prior_private: false,
    }
}

/// `ctx` with trust mode (`agent.trust`) switched on or off.
pub(crate) fn with_trust(mut ctx: ToolContext, on: bool) -> ToolContext {
    let mut cfg = (*ctx.config).clone();
    cfg.agent.trust = on;
    ctx.config = Arc::new(cfg);
    ctx
}

/// One scripted model response.
pub(crate) struct Reply {
    pub events: Vec<Result<StreamEvent, LlmError>>,
    /// After yielding `events`, never finish (simulates a stalled stream).
    pub hang: bool,
}

impl Reply {
    pub(crate) fn ok(events: Vec<StreamEvent>) -> Self {
        Self {
            events: events.into_iter().map(Ok).collect(),
            hang: false,
        }
    }
    pub(crate) fn hanging(events: Vec<StreamEvent>) -> Self {
        Self {
            events: events.into_iter().map(Ok).collect(),
            hang: true,
        }
    }
}

type Responder = dyn Fn(usize, &ChatRequest) -> Reply + Send + Sync;

/// A provider that answers from a closure and records every request.
pub(crate) struct ScriptedProvider {
    responder: Box<Responder>,
    pub requests: Mutex<Vec<ChatRequest>>,
}

impl ScriptedProvider {
    pub(crate) fn new(
        f: impl Fn(usize, &ChatRequest) -> Reply + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            responder: Box::new(f),
            requests: Mutex::new(Vec::new()),
        })
    }

    /// Replies popped in order; panics (in the stream call) when exhausted.
    pub(crate) fn sequence(replies: Vec<Reply>) -> Arc<Self> {
        let queue = Mutex::new(replies.into_iter().map(Some).collect::<VecDeque<_>>());
        Self::new(move |_, _| {
            queue
                .lock()
                .expect("script lock")
                .pop_front()
                .flatten()
                .expect("scripted provider ran out of replies")
        })
    }

    pub(crate) fn requests(&self) -> Vec<ChatRequest> {
        self.requests.lock().expect("requests lock").clone()
    }
}

impl LlmProvider for ScriptedProvider {
    fn stream(&self, request: ChatRequest) -> BoxFuture<'_, Result<EventStream, LlmError>> {
        let n = {
            let mut reqs = self.requests.lock().expect("requests lock");
            reqs.push(request.clone());
            reqs.len() - 1
        };
        let reply = (self.responder)(n, &request);
        Box::pin(async move {
            let head = futures::stream::iter(reply.events);
            let stream: EventStream = if reply.hang {
                head.chain(futures::stream::pending()).boxed()
            } else {
                head.boxed()
            };
            Ok(stream)
        })
    }

    fn id(&self) -> &str {
        "scripted"
    }
}
