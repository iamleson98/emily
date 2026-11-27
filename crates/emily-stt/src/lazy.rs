//! The recogniser as a lazily loaded, idle-unloaded model.
//!
//! The whisper model is about 600 MB resident and only matters while someone is talking, so the
//! app holds a [`LazyStt`] instead of a loaded [`WhisperStt`]: the first `transcribe` (or an
//! earlier [`SpeechToText::prewarm`], issued when a conversation starts) loads it, and it is
//! dropped again after `idle` without use. Loading takes a fraction of a second, which the
//! seconds the user spends speaking hide.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use emily_core::LazyModel;

use crate::{SpeechToText, SttError, TranscribeOptions, Transcript, WhisperStt};

/// A [`WhisperStt`] that loads on demand and unloads when idle.
pub struct LazyStt {
    model: LazyModel<WhisperStt, SttError>,
    path: PathBuf,
}

impl LazyStt {
    /// Prepare to load `model_path` on first use. Nothing is loaded now, but a missing file is
    /// reported now ([`SttError::ModelMissing`]) so start-up can say so. `idle` is how long the
    /// loaded model may go unused before it is dropped (zero: never).
    pub fn new(
        model_path: &Path,
        threads: u32,
        gpu: bool,
        idle: Duration,
    ) -> Result<Self, SttError> {
        Self::with_loader(model_path, idle, {
            let path = model_path.to_path_buf();
            move || WhisperStt::load(&path, threads, gpu)
        })
    }

    /// Like [`LazyStt::new`] with a custom loader (tests).
    pub fn with_loader(
        model_path: &Path,
        idle: Duration,
        loader: impl Fn() -> Result<WhisperStt, SttError> + Send + Sync + 'static,
    ) -> Result<Self, SttError> {
        if !model_path.is_file() {
            return Err(SttError::ModelMissing(model_path.to_path_buf()));
        }
        Ok(Self {
            model: LazyModel::new("stt", idle, loader),
            path: model_path.to_path_buf(),
        })
    }

    /// The holder, for inspection (is it loaded) and for unloading on demand.
    pub fn model(&self) -> &LazyModel<WhisperStt, SttError> {
        &self.model
    }

    /// Load now (blocking) if needed and return how long this call waited.
    pub fn load_now(&self) -> Result<Duration, SttError> {
        self.model
            .get()
            .map(|lease| lease.waited())
            .map_err(|e| self.error(&e))
    }

    /// An owned copy of a load error (the holder shares one between waiters).
    fn error(&self, e: &Arc<SttError>) -> SttError {
        match &**e {
            SttError::ModelMissing(p) => SttError::ModelMissing(p.clone()),
            SttError::Load { path, message } => SttError::Load {
                path: path.clone(),
                message: message.clone(),
            },
            other => SttError::Load {
                path: self.path.clone(),
                message: other.to_string(),
            },
        }
    }
}

impl SpeechToText for LazyStt {
    fn transcribe(
        &self,
        samples_16k: &[f32],
        opts: &TranscribeOptions,
    ) -> Result<Transcript, SttError> {
        if opts
            .cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
        {
            return Err(SttError::Cancelled);
        }
        let lease = self.model.get().map_err(|e| self.error(&e))?;
        let waited = lease.waited();
        if waited > Duration::from_millis(50) {
            tracing::info!(
                stt_load_wait_ms = waited.as_millis() as u64,
                "transcription waited for the speech model to load"
            );
        }
        lease.transcribe(samples_16k, opts)
    }

    fn prewarm(&self) {
        self.model.prewarm();
    }

    fn set_idle_unload(&self, idle: Duration) {
        self.model.set_idle(idle);
    }
}

/// Set once the first load of the process has run a silent clip through the model (shader
/// compilation and cold caches), so later loads skip it.
static FIRST_LOAD_DONE: AtomicBool = AtomicBool::new(false);

/// Whether this is the first model load of the process (returns true once).
pub fn first_load_of_process() -> bool {
    !FIRST_LOAD_DONE.swap(true, Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_file_is_reported_at_construction() {
        let dir = tempfile::tempdir().unwrap();
        let err = LazyStt::new(&dir.path().join("none.bin"), 0, false, Duration::ZERO)
            .err()
            .unwrap();
        assert!(matches!(err, SttError::ModelMissing(_)));
    }

    #[test]
    fn a_failing_load_surfaces_at_first_use_and_is_retried() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bad.bin");
        std::fs::write(&file, b"not a model").unwrap();
        let stt = LazyStt::new(&file, 1, false, Duration::ZERO).unwrap();
        assert!(!stt.model().is_loaded());
        let opts = TranscribeOptions::default();
        for _ in 0..2 {
            let err = stt.transcribe(&[0.0; 16_000], &opts).unwrap_err();
            assert!(matches!(err, SttError::Load { .. }), "{err}");
        }
    }

    #[test]
    fn an_already_cancelled_call_does_not_load() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bad.bin");
        std::fs::write(&file, b"x").unwrap();
        let stt = LazyStt::new(&file, 1, false, Duration::ZERO).unwrap();
        let opts = TranscribeOptions {
            cancel: Some(Arc::new(AtomicBool::new(true))),
            ..TranscribeOptions::default()
        };
        assert!(matches!(
            stt.transcribe(&[0.0; 16_000], &opts),
            Err(SttError::Cancelled)
        ));
    }
}
