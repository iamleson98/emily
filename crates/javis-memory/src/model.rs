//! Plain data types for memories.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// What sort of thing a memory records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    /// Who the user is: name, location, job, family.
    Profile,
    /// How the user likes things done.
    Preference,
    /// A durable fact about the user's world.
    Fact,
    /// An ongoing project or goal.
    Project,
    /// A notable past event or decision.
    Episode,
}

impl MemoryKind {
    /// The snake_case name used on disk and in prompts.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Profile => "profile",
            Self::Preference => "preference",
            Self::Fact => "fact",
            Self::Project => "project",
            Self::Episode => "episode",
        }
    }

    /// Parse a kind name, case-insensitively. Returns `None` for unknown names.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "profile" => Some(Self::Profile),
            "preference" => Some(Self::Preference),
            "fact" => Some(Self::Fact),
            "project" => Some(Self::Project),
            "episode" => Some(Self::Episode),
            _ => None,
        }
    }
}

/// A stored memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    /// Stable slug id; also the file stem on disk.
    pub id: String,
    /// Short title.
    pub title: String,
    /// Category.
    pub kind: MemoryKind,
    /// Body text.
    pub content: String,
    /// Pinned memories are always shown in the system prompt.
    pub pinned: bool,
    /// Creation time (second precision).
    pub created: DateTime<Utc>,
    /// Last update time (second precision).
    pub updated: DateTime<Utc>,
}

/// A request to create or update a memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryDraft {
    /// `None` creates (or merges into a memory with the same title); `Some` updates that id.
    pub id: Option<String>,
    /// Short title.
    pub title: String,
    /// Category.
    pub kind: MemoryKind,
    /// Body text.
    pub content: String,
    /// Whether to pin it.
    pub pinned: bool,
}
