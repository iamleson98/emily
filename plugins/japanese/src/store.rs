//! Reading and writing the tutor's small JSON files (progress, deck, voice tuning, ...) the same
//! safe way: a file that does not parse is kept as `<name>.bak` and a fresh start is made, and a
//! write goes to a temp file first, so a crash never leaves half a file.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde::de::DeserializeOwned;

/// `path` with `suffix` added to its file name (`progress.json` and `.tmp`).
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Read the file at `path`. A missing file gives `T::default()`; one that does not parse is
/// renamed `<path>.bak` and also gives the default, so a bad file never blocks practice. `what`
/// names the file in the log.
pub fn load<T: DeserializeOwned + Default>(path: &Path, what: &str) -> T {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|error| {
            tracing::warn!(%error, path = %path.display(), "the {what} file is corrupt; starting fresh");
            if let Err(error) = fs::rename(path, with_suffix(path, ".bak")) {
                tracing::warn!(%error, "could not keep a backup of the corrupt {what} file");
            }
            T::default()
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => T::default(),
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "cannot read the {what} file");
            T::default()
        }
    }
}

/// Write `bytes` to `path` through a temp file and a rename.
pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temp = with_suffix(path, ".tmp");
    fs::write(&temp, bytes)?;
    fs::rename(&temp, path)
}

/// Write `value` to `path` as pretty JSON (see [`write`]).
pub fn save<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    write(path, &serde_json::to_vec_pretty(value)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_corrupt_file_is_kept_aside_and_a_missing_one_is_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.json");
        assert_eq!(load::<Vec<u8>>(&path, "test"), Vec::<u8>::new());
        assert!(!dir.path().join("x.json.bak").exists());
        fs::write(&path, "{ nope").unwrap();
        assert_eq!(load::<Vec<u8>>(&path, "test"), Vec::<u8>::new());
        assert_eq!(
            fs::read_to_string(dir.path().join("x.json.bak")).unwrap(),
            "{ nope"
        );
    }

    #[test]
    fn a_saved_value_comes_back_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.json");
        save(&path, &vec![1u8, 2]).unwrap();
        assert_eq!(load::<Vec<u8>>(&path, "test"), [1, 2]);
        assert!(!dir.path().join("x.json.tmp").exists());
    }
}
