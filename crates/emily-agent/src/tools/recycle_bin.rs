//! The Windows Recycle Bin (and the freedesktop Trash on Linux), through the `trash` crate.
//!
//! A delete keeps the id of the item in the bin, so an undo can put exactly that item back:
//! the bin is listed before and after `trash::delete`, and the one new item with the same
//! original folder and name is taken (none, or more than one: not confirmed, no id). An undo
//! lists the bin again, finds the
//! item by that id and restores it with `trash::os_limited::restore_all`, only when nothing is
//! at the old place now. When the item cannot be found, nothing is claimed: the caller says to
//! open the bin.
//!
//! Every call into the `trash` crate runs on a short-lived thread of its own: on Windows the
//! crate starts COM once per thread and panics when a reused thread (a tokio blocking thread,
//! say) already started COM in another mode. Each call has a time limit, so a bin that does
//! not answer cannot hold a tool call up for ever.
//!
//! The matching rules ([`pick_new`], [`same_place`]) are plain code and tested on every system.

// macOS uses its own Trash (`file_ops`): only the matching rules' tests run there.
#![cfg_attr(target_os = "macos", allow(dead_code))]

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long listing the bin may take.
const LIST_LIMIT: Duration = Duration::from_secs(20);
/// How long moving one file or folder to the bin, or back, may take.
const MOVE_LIMIT: Duration = Duration::from_secs(120);

/// One item of the bin, as far as matching needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BinEntry {
    pub id: OsString,
    /// Where it was before it was deleted.
    pub original: PathBuf,
    /// When it was deleted, in seconds since 1970.
    pub deleted: i64,
}

/// Seconds of clock slack when an item's deletion time is compared with the delete call.
const SLACK_SECS: i64 = 5;

/// Whether two paths name the same place (letter case ignored on Windows, as NTFS does).
pub(crate) fn same_place(a: &Path, b: &Path, windows: bool) -> bool {
    super::platform_paths::starts_with_rules(a, b, windows)
        && super::platform_paths::starts_with_rules(b, a, windows)
}

/// The id of the item that `path` became: same original place, deleted at or after `since`
/// (seconds since 1970, minus a little slack), the newest of those. `None` when there is none.
/// Not exact when two items share the place and the second; [`pick_new`] is.
#[allow(dead_code)]
pub(crate) fn pick(items: &[BinEntry], path: &Path, since: i64, windows: bool) -> Option<OsString> {
    items
        .iter()
        .filter(|i| i.deleted >= since - SLACK_SECS && same_place(&i.original, path, windows))
        .max_by_key(|i| i.deleted)
        .map(|i| i.id.clone())
}

/// The id of the item that `path` became: the one item of `items` with that original place
/// whose id was not in the bin before the delete (`before`). `None` when there is no such item
/// or more than one (then it is not known which one is ours).
pub(crate) fn pick_new(
    before: &HashSet<OsString>,
    items: &[BinEntry],
    path: &Path,
    windows: bool,
) -> Option<OsString> {
    let mut new = items
        .iter()
        .filter(|i| !before.contains(&i.id) && same_place(&i.original, path, windows));
    let first = new.next()?;
    new.next().is_none().then(|| first.id.clone())
}

/// What an undo from the bin came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Restore {
    /// The bin reported it put the item back.
    Done,
    /// The item is not in the bin any more (emptied, or restored by hand).
    NotInBin,
    /// Something is at the old place now; nothing was moved.
    Occupied,
}

/// Runs `f` on a new thread of its own (see the module docs) and waits for it, at most
/// `limit`. After that the thread is left to finish on its own, and the answer is an error.
#[cfg(not(target_os = "macos"))]
fn on_own_thread<T: Send + 'static>(
    limit: Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("emily-recycle-bin".into())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .map_err(|e| format!("could not start a thread: {e}"))?;
    match rx.recv_timeout(limit) {
        Ok(value) => Ok(value),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(format!(
            "the system did not answer within {} seconds",
            limit.as_secs()
        )),
        // The thread ended without an answer: it panicked.
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err("the system's bin call failed unexpectedly".to_owned())
        }
    }
}

/// The ids of everything in the bin now.
#[cfg(not(target_os = "macos"))]
fn list_entries() -> Result<Vec<BinEntry>, String> {
    on_own_thread(LIST_LIMIT, || {
        trash::os_limited::list()
            .map(|items| entries(&items))
            .map_err(|e| e.to_string())
    })?
}

#[cfg(not(target_os = "macos"))]
fn entries(items: &[trash::TrashItem]) -> Vec<BinEntry> {
    items
        .iter()
        .map(|i| BinEntry {
            id: i.id.clone(),
            original: i.original_path(),
            deleted: i.time_deleted,
        })
        .collect()
}

/// Moves `path` to the bin. Returns the id of its item there when it is found for certain;
/// `Ok(None)` when it was deleted but its item was not confirmed (then an undo cannot restore
/// it, and the caller says so).
#[cfg(not(target_os = "macos"))]
pub(crate) fn delete(path: &Path) -> Result<Option<OsString>, String> {
    let before =
        list_entries().map(|items| items.into_iter().map(|i| i.id).collect::<HashSet<_>>());
    let p = path.to_path_buf();
    on_own_thread(MOVE_LIMIT, move || {
        trash::delete(&p).map_err(|e| e.to_string())
    })??;
    let before = match before {
        Ok(before) => before,
        Err(e) => {
            tracing::warn!(error = %e, "deleted, but the bin could not be listed before");
            return Ok(None);
        }
    };
    match list_entries() {
        Ok(items) => {
            let id = pick_new(&before, &items, path, cfg!(windows));
            if id.is_none() {
                tracing::warn!(path = %path.display(), "deleted, but its item was not found in the bin for certain");
            }
            Ok(id)
        }
        Err(e) => {
            tracing::warn!(error = %e, "deleted, but the bin could not be listed");
            Ok(None)
        }
    }
}

/// Puts the bin item `id` back at `dest`, its old place. Refuses when something is at `dest`
/// now, and reports an item that is gone, or that belongs somewhere else, as not in the bin.
#[cfg(not(target_os = "macos"))]
pub(crate) fn restore(id: &OsString, dest: &Path) -> Result<Restore, String> {
    let (id, dest) = (id.clone(), dest.to_path_buf());
    on_own_thread(MOVE_LIMIT, move || {
        let items = trash::os_limited::list().map_err(|e| e.to_string())?;
        let Some(item) = items.into_iter().find(|i| i.id == id) else {
            return Ok(Restore::NotInBin);
        };
        if !same_place(&item.original_path(), &dest, cfg!(windows)) {
            return Ok(Restore::NotInBin);
        }
        if dest.symlink_metadata().is_ok() {
            return Ok(Restore::Occupied);
        }
        // The folder it was in may be gone since; it is made again, as the Finder does.
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("could not make its folder again: {e}"))?;
        }
        match trash::os_limited::restore_all([item]) {
            Ok(()) => Ok(Restore::Done),
            Err(trash::Error::RestoreCollision { .. }) => Ok(Restore::Occupied),
            Err(e) => Err(e.to_string()),
        }
    })?
}

/// Removes the bin item `id` for good (tests clean up what they put in the bin; never used on
/// anything else).
#[cfg(all(test, windows))]
pub(crate) fn purge(id: &OsString) -> Result<bool, String> {
    let id = id.clone();
    on_own_thread(MOVE_LIMIT, move || {
        let items = trash::os_limited::list().map_err(|e| e.to_string())?;
        let mine: Vec<_> = items.into_iter().filter(|i| i.id == id).collect();
        if mine.is_empty() {
            return Ok(false);
        }
        trash::os_limited::purge_all(mine)
            .map(|()| true)
            .map_err(|e| e.to_string())
    })?
}

/// Whether the bin holds the item `id`.
#[cfg(all(test, windows))]
pub(crate) fn holds(id: &OsString) -> Result<bool, String> {
    Ok(list_entries()?.iter().any(|i| &i.id == id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, original: &str, deleted: i64) -> BinEntry {
        BinEntry {
            id: id.into(),
            original: PathBuf::from(original),
            deleted,
        }
    }

    #[test]
    fn the_newest_item_from_the_same_place_is_picked() {
        let items = [
            entry("old", "/h/Desktop/a.txt", 100),
            entry("other-name", "/h/Desktop/b.txt", 500),
            entry("other-folder", "/h/Documents/a.txt", 500),
            entry("new", "/h/Desktop/a.txt", 400),
            entry("newest", "/h/Desktop/a.txt", 450),
        ];
        let a = Path::new("/h/Desktop/a.txt");
        assert_eq!(pick(&items, a, 400, false), Some("newest".into()));
        // Deleted before this delete began (beyond the slack): not ours.
        assert_eq!(pick(&items, a, 1000, false), None);
        assert_eq!(pick(&items, Path::new("/h/Desktop/c.txt"), 0, false), None);
        // A few seconds of clock slack are allowed.
        assert_eq!(pick(&items, a, 452, false), Some("newest".into()));
    }

    #[test]
    fn only_the_one_new_item_from_the_same_place_is_ours() {
        let before: HashSet<OsString> = ["old".into()].into_iter().collect();
        let a = Path::new("/h/Desktop/a.txt");
        // The old item of the same place, and new items of other places, are not ours.
        let items = [
            entry("old", "/h/Desktop/a.txt", 100),
            entry("other", "/h/Desktop/b.txt", 100),
            entry("ours", "/h/Desktop/a.txt", 100),
        ];
        assert_eq!(pick_new(&before, &items, a, false), Some("ours".into()));
        // Two new items of the same place in the same second: not known which, so none.
        let twins = [
            entry("old", "/h/Desktop/a.txt", 100),
            entry("x", "/h/Desktop/a.txt", 100),
            entry("y", "/h/Desktop/a.txt", 100),
        ];
        assert_eq!(pick_new(&before, &twins, a, false), None);
        // Nothing new: none.
        assert_eq!(pick_new(&before, &items[..1], a, false), None);
    }

    #[test]
    fn letter_case_counts_only_on_windows() {
        let items = [entry("x", "C:\\Users\\Me\\Desktop\\A.txt", 10)];
        let p = Path::new("C:\\Users\\Me\\Desktop\\A.txt");
        assert_eq!(pick(&items, p, 10, true), Some("x".into()));
        assert!(same_place(
            Path::new("/Users/Me/a.txt"),
            Path::new("/users/me/A.TXT"),
            true
        ));
        assert!(!same_place(
            Path::new("/Users/Me/a.txt"),
            Path::new("/users/me/A.TXT"),
            false
        ));
        // A folder and something inside it are different places.
        assert!(!same_place(
            Path::new("/Users/Me"),
            Path::new("/Users/Me/a.txt"),
            true
        ));
    }
}
