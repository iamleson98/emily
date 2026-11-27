//! A model that is loaded when it is needed and unloaded when it has not been used for a while.
//!
//! The speech models are hundreds of megabytes and only matter while a conversation is going on,
//! so the app keeps them in a [`LazyModel`]: [`LazyModel::get`] loads the model on the calling
//! (blocking) thread the first time and hands out a shared [`Lease`] while it is in use;
//! [`LazyModel::prewarm`] starts the same load in the background; a watcher thread drops the model
//! once `idle` has passed since the last use. Everything here is blocking and `std`-only, so it
//! works from `spawn_blocking`, from plain threads and from tests alike.
//!
//! Rules:
//! - Requests that arrive while a load is running wait for that load; nobody loads twice.
//! - A failed load is returned to everyone who was waiting for it and forgotten: the next
//!   request tries again (the caller decides how to report it).
//! - "Used" means a lease was taken or released. A model is never unloaded while a lease is out;
//!   the idle period starts again when the last lease is dropped.
//! - `idle == 0` never unloads.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

type Loader<T, E> = Box<dyn Fn() -> Result<T, E> + Send + Sync>;

enum Phase<T> {
    Unloaded,
    Loading,
    Loaded(Arc<T>),
}

struct State<T, E> {
    phase: Phase<T>,
    /// Leases currently handed out.
    leases: usize,
    last_used: Instant,
    /// Number of the load in progress or last started (waiters match their error to it).
    load_gen: u64,
    last_error: Option<(u64, Arc<E>)>,
    watcher_running: bool,
}

struct Shared<T, E> {
    name: &'static str,
    /// Idle period in milliseconds (0 = never unload); changeable at run time.
    idle_ms: AtomicU64,
    loader: Loader<T, E>,
    state: Mutex<State<T, E>>,
    changed: Condvar,
    closed: AtomicBool,
}

/// What a [`Lease`] needs from its owner, without the model's error type.
trait Releasable: Send + Sync {
    fn release(&self);
}

/// A model in use. Dereferences to the model; while any lease exists the model stays loaded.
pub struct Lease<T> {
    model: Arc<T>,
    owner: Arc<dyn Releasable>,
    waited: Duration,
}

impl<T> Lease<T> {
    /// How long [`LazyModel::get`] took to produce this lease: zero when the model was already
    /// loaded, otherwise the time spent loading it or waiting for another caller's load.
    pub fn waited(&self) -> Duration {
        self.waited
    }
}

impl<T> std::ops::Deref for Lease<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.model
    }
}

impl<T> Drop for Lease<T> {
    fn drop(&mut self) {
        self.owner.release();
    }
}

fn lock<S>(m: &Mutex<S>) -> MutexGuard<'_, S> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<T: Send + Sync + 'static, E: Send + Sync + 'static> Releasable for Shared<T, E> {
    fn release(&self) {
        let mut st = lock(&self.state);
        st.leases = st.leases.saturating_sub(1);
        st.last_used = Instant::now();
        drop(st);
        // The watcher may be waiting for the last lease.
        self.changed.notify_all();
    }
}

/// Puts the state back to `Unloaded` if the loader panics, so waiters are not stuck.
struct LoadGuard<'a, T, E> {
    shared: &'a Shared<T, E>,
    armed: bool,
}

impl<T, E> Drop for LoadGuard<'_, T, E> {
    fn drop(&mut self) {
        if self.armed {
            lock(&self.shared.state).phase = Phase::Unloaded;
            self.shared.changed.notify_all();
        }
    }
}

impl<T: Send + Sync + 'static, E: Send + Sync + 'static> Shared<T, E> {
    fn idle(&self) -> Duration {
        Duration::from_millis(self.idle_ms.load(Ordering::Relaxed))
    }

    fn lease(self: &Arc<Self>, st: &mut State<T, E>, model: &Arc<T>, waited: Duration) -> Lease<T> {
        st.leases += 1;
        st.last_used = Instant::now();
        Lease {
            model: Arc::clone(model),
            owner: Arc::clone(self) as Arc<dyn Releasable>,
            waited,
        }
    }

    fn get(self: &Arc<Self>) -> Result<Lease<T>, Arc<E>> {
        let started = Instant::now();
        let mut blocked = false;
        let mut st = lock(&self.state);
        loop {
            match &st.phase {
                Phase::Loaded(model) => {
                    let model = Arc::clone(model);
                    let waited = if blocked {
                        started.elapsed()
                    } else {
                        Duration::ZERO
                    };
                    return Ok(self.lease(&mut st, &model, waited));
                }
                Phase::Loading => {
                    blocked = true;
                    let generation = st.load_gen;
                    st = self
                        .changed
                        .wait(st)
                        .unwrap_or_else(PoisonError::into_inner);
                    if let Some((g, e)) = &st.last_error
                        && *g == generation
                    {
                        return Err(Arc::clone(e));
                    }
                }
                Phase::Unloaded => {
                    blocked = true;
                    st.phase = Phase::Loading;
                    st.load_gen += 1;
                    let generation = st.load_gen;
                    drop(st);
                    let mut guard = LoadGuard {
                        shared: self,
                        armed: true,
                    };
                    let load_started = Instant::now();
                    let result = (self.loader)();
                    guard.armed = false;
                    st = lock(&self.state);
                    match result {
                        Ok(model) => {
                            st.phase = Phase::Loaded(Arc::new(model));
                            st.last_used = Instant::now();
                            st.last_error = None;
                            tracing::info!(
                                model = self.name,
                                load_ms = load_started.elapsed().as_millis() as u64,
                                idle_unload_secs = self.idle().as_secs(),
                                "models loaded"
                            );
                            self.start_watcher(&mut st);
                            self.changed.notify_all();
                        }
                        Err(e) => {
                            let e = Arc::new(e);
                            st.phase = Phase::Unloaded;
                            st.last_error = Some((generation, Arc::clone(&e)));
                            self.changed.notify_all();
                            return Err(e);
                        }
                    }
                }
            }
        }
    }

    fn start_watcher(self: &Arc<Self>, st: &mut State<T, E>) {
        if self.idle().is_zero() || st.watcher_running {
            return;
        }
        st.watcher_running = true;
        let weak = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name(format!("unload-{}", self.name))
            .spawn(move || watch(&weak));
        if spawned.is_err() {
            st.watcher_running = false;
            tracing::warn!(model = self.name, "could not start the idle-unload timer");
        }
    }

    /// Drop the model if nothing uses it. Returns whether it was unloaded.
    fn unload_locked(&self, st: &mut State<T, E>, reason: &str) -> bool {
        if st.leases > 0 || !matches!(st.phase, Phase::Loaded(_)) {
            return false;
        }
        let started = Instant::now();
        let idle_for = st.last_used.elapsed();
        // Dropped here, under the lock: a request arriving meanwhile waits for the memory to
        // be freed instead of loading a second copy next to it.
        st.phase = Phase::Unloaded;
        tracing::info!(
            model = self.name,
            idle_ms = idle_for.as_millis() as u64,
            unload_ms = started.elapsed().as_millis() as u64,
            reason,
            "models unloaded"
        );
        true
    }
}

/// The idle-unload timer: sleeps until `last_used + idle`, drops the model if it is still
/// unused, and exits when the model is gone or the holder was dropped.
fn watch<T: Send + Sync + 'static, E: Send + Sync + 'static>(weak: &Weak<Shared<T, E>>) {
    loop {
        let Some(shared) = weak.upgrade() else { return };
        let mut st = lock(&shared.state);
        if shared.closed.load(Ordering::Relaxed)
            || shared.idle().is_zero()
            || !matches!(st.phase, Phase::Loaded(_))
        {
            st.watcher_running = false;
            return;
        }
        let wait = if st.leases > 0 {
            // In use: nothing to do until a lease is released.
            None
        } else {
            let deadline = st.last_used + shared.idle();
            let now = Instant::now();
            if now >= deadline {
                shared.unload_locked(&mut st, "idle");
                st.watcher_running = false;
                return;
            }
            Some(deadline - now)
        };
        // Release our strong reference while sleeping is not possible with a condvar on the
        // shared state; `LazyModel::drop` wakes us so the holder never lingers.
        let _guard = match wait {
            Some(d) => {
                shared
                    .changed
                    .wait_timeout(st, d)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
            None => shared
                .changed
                .wait(st)
                .unwrap_or_else(PoisonError::into_inner),
        };
    }
}

/// A lazily loaded, idle-unloaded model. See the module documentation.
pub struct LazyModel<T: Send + Sync + 'static, E: Send + Sync + 'static> {
    shared: Arc<Shared<T, E>>,
}

fn idle_millis(idle: Duration) -> u64 {
    u64::try_from(idle.as_millis()).unwrap_or(u64::MAX)
}

impl<T: Send + Sync + 'static, E: Send + Sync + 'static> LazyModel<T, E> {
    /// A holder that calls `loader` to produce the model (blocking, possibly on several threads
    /// one after another, never concurrently) and unloads it after `idle` without use. `name`
    /// appears in the logs.
    pub fn new(
        name: &'static str,
        idle: Duration,
        loader: impl Fn() -> Result<T, E> + Send + Sync + 'static,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                name,
                idle_ms: AtomicU64::new(idle_millis(idle)),
                loader: Box::new(loader),
                state: Mutex::new(State {
                    phase: Phase::Unloaded,
                    leases: 0,
                    last_used: Instant::now(),
                    load_gen: 0,
                    last_error: None,
                    watcher_running: false,
                }),
                changed: Condvar::new(),
                closed: AtomicBool::new(false),
            }),
        }
    }

    /// The model, loading it first if needed (blocking). Concurrent callers share one load.
    pub fn get(&self) -> Result<Lease<T>, Arc<E>> {
        self.shared.get()
    }

    /// Start loading in the background so a later [`LazyModel::get`] finds the model ready. If
    /// it is already loaded this just counts as a use (the idle timer starts over); if a load is
    /// running nothing is started. A failure is logged and retried by the next `get`.
    pub fn prewarm(&self) {
        {
            let mut st = lock(&self.shared.state);
            match st.phase {
                Phase::Loaded(_) => {
                    st.last_used = Instant::now();
                    return;
                }
                Phase::Loading => return,
                Phase::Unloaded => {}
            }
        }
        let shared = Arc::clone(&self.shared);
        let spawned = std::thread::Builder::new()
            .name(format!("load-{}", shared.name))
            .spawn(move || {
                if shared.get().is_err() {
                    tracing::warn!(model = shared.name, "background load failed");
                }
            });
        if let Err(e) = spawned {
            tracing::warn!(model = self.shared.name, "could not start loading: {e}");
        }
    }

    /// Change the idle period (zero: never unload). Takes effect for a model that is already
    /// loaded; the period is measured from its last use.
    pub fn set_idle(&self, idle: Duration) {
        self.shared
            .idle_ms
            .store(idle_millis(idle), Ordering::Relaxed);
        let mut st = lock(&self.shared.state);
        if matches!(st.phase, Phase::Loaded(_)) {
            self.shared.start_watcher(&mut st);
        }
        drop(st);
        self.shared.changed.notify_all();
    }

    /// Whether the model is in memory right now.
    pub fn is_loaded(&self) -> bool {
        matches!(lock(&self.shared.state).phase, Phase::Loaded(_))
    }

    /// Whether a load is running right now.
    pub fn is_loading(&self) -> bool {
        matches!(lock(&self.shared.state).phase, Phase::Loading)
    }

    /// Unload immediately unless the model is in use or not loaded. Returns whether it was
    /// unloaded.
    pub fn unload_now(&self) -> bool {
        let mut st = lock(&self.shared.state);
        self.shared.unload_locked(&mut st, "requested")
    }
}

impl<T: Send + Sync + 'static, E: Send + Sync + 'static> Drop for LazyModel<T, E> {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Relaxed);
        self.shared.changed.notify_all();
        // Leases still out keep their own reference to the model; the holder's is dropped now.
        let mut st = lock(&self.shared.state);
        if matches!(st.phase, Phase::Loaded(_)) {
            st.phase = Phase::Unloaded;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    const IDLE: Duration = Duration::from_millis(150);

    fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn counting(
        idle: Duration,
        load_time: Duration,
    ) -> (Arc<LazyModel<u32, String>>, Arc<AtomicUsize>) {
        let loads = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&loads);
        let model = LazyModel::new("test", idle, move || {
            std::thread::sleep(load_time);
            Ok(counter.fetch_add(1, Ordering::SeqCst) as u32 + 1)
        });
        (Arc::new(model), loads)
    }

    #[test]
    fn loads_on_first_get_and_shares_afterwards() {
        let (m, loads) = counting(Duration::ZERO, Duration::ZERO);
        assert!(!m.is_loaded());
        let a = m.get().unwrap();
        let b = m.get().unwrap();
        assert_eq!((*a, *b), (1, 1));
        assert_eq!(loads.load(Ordering::SeqCst), 1);
        assert!(m.is_loaded());
        assert_eq!(b.waited(), Duration::ZERO);
    }

    #[test]
    fn concurrent_gets_during_a_load_share_it() {
        let (m, loads) = counting(Duration::ZERO, Duration::from_millis(150));
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let m = Arc::clone(&m);
                std::thread::spawn(move || {
                    let lease = m.get().unwrap();
                    (*lease, lease.waited())
                })
            })
            .collect();
        for h in handles {
            let (value, waited) = h.join().unwrap();
            assert_eq!(value, 1);
            assert!(waited >= Duration::from_millis(50), "waited {waited:?}");
        }
        assert_eq!(loads.load(Ordering::SeqCst), 1, "one load for everybody");
    }

    #[test]
    fn prewarm_loads_in_the_background_and_get_waits_for_it() {
        let (m, loads) = counting(Duration::ZERO, Duration::from_millis(150));
        m.prewarm();
        m.prewarm();
        wait_until("the load to start", || m.is_loading() || m.is_loaded());
        let lease = m.get().unwrap();
        assert_eq!(*lease, 1);
        assert_eq!(loads.load(Ordering::SeqCst), 1);
        assert!(lease.waited() > Duration::ZERO);
    }

    #[test]
    fn unloads_after_the_idle_period_and_loads_again_on_use() {
        let (m, loads) = counting(IDLE, Duration::ZERO);
        drop(m.get().unwrap());
        assert!(m.is_loaded());
        wait_until("the idle unload", || !m.is_loaded());
        assert_eq!(*m.get().unwrap(), 2);
        assert_eq!(loads.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn use_resets_the_idle_timer() {
        let (m, loads) = counting(IDLE, Duration::ZERO);
        drop(m.get().unwrap());
        // Keep using it for longer than one idle period, each time just before it would expire.
        for _ in 0..4 {
            std::thread::sleep(IDLE / 2);
            assert!(m.is_loaded(), "unloaded while in regular use");
            drop(m.get().unwrap());
        }
        assert_eq!(loads.load(Ordering::SeqCst), 1);
        wait_until("the idle unload", || !m.is_loaded());
    }

    #[test]
    fn prewarm_of_a_loaded_model_counts_as_use() {
        let (m, loads) = counting(IDLE, Duration::ZERO);
        drop(m.get().unwrap());
        for _ in 0..4 {
            std::thread::sleep(IDLE / 2);
            m.prewarm();
            assert!(m.is_loaded());
        }
        assert_eq!(loads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn unload_is_deferred_while_a_lease_is_out() {
        let (m, _) = counting(Duration::from_millis(60), Duration::ZERO);
        let lease = m.get().unwrap();
        std::thread::sleep(Duration::from_millis(250));
        assert!(m.is_loaded(), "unloaded under a lease");
        assert!(!m.unload_now());
        assert_eq!(*lease, 1);
        drop(lease);
        // The idle period restarts when the lease ends.
        assert!(m.is_loaded());
        wait_until("the deferred unload", || !m.is_loaded());
    }

    #[test]
    fn a_failed_load_is_reported_to_waiters_and_retried_next_time() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);
        let m = Arc::new(LazyModel::new("flaky", Duration::ZERO, move || {
            std::thread::sleep(Duration::from_millis(100));
            match counter.fetch_add(1, Ordering::SeqCst) {
                0 => Err("no luck".to_owned()),
                n => Ok(n),
            }
        }));
        let waiters: Vec<_> = (0..3)
            .map(|_| {
                let m = Arc::clone(&m);
                std::thread::spawn(move || m.get().map(|l| *l).map_err(|e| (*e).clone()))
            })
            .collect();
        for w in waiters {
            assert_eq!(w.join().unwrap(), Err("no luck".to_owned()));
        }
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "one attempt for all waiters"
        );
        assert!(!m.is_loaded());
        assert_eq!(*m.get().unwrap(), 1, "the next use retries");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_panicking_loader_does_not_wedge_the_holder() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let m = Arc::new(LazyModel::<u32, String>::new(
            "panicky",
            Duration::ZERO,
            move || {
                assert!(counter.fetch_add(1, Ordering::SeqCst) > 0, "boom");
                Ok(7)
            },
        ));
        let first = Arc::clone(&m);
        assert!(
            std::thread::spawn(move || first.get().map(|_| ()))
                .join()
                .is_err()
        );
        assert_eq!(*m.get().unwrap(), 7);
    }

    #[test]
    fn the_idle_period_can_be_changed_while_loaded() {
        let (m, _) = counting(Duration::ZERO, Duration::ZERO);
        drop(m.get().unwrap());
        std::thread::sleep(Duration::from_millis(100));
        assert!(m.is_loaded(), "zero never unloads");
        m.set_idle(Duration::from_millis(80));
        wait_until("the unload after enabling the timer", || !m.is_loaded());
        drop(m.get().unwrap());
        m.set_idle(Duration::ZERO);
        std::thread::sleep(Duration::from_millis(200));
        assert!(m.is_loaded(), "the timer was switched off");
    }

    #[test]
    fn never_unloads_with_a_zero_idle_time() {
        let (m, _) = counting(Duration::ZERO, Duration::ZERO);
        drop(m.get().unwrap());
        std::thread::sleep(Duration::from_millis(200));
        assert!(m.is_loaded());
        assert!(m.unload_now());
        assert!(!m.is_loaded());
    }

    #[test]
    fn dropping_the_holder_frees_the_model_even_if_a_lease_lives_on() {
        struct Tracked(Arc<AtomicUsize>);
        impl Drop for Tracked {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicUsize::new(0));
        let d = Arc::clone(&dropped);
        let m =
            LazyModel::<Tracked, String>::new("tracked", IDLE, move || Ok(Tracked(Arc::clone(&d))));
        let lease = m.get().unwrap();
        drop(m);
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            0,
            "the lease still holds it"
        );
        drop(lease);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }
}
