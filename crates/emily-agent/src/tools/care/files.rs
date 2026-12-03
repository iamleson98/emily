//! Big files and duplicate files: reports only. Nothing here removes anything; the user can ask
//! for a file to be moved to the Trash with `delete_file`.
//!
//! Both walks skip links, other volumes, hidden folders and `~/Library` (the file tools cannot
//! reach those places, so a file there could not be removed from here anyway). On Windows they
//! skip `~\AppData` instead, and a file that is only in OneDrive's cloud is never opened.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fs::Metadata;
use std::io::Read;
#[cfg(target_os = "macos")]
use std::os::macos::fs::MetadataExt as MacMetadataExt;
#[cfg(unix)]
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
    /// The walk stopped early (time or cancel), or looked at fewer files than there were.
    pub partial: bool,
    /// Big files whose content is not on this Mac (iCloud Drive keeps them in the cloud):
    /// reading one would download it, so none was opened.
    pub not_local: usize,
}

/// `SF_DATALESS`: the file's content is not on this disk (`st_flags`).
#[cfg(target_os = "macos")]
const SF_DATALESS: u32 = 0x4000_0000;

#[cfg(target_os = "macos")]
fn flags_say_dataless(flags: u32) -> bool {
    flags & SF_DATALESS != 0
}

/// Whether a file's content is not on this Mac: it has the dataless flag, or it claims a size
/// but takes no space. Reading such a file could download it from iCloud. Decided from the
/// file's metadata alone.
#[cfg(target_os = "macos")]
pub(super) fn is_dataless(meta: &Metadata) -> bool {
    flags_say_dataless(meta.st_flags()) || (meta.blocks() == 0 && meta.len() > 0)
}

/// Whether a file's content is not on this computer (a OneDrive file that is online only).
/// Reading it would download it. Decided from the file's metadata alone.
#[cfg(windows)]
pub(super) fn is_dataless(meta: &Metadata) -> bool {
    super::meta::not_local(meta)
}

/// Whether `path` is one more name of a file already in `seen` (hard links): its space is
/// counted once. Windows asks for the file's id only here, for files big enough to list.
fn another_name(path: &Path, meta: &Metadata, seen: &mut HashSet<(u64, u64)>) -> bool {
    #[cfg(unix)]
    {
        let _ = path;
        meta.nlink() > 1 && !seen.insert((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        let _ = meta;
        super::meta_win::file_id(path)
            .is_some_and(|id| id.links > 1 && !seen.insert((id.volume, id.index)))
    }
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
    let library = home.join(if cfg!(windows) { "AppData" } else { "Library" });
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
            if meta.file_type().is_symlink()
                || volume.is_some_and(|v| super::meta::volume(&meta) != Some(v))
            {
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
        if bytes < min || another_name(path, meta, &mut linked) {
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
    duplicates_capped(roots, home, min, MAX_CANDIDATES, limit)
}

/// [`duplicates`] looking at no more than `max_candidates` files.
fn duplicates_capped(
    roots: &[PathBuf],
    home: &Path,
    min: u64,
    max_candidates: usize,
    limit: &Limit,
) -> (Vec<DuplicateGroup>, Notes) {
    let mut notes = Notes::default();
    let mut by_size: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
    let mut count = 0usize;
    let (mut not_local, mut capped) = (0usize, false);
    for root in roots {
        walk_files(root, home, limit, &mut notes, |path, meta| {
            if meta.len() < min {
                return;
            }
            // Never open what is not on this Mac: that would download it.
            if is_dataless(meta) {
                not_local += 1;
                return;
            }
            if count >= max_candidates {
                capped = true;
                return;
            }
            // Two names of one file are not two copies.
            if super::meta::file_key(path, meta).is_some_and(|key| !seen_inodes.insert(key)) {
                return;
            }
            count += 1;
            by_size
                .entry(meta.len())
                .or_default()
                .push(path.to_path_buf());
        });
    }
    notes.not_local = not_local;
    // Files beyond the limit were not compared: the answer is not complete.
    notes.partial |= capped;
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

#[cfg(all(test, target_os = "macos"))]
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
    fn a_file_whose_content_is_not_on_this_mac_is_never_opened_or_compared() {
        let tmp = TempDir::new("care-dups-cloud");
        let home = tmp.path().canonicalize().unwrap();
        let size = 3_000_000u64;
        // A real copy and a file that claims the same size but holds nothing (a sparse file has
        // no blocks, like an iCloud file that is only in the cloud).
        big(&home.join("Documents/real.iso"), size as usize, 4);
        let ghost = home.join("Documents/ghost.iso");
        std::fs::File::create(&ghost)
            .unwrap()
            .set_len(size)
            .unwrap();
        let meta = ghost.symlink_metadata().unwrap();
        assert!(
            is_dataless(&meta),
            "blocks {} len {}",
            meta.blocks(),
            meta.len()
        );
        assert!(!is_dataless(
            &home.join("Documents/real.iso").symlink_metadata().unwrap()
        ));
        let (groups, notes) = duplicates(&[home.join("Documents")], &home, 2_000_000, &limit());
        assert!(groups.is_empty(), "{groups:?}");
        assert_eq!(notes.not_local, 1);
        // An empty file is not "not local".
        std::fs::write(home.join("Documents/empty"), "").unwrap();
        assert!(!is_dataless(
            &home.join("Documents/empty").symlink_metadata().unwrap()
        ));
    }

    #[test]
    fn the_dataless_flag_is_recognised() {
        assert!(flags_say_dataless(0x4000_0000));
        assert!(flags_say_dataless(0x4000_0020));
        assert!(!flags_say_dataless(0x0000_0020));
        assert!(!flags_say_dataless(0));
    }

    #[test]
    fn a_search_with_too_many_candidates_says_it_is_incomplete() {
        let tmp = TempDir::new("care-dups-cap");
        let home = tmp.path().canonicalize().unwrap();
        // Three candidates are compared at most here.
        for i in 0..5 {
            big(
                &home.join(format!("Documents/f{i}.bin")),
                3_000_000,
                i as u8,
            );
        }
        let (_, notes) =
            duplicates_capped(&[home.join("Documents")], &home, 2_000_000, 3, &limit());
        assert!(notes.partial);
        let (_, notes) =
            duplicates_capped(&[home.join("Documents")], &home, 2_000_000, 10, &limit());
        assert!(!notes.partial);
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
