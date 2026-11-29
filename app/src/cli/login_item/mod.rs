//! `emily install-login-item` / `uninstall-login-item`, and the menu's "Start at Login".
//!
//! macOS uses a LaunchAgent; Windows uses a value in the user's `Run` registry key.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;
