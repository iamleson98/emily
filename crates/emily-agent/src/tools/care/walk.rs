//! Measuring folders the way Finder's "Get Info" does: the space they take on the disk (blocks
//! allocated), not the sum of file lengths. Links are never followed, and a walk can stay on
//! one volume. A folder macOS refuses to open is named, never guessed.

use std::collections::HashSet;
use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use tokio_util::sync::CancellationToken;

/// When a walk must stop: a deadline and the user's cancel.
#[derive(Clone)]
pub struct Limit {
    /// The walk gives up at this time.
    pub deadline: Instant,
    /// The walk gives up when this fires.
    pub cancel: CancellationToken,
}

impl Limit {
    /// Whether the walk must stop now.
    pub fn hit(&self) -> bool {
        self.cancel.is_cancelled() || Instant::now() >= self.deadline
    }
}

/// What a walk found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Measured {
    /// Bytes allocated on the disk.
    pub bytes: u64,
    /// Folders that could not be opened.
    pub unreadable: Vec<PathBuf>,
    /// The walk stopped early: `bytes` is at least that much.
    pub partial: bool,
}

impl Measured {
    /// Add another measurement to this one.
    pub fn add(&mut self, other: Measured) {
        self.bytes += other.bytes;
        self.unreadable.extend(other.unreadable);
        self.partial |= other.partial;
    }
}

/// Bytes a file or folder takes on the disk.
pub fn allocated(meta: &Metadata) -> u64 {
    meta.blocks().saturating_mul(512)
}

/// Add up `path` and everything below it. Links count as themselves and are not entered. With
/// `volume` set (a device number), anything on another volume is left out.
pub fn measure(path: &Path, volume: Option<u64>, limit: &Limit) -> Measured {
    let mut out = Measured::default();
    if limit.hit() {
        out.partial = true;
        return out;
    }
    let Ok(meta) = path.symlink_metadata() else {
        return out;
    };
    out.bytes += allocated(&meta);
    if !meta.is_dir() {
        return out;
    }
    // A file with several hard links takes its space once.
    let mut linked: HashSet<(u64, u64)> = HashSet::new();
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                out.unreadable.push(dir);
                continue;
            }
        };
        for entry in entries.flatten() {
            if limit.hit() {
                out.partial = true;
                return out;
            }
            let Ok(meta) = entry.path().symlink_metadata() else {
                continue;
            };
            if volume.is_some_and(|v| meta.dev() != v) {
                continue;
            }
            if meta.nlink() > 1 && !meta.is_dir() && !linked.insert((meta.dev(), meta.ino())) {
                continue;
            }
            out.bytes += allocated(&meta);
            if meta.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    out
}

/// [`measure`] for several paths at once (a few threads), in the same order.
pub fn measure_many(paths: &[PathBuf], volume: Option<u64>, limit: &Limit) -> Vec<Measured> {
    let next = AtomicUsize::new(0);
    let slots: Vec<Mutex<Measured>> = paths.iter().map(|_| Mutex::default()).collect();
    std::thread::scope(|scope| {
        for _ in 0..paths.len().min(4) {
            scope.spawn(|| {
                loop {
                    let at = next.fetch_add(1, Ordering::Relaxed);
                    let Some(path) = paths.get(at) else { break };
                    let found = measure(path, volume, limit);
                    *slots[at].lock().unwrap_or_else(PoisonError::into_inner) = found;
                }
            });
        }
    });
    slots
        .into_iter()
        .map(|m| m.into_inner().unwrap_or_else(PoisonError::into_inner))
        .collect()
}

/// The volume (device number) of a path.
pub fn volume_of(path: &Path) -> Option<u64> {
    path.symlink_metadata().ok().map(|m| m.dev())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use std::os::unix::fs::symlink;
    use std::time::Duration;

    fn limit() -> Limit {
        Limit {
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: CancellationToken::new(),
        }
    }

    #[test]
    fn a_folder_is_added_up_without_following_links() {
        let tmp = TempDir::new("care-walk");
        let root = tmp.path().canonicalize().unwrap();
        let dir = root.join("d");
        std::fs::create_dir_all(dir.join("inner")).unwrap();
        std::fs::write(dir.join("a.bin"), vec![1u8; 300_000]).unwrap();
        std::fs::write(dir.join("inner/b.bin"), vec![1u8; 300_000]).unwrap();
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("big.bin"), vec![1u8; 5_000_000]).unwrap();
        symlink(&outside, dir.join("link")).unwrap();
        let got = measure(&dir, None, &limit());
        assert!(!got.partial && got.unreadable.is_empty());
        // Two files of about 300 kilobytes; the linked 5 megabytes are not counted.
        assert!(got.bytes >= 600_000, "{}", got.bytes);
        assert!(got.bytes < 1_000_000, "{}", got.bytes);
    }

    #[test]
    fn a_file_with_two_names_takes_its_space_once() {
        let tmp = TempDir::new("care-walk-links");
        let root = tmp.path().canonicalize().unwrap();
        let dir = root.join("d");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.bin"), vec![1u8; 500_000]).unwrap();
        let single = measure(&dir, None, &limit()).bytes;
        std::fs::hard_link(dir.join("a.bin"), dir.join("b.bin")).unwrap();
        std::fs::hard_link(dir.join("a.bin"), dir.join("c.bin")).unwrap();
        // Two more names, no more space.
        assert_eq!(measure(&dir, None, &limit()).bytes, single);
    }

    #[test]
    fn a_folder_that_cannot_be_opened_is_named() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new("care-walk-locked");
        let root = tmp.path().canonicalize().unwrap();
        let locked = root.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("x"), "1").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let got = measure(&root, None, &limit());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(got.unreadable, vec![locked]);
    }

    #[test]
    fn a_cancelled_or_late_walk_says_it_is_partial() {
        let tmp = TempDir::new("care-walk-cancel");
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("a"), "1").unwrap();
        let cancelled = limit();
        cancelled.cancel.cancel();
        assert!(measure(&root, None, &cancelled).partial);
        let late = Limit {
            deadline: Instant::now(),
            cancel: CancellationToken::new(),
        };
        assert!(measure(&root, None, &late).partial);
    }
}
