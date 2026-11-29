//! `ui_look` and `ui_act` through Windows UI Automation (see the parent module).

use std::sync::Arc;

use crate::tools::Tool;

/// The tools of this group.
pub fn tools() -> Vec<Arc<dyn Tool>> {
    Vec::new()
}
