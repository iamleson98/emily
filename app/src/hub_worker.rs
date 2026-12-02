//! One background thread for the microphone hub's blocking setters.
//!
//! `MicHub::set_device` and `MicHub::set_avoid_bluetooth` may reopen the input stream, and a
//! stuck CoreAudio can make that take seconds. Called on the async loop they would freeze it.
//! Here they run on a single thread in the order they were submitted, so a change of device
//! and a change of the Bluetooth policy can never overtake each other.

use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, Sender, channel};

type Job = Box<dyn FnOnce() + Send + 'static>;

static WORKER: OnceLock<Option<Sender<Job>>> = OnceLock::new();

fn sender() -> Option<&'static Sender<Job>> {
    WORKER
        .get_or_init(|| {
            let (tx, rx) = channel::<Job>();
            std::thread::Builder::new()
                .name("emily-hub".into())
                .spawn(move || {
                    while let Ok(job) = rx.recv() {
                        job();
                    }
                })
                .ok()
                .map(|_| tx)
        })
        .as_ref()
}

/// Queue `job` behind the earlier ones and return a receiver that gets `()` when it has run
/// (it disconnects if the job never runs). If the thread cannot be started the job runs here,
/// so a change is never lost.
pub(crate) fn submit(job: impl FnOnce() + Send + 'static) -> Receiver<()> {
    let (done_tx, done_rx) = channel();
    let wrapped: Job = Box::new(move || {
        job();
        let _ = done_tx.send(());
    });
    match sender() {
        Some(tx) => {
            if let Err(e) = tx.send(wrapped) {
                (e.0)();
            }
        }
        None => wrapped(),
    }
    done_rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[test]
    fn jobs_run_off_the_caller_in_submission_order() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let caller = std::thread::current().id();
        let mut last = None;
        for i in 0..20 {
            let log = Arc::clone(&log);
            last = Some(submit(move || {
                let same = std::thread::current().id() == caller;
                log.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((i, same));
            }));
        }
        let Some(last) = last else { return };
        assert!(last.recv_timeout(Duration::from_secs(5)).is_ok());
        let log = log.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            log.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            (0..20).collect::<Vec<_>>()
        );
        assert!(
            log.iter().all(|(_, same)| !same),
            "ran on the caller's thread"
        );
    }

    #[test]
    fn an_empty_barrier_job_waits_for_the_jobs_before_it() {
        let ran = Arc::new(Mutex::new(false));
        let flag = Arc::clone(&ran);
        drop(submit(move || {
            std::thread::sleep(Duration::from_millis(200));
            *flag.lock().unwrap_or_else(|e| e.into_inner()) = true;
        }));
        let barrier = submit(|| ());
        assert!(barrier.recv_timeout(Duration::from_secs(5)).is_ok());
        assert!(
            *ran.lock().unwrap_or_else(|e| e.into_inner()),
            "barrier overtook a job"
        );
    }

    #[test]
    fn a_slow_job_does_not_block_the_caller() {
        let started = std::time::Instant::now();
        let ack = submit(|| std::thread::sleep(Duration::from_millis(300)));
        assert!(started.elapsed() < Duration::from_millis(100));
        assert!(ack.recv_timeout(Duration::from_secs(5)).is_ok());
    }
}
