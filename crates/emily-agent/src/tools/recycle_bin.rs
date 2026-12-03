//! The Windows Recycle Bin (and the freedesktop Trash on Linux), through the `trash` crate.
//!
//! A delete keeps the id of the item in the bin, so an undo can put exactly that item back:
//! after `trash::delete`, the bin is listed and the newest item with the same original folder
//! and name (deleted since the call began) is taken. An undo lists the bin again, finds the
//! item by that id and restores it with `trash::os_limited::restore_all`, only when nothing is
//! at the old place now. When the item cannot be found, nothing is claimed: the caller says to
//! open the bin.
//!
//! Every call into the `trash` crate runs on a short-lived thread of its own: on Windows the
//! crate starts COM once per thread and panics when a reused thread (a tokio blocking thread,
//! say) already started COM in another mode.
//!
//! The matching rules ([`pick`], [`same_place`]) are plain code and tested on every system.

// macOS uses its own Trash (`file_ops`): only the matching rules' tests run there.
#![cfg_attr(target_os = "macos", allow(dead_code))]

use std::ffi::OsString;
use std::path::{Path, PathBuf};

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
pub(crate) fn pick(items: &[BinEntry], path: &Path, since: i64, windows: bool) -> Option<OsString> {
    items
        .iter()
        .filter(|i| i.deleted >= since - SLACK_SECS && same_place(&i.original, path, windows))
        .max_by_key(|i| i.deleted)
        .map(|i| i.id.clone())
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

/// Seconds since 1970 now.
fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Runs `f` on a new thread of its own (see the module docs) and waits for it.
#[cfg(not(target_os = "macos"))]
fn on_own_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    std::thread::Builder::new()
        .name("emily-recycle-bin".into())
        .spawn(f)
        .map_err(|e| format!("could not start a thread: {e}"))?
        .join()
        .map_err(|_| "the system's bin call failed unexpectedly".to_owned())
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

/// Moves `path` to the bin. Returns the id of its item there when it can be found again;
/// `Ok(None)` when it was deleted but its item was not found (then an undo cannot restore it).
#[cfg(not(target_os = "macos"))]
pub(crate) fn delete(path: &Path) -> Result<Option<OsString>, String> {
    let since = now_secs();
    let p = path.to_path_buf();
    on_own_thread(move || trash::delete(&p).map_err(|e| e.to_string()))??;
    let p = path.to_path_buf();
    let found = on_own_thread(move || {
        trash::os_limited::list()
            .map(|items| pick(&entries(&items), &p, since, cfg!(windows)))
            .map_err(|e| e.to_string())
    })
    .and_then(|r| r);
    match found {
        Ok(Some(id)) => Ok(Some(id)),
        Ok(None) => {
            tracing::warn!(path = %path.display(), "deleted, but its item was not found in the bin");
            Ok(None)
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
    on_own_thread(move || {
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
        match trash::os_limited::restore_all([item]) {
            Ok(()) => Ok(Restore::Done),
            Err(trash::Error::RestoreCollision { .. }) => Ok(Restore::Occupied),
            Err(e) => Err(e.to_string()),
        }
    })?
}

/// Everything in the bin: each item's id and, for a file, its size as the bin reports it
/// (`None` for a folder, whose size the bin does not give).
#[cfg(windows)]
pub(crate) fn list_all() -> Result<Vec<(OsString, Option<u64>)>, String> {
    on_own_thread(|| {
        let items = trash::os_limited::list().map_err(|e| e.to_string())?;
        Ok(items
            .iter()
            .map(|i| {
                let size = trash::os_limited::metadata(i)
                    .ok()
                    .and_then(|m| m.size.size());
                (i.id.clone(), size)
            })
            .collect())
    })?
}

/// Removes for good the items of the bin whose ids are in `ids` and that are still there;
/// nothing else. Returns how many were removed (computer care's `cleanup`, after the user's yes).
#[cfg(windows)]
pub(crate) fn purge_ids(ids: &[OsString]) -> Result<usize, String> {
    let ids = ids.to_vec();
    on_own_thread(move || {
        let items = trash::os_limited::list().map_err(|e| e.to_string())?;
        let chosen: Vec<_> = items.into_iter().filter(|i| ids.contains(&i.id)).collect();
        let n = chosen.len();
        if n == 0 {
            return Ok(0);
        }
        trash::os_limited::purge_all(chosen)
            .map(|()| n)
            .map_err(|e| e.to_string())
    })?
}

/// Removes the bin item `id` for good (tests clean up what they put in the bin; never used on
/// anything else).
#[cfg(all(test, windows))]
pub(crate) fn purge(id: &OsString) -> Result<bool, String> {
    let id = id.clone();
    on_own_thread(move || {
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
    let id = id.clone();
    on_own_thread(move || {
        trash::os_limited::list()
            .map(|items| items.iter().any(|i| i.id == id))
            .map_err(|e| e.to_string())
    })?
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
