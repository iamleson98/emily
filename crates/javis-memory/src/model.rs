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
    /// Lifecycle state: expiry, supersession, retirement and usage.
    pub life: Lifecycle,
}

/// Optional lifecycle state of a memory. Every field is optional on disk, so files written
/// before these existed load with [`Lifecycle::default`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lifecycle {
    /// The fact stops being true after this moment (e.g. "in Tokyo until 2026-12-01").
    pub valid_until: Option<DateTime<Utc>>,
    /// Id of the memory that replaced this one. Superseded memories are kept but never retrieved.
    pub superseded_by: Option<String>,
    /// Set by the weekly tidy when a project/episode memory has gone unused; excluded from
    /// retrieval until it is updated or used again.
    pub retired: Option<DateTime<Utc>>,
    /// When recall last surfaced this memory (persisted at day granularity).
    pub last_used: Option<DateTime<Utc>>,
    /// How many times recall surfaced it.
    pub use_count: u32,
}

impl Memory {
    /// Whether this memory takes part in retrieval and prompts at `now`: not superseded, not
    /// retired and not expired.
    pub fn is_active(&self, now: DateTime<Utc>) -> bool {
        self.life.superseded_by.is_none()
            && self.life.retired.is_none()
            && self.life.valid_until.is_none_or(|t| t > now)
    }

    /// Short status word for listings: `active`, `superseded`, `retired` or `expired`.
    pub fn status(&self, now: DateTime<Utc>) -> &'static str {
        if self.life.superseded_by.is_some() {
            "superseded"
        } else if self.life.retired.is_some() {
            "retired"
        } else if self.life.valid_until.is_some_and(|t| t <= now) {
            "expired"
        } else {
            "active"
        }
    }

    /// The most recent of last use and last update: what "unused for N days" measures.
    pub fn last_touched(&self) -> DateTime<Utc> {
        self.life
            .last_used
            .map_or(self.updated, |u| u.max(self.updated))
    }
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
