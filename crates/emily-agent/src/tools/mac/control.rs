//! Music, apps, volume, appearance, clipboard, Shortcuts and what is on screen.

use std::sync::Arc;

use crate::tools::Tool;

/// The tools of this group.
pub fn tools() -> Vec<Arc<dyn Tool>> {
    Vec::new()
}
