//! Reminders, Calendar, Notes, Contacts, Mail drafts and Messages.

use std::sync::Arc;

use crate::tools::Tool;

/// The tools of this group.
pub fn tools() -> Vec<Arc<dyn Tool>> {
    Vec::new()
}
