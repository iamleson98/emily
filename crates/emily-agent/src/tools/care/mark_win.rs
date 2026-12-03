//! Windows: marks written into a file's alternate data streams (NTFS), with the standard
//! library alone (a stream is opened as `<file>:<stream>`).
//!
//! - The Mark of the Web: the stream `Zone.Identifier` with `[ZoneTransfer]`, `ZoneId=3` (the
//!   internet) and `HostUrl=` the address it came from, as browsers write it. SmartScreen and
//!   Office check a marked file before it runs or opens for editing. The address is kept without
//!   its query and fragment, which may hold a secret.
//! - Emily's own part files carry the stream `Emily.Part`, so a later download removes only her
//!   own leftovers (macOS uses an extended attribute for the same).
//!
//! A drive without streams (FAT32, exFAT: most USB sticks) cannot hold either mark: writing one
//! fails, the download still works and its answer says the file could not be marked.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The stream browsers write the Mark of the Web into.
const ZONE_STREAM: &str = "Zone.Identifier";
/// The stream that marks a part file as Emily's.
const PART_STREAM: &str = "Emily.Part";

/// `<path>:<stream>`.
fn stream(path: &Path, name: &str) -> PathBuf {
    let mut full = OsString::from(path.as_os_str());
    full.push(":");
    full.push(name);
    PathBuf::from(full)
}

/// The text of a Mark of the Web for a file from `url` (internet zone).
pub(crate) fn zone_text(url: &reqwest::Url) -> String {
    let mut shown = url.clone();
    shown.set_query(None);
    shown.set_fragment(None);
    format!(
        "[ZoneTransfer]\r\nZoneId=3\r\nHostUrl={}\r\n",
        shown.as_str()
    )
}

/// Marks `path` as downloaded from the internet, from `url`. Whether the mark is there now.
pub(crate) fn mark_from_internet(path: &Path, url: &reqwest::Url) -> bool {
    std::fs::write(stream(path, ZONE_STREAM), zone_text(url)).is_ok()
}

/// The Mark of the Web of `path`, when it has one.
#[cfg(test)]
pub(crate) fn zone_of(path: &Path) -> Option<String> {
    std::fs::read_to_string(stream(path, ZONE_STREAM)).ok()
}

/// Marks a part file as Emily's.
pub(crate) fn mark_part(path: &Path) -> bool {
    std::fs::write(stream(path, PART_STREAM), b"1").is_ok()
}

/// Whether `path` carries Emily's part mark.
pub(crate) fn is_part(path: &Path) -> bool {
    std::fs::read(stream(path, PART_STREAM)).is_ok_and(|v| v == b"1")
}

/// Takes Emily's part mark off a finished file (it shares its streams with the part file it was
/// linked from).
pub(crate) fn unmark_part(path: &Path) {
    let part = stream(path, PART_STREAM);
    // A stream is removed like a file; should that be refused, an empty stream is no mark.
    if std::fs::remove_file(&part).is_err() {
        let _ = std::fs::write(&part, b"");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    #[test]
    fn the_mark_of_the_web_is_written_and_read_back_without_the_query() {
        let tmp = TempDir::new("care-motw");
        let file = tmp.path().join("setup.exe");
        std::fs::write(&file, b"MZ").unwrap();
        assert!(zone_of(&file).is_none());
        let url = reqwest::Url::parse("https://example.com/dl/setup.exe?token=secret#x").unwrap();
        assert!(mark_from_internet(&file, &url));
        let mark = zone_of(&file).unwrap();
        assert_eq!(
            mark,
            "[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=https://example.com/dl/setup.exe\r\n"
        );
        assert!(!mark.contains("secret"));
        // The file's own content is untouched.
        assert_eq!(std::fs::read(&file).unwrap(), b"MZ");
    }

    #[test]
    fn a_part_file_is_marked_and_the_mark_comes_off() {
        let tmp = TempDir::new("care-part-mark");
        let part = tmp.path().join("a.zip.emily-download");
        std::fs::write(&part, b"x").unwrap();
        assert!(!is_part(&part));
        assert!(mark_part(&part));
        assert!(is_part(&part));
        // Another name of the same file shares the mark until it is taken off.
        let done = tmp.path().join("a.zip");
        std::fs::hard_link(&part, &done).unwrap();
        assert!(is_part(&done));
        unmark_part(&done);
        assert!(!is_part(&done) && !is_part(&part));
        assert_eq!(std::fs::read(&done).unwrap(), b"x");
    }
}
