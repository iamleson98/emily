//! A small Chrome DevTools Protocol client: JSON messages over one local WebSocket.
//!
//! Commands get a number and wait for the reply with the same number; everything else the
//! browser sends is an event, handed to whoever subscribed. Only `ws://127.0.0.1` is ever
//! used, so there is no TLS and no extra features of the WebSocket crate.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

/// Largest message accepted from the browser.
const MAX_MESSAGE: usize = 256 * 1024 * 1024;
/// Events kept for a slow subscriber before it misses some.
const EVENT_BUFFER: usize = 1024;

/// Why a command failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CdpError {
    /// The connection is closed (the browser quit or crashed).
    Closed,
    /// No answer in time.
    Timeout(String),
    /// The browser answered with an error.
    Remote {
        /// The protocol's error code.
        code: i64,
        /// The protocol's message.
        message: String,
    },
    /// Something that is not the protocol came back.
    Protocol(String),
}

impl std::fmt::Display for CdpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => write!(f, "the browser window was closed"),
            Self::Timeout(m) => write!(f, "the browser did not answer ({m})"),
            Self::Remote { message, .. } => write!(f, "the browser refused: {message}"),
            Self::Protocol(m) => write!(f, "unexpected answer from the browser: {m}"),
        }
    }
}

/// One event from the browser.
#[derive(Debug, Clone)]
pub(crate) struct CdpEvent {
    /// `Page.frameNavigated`.
    pub method: String,
    /// The event's data.
    pub params: Value,
    /// The tab it belongs to (flat protocol); `None` for browser-wide events.
    pub session: Option<String>,
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, CdpError>>>>>;

/// A connection to one browser.
pub(crate) struct CdpClient {
    out: mpsc::UnboundedSender<String>,
    pending: Pending,
    next: AtomicU64,
    events: broadcast::Sender<CdpEvent>,
    closed: Arc<AtomicBool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for CdpClient {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

fn fail_all(pending: &Pending, closed: &AtomicBool) {
    closed.store(true, Ordering::SeqCst);
    let all: Vec<_> = pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain()
        .collect();
    for (_, tx) in all {
        let _ = tx.send(Err(CdpError::Closed));
    }
}

impl CdpClient {
    /// Connect to `ws://127.0.0.1:<port>/...` (the address the browser wrote in
    /// `DevToolsActivePort`).
    pub(crate) async fn connect(url: &str) -> Result<Self, CdpError> {
        let rest = url
            .strip_prefix("ws://")
            .ok_or_else(|| CdpError::Protocol("not a ws:// address".into()))?;
        let authority = rest.split('/').next().unwrap_or("");
        // Never a remote machine: the browser's debugging port is local only.
        let local = authority.starts_with("127.0.0.1:") || authority.starts_with("localhost:");
        if !local {
            return Err(CdpError::Protocol(
                "the debugging address is not local".into(),
            ));
        }
        let stream = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::TcpStream::connect(authority),
        )
        .await
        .map_err(|_| CdpError::Timeout("connect".into()))?
        .map_err(|e| CdpError::Protocol(format!("connect: {e}")))?;
        // A big page must not end the session: allow messages far above the library's default.
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let (ws, _) = tokio_tungstenite::client_async_with_config(url, stream, Some(config))
            .await
            .map_err(|e| CdpError::Protocol(format!("handshake: {e}")))?;
        let (mut sink, mut source) = ws.split();
        let (out, mut out_rx) = mpsc::unbounded_channel::<String>();
        let pending: Pending = Arc::default();
        let (events, _) = broadcast::channel(EVENT_BUFFER);
        let closed = Arc::new(AtomicBool::new(false));

        let writer = {
            let (pending, closed) = (Arc::clone(&pending), Arc::clone(&closed));
            tokio::spawn(async move {
                while let Some(text) = out_rx.recv().await {
                    if sink.send(Message::text(text)).await.is_err() {
                        break;
                    }
                }
                fail_all(&pending, &closed);
            })
        };
        let reader = {
            let (pending, closed, events) =
                (Arc::clone(&pending), Arc::clone(&closed), events.clone());
            tokio::spawn(async move {
                while let Some(Ok(msg)) = source.next().await {
                    let Message::Text(text) = msg else {
                        if matches!(msg, Message::Close(_)) {
                            break;
                        }
                        continue;
                    };
                    let Ok(v) = serde_json::from_str::<Value>(text.as_str()) else {
                        continue;
                    };
                    if let Some(id) = v.get("id").and_then(Value::as_u64) {
                        let tx = pending
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&id);
                        if let Some(tx) = tx {
                            let _ = tx.send(reply_of(&v));
                        }
                    } else if let Some(method) = v.get("method").and_then(Value::as_str) {
                        // Nobody listening is fine.
                        let _ = events.send(CdpEvent {
                            method: method.to_owned(),
                            params: v.get("params").cloned().unwrap_or(Value::Null),
                            session: v
                                .get("sessionId")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                        });
                    }
                }
                fail_all(&pending, &closed);
            })
        };
        Ok(Self {
            out,
            pending,
            next: AtomicU64::new(1),
            events,
            closed,
            tasks: vec![writer, reader],
        })
    }

    /// Whether the connection has ended.
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Listen to the events from now on. Subscribe before sending the command that causes them.
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.events.subscribe()
    }

    /// Send a command (to the tab `session`, when given) and wait for its answer.
    pub(crate) async fn call(
        &self,
        method: &str,
        params: Value,
        session: Option<&str>,
        timeout: Duration,
    ) -> Result<Value, CdpError> {
        if self.is_closed() {
            return Err(CdpError::Closed);
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        let mut msg = json!({"id": id, "method": method, "params": params});
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        if self.out.send(msg.to_string()).is_err() {
            self.forget(id);
            return Err(CdpError::Closed);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => Err(CdpError::Closed),
            Err(_) => {
                self.forget(id);
                Err(CdpError::Timeout(method.to_owned()))
            }
        }
    }

    fn forget(&self, id: u64) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
    }
}

/// The result of a reply, or its error.
fn reply_of(v: &Value) -> Result<Value, CdpError> {
    if let Some(e) = v.get("error") {
        return Err(CdpError::Remote {
            code: e.get("code").and_then(Value::as_i64).unwrap_or(0),
            message: e
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("error")
                .to_owned(),
        });
    }
    Ok(v.get("result").cloned().unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::WebSocketStream;

    /// A fake browser: `script` gets the socket after the handshake.
    async fn fake_browser<F, Fut>(script: F) -> String
    where
        F: FnOnce(WebSocketStream<tokio::net::TcpStream>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            script(ws).await;
        });
        format!("ws://127.0.0.1:{port}/devtools/browser/x")
    }

    async fn next_json(ws: &mut WebSocketStream<tokio::net::TcpStream>) -> Value {
        loop {
            if let Message::Text(t) = ws.next().await.unwrap().unwrap() {
                return serde_json::from_str(t.as_str()).unwrap();
            }
        }
    }

    async fn send_json(ws: &mut WebSocketStream<tokio::net::TcpStream>, v: Value) {
        ws.send(Message::text(v.to_string())).await.unwrap();
    }

    #[tokio::test]
    async fn answers_are_matched_by_number_even_out_of_order() {
        let url = fake_browser(|mut ws| async move {
            let a = next_json(&mut ws).await;
            let b = next_json(&mut ws).await;
            // Answer the second command first.
            send_json(
                &mut ws,
                json!({"id": b["id"], "result": {"which": b["method"]}}),
            )
            .await;
            send_json(
                &mut ws,
                json!({"id": a["id"], "result": {"which": a["method"]}}),
            )
            .await;
            // Keep the socket open until the client is done.
            let _ = ws.next().await;
        })
        .await;
        let client = Arc::new(CdpClient::connect(&url).await.unwrap());
        let c1 = Arc::clone(&client);
        let first = tokio::spawn(async move {
            c1.call("A.one", json!({}), None, Duration::from_secs(5))
                .await
        });
        // Make sure the first command is sent before the second.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let second = client
            .call("B.two", json!({"x": 1}), None, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(second["which"], "B.two");
        assert_eq!(first.await.unwrap().unwrap()["which"], "A.one");
    }

    #[tokio::test]
    async fn the_tab_session_is_sent_and_events_are_delivered() {
        let url = fake_browser(|mut ws| async move {
            let m = next_json(&mut ws).await;
            assert_eq!(m["sessionId"], "S1");
            assert_eq!(m["params"]["url"], "https://example.com/");
            send_json(
                &mut ws,
                json!({"method": "Page.loadEventFired", "params": {"timestamp": 1}, "sessionId": "S1"}),
            )
            .await;
            send_json(&mut ws, json!({"id": m["id"], "result": {}})).await;
            let _ = ws.next().await;
        })
        .await;
        let client = CdpClient::connect(&url).await.unwrap();
        let mut events = client.subscribe();
        client
            .call(
                "Page.navigate",
                json!({"url": "https://example.com/"}),
                Some("S1"),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        let ev = events.recv().await.unwrap();
        assert_eq!(ev.method, "Page.loadEventFired");
        assert_eq!(ev.session.as_deref(), Some("S1"));
        assert_eq!(ev.params["timestamp"], 1);
    }

    #[tokio::test]
    async fn an_error_reply_is_an_error() {
        let url = fake_browser(|mut ws| async move {
            let m = next_json(&mut ws).await;
            send_json(
                &mut ws,
                json!({"id": m["id"], "error": {"code": -32000, "message": "Cannot find context"}}),
            )
            .await;
            let _ = ws.next().await;
        })
        .await;
        let client = CdpClient::connect(&url).await.unwrap();
        let err = client
            .call("Runtime.evaluate", json!({}), None, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            CdpError::Remote {
                code: -32000,
                message: "Cannot find context".into()
            }
        );
    }

    #[tokio::test]
    async fn no_answer_times_out_and_a_closed_socket_fails_waiting_commands() {
        let url = fake_browser(|mut ws| async move {
            // Read one command, never answer it, then hang up on the second.
            let _ = next_json(&mut ws).await;
            let _ = next_json(&mut ws).await;
            drop(ws);
        })
        .await;
        let client = Arc::new(CdpClient::connect(&url).await.unwrap());
        let err = client
            .call("Slow.call", json!({}), None, Duration::from_millis(100))
            .await
            .unwrap_err();
        assert!(matches!(err, CdpError::Timeout(_)), "{err:?}");
        let err = client
            .call("Gone.call", json!({}), None, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(err, CdpError::Closed);
        assert!(client.is_closed());
        // Later commands fail at once.
        assert_eq!(
            client
                .call("After.call", json!({}), None, Duration::from_secs(5))
                .await
                .unwrap_err(),
            CdpError::Closed
        );
    }

    #[tokio::test]
    async fn only_a_local_debugging_address_is_accepted() {
        for url in [
            "ws://example.com:9222/devtools/browser/x",
            "ws://10.0.0.5:9222/devtools/browser/x",
            "wss://127.0.0.1:9222/devtools/browser/x",
            "http://127.0.0.1:9222/",
        ] {
            assert!(
                matches!(
                    CdpClient::connect(url).await.map(|_| ()),
                    Err(CdpError::Protocol(_))
                ),
                "{url}"
            );
        }
    }

    #[tokio::test]
    async fn a_very_large_message_does_not_end_the_session() {
        let url = fake_browser(|mut ws| async move {
            // Above the library's own 64 MiB default.
            let big = "x".repeat(70 * 1024 * 1024);
            send_json(
                &mut ws,
                json!({"method": "Big.event", "params": {"data": big}}),
            )
            .await;
            let m = next_json(&mut ws).await;
            send_json(&mut ws, json!({"id": m["id"], "result": {"ok": true}})).await;
            let _ = ws.next().await;
        })
        .await;
        let client = CdpClient::connect(&url).await.unwrap();
        let mut events = client.subscribe();
        let ev = tokio::time::timeout(Duration::from_secs(30), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev.params["data"].as_str().unwrap().len(), 70 * 1024 * 1024);
        let r = client
            .call("After.big", json!({}), None, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(r["ok"], true);
        assert!(!client.is_closed());
    }
}
