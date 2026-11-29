//! `emily install`: put Emily where the system expects an app and make it start at login.
//!
//! macOS copies `Emily.app` to Applications; Windows copies `emily.exe` to
//! `%LOCALAPPDATA%\Programs\Emily`.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;
