//! Mac apps through AppleScript: productivity apps (Reminders, Calendar, Notes, Contacts, Mail,
//! Messages) and control of the Mac (Music, apps, volume, clipboard, Shortcuts, screen context).

use std::sync::Arc;

use super::Tool;

pub mod control;
pub mod osa;
pub mod productivity;

/// Every Mac app tool.
pub fn mac_tools() -> Vec<Arc<dyn Tool>> {
    let mut tools = productivity::tools();
    tools.extend(control::tools());
    tools
}
