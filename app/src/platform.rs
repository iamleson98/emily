//! Small differences between macOS and Windows that several parts of the app share.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

/// The command that opens `path` with its default application. With `as_text` a file opens in
/// a text editor where the system has one for it (macOS `open -t`; Windows has no such switch,
/// so the default application for the file is used).
///
/// The path is always one separate argument, never part of a string a shell reads.
fn open_command(path: &Path, as_text: bool) -> Command {
    #[cfg(target_os = "windows")]
    {
        let _ = as_text;
        let mut cmd = Command::new("explorer.exe");
        cmd.arg(path);
        cmd
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mut cmd = Command::new("open");
        if as_text {
            cmd.arg("-t");
        }
        cmd.arg(path);
        cmd
    }
}

/// Open a file or folder with its default application, without waiting. A small thread reaps
/// the helper process when it exits, so it does not linger as a zombie.
pub fn open_detached(path: &Path, as_text: bool) {
    match open_command(path, as_text).spawn() {
        Ok(mut child) => {
            let reaped = std::thread::Builder::new()
                .name("open-reaper".into())
                .spawn(move || child.wait());
            if let Err(e) = reaped {
                tracing::warn!("could not wait for the opener: {e}");
            }
        }
        Err(e) => tracing::warn!("could not open {}: {e}", path.display()),
    }
}

/// Open a file or folder with its default application and report failure. On Windows
/// `explorer.exe` exits with 1 even when it worked, so only a failure to start counts there.
pub fn open_and_check(path: &Path, as_text: bool) -> Result<()> {
    let status = open_command(path, as_text)
        .status()
        .context("could not open the path with the system")?;
    if cfg!(not(target_os = "windows")) && !status.success() {
        bail!("opening {} failed: {status}", path.display());
    }
    Ok(())
}

/// Windows only: when Emily was started by the login item or a double click, Windows gives it a
/// console window of its own. Close that window (the tray icon is the interface). A console
/// shared with a terminal is left alone, so `emily run` there keeps its logs.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn hide_own_console() {
    if has_own_console() {
        // SAFETY: FreeConsole takes no arguments.
        unsafe {
            windows_sys::Win32::System::Console::FreeConsole();
        }
    }
}

/// Windows only: the console window is Emily's own (started from the Start menu, a double
/// click or at login), not a terminal someone typed into, so nobody reads what is printed.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn has_own_console() -> bool {
    use windows_sys::Win32::System::Console::GetConsoleProcessList;
    let mut ids = [0u32; 2];
    // SAFETY: `ids` is a valid buffer of the length passed.
    unsafe { GetConsoleProcessList(ids.as_mut_ptr(), 2) == 1 }
}

/// Windows only: show `text` in a message box with an OK button and wait for it.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn message_box(title: &str, text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    let wide = |s: &str| {
        s.encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    };
    let (title, text) = (wide(title), wide(text));
    // SAFETY: both strings are zero-terminated UTF-16 that outlive the call; no owner window.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_path_is_a_single_argument() {
        let cmd = open_command(Path::new("a folder/with spaces & more"), false);
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(
            args.last().copied(),
            Some(std::ffi::OsStr::new("a folder/with spaces & more"))
        );
    }
}
