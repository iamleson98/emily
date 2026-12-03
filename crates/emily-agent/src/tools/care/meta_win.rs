//! Windows: a file's id and link count, which the standard library does not offer on stable
//! Rust. One system call (`GetFileInformationByHandle`) on a handle the standard library opens.
//!
//! The workspace denies `unsafe`; this module allows it for that one call. The handle is opened
//! with no access rights at all, without following a link or junction
//! (`FILE_FLAG_OPEN_REPARSE_POINT`) and without fetching a cloud file's content
//! (`FILE_FLAG_OPEN_NO_RECALL`), so asking never downloads anything.

#![allow(unsafe_code)]

use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL,
    FILE_FLAG_OPEN_REPARSE_POINT, GetFileInformationByHandle,
};

/// Who a file is, whatever name it is reached by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId {
    /// The volume's serial number.
    pub volume: u64,
    /// The file's index on that volume.
    pub index: u64,
    /// How many names (hard links) the file has.
    pub links: u32,
}

/// The id of the file at `path` (a link itself when it is one). `None` when it cannot be opened.
pub fn file_id(path: &Path) -> Option<FileId> {
    let file = std::fs::OpenOptions::new()
        // No read or write access: only the file's information is asked for.
        .access_mode(0)
        .custom_flags(
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OPEN_NO_RECALL,
        )
        .open(path)
        .ok()?;
    // SAFETY: `BY_HANDLE_FILE_INFORMATION` is plain data (integers and `FILETIME`s, which are
    // integers too), for which all zero bits are a valid value.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle comes from `file`, which stays open until the end of this function;
    // `info` is a valid, writable structure of the type the call fills in.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    if ok == 0 {
        return None;
    }
    Some(FileId {
        volume: u64::from(info.dwVolumeSerialNumber),
        index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        links: info.nNumberOfLinks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    #[test]
    fn two_names_of_one_file_have_one_id_and_two_links() {
        let tmp = TempDir::new("care-file-id");
        let a = tmp.path().join("a.bin");
        std::fs::write(&a, b"hello").unwrap();
        let one = file_id(&a).unwrap();
        assert_eq!(one.links, 1);
        let b = tmp.path().join("b.bin");
        std::fs::hard_link(&a, &b).unwrap();
        let (ia, ib) = (file_id(&a).unwrap(), file_id(&b).unwrap());
        assert_eq!((ia.volume, ia.index), (ib.volume, ib.index));
        assert_eq!(ia.links, 2);
        // Another file is someone else.
        let c = tmp.path().join("c.bin");
        std::fs::write(&c, b"hello").unwrap();
        assert_ne!(file_id(&c).unwrap().index, ia.index);
        assert!(file_id(&tmp.path().join("missing")).is_none());
    }
}
