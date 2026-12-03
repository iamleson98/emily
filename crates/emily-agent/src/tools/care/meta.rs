//! What computer care reads from a file's metadata, on each system.
//!
//! macOS (unix): the space on the disk is the blocks allocated; volumes, file ids and link
//! counts come from `stat`. This is the code computer care always used.
//!
//! Windows: the size is the file's length ([`std::fs::Metadata::len`]), so the numbers are file
//! sizes, not space on the disk. A file whose content is only in the cloud (OneDrive "online
//! only": offline or recall-on-open/on-access attributes) counts as 0 bytes and is never opened,
//! because opening it would download it. Links and junctions are never followed (the walks use
//! `symlink_metadata`, which reports them as links). File ids and link counts need a handle
//! ([`super::meta_win`]), so they are only asked for inside folders known to hold hard links
//! (`node_modules`, the pnpm store); a normal walk stays fast.

use std::fs::Metadata;
use std::path::Path;
use std::time::SystemTime;

/// Bytes a file or folder counts for: blocks allocated (unix), the length (Windows; 0 for a
/// folder and for a file whose content is not on this computer).
#[cfg(unix)]
pub fn disk_bytes(meta: &Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.blocks().saturating_mul(512)
}

/// Bytes a file or folder counts for: blocks allocated (unix), the length (Windows; 0 for a
/// folder and for a file whose content is not on this computer).
#[cfg(windows)]
pub fn disk_bytes(meta: &Metadata) -> u64 {
    if meta.is_dir() || not_local(meta) {
        0
    } else {
        meta.len()
    }
}

/// `FILE_ATTRIBUTE_OFFLINE`.
#[cfg(any(windows, test))]
const OFFLINE: u32 = 0x1000;
/// `FILE_ATTRIBUTE_RECALL_ON_OPEN`.
#[cfg(any(windows, test))]
const RECALL_ON_OPEN: u32 = 0x4_0000;
/// `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS`.
#[cfg(any(windows, test))]
const RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;

/// Whether Windows file attributes say the content is elsewhere (a cloud placeholder).
#[cfg(any(windows, test))]
pub(crate) fn attributes_say_not_local(attributes: u32) -> bool {
    attributes & (OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) != 0
}

/// Whether a file's content is not on this computer (Windows: a OneDrive file that is online
/// only). Reading it would download it. Decided from the metadata alone.
#[cfg(windows)]
pub fn not_local(meta: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    attributes_say_not_local(meta.file_attributes())
}

/// The volume a path's metadata belongs to (unix: the device number). `None` on Windows: there
/// a walk never crosses into another volume anyway, since mount points and junctions are links
/// and are never followed.
#[cfg(unix)]
pub fn volume(meta: &Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(meta.dev())
}

/// The volume a path's metadata belongs to (unix: the device number). `None` on Windows: there
/// a walk never crosses into another volume anyway, since mount points and junctions are links
/// and are never followed.
#[cfg(windows)]
pub fn volume(_meta: &Metadata) -> Option<u64> {
    None
}

/// For a file with more than one name (hard links): an id that is the same for every name, so
/// its space is counted once. `None` for folders and files with one name.
#[cfg(unix)]
pub fn link_key(_path: &Path, meta: &Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    (meta.nlink() > 1 && !meta.is_dir()).then(|| (meta.dev(), meta.ino()))
}

/// For a file with more than one name (hard links): an id that is the same for every name, so
/// its space is counted once. `None` for folders and files with one name. On Windows only asked
/// inside folders that hold hard links (see [`may_hold_links`]).
#[cfg(windows)]
pub fn link_key(path: &Path, meta: &Metadata) -> Option<(u64, u64)> {
    if !meta.is_file() || not_local(meta) || !may_hold_links(path) {
        return None;
    }
    let id = super::meta_win::file_id(path)?;
    (id.links > 1).then_some((id.volume, id.index))
}

/// The id of a file whatever its name, for telling two names of one file from two copies.
/// Unlike [`link_key`] it is asked for every file (callers use it for a few big files only).
#[cfg(unix)]
pub fn file_key(_path: &Path, meta: &Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

/// The id of a file whatever its name, for telling two names of one file from two copies.
/// Unlike [`link_key`] it is asked for every file (callers use it for a few big files only).
#[cfg(windows)]
pub fn file_key(path: &Path, meta: &Metadata) -> Option<(u64, u64)> {
    if not_local(meta) {
        return None;
    }
    super::meta_win::file_id(path).map(|id| (id.volume, id.index))
}

/// Whether a path is inside a folder where hard links are usual: `node_modules` and the pnpm
/// store (`.pnpm-store`, `pnpm\store`). Letter case is ignored.
#[cfg(any(windows, test))]
pub(crate) fn may_hold_links(path: &Path) -> bool {
    let parts: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect();
    parts
        .iter()
        .any(|p| p == "node_modules" || p == ".pnpm-store")
        || parts.windows(2).any(|w| w[0] == "pnpm" && w[1] == "store")
}

/// When a file's metadata last changed (unix: the change time, which cannot be set back).
/// `None` on Windows, which keeps no such time that Rust can read; callers use the other times.
#[cfg(unix)]
pub fn changed(meta: &Metadata) -> Option<SystemTime> {
    use std::os::unix::fs::MetadataExt;
    Some(
        SystemTime::UNIX_EPOCH
            + std::time::Duration::from_secs(u64::try_from(meta.ctime()).unwrap_or(0)),
    )
}

/// When a file's metadata last changed (unix: the change time, which cannot be set back).
/// Windows keeps no such time that Rust can read: its creation time stands in, which is when
/// the file arrived here (a fresh copy or checkout of an old project looks new, never old).
#[cfg(windows)]
pub fn changed(meta: &Metadata) -> Option<SystemTime> {
    meta.created().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_placeholders_are_told_by_their_attributes() {
        assert!(attributes_say_not_local(0x1000));
        assert!(attributes_say_not_local(0x40_0000 | 0x20));
        assert!(attributes_say_not_local(0x4_0000));
        // Archive, read-only, hidden, a plain reparse point: all local.
        assert!(!attributes_say_not_local(0x20 | 0x1 | 0x2 | 0x400));
    }

    #[test]
    fn only_link_folders_are_asked_for_file_ids() {
        assert!(may_hold_links(Path::new("/h/web/node_modules/x/a.js")));
        assert!(may_hold_links(Path::new("/h/web/Node_Modules/a.js")));
        assert!(may_hold_links(Path::new("/h/.pnpm-store/v3/files/00/a")));
        assert!(may_hold_links(Path::new(
            "/h/AppData/Local/pnpm/store/v3/a"
        )));
        assert!(!may_hold_links(Path::new("/h/Documents/a.txt")));
        assert!(!may_hold_links(Path::new("/h/pnpm/a/store")));
    }
}
