//! Microsoft account tools (Microsoft Graph) (see the parent module).
//!
//! The tools themselves live in [`crate::tools::msgraph`], which has no Windows-only code, so
//! it is built and tested on every system; Windows only registers them here.

use std::sync::Arc;

use crate::tools::Tool;

/// The tools of this group.
pub fn tools() -> Vec<Arc<dyn Tool>> {
    crate::tools::msgraph::tools()
}
