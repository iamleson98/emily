//! VieNeu-TTS: a Vietnamese voice served by a local Python sidecar.
//!
//! VieNeu is a Python package (ONNX on CPU, ~1.5 GB resident), so Javis runs it as a small HTTP
//! server (`scripts/vieneu_server.py`) in a private venv:
//!
//! * [`VieneuSidecar`] owns the child process: it starts it lazily in a background thread,
//!   waits for `/health`, restarts it after a crash (with backoff), stops it after a period of
//!   inactivity and kills it when dropped.
//! * [`VieneuTts`] is the [`TextToSpeech`] backend. It **never waits for the sidecar to
//!   start**: while it is loading or down it returns [`TtsError::Unavailable`], which
//!   [`RoutedTts`](crate::RoutedTts) answers by speaking with the macOS voice instead.

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use javis_core::config::VieneuConfig;

use crate::error::TtsError;
use crate::{Speech, TextToSpeech};

/// How long the first start may take (model load, plus a download on the very first run).
pub const STARTUP_TIMEOUT: Duration = Duration::from_secs(90);
/// The sidecar rejects longer inputs; longer text is split first.
const MAX_INPUT_CHARS: usize = 1000;
/// Per-request limit: a long paragraph takes a few seconds on CPU.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// How often the idle monitor looks at the clock.
const MONITOR_TICK: Duration = Duration::from_secs(20);
const HEALTH_POLL: Duration = Duration::from_millis(250);
const SCRIPT_NAME: &str = "vieneu_server.py";

// ---------------------------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------------------------

/// Decode little-endian signed 16-bit mono PCM into `f32` samples in -1..1.
pub(crate) fn decode_pcm_s16le(bytes: &[u8]) -> Result<Vec<f32>, TtsError> {
    if !bytes.len().is_multiple_of(2) {
        return Err(TtsError::Audio(format!(
            "PCM body has an odd length ({} bytes)",
            bytes.len()
        )));
    }
    Ok(bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| f32::from(i16::from_le_bytes(*b)) / 32768.0)
        .collect())
}

/// Decides when an idle sidecar should be stopped. Pure: the caller supplies the clock.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IdlePolicy {
    /// `None` = never shut down.
    idle: Option<Duration>,
    last_used: Instant,
}

impl IdlePolicy {
    pub(crate) fn new(idle_mins: u32, now: Instant) -> Self {
        Self {
            idle: (idle_mins > 0).then(|| Duration::from_secs(u64::from(idle_mins) * 60)),
            last_used: now,
        }
    }

    pub(crate) fn touch(&mut self, now: Instant) {
        self.last_used = now;
    }

    pub(crate) fn should_shutdown(&self, now: Instant) -> bool {
        self.idle
            .is_some_and(|idle| now.saturating_duration_since(self.last_used) >= idle)
    }
}

/// Restart delays after consecutive failures: 2 s, 4 s, 8 s ... capped at 2 minutes.
pub(crate) fn backoff_delay(failures: u32) -> Duration {
    let secs = 2u64.saturating_mul(1u64 << failures.saturating_sub(1).min(6));
    Duration::from_secs(secs.min(120))
}

/// Where `vieneu_server.py` lives: the configured path, else next to the app bundle's binary
/// (`Javis.app/Contents/Resources`), else the repository's `scripts/` (development builds).
/// Returns the first candidate that exists.
pub(crate) fn resolve_script(configured: &str, exe: Option<&Path>, repo: &Path) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if !configured.trim().is_empty() {
        candidates.push(javis_core::paths::expand_tilde(configured.trim()));
    } else {
        if let Some(contents) = exe.and_then(Path::parent).and_then(Path::parent) {
            candidates.push(contents.join("Resources").join(SCRIPT_NAME));
        }
        if let Some(dir) = exe.and_then(Path::parent) {
            candidates.push(dir.join(SCRIPT_NAME));
        }
        candidates.push(repo.join("scripts").join(SCRIPT_NAME));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Split `text` into pieces of at most `max` characters, at whitespace where possible.
pub(crate) fn split_for_server(text: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text.trim();
    while rest.chars().count() > max {
        let cut = rest.char_indices().nth(max).map_or(rest.len(), |(i, _)| i);
        let split = rest[..cut]
            .rfind(char::is_whitespace)
            .filter(|&i| i > 0)
            .unwrap_or(cut);
        out.push(rest[..split].trim().to_owned());
        rest = rest[split..].trim_start();
    }
    if !rest.is_empty() {
        out.push(rest.to_owned());
    }
    out
}

// ---------------------------------------------------------------------------------------------
// The sidecar process
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Stopped,
    Starting,
    Ready,
}

struct State {
    phase: Phase,
    child: Option<Child>,
    idle: IdlePolicy,
    failures: u32,
    /// No new start before this instant (backoff after a failure).
    retry_at: Option<Instant>,
    last_error: Option<String>,
}

struct Inner {
    python: PathBuf,
    script: Option<PathBuf>,
    port: u16,
    startup_timeout: Duration,
    log_path: Option<PathBuf>,
    client: reqwest::blocking::Client,
    state: Mutex<State>,
    /// Wakes the idle monitor early on shutdown.
    wake: Condvar,
}

/// Manages the VieNeu sidecar process. Cheap to clone-share through an `Arc`; nothing is
/// started until [`ensure_started`](Self::ensure_started) (or a synthesis) asks for it.
pub struct VieneuSidecar {
    inner: Arc<Inner>,
}

impl VieneuSidecar {
    /// Build from `[tts.vieneu]`. Does not start anything.
    pub fn new(cfg: &VieneuConfig) -> Self {
        let exe = std::env::current_exe().ok();
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let log_path = javis_core::paths::log_dir()
            .ok()
            .map(|d| d.join("vieneu.log"));
        Self::with_parts(
            cfg,
            resolve_script(&cfg.script, exe.as_deref(), &repo),
            log_path,
            STARTUP_TIMEOUT,
        )
    }

    fn with_parts(
        cfg: &VieneuConfig,
        script: Option<PathBuf>,
        log_path: Option<PathBuf>,
        startup_timeout: Duration,
    ) -> Self {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .timeout(REQUEST_TIMEOUT)
            .no_proxy()
            .build()
            .unwrap_or_default();
        let inner = Arc::new(Inner {
            python: javis_core::paths::expand_tilde(&cfg.python),
            script,
            port: cfg.port,
            startup_timeout,
            log_path,
            client,
            state: Mutex::new(State {
                phase: Phase::Stopped,
                child: None,
                idle: IdlePolicy::new(cfg.idle_shutdown_mins, Instant::now()),
                failures: 0,
                retry_at: None,
                last_error: None,
            }),
            wake: Condvar::new(),
        });
        spawn_idle_monitor(Arc::downgrade(&inner));
        Self { inner }
    }

    /// The configured venv python and the sidecar script both exist.
    pub fn is_installed(&self) -> bool {
        self.inner.python.is_file() && self.inner.script.is_some()
    }

    /// Why VieNeu cannot run on this machine, if it cannot.
    pub fn install_problem(&self) -> Option<String> {
        if !self.inner.python.is_file() {
            return Some(format!(
                "VieNeu venv python not found at {}",
                self.inner.python.display()
            ));
        }
        if self.inner.script.is_none() {
            return Some(format!("{SCRIPT_NAME} not found (set tts.vieneu.script)"));
        }
        None
    }

    /// Is the sidecar up and answering (as far as we know)? Notices a crashed child.
    pub fn is_ready(&self) -> bool {
        let mut st = self.inner.lock();
        self.inner.reap_if_dead(&mut st);
        st.phase == Phase::Ready
    }

    /// Start the sidecar in the background unless it is running, starting, uninstalled or in
    /// its backoff period. Returns immediately.
    pub fn ensure_started(&self) {
        let mut st = self.inner.lock();
        self.inner.reap_if_dead(&mut st);
        if st.phase != Phase::Stopped || !self.is_installed() {
            return;
        }
        if st.retry_at.is_some_and(|t| Instant::now() < t) {
            return;
        }
        st.phase = Phase::Starting;
        st.idle.touch(Instant::now());
        drop(st);
        let weak = Arc::downgrade(&self.inner);
        let spawned = std::thread::Builder::new()
            .name("vieneu-start".into())
            .spawn(move || start_blocking(&weak));
        if let Err(e) = spawned {
            let mut st = self.inner.lock();
            self.inner
                .fail(&mut st, format!("could not start a thread: {e}"));
        }
    }

    /// Start (if needed) and wait until the sidecar answers `/health`. Used by `javis doctor`
    /// and `javis say`, never on the speaking path.
    pub fn wait_ready(&self, timeout: Duration) -> Result<(), TtsError> {
        if let Some(p) = self.install_problem() {
            return Err(TtsError::Unavailable(p));
        }
        let deadline = Instant::now() + timeout;
        loop {
            self.ensure_started();
            if self.is_ready() {
                return Ok(());
            }
            {
                let st = self.inner.lock();
                if st.phase == Phase::Stopped && st.retry_at.is_some_and(|t| t > Instant::now()) {
                    let why = st.last_error.clone().unwrap_or_default();
                    return Err(TtsError::Unavailable(format!(
                        "VieNeu failed to start: {why}"
                    )));
                }
            }
            if Instant::now() >= deadline {
                return Err(TtsError::Unavailable(format!(
                    "VieNeu did not become ready within {} s",
                    timeout.as_secs()
                )));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Voice names reported by `/health`.
    pub fn health_voices(&self) -> Result<Vec<String>, TtsError> {
        self.inner.health()
    }

    /// Record activity so the idle timer restarts.
    pub(crate) fn touch(&self) {
        self.inner.lock().idle.touch(Instant::now());
    }

    /// A request failed at the transport level: assume the sidecar is wedged or gone, stop it
    /// and let the backoff decide when to start a new one.
    pub(crate) fn report_failure(&self, why: &str) {
        let mut st = self.inner.lock();
        self.inner.fail(&mut st, why.to_owned());
    }

    pub(crate) fn client(&self) -> &reqwest::blocking::Client {
        &self.inner.client
    }

    pub(crate) fn speech_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1/audio/speech", self.inner.port)
    }

    /// Test hook: pretend a healthy child is running (the fake server plays its part).
    #[cfg(test)]
    pub(crate) fn assume_ready(&self) {
        self.inner.lock().phase = Phase::Ready;
    }

    /// Stop the child now (it restarts on next use).
    pub fn stop(&self) {
        let mut st = self.inner.lock();
        self.inner.kill_child(&mut st);
        st.phase = Phase::Stopped;
    }
}

impl std::fmt::Debug for VieneuSidecar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VieneuSidecar")
            .field("port", &self.inner.port)
            .finish_non_exhaustive()
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Ok(mut st) = self.state.lock()
            && let Some(mut child) = st.child.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn kill_child(&self, st: &mut State) {
        if let Some(mut child) = st.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// If the child exited behind our back, record a failure.
    fn reap_if_dead(&self, st: &mut State) {
        if st.phase == Phase::Stopped {
            return;
        }
        let exited = match st.child.as_mut() {
            Some(c) => c.try_wait().ok().flatten(),
            None => return, // starting thread has not stored it yet
        };
        if let Some(status) = exited {
            self.fail(st, format!("the VieNeu process exited ({status})"));
        }
    }

    /// Stop the child, count a failure and schedule the next allowed start.
    fn fail(&self, st: &mut State, why: String) {
        self.kill_child(st);
        st.failures = st.failures.saturating_add(1);
        let delay = backoff_delay(st.failures);
        tracing::warn!(error = why.as_str(), retry_in = ?delay, "VieNeu sidecar unavailable");
        st.last_error = Some(why);
        st.retry_at = Some(Instant::now() + delay);
        st.phase = Phase::Stopped;
    }

    fn health(&self) -> Result<Vec<String>, TtsError> {
        let url = format!("http://127.0.0.1:{}/health", self.port);
        let resp = self
            .client
            .get(url)
            .timeout(Duration::from_secs(2))
            .send()
            .map_err(|e| TtsError::Http(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(TtsError::Unavailable(format!("health: {}", resp.status())));
        }
        let body: serde_json::Value = resp.json().map_err(|e| TtsError::Http(e.to_string()))?;
        Ok(body["voices"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default())
    }

    fn spawn_child(&self) -> Result<Child, String> {
        let script = self.script.as_ref().ok_or("sidecar script not found")?;
        let mut cmd = Command::new(&self.python);
        cmd.arg(script)
            .args(["--port", &self.port.to_string()])
            .args(["--parent-pid", &std::process::id().to_string()])
            .stdin(Stdio::null());
        let log = self.log_path.as_ref().and_then(|p| {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            OpenOptions::new().create(true).append(true).open(p).ok()
        });
        match log {
            Some(file) => {
                let err = file.try_clone().map_err(|e| e.to_string())?;
                cmd.stdout(file).stderr(err);
            }
            None => {
                cmd.stdout(Stdio::null()).stderr(Stdio::null());
            }
        }
        cmd.spawn()
            .map_err(|e| format!("could not run {}: {e}", self.python.display()))
    }
}

/// Body of the background start thread: spawn, then poll `/health` until ready, the child dies
/// or the timeout passes.
fn start_blocking(weak: &Weak<Inner>) {
    let Some(inner) = weak.upgrade() else { return };
    let began = Instant::now();
    {
        let mut st = inner.lock();
        if st.phase != Phase::Starting {
            return;
        }
        match inner.spawn_child() {
            Ok(child) => st.child = Some(child),
            Err(e) => {
                inner.fail(&mut st, e);
                return;
            }
        }
    }
    let timeout = inner.startup_timeout;
    drop(inner);
    loop {
        std::thread::sleep(HEALTH_POLL);
        let Some(inner) = weak.upgrade() else { return };
        {
            let mut st = inner.lock();
            if st.phase != Phase::Starting {
                return; // stopped from outside
            }
            inner.reap_if_dead(&mut st);
            if st.phase != Phase::Starting {
                return;
            }
            if began.elapsed() > timeout {
                inner.fail(&mut st, format!("no /health after {} s", timeout.as_secs()));
                return;
            }
        }
        if inner.health().is_ok() {
            let mut st = inner.lock();
            if st.phase == Phase::Starting {
                st.phase = Phase::Ready;
                st.failures = 0;
                st.retry_at = None;
                st.last_error = None;
                st.idle.touch(Instant::now());
                tracing::info!(secs = began.elapsed().as_secs_f32(), "VieNeu sidecar ready");
            }
            return;
        }
    }
}

/// Stops an idle sidecar. Holds only a weak reference, so it ends with the manager.
fn spawn_idle_monitor(weak: Weak<Inner>) {
    let _ = std::thread::Builder::new()
        .name("vieneu-idle".into())
        .spawn(move || {
            loop {
                let Some(inner) = weak.upgrade() else { return };
                let guard = inner.lock();
                let (mut st, _) = inner
                    .wake
                    .wait_timeout(guard, MONITOR_TICK)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if st.phase == Phase::Ready && st.idle.should_shutdown(Instant::now()) {
                    tracing::info!("VieNeu sidecar idle; stopping it to free memory");
                    inner.kill_child(&mut st);
                    st.phase = Phase::Stopped;
                }
            }
        });
}

// ---------------------------------------------------------------------------------------------
// The TTS backend
// ---------------------------------------------------------------------------------------------

/// One VieNeu voice (`vieneu:Kim Thanh`) served by a shared [`VieneuSidecar`].
pub struct VieneuTts {
    sidecar: Arc<VieneuSidecar>,
    voice: String,
    speed: f32,
}

impl std::fmt::Debug for VieneuTts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VieneuTts")
            .field("voice", &self.voice)
            .finish_non_exhaustive()
    }
}

impl VieneuTts {
    /// `voice` is a short preset name such as `Kim Thanh` (empty = the server's default).
    pub fn new(sidecar: Arc<VieneuSidecar>, voice: impl Into<String>, speed: f32) -> Self {
        let speed = if speed.is_finite() {
            speed.clamp(0.8, 1.6)
        } else {
            javis_core::config::VIENEU_DEFAULT_SPEED
        };
        Self {
            sidecar,
            voice: voice.into(),
            speed,
        }
    }

    fn request(&self, text: &str) -> Result<Speech, TtsError> {
        let body = serde_json::json!({ "input": text, "voice": self.voice, "speed": self.speed });
        let resp = self
            .sidecar
            .client()
            .post(self.sidecar.speech_url())
            .json(&body)
            .send()
            .map_err(|e| {
                self.sidecar.report_failure(&format!("request failed: {e}"));
                TtsError::Unavailable(format!("VieNeu request failed: {e}"))
            })?;
        let status = resp.status();
        if !status.is_success() {
            let detail = resp.text().unwrap_or_default();
            return Err(if status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
                TtsError::Unavailable(format!("VieNeu not ready: {detail}"))
            } else {
                TtsError::Synthesis(format!("VieNeu returned {status}: {detail}"))
            });
        }
        let sample_rate = resp
            .headers()
            .get("x-sample-rate")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|&r| r > 0)
            .ok_or_else(|| TtsError::Audio("missing or invalid X-Sample-Rate header".into()))?;
        let bytes = resp.bytes().map_err(|e| TtsError::Http(e.to_string()))?;
        Ok(Speech {
            samples: decode_pcm_s16le(&bytes)?,
            sample_rate,
        })
    }
}

impl TextToSpeech for VieneuTts {
    fn synthesize(&self, text: &str) -> Result<Speech, TtsError> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(Speech {
                samples: Vec::new(),
                sample_rate: 24_000,
            });
        }
        if !self.sidecar.is_ready() {
            self.sidecar.ensure_started();
            return Err(TtsError::Unavailable(
                self.sidecar
                    .install_problem()
                    .unwrap_or_else(|| "VieNeu is starting".into()),
            ));
        }
        self.sidecar.touch();
        let parts = split_for_server(text, MAX_INPUT_CHARS)
            .iter()
            .map(|piece| self.request(piece))
            .collect::<Result<Vec<_>, _>>()?;
        self.sidecar.touch();
        Ok(crate::mix::concat(parts))
    }

    fn warm(&self) {
        self.sidecar.ensure_started();
    }

    fn await_ready(&self, timeout: Duration) -> bool {
        self.sidecar.wait_ready(timeout).is_ok()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn decodes_little_endian_pcm() {
        let pcm = [0x00, 0x00, 0xFF, 0x7F, 0x00, 0x80, 0x00, 0x40];
        let s = decode_pcm_s16le(&pcm).unwrap();
        assert_eq!(s.len(), 4);
        assert_eq!(s[0], 0.0);
        assert!((s[1] - 32767.0 / 32768.0).abs() < 1e-6);
        assert_eq!(s[2], -1.0);
        assert_eq!(s[3], 0.5);
        assert!(decode_pcm_s16le(&[]).unwrap().is_empty());
        assert!(matches!(
            decode_pcm_s16le(&[1, 2, 3]),
            Err(TtsError::Audio(_))
        ));
    }

    #[test]
    fn idle_policy_shuts_down_after_the_limit() {
        let t0 = Instant::now();
        let mut p = IdlePolicy::new(15, t0);
        assert!(!p.should_shutdown(t0 + Duration::from_secs(14 * 60 + 59)));
        assert!(p.should_shutdown(t0 + Duration::from_secs(15 * 60)));
        p.touch(t0 + Duration::from_secs(14 * 60));
        assert!(!p.should_shutdown(t0 + Duration::from_secs(20 * 60)));
        assert!(p.should_shutdown(t0 + Duration::from_secs(29 * 60)));
        // A clock that went backwards must not shut down.
        assert!(!p.should_shutdown(t0));
    }

    #[test]
    fn idle_zero_means_never() {
        let t0 = Instant::now();
        let p = IdlePolicy::new(0, t0);
        assert!(!p.should_shutdown(t0 + Duration::from_secs(10 * 24 * 3600)));
    }

    #[test]
    fn backoff_grows_and_caps() {
        let secs: Vec<u64> = (1..=9).map(|n| backoff_delay(n).as_secs()).collect();
        assert_eq!(secs, [2, 4, 8, 16, 32, 64, 120, 120, 120]);
        assert_eq!(backoff_delay(0).as_secs(), 2);
        assert_eq!(backoff_delay(u32::MAX).as_secs(), 120);
    }

    #[test]
    fn splits_long_text_at_whitespace() {
        let text = "một hai ba bốn năm sáu bảy tám chín mười";
        let parts = split_for_server(text, 12);
        assert!(parts.iter().all(|p| p.chars().count() <= 12), "{parts:?}");
        assert_eq!(parts.join(" "), text);
        assert_eq!(split_for_server("ngắn", 100), ["ngắn"]);
        assert!(split_for_server("  ", 10).is_empty());
        // No whitespace at all: hard cut on a char boundary.
        let hard = split_for_server(&"ế".repeat(25), 10);
        assert_eq!(
            hard.iter().map(|p| p.chars().count()).collect::<Vec<_>>(),
            [10, 10, 5]
        );
    }

    #[test]
    fn script_resolution_order() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Javis.app/Contents");
        std::fs::create_dir_all(app.join("MacOS")).unwrap();
        std::fs::create_dir_all(app.join("Resources")).unwrap();
        let exe = app.join("MacOS/javis");
        let bundled = app.join("Resources").join(SCRIPT_NAME);
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("scripts")).unwrap();
        let dev = repo.join("scripts").join(SCRIPT_NAME);

        assert_eq!(resolve_script("", Some(&exe), &repo), None);
        std::fs::write(&dev, "").unwrap();
        assert_eq!(resolve_script("", Some(&exe), &repo), Some(dev.clone()));
        std::fs::write(&bundled, "").unwrap();
        assert_eq!(resolve_script("", Some(&exe), &repo), Some(bundled));
        let custom = dir.path().join("custom.py");
        std::fs::write(&custom, "").unwrap();
        assert_eq!(
            resolve_script(custom.to_str().unwrap(), Some(&exe), &repo),
            Some(custom)
        );
        // A configured path that does not exist is not silently replaced.
        assert_eq!(resolve_script("/no/such.py", Some(&exe), &repo), None);
    }

    /// A one-connection-at-a-time fake sidecar answering every request with `reply`.
    fn fake_server(reply: Vec<u8>) -> (u16, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf);
                let _ = sock.write_all(&reply);
            }
        });
        (port, handle)
    }

    fn http_reply(rate: &str, pcm: &[u8]) -> Vec<u8> {
        let mut r = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: audio/L16\r\nx-sample-rate: {rate}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            pcm.len()
        )
        .into_bytes();
        r.extend_from_slice(pcm);
        r
    }

    /// A sidecar manager that believes the fake server is its ready child.
    pub(crate) fn ready_sidecar(port: u16) -> Arc<VieneuSidecar> {
        let cfg = VieneuConfig {
            port,
            ..VieneuConfig::default()
        };
        let sc = VieneuSidecar::with_parts(&cfg, None, None, Duration::from_secs(1));
        sc.assume_ready();
        Arc::new(sc)
    }

    #[test]
    fn synthesizes_from_the_server_response() {
        let pcm: Vec<u8> = [0i16, 16384, -16384]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let (port, server) = fake_server(http_reply("24000", &pcm));
        let tts = VieneuTts::new(ready_sidecar(port), "Kim Thanh", 1.0);
        let speech = tts.synthesize("Xin chào").unwrap();
        assert_eq!(speech.sample_rate, 24_000);
        assert_eq!(speech.samples, [0.0, 0.5, -0.5]);
        server.join().unwrap();
    }

    #[test]
    fn missing_sample_rate_header_is_an_error() {
        let (port, server) = fake_server(http_reply("0", &[0, 0]));
        let tts = VieneuTts::new(ready_sidecar(port), "Kim Thanh", 1.0);
        assert!(matches!(tts.synthesize("a"), Err(TtsError::Audio(_))));
        server.join().unwrap();
    }

    #[test]
    fn empty_text_is_empty_speech_without_a_sidecar() {
        let sc = Arc::new(VieneuSidecar::with_parts(
            &VieneuConfig::default(),
            None,
            None,
            Duration::from_secs(1),
        ));
        let tts = VieneuTts::new(sc, "Kim Thanh", 1.0);
        assert!(tts.synthesize("  ").unwrap().samples.is_empty());
    }

    #[test]
    fn not_installed_is_unavailable_immediately_and_never_blocks() {
        let cfg = VieneuConfig {
            python: "/nonexistent/python".into(),
            ..VieneuConfig::default()
        };
        let sc = Arc::new(VieneuSidecar::with_parts(
            &cfg,
            None,
            None,
            Duration::from_secs(1),
        ));
        assert!(!sc.is_installed());
        let tts = VieneuTts::new(Arc::clone(&sc), "Kim Thanh", 1.0);
        let began = Instant::now();
        let err = tts.synthesize("Xin chào").unwrap_err();
        assert!(matches!(err, TtsError::Unavailable(_)), "{err}");
        assert!(began.elapsed() < Duration::from_secs(1));
        assert!(!tts.await_ready(Duration::from_millis(50)));
    }

    #[test]
    fn dead_server_is_reported_unavailable_and_stops_the_sidecar() {
        // Bind then drop to get a port nobody listens on.
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let sc = ready_sidecar(port);
        let tts = VieneuTts::new(Arc::clone(&sc), "Kim Thanh", 1.0);
        let err = tts.synthesize("Xin chào").unwrap_err();
        assert!(matches!(err, TtsError::Unavailable(_)), "{err}");
        assert!(!sc.is_ready(), "a transport failure must mark it down");
    }

    /// The real thing: needs the private venv and downloads/loads the model.
    /// `cargo test --release -p javis-tts -- --ignored --nocapture real_sidecar`
    #[test]
    #[ignore = "starts the real VieNeu sidecar (needs the venv; ~25 s startup, 1.5 GB RAM)"]
    fn real_sidecar_speaks_vietnamese() {
        let sc = Arc::new(VieneuSidecar::new(&VieneuConfig {
            port: 8772,
            ..VieneuConfig::default()
        }));
        if let Some(p) = sc.install_problem() {
            panic!("{p}");
        }
        let tts = VieneuTts::new(Arc::clone(&sc), "Kim Thanh", 1.0);
        let text = "Xin chào, tôi là Javis.";

        // While the sidecar loads, synthesis must fail fast instead of blocking.
        let t = Instant::now();
        assert!(matches!(
            tts.synthesize(text),
            Err(TtsError::Unavailable(_))
        ));
        println!("fast-fail while starting: {} ms", t.elapsed().as_millis());

        let t = Instant::now();
        sc.wait_ready(Duration::from_secs(120)).unwrap();
        println!("sidecar startup: {:.1} s", t.elapsed().as_secs_f32());
        let voices = sc.health_voices().unwrap();
        assert!(voices.iter().any(|v| v == "Kim Thanh"), "{voices:?}");

        for label in ["first synth", "warm synth"] {
            let t = Instant::now();
            let speech = tts.synthesize(text).unwrap();
            let secs = speech.samples.len() as f32 / speech.sample_rate as f32;
            println!(
                "{label}: {} ms for {secs:.2} s of audio at {} Hz",
                t.elapsed().as_millis(),
                speech.sample_rate
            );
            assert!(secs > 1.0 && secs < 8.0);
            let peak = speech.samples.iter().fold(0f32, |m, s| m.max(s.abs()));
            assert!(peak > 0.05, "silent output");
        }
        sc.stop();
        assert!(!sc.is_ready());
    }
}
