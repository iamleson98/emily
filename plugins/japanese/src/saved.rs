//! A drill that was cut off (the conversation ended, or the learner went away), kept in a small
//! JSON file so the next lesson the same day can pick it up where it stopped.

use std::fs;
use std::path::Path;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::engine::Drill;
use crate::session::Focus;
use crate::store;

/// The layout of the saved drill now.
pub const VERSION: u32 = 2;

/// A drill with what it was about and the day it was saved.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Saved {
    /// The layout of the file: a drill saved by another one is dropped (it costs at most a
    /// resume the same day).
    #[serde(default)]
    pub version: u32,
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
        match serde_json::from_str::<Self>(&text) {
            Ok(saved) if saved.version == VERSION => Some(saved),
            Ok(_) => {
                tracing::info!("the saved drill is from an older tutor: dropped");
                None
            }
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "the saved drill is unreadable");
                None
            }
        }
    }

    /// Write it to `path`.
    pub fn store(&self, path: &Path) {
        if let Err(error) = store::write(path, &serde_json::to_vec(self).unwrap_or_default()) {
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
