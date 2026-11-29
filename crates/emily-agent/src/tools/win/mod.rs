//! Windows versions of the Mac app tools (`super::mac`): the same tool names, the same arguments
//! and the same kind of answers, so Emily behaves the same on both systems.
//!
//! - [`control`]: apps, media, volume, appearance, clipboard, links, screen power, what is on
//!   screen and screen text (built-in Windows APIs).
//! - [`ui`]: `ui_look` / `ui_act` through Windows UI Automation.
//! - [`graph`]: calendar, contacts, mail drafts, reminders (Microsoft To Do) and notes (OneNote)
//!   through the user's Microsoft account (Microsoft Graph).
//!
//! iMessage/SMS and Apple Shortcuts have no Windows equivalent: those tools are not offered here.
//!
//! The module is called `win` (not `windows`) so it never shadows the `windows` crate.

use std::sync::Arc;

use super::Tool;

pub mod control;
pub mod graph;
pub mod ps;
pub mod ui;

/// Every Windows app tool.
pub fn windows_tools() -> Vec<Arc<dyn Tool>> {
    let mut tools = control::tools();
    tools.extend(ui::tools());
    tools.extend(graph::tools());
    tools
}
