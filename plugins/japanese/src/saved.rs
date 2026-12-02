//! A drill that was cut off (the conversation ended, or the learner went away), kept in a small
//! JSON file so the next lesson the same day can pick it up where it stopped.

use std::fs;
use std::path::Path;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::drill::Drill;
use crate::session::Focus;

/// A drill with what it was about and the day it was saved.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Saved {
    /// The drill as it stood.
    pub drill: Drill,
    /// What the practice was about.
    pub focus: Focus,
    /// The kana row, when one was asked for.
    pub row: Option<String>,
    /// The day it was saved; it is only picked up again that day.
    pub date: NaiveDate,
}

impl Saved {
    /// Read the saved drill at `path`. A missing or unreadable file is no saved drill.
    pub fn load(path: &Path) -> Option<Self> {
        let text = fs::read_to_string(path).ok()?;
        match serde_json::from_str(&text) {
            Ok(saved) => Some(saved),
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "the saved drill is unreadable");
                None
            }
        }
    }

    /// Write it to `path` (temp file, then rename).
    pub fn store(&self, path: &Path) {
        let mut temp = path.as_os_str().to_owned();
        temp.push(".tmp");
        let temp = std::path::PathBuf::from(temp);
        let result = serde_json::to_vec(self)
            .map_err(std::io::Error::from)
            .and_then(|bytes| fs::write(&temp, bytes))
            .and_then(|()| fs::rename(&temp, path));
        if let Err(error) = result {
            tracing::warn!(%error, "could not save the Japanese drill");
        }
    }

    /// Delete the file at `path`, if there is one.
    pub fn remove(path: &Path) {
        if let Err(error) = fs::remove_file(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "could not remove the saved Japanese drill");
        }
    }
}
