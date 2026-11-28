//! When the "only my voice" gate is loaded and unloaded.
//!
//! The speaker model costs about 130 MB, so it follows the other speech models: it is loaded
//! (in the background) when a conversation starts and there is a voice profile, loaded again
//! when the profile file changed, and dropped after the same idle period. This holds the
//! bookkeeping; the orchestrator does the loading and keeps the gate itself.

use std::time::SystemTime;

use emily_audio::VoiceGate;
use emily_core::Config;
use emily_voiceid::VoiceIdError;
use tokio::sync::watch;

/// How the slot looks at the profile and builds the gate. A seam so that tests never read the
/// user's real profile or load a model.
#[derive(Clone, Copy)]
pub struct Source {
    /// When the voice profile was last written (`None`: no profile).
    pub stamp: fn() -> Option<SystemTime>,
    /// Build the gate (slow: loads the model).
    pub load: fn(&Config) -> Result<Option<VoiceGate>, VoiceIdError>,
}

impl Source {
    /// The real profile and model.
    pub fn real() -> Self {
        Self {
            stamp: emily_voiceid::profile_modified,
            load: emily_voiceid::load_gate,
        }
    }

    /// No profile, ever.
    #[cfg(test)]
    pub fn none() -> Self {
        Self {
            stamp: || None,
            load: |_| Ok(None),
        }
    }
}

/// What a recording that is about to open can wait for: `Some(gate)` once the load finished
/// (the gate is `None` when it failed or there is nothing to load).
pub type Pending = watch::Receiver<Option<Option<VoiceGate>>>;

/// What to do at the start of a conversation.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// Whatever is loaded (or loading, or failed) is right for the profile as it is now.
    Keep,
    /// No gate: the setting is off or there is no profile.
    Drop,
    /// Load a gate; its result is reported with this id.
    Load(u64),
}

/// What a finished load means.
#[derive(Debug)]
pub enum Loaded {
    /// A newer load or an unload came in between: ignore it.
    Stale,
    /// Use this gate.
    Use(VoiceGate),
    /// There is nothing to gate with.
    Nothing,
    /// Loading failed (the reason is for the log).
    Failed(String),
}

pub struct VoiceSlot {
    pub source: Source,
    /// The profile's modification time the gate (or the load in progress) belongs to.
    stamp: Option<SystemTime>,
    load_id: u64,
    /// Bumped every time the models are used: an idle timer only acts if it did not change.
    used: u64,
    /// A load in progress.
    loading: Option<Pending>,
    /// The last load failed for this profile; it is not retried until the profile changes or
    /// the configuration is reloaded (it would only repeat the warning).
    failed: bool,
}

impl VoiceSlot {
    pub fn new(source: Source) -> Self {
        Self {
            source,
            stamp: None,
            load_id: 0,
            used: 0,
            loading: None,
            failed: false,
        }
    }

    /// A conversation starts (or goes on): is a gate needed, and is the one we have still right?
    /// `have_gate`: the orchestrator holds one now.
    pub fn on_use(&mut self, cfg: &Config, have_gate: bool) -> Plan {
        self.used += 1;
        let stamp = if cfg.audio.only_my_voice {
            (self.source.stamp)()
        } else {
            None
        };
        let Some(stamp) = stamp else {
            self.unload();
            return Plan::Drop;
        };
        let same = self.stamp == Some(stamp);
        if same && (have_gate || self.loading.is_some() || self.failed) {
            return Plan::Keep;
        }
        self.load_id += 1;
        self.stamp = Some(stamp);
        self.failed = false;
        Plan::Load(self.load_id)
    }

    /// The load `id` started; recordings that open meanwhile can wait on `pending`.
    pub fn set_loading(&mut self, pending: Pending) {
        self.loading = Some(pending);
    }

    /// A recording that opens now should wait for this, if a load is under way.
    pub fn pending(&self) -> Option<Pending> {
        self.loading.clone()
    }

    pub fn loaded(&mut self, id: u64, result: Result<Option<VoiceGate>, String>) -> Loaded {
        if id != self.load_id {
            return Loaded::Stale;
        }
        self.loading = None;
        match result {
            Ok(Some(gate)) => Loaded::Use(gate),
            Ok(None) => Loaded::Nothing,
            Err(e) => {
                self.failed = true;
                Loaded::Failed(e)
            }
        }
    }

    /// Forget everything: the next use loads afresh (the config was reloaded, or the models
    /// were unloaded).
    pub fn unload(&mut self) {
        self.stamp = None;
        self.load_id += 1;
        self.loading = None;
        self.failed = false;
    }

    /// The use counter an idle timer starts with.
    pub fn use_mark(&self) -> u64 {
        self.used
    }

    /// Has nothing used the models since the timer started?
    pub fn is_idle_since(&self, mark: u64) -> bool {
        self.used == mark
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use super::*;

    static STAMP: AtomicU64 = AtomicU64::new(0);

    fn stamp() -> Option<SystemTime> {
        match STAMP.load(Ordering::SeqCst) {
            0 => None,
            n => Some(SystemTime::UNIX_EPOCH + Duration::from_secs(n)),
        }
    }

    fn slot() -> VoiceSlot {
        VoiceSlot::new(Source {
            stamp,
            load: |_| Ok(None),
        })
    }

    fn cfg(on: bool) -> Config {
        let mut c = Config::default();
        c.audio.only_my_voice = on;
        c
    }

    /// The tests share the stamp, so they run in one.
    #[test]
    fn the_slot_follows_the_profile_and_the_idle_period() {
        let c = cfg(true);
        let mut s = slot();

        // No profile: nothing is loaded at all.
        STAMP.store(0, Ordering::SeqCst);
        assert_eq!(s.on_use(&c, false), Plan::Drop);

        // A profile appears: load once; while it loads (or is loaded) nothing starts again.
        STAMP.store(10, Ordering::SeqCst);
        let Plan::Load(id) = s.on_use(&c, false) else {
            panic!("should load");
        };
        let (_tx, rx) = watch::channel(None);
        s.set_loading(rx);
        assert!(s.pending().is_some());
        assert_eq!(s.on_use(&c, false), Plan::Keep);
        assert!(matches!(s.loaded(id, Ok(None)), Loaded::Nothing));
        assert!(s.pending().is_none());
        assert_eq!(s.on_use(&c, true), Plan::Keep);

        // The profile was rewritten (enrolled again): load again.
        STAMP.store(11, Ordering::SeqCst);
        let Plan::Load(id2) = s.on_use(&c, true) else {
            panic!("should reload");
        };
        assert_ne!(id, id2);
        // The older load, finishing late, is ignored.
        assert!(matches!(s.loaded(id, Ok(None)), Loaded::Stale));

        // A failed load is not retried for the same profile, but is for a changed one.
        assert!(matches!(
            s.loaded(id2, Err("model missing".into())),
            Loaded::Failed(_)
        ));
        assert_eq!(s.on_use(&c, false), Plan::Keep);
        STAMP.store(12, Ordering::SeqCst);
        assert!(matches!(s.on_use(&c, false), Plan::Load(_)));

        // Idle: a timer set before a use does not unload.
        let mark = s.use_mark();
        assert!(s.is_idle_since(mark));
        s.on_use(&c, true);
        assert!(!s.is_idle_since(mark));

        // Unloading (idle, or a config reload) makes the next use load afresh.
        s.unload();
        assert!(matches!(s.on_use(&c, false), Plan::Load(_)));

        // Setting switched off: dropped, nothing loaded.
        assert_eq!(s.on_use(&cfg(false), true), Plan::Drop);
    }
}
