//! One Emily at a time.
//!
//! Two copies would each put an icon in the menu bar and each open the microphone for the wake
//! word, which happens easily: `emily install` starts the app while an old copy is running, or
//! the bundle is double-clicked twice. The first copy holds an exclusive lock on a file in the
//! data directory for as long as it lives; the operating system releases it when the process
//! ends, however it ends, so a crash never leaves Emily locked out.
//!
//! The holder also writes its process id into the file, so that `emily install` can ask the
//! running copy to quit before it replaces the app (see [`stop_holder`]).

use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

/// How long `emily install` waits for the running copy to let go of the lock.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the lock is tried while waiting.
const STOP_POLL: Duration = Duration::from_millis(100);

/// Holds the lock; dropping it (or exiting) releases it.
#[derive(Debug)]
pub struct Instance {
    _file: File,
}

/// The outcome of trying to become the running instance.
#[derive(Debug)]
pub enum Claim {
    /// This process is the only Emily.
    Acquired(Instance),
    /// Another Emily holds the lock.
    AlreadyRunning,
}

/// Try to take the lock at `path` (created if needed, along with its folder). On success the
/// file holds this process's id.
pub fn claim(path: &Path) -> Result<Claim> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("could not open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => {
            // Best effort: a lock without a pid only means `emily install` cannot ask this copy
            // to quit.
            let write = file
                .set_len(0)
                .and_then(|()| file.write_all(format!("{}\n", std::process::id()).as_bytes()))
                .and_then(|()| file.flush());
            if let Err(e) = write {
                tracing::warn!("could not record the process id in {}: {e}", path.display());
            }
            // Windows locks are mandatory: nobody else can read the locked file, so the pid is
            // also written next to it.
            #[cfg(windows)]
            if let Err(e) = std::fs::write(pid_file(path), format!("{}\n", std::process::id())) {
                tracing::warn!("could not record the process id next to the lock: {e}");
            }
            Ok(Claim::Acquired(Instance { _file: file }))
        }
        Err(TryLockError::WouldBlock) => Ok(Claim::AlreadyRunning),
        Err(TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("could not lock {}", path.display()))
        }
    }
}

/// Where the lock file lives.
pub fn lock_path() -> Result<std::path::PathBuf> {
    Ok(emily_core::paths::data_dir()?.join("emily.lock"))
}

/// Where a copy started before the rename may hold its lock: `javis.lock` in the old data
/// folder and in the new one (a folder renamed under a running copy keeps the file open by its
/// old name), whatever `EMILY_DATA_DIR` says, plus the configured data folder.
pub fn legacy_lock_paths() -> Vec<std::path::PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(std::path::PathBuf::from);
    legacy_lock_paths_in(home.as_deref(), emily_core::paths::data_dir().ok())
}

/// [`legacy_lock_paths`] for a given home and configured data folder.
fn legacy_lock_paths_in(
    home: Option<&Path>,
    data_dir: Option<std::path::PathBuf>,
) -> Vec<std::path::PathBuf> {
    let mut paths: Vec<std::path::PathBuf> = Vec::new();
    if let Some(home) = home {
        paths.extend(emily_core::legacy::old_lock_files(home));
    }
    if let Some(dir) = data_dir {
        paths.push(dir.join(emily_core::legacy::OLD_LOCK_FILE));
    }
    let mut unique = Vec::new();
    for p in paths {
        if !unique.contains(&p) {
            unique.push(p);
        }
    }
    unique
}

/// Is any of the locks held by a running copy?
pub fn any_held(paths: &[std::path::PathBuf]) -> Result<bool> {
    for p in paths {
        if is_held(p)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Ask every holder of the `paths` locks to quit and wait for each (see [`stop_holder`]).
/// Returns the pids that quit.
pub fn stop_all(
    paths: &[std::path::PathBuf],
    timeout: Duration,
    terminate: impl Fn(u32) -> Result<()>,
) -> Result<Vec<u32>> {
    let mut quit = Vec::new();
    for p in paths {
        if let Stopped::Quit { pid } = stop_holder(p, timeout, &terminate)? {
            quit.push(pid);
        }
    }
    Ok(quit)
}

/// What to do about the migration from the old name, given a possibly running old copy.
#[derive(Debug, PartialEq, Eq)]
pub enum Upgrade {
    /// Nobody holds an old lock (or it was stopped): migrate the folders now.
    Migrate,
    /// An older copy is still running and was not stopped: leave its folders where they are.
    SkipRunning,
}

/// Decide whether to migrate. With `stop_old` (`install`, `run`) a running old copy is asked
/// to quit first; otherwise it is left alone and the migration is skipped this time.
pub fn plan_upgrade(
    paths: &[std::path::PathBuf],
    stop_old: bool,
    timeout: Duration,
    terminate: impl Fn(u32) -> Result<()>,
) -> Result<Upgrade> {
    if !any_held(paths)? {
        return Ok(Upgrade::Migrate);
    }
    if !stop_old {
        return Ok(Upgrade::SkipRunning);
    }
    stop_all(paths, timeout, terminate)?;
    Ok(Upgrade::Migrate)
}

/// The line printed when the migration is skipped because an older copy is running.
pub const OLD_STILL_RUNNING: &str =
    "An older Emily is still running; quit it or run `emily install` to finish the upgrade.";

/// Where the pid of the holder of the lock at `path` is read from: the lock file itself, except
/// on Windows, where a held lock file cannot be read (see [`claim`]) and a file next to it
/// holds the pid.
fn pid_file(path: &Path) -> std::path::PathBuf {
    if cfg!(windows) {
        path.with_extension("pid")
    } else {
        path.to_path_buf()
    }
}

/// The process id the lock holder recorded, if the file holds a plausible one.
pub fn read_pid(path: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(pid_file(path)).ok()?;
    let pid: u32 = text.trim().parse().ok()?;
    // 0 and 1 are never Emily (and `kill 0` would signal a whole process group).
    (pid > 1).then_some(pid)
}

/// What [`stop_holder`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    /// No Emily was running.
    NotRunning,
    /// The running Emily was asked to quit and has let go of the lock.
    Quit {
        /// Its process id.
        pid: u32,
    },
}

/// Ask the running Emily (the holder of the lock at `path`) to quit and wait up to `timeout`
/// until the lock is free.
///
/// `terminate` delivers the request for the pid (a SIGTERM; see [`sigterm`]). It is a
/// parameter so the waiting logic can be tested without killing anything. Fails when the lock
/// is held but no pid is recorded (an old copy of Emily), when the request cannot be
/// delivered, or when the holder is still there after `timeout`.
pub fn stop_holder(
    path: &Path,
    timeout: Duration,
    terminate: impl Fn(u32) -> Result<()>,
) -> Result<Stopped> {
    if !is_held(path)? {
        return Ok(Stopped::NotRunning);
    }
    let Some(pid) = read_pid(path) else {
        bail!(
            "Emily is running but did not record its process id (an old version). Quit it from the menu bar, then run `emily install` again."
        );
    };
    if pid == std::process::id() {
        bail!("refusing to stop myself (pid {pid})");
    }
    terminate(pid).with_context(|| format!("could not ask Emily (pid {pid}) to quit"))?;
    let deadline = Instant::now() + timeout;
    loop {
        if !is_held(path)? {
            return Ok(Stopped::Quit { pid });
        }
        if Instant::now() >= deadline {
            bail!(
                "Emily (pid {pid}) did not quit within {} seconds. Quit it from the menu bar, then run `emily install` again.",
                timeout.as_secs()
            );
        }
        std::thread::sleep(STOP_POLL);
    }
}

/// Is the lock held by someone else? (Takes it for an instant to find out, without writing a
/// pid.)
pub fn is_held(path: &Path) -> Result<bool> {
    let Ok(file) = OpenOptions::new().read(true).write(true).open(path) else {
        // No lock file: nobody has ever run Emily here.
        return Ok(false);
    };
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("could not lock {}", path.display()))
        }
    }
}

/// Send SIGTERM to `pid` with `/bin/kill` (Emily shuts down gracefully on it, saving memories,
/// and exits with status 0).
#[cfg(unix)]
pub fn sigterm(pid: u32) -> Result<()> {
    let output = std::process::Command::new("/bin/kill")
        .args(["-TERM", &pid.to_string()])
        .output()
        .context("could not run /bin/kill")?;
    if !output.status.success() {
        bail!(
            "/bin/kill failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Ask `pid` to quit with `taskkill.exe` (found through `SystemRoot`, never through `PATH`).
/// Without `/F` it sends a close request, which a program without windows ignores; then the
/// process is ended with `/F`, the nearest thing Windows has to SIGTERM across processes.
#[cfg(windows)]
pub fn sigterm(pid: u32) -> Result<()> {
    use std::os::windows::process::CommandExt;
    // CREATE_NO_WINDOW: no console window flashes up.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let taskkill = std::path::PathBuf::from(root)
        .join("System32")
        .join("taskkill.exe");
    let run = |force: bool| -> Result<std::process::Output> {
        let mut cmd = std::process::Command::new(&taskkill);
        cmd.arg("/PID").arg(pid.to_string());
        if force {
            cmd.arg("/F");
        }
        cmd.creation_flags(CREATE_NO_WINDOW)
            .output()
            .with_context(|| format!("could not run {}", taskkill.display()))
    };
    let polite = run(false)?;
    if polite.status.success() {
        return Ok(());
    }
    let forced = run(true)?;
    if !forced.status.success() {
        bail!(
            "taskkill failed: {}",
            String::from_utf8_lossy(&forced.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_locks_are_looked_for_in_both_folders_whatever_the_data_dir_override() {
        let paths = legacy_lock_paths_in(
            Some(Path::new("/h")),
            Some(std::path::PathBuf::from("/custom")),
        );
        assert_eq!(paths.len(), 3);
        assert!(paths[0].ends_with("Application Support/javis/javis.lock"));
        assert!(paths[1].ends_with("Application Support/emily/javis.lock"));
        assert_eq!(paths[2], Path::new("/custom/javis.lock"));
        // The default folder is not listed twice.
        let same = legacy_lock_paths_in(
            Some(Path::new("/h")),
            Some(std::path::PathBuf::from(
                "/h/Library/Application Support/emily",
            )),
        );
        assert_eq!(same.len(), 2);
    }

    #[test]
    fn a_running_old_copy_is_stopped_for_install_and_run_and_skipped_otherwise() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("javis.lock");
        let paths = vec![dir.path().join("missing.lock"), path.clone()];
        let never = |_: u32| -> Result<()> { panic!("must not signal anybody") };
        assert_eq!(
            plan_upgrade(&paths[..1], false, Duration::from_millis(100), never).expect("plan"),
            Upgrade::Migrate
        );
        let fake = FakeEmily::start(&path, "424242\n");
        assert_eq!(
            plan_upgrade(&paths, false, Duration::from_millis(100), never).expect("plan"),
            Upgrade::SkipRunning
        );
        let asked = std::cell::Cell::new(0u32);
        let outcome = plan_upgrade(&paths, true, Duration::from_secs(5), |pid| {
            asked.set(pid);
            fake.quit_after(Duration::from_millis(100));
            Ok(())
        })
        .expect("plan");
        assert_eq!(outcome, Upgrade::Migrate);
        assert_eq!(asked.get(), 424_242);
        fake.finish();
    }

    #[test]
    fn the_second_copy_is_turned_away_until_the_first_is_gone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("emily.lock");
        let first = claim(&path).expect("claim");
        let Claim::Acquired(guard) = first else {
            panic!("the first claim must succeed");
        };
        assert!(matches!(
            claim(&path).expect("claim"),
            Claim::AlreadyRunning
        ));
        drop(guard);
        assert!(matches!(claim(&path).expect("claim"), Claim::Acquired(_)));
    }

    #[test]
    fn different_files_do_not_interfere() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = claim(&dir.path().join("a.lock")).expect("a");
        let b = claim(&dir.path().join("b.lock")).expect("b");
        assert!(matches!(a, Claim::Acquired(_)) && matches!(b, Claim::Acquired(_)));
    }

    #[test]
    fn the_holder_records_its_pid() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("emily.lock");
        assert_eq!(read_pid(&path), None, "no file");
        let Claim::Acquired(_guard) = claim(&path).expect("claim") else {
            panic!("first claim");
        };
        assert_eq!(read_pid(&path), Some(std::process::id()));
        // A failed second claim does not disturb it.
        assert!(matches!(
            claim(&path).expect("claim"),
            Claim::AlreadyRunning
        ));
        assert_eq!(read_pid(&path), Some(std::process::id()));
    }

    #[test]
    fn implausible_pids_are_not_believed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("emily.lock");
        for text in ["", "abc", "0", "1", "-5", "12 34", "99999999999999999999"] {
            std::fs::write(pid_file(&path), text).expect("write");
            assert_eq!(read_pid(&path), None, "{text:?}");
        }
        std::fs::write(pid_file(&path), " 4242\n").expect("write");
        assert_eq!(read_pid(&path), Some(4242));
    }

    #[test]
    fn a_shorter_pid_replaces_a_longer_one_completely() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("emily.lock");
        std::fs::write(&path, "1234567890\n").expect("write");
        let Claim::Acquired(_guard) = claim(&path).expect("claim") else {
            panic!("claim");
        };
        assert_eq!(read_pid(&path), Some(std::process::id()));
    }

    #[test]
    fn nothing_to_stop_when_emily_is_not_running() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("emily.lock");
        let never = |_: u32| -> Result<()> { panic!("must not signal anybody") };
        assert_eq!(
            stop_holder(&path, Duration::from_millis(200), never).expect("stop"),
            Stopped::NotRunning
        );
        // A stale lock file left by a crashed copy is not "running" either.
        std::fs::write(&path, "4242\n").expect("write");
        assert_eq!(
            stop_holder(&path, Duration::from_millis(200), never).expect("stop"),
            Stopped::NotRunning
        );
    }

    /// A "running Emily": a thread that holds the lock until it is told to let go (or 5 s pass).
    struct FakeEmily {
        release: std::sync::mpsc::Sender<()>,
        thread: std::thread::JoinHandle<()>,
    }

    impl FakeEmily {
        /// Running, with `pid` recorded in the lock file instead of this test's own (which
        /// `stop_holder` would refuse to signal).
        fn start(path: &Path, pid: &str) -> Self {
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
            let lock = path.to_path_buf();
            let thread = std::thread::spawn(move || {
                let Claim::Acquired(guard) = claim(&lock).expect("claim") else {
                    panic!("the fake must get the lock");
                };
                ready_tx.send(()).expect("ready");
                let _ = wait.recv_timeout(Duration::from_secs(5));
                drop(guard);
            });
            ready_rx.recv().expect("running");
            std::fs::write(pid_file(path), pid).expect("record a foreign pid");
            Self { release, thread }
        }

        /// What `terminate` does for it: shut down after `delay`.
        fn quit_after(&self, delay: Duration) {
            let release = self.release.clone();
            std::thread::spawn(move || {
                std::thread::sleep(delay);
                let _ = release.send(());
            });
        }

        fn finish(self) {
            let _ = self.release.send(());
            self.thread.join().expect("join");
        }
    }

    #[test]
    fn a_running_emily_is_asked_to_quit_and_waited_for() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("emily.lock");
        let fake = FakeEmily::start(&path, "424242\n");
        let started = Instant::now();
        let asked = std::cell::Cell::new(0u32);
        let outcome = stop_holder(&path, Duration::from_secs(5), |pid| {
            asked.set(pid);
            fake.quit_after(Duration::from_millis(400));
            Ok(())
        })
        .expect("stopped");
        assert_eq!(outcome, Stopped::Quit { pid: 424_242 });
        assert_eq!(asked.get(), 424_242, "the pid from the lock file");
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_millis(300) && waited < Duration::from_secs(4),
            "waited {waited:?} for the release"
        );
        fake.finish();
        // And now the lock is free for the new copy.
        assert!(matches!(claim(&path).expect("claim"), Claim::Acquired(_)));
    }

    #[test]
    fn a_holder_that_ignores_the_request_is_an_error_after_the_timeout_not_a_hang() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("emily.lock");
        let fake = FakeEmily::start(&path, "424242\n");
        let started = Instant::now();
        let err =
            stop_holder(&path, Duration::from_millis(400), |_| Ok(())).expect_err("times out");
        assert!(err.to_string().contains("did not quit"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(3));
        fake.finish();
    }

    #[test]
    fn this_process_is_never_signalled_and_a_lock_without_a_pid_asks_for_a_manual_quit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("emily.lock");
        let never = |_: u32| -> Result<()> { panic!("must not signal anybody") };
        let fake = FakeEmily::start(&path, &std::process::id().to_string());
        let err = stop_holder(&path, Duration::from_millis(100), never).expect_err("self");
        assert!(err.to_string().contains("refusing"), "{err:#}");

        // (On Windows the pid lives in the file next to the lock, which is what `read_pid` reads.)
        std::fs::write(pid_file(&path), "").expect("an old version recorded nothing");
        let err = stop_holder(&path, Duration::from_millis(100), never).expect_err("no pid");
        assert!(err.to_string().contains("menu bar"), "{err:#}");
        fake.finish();
    }

    #[test]
    fn a_signal_that_cannot_be_delivered_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("emily.lock");
        let fake = FakeEmily::start(&path, "424242\n");
        let err = stop_holder(&path, Duration::from_millis(100), |_| {
            bail!("no such process")
        })
        .expect_err("signal fails");
        assert!(format!("{err:#}").contains("no such process"), "{err:#}");
        fake.finish();
    }
}
