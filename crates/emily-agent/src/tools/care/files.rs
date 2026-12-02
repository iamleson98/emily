//! Big files and duplicate files: reports only. Nothing here removes anything; the user can ask
//! for a file to be moved to the Trash with `delete_file`.
//!
//! Both walks skip links, other volumes, hidden folders and `~/Library` (the file tools cannot
//! reach those places, so a file there could not be removed from here anyway).

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fs::Metadata;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use super::walk::{Limit, allocated, volume_of};

/// Files at least this big are listed by `largest_files`.
pub(super) const BIG_FILE: u64 = 100_000_000;
/// How many are listed.
pub(super) const TOP_FILES: usize = 20;
/// Files at least this big are compared for `duplicates`.
pub(super) const DUPLICATE_MIN: u64 = 50_000_000;
/// Most candidates of one duplicates search.
const MAX_CANDIDATES: usize = 20_000;
/// Bytes hashed first, to tell files apart cheaply.
const HEAD_BYTES: usize = 1024 * 1024;

/// One big file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Big {
    pub path: PathBuf,
    /// Bytes on the disk.
    pub bytes: u64,
    /// When the file system last saw it opened.
    pub accessed: Option<SystemTime>,
}

/// What a walk found besides its results.
#[derive(Debug, Default)]
pub(super) struct Notes {
    pub unreadable: Vec<PathBuf>,
    /// The walk stopped early (time or cancel).
    pub partial: bool,
}

/// Visit every file below `root` that a report may name.
fn walk_files(
    root: &Path,
    home: &Path,
    limit: &Limit,
    notes: &mut Notes,
    mut visit: impl FnMut(&Path, &Metadata),
) {
    let volume = volume_of(root);
    let library = home.join("Library");
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            notes.unreadable.push(dir);
            continue;
        };
        for entry in entries.flatten() {
            if limit.hit() {
                notes.partial = true;
                return;
            }
            let path = entry.path();
            let Ok(meta) = path.symlink_metadata() else {
                continue;
            };
            if meta.file_type().is_symlink() || volume.is_some_and(|v| meta.dev() != v) {
                continue;
            }
            if meta.is_dir() {
                let hidden = entry.file_name().to_string_lossy().starts_with('.');
                if !hidden && path != library {
                    stack.push(path);
                }
            } else if meta.is_file() {
                visit(&path, &meta);
            }
        }
    }
}

/// The biggest files below `root`, largest first (at most [`TOP_FILES`], each at least
/// [`BIG_FILE`] on the disk).
pub(super) fn largest_files(
    root: &Path,
    home: &Path,
    min: u64,
    limit: &Limit,
) -> (Vec<Big>, Notes) {
    let mut notes = Notes::default();
    let mut heap: BinaryHeap<Reverse<(u64, PathBuf, Option<SystemTime>)>> = BinaryHeap::new();
    let mut linked: HashSet<(u64, u64)> = HashSet::new();
    walk_files(root, home, limit, &mut notes, |path, meta| {
        let bytes = allocated(meta);
        if bytes < min || (meta.nlink() > 1 && !linked.insert((meta.dev(), meta.ino()))) {
            return;
        }
        heap.push(Reverse((bytes, path.to_path_buf(), meta.accessed().ok())));
        if heap.len() > TOP_FILES {
            heap.pop();
        }
    });
    let mut rows: Vec<Big> = heap
        .into_iter()
        .map(|Reverse((bytes, path, accessed))| Big {
            path,
            bytes,
            accessed,
        })
        .collect();
    rows.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    (rows, notes)
}

/// Files with identical content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DuplicateGroup {
    /// Size of each copy.
    pub bytes: u64,
    pub paths: Vec<PathBuf>,
}

impl DuplicateGroup {
    /// What removing all but one copy would free.
    pub(super) fn wasted(&self) -> u64 {
        self.bytes * (self.paths.len() as u64 - 1)
    }
}

type Digest32 = [u8; 32];

/// SHA-256 of the first `limit_bytes` of a file (all of it with `None`). `None` when the file
/// cannot be read or the walk must stop.
fn hash_file(path: &Path, limit_bytes: Option<usize>, limit: &Limit) -> Option<Digest32> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut left = limit_bytes.unwrap_or(usize::MAX);
    while left > 0 {
        if limit.hit() {
            return None;
        }
        let want = buf.len().min(left);
        let n = file.read(&mut buf[..want]).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        left -= n;
    }
    Some(hasher.finalize().into())
}

/// Files of at least [`DUPLICATE_MIN`] bytes below `roots` whose content is identical: grouped by
/// size, then by a hash of the first megabyte, then by a hash of everything. Only groups proven
/// equal by the full hash are returned, largest waste first.
pub(super) fn duplicates(
    roots: &[PathBuf],
    home: &Path,
    min: u64,
    limit: &Limit,
) -> (Vec<DuplicateGroup>, Notes) {
    let mut notes = Notes::default();
    let mut by_size: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
    let mut count = 0usize;
    for root in roots {
        walk_files(root, home, limit, &mut notes, |path, meta| {
            if meta.len() < min || count >= MAX_CANDIDATES {
                return;
            }
            // Two names of one file are not two copies.
            if !seen_inodes.insert((meta.dev(), meta.ino())) {
                return;
            }
            count += 1;
            by_size
                .entry(meta.len())
                .or_default()
                .push(path.to_path_buf());
        });
    }
    let mut groups = Vec::new();
    'sizes: for (bytes, paths) in by_size.into_iter().filter(|(_, p)| p.len() > 1) {
        let mut by_head: HashMap<Digest32, Vec<PathBuf>> = HashMap::new();
        for path in paths {
            let Some(head) = hash_file(&path, Some(HEAD_BYTES), limit) else {
                if limit.hit() {
                    notes.partial = true;
                    break 'sizes;
                }
                continue;
            };
            by_head.entry(head).or_default().push(path);
        }
        for same_head in by_head.into_values().filter(|p| p.len() > 1) {
            let mut by_full: HashMap<Digest32, Vec<PathBuf>> = HashMap::new();
            for path in same_head {
                let Some(full) = hash_file(&path, None, limit) else {
                    if limit.hit() {
                        notes.partial = true;
                        break 'sizes;
                    }
                    continue;
                };
                by_full.entry(full).or_default().push(path);
            }
            for mut same in by_full.into_values().filter(|p| p.len() > 1) {
                same.sort();
                groups.push(DuplicateGroup { bytes, paths: same });
            }
        }
    }
    groups.sort_by(|a, b| {
        b.wasted()
            .cmp(&a.wasted())
            .then_with(|| a.paths.cmp(&b.paths))
    });
    (groups, notes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use std::os::unix::fs::symlink;
    use std::time::{Duration, Instant};

    fn limit() -> Limit {
        Limit {
            deadline: Instant::now() + Duration::from_secs(60),
            cancel: Default::default(),
        }
    }

    fn big(path: &Path, bytes: usize, fill: u8) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![fill; bytes]).unwrap();
    }

    #[test]
    fn the_largest_files_are_listed_largest_first_and_hidden_or_linked_places_are_skipped() {
        let tmp = TempDir::new("care-largest");
        let home = tmp.path().canonicalize().unwrap();
        big(&home.join("Movies/a.mov"), 2_000_000, 1);
        big(&home.join("Documents/b.bin"), 3_000_000, 2);
        big(&home.join("Documents/small.bin"), 100_000, 3);
        big(&home.join("Library/Caches/huge.bin"), 4_000_000, 4);
        big(&home.join(".hidden/huge.bin"), 4_000_000, 5);
        let outside = tmp.path().join("../care-largest-outside");
        let _ = std::fs::remove_dir_all(&outside);
        big(&outside.join("x.bin"), 4_000_000, 6);
        symlink(&outside, home.join("link")).unwrap();
        let (rows, notes) = largest_files(&home, &home, 1_500_000, &limit());
        let _ = std::fs::remove_dir_all(&outside);
        let names: Vec<String> = rows
            .iter()
            .map(|r| r.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["b.bin", "a.mov"], "{rows:?}");
        assert!(!notes.partial && notes.unreadable.is_empty());
    }

    #[test]
    fn a_file_with_two_names_is_listed_once() {
        let tmp = TempDir::new("care-largest-links");
        let home = tmp.path().canonicalize().unwrap();
        big(&home.join("a/x.bin"), 2_000_000, 1);
        std::fs::hard_link(home.join("a/x.bin"), home.join("a/y.bin")).unwrap();
        let (rows, _) = largest_files(&home, &home, 1_500_000, &limit());
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn duplicates_are_proven_by_content_not_by_size_or_name() {
        let tmp = TempDir::new("care-dups");
        let home = tmp.path().canonicalize().unwrap();
        let size = 3_000_000;
        big(&home.join("Downloads/a.iso"), size, 7);
        big(&home.join("Documents/copy of a.iso"), size, 7);
        // Same size, same first megabyte, different end: not a duplicate.
        let mut other = vec![7u8; size];
        other[size - 1] = 9;
        std::fs::create_dir_all(home.join("Desktop")).unwrap();
        std::fs::write(home.join("Desktop/almost.iso"), other).unwrap();
        // Same size, different start.
        big(&home.join("Desktop/different.iso"), size, 8);
        // Too small to look at.
        big(&home.join("Desktop/s1.bin"), 1000, 1);
        big(&home.join("Desktop/s2.bin"), 1000, 1);
        // Two names of one file.
        std::fs::hard_link(home.join("Downloads/a.iso"), home.join("Downloads/a2.iso")).unwrap();
        let roots = vec![
            home.join("Downloads"),
            home.join("Documents"),
            home.join("Desktop"),
        ];
        let (groups, notes) = duplicates(&roots, &home, 2_000_000, &limit());
        assert!(!notes.partial);
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(groups[0].paths.len(), 2);
        assert_eq!(groups[0].wasted(), size as u64);
        let names: Vec<String> = groups[0]
            .paths
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"copy of a.iso".to_owned()), "{names:?}");
    }
}
