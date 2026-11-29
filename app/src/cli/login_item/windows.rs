//! Start Emily at login on Windows: a value named `Emily` in
//! `HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Run`. It needs no administrator
//! rights, and "Settings > Apps > Startup" lists it so the user can switch it off.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use windows_registry::CURRENT_USER;

/// The registry key Windows reads at login.
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// The name of our value in [`RUN_KEY`].
const VALUE_NAME: &str = "Emily";
/// The installed executable's folder under `%LOCALAPPDATA%\Programs`.
const INSTALL_FOLDER: &str = "Emily";
/// The installed executable's name.
pub const EXE_NAME: &str = "emily.exe";

/// The command line Windows runs at login: the quoted path (it may contain spaces), then `run`.
pub fn run_value(exe: &Path) -> String {
    format!("\"{}\" run", exe.display())
}

/// `%LOCALAPPDATA%\Programs\Emily`, where `emily install` puts the app.
pub fn install_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|p| !p.is_empty())
        .map(|p| PathBuf::from(p).join("Programs").join(INSTALL_FOLDER))
}

/// The executable the login item should start: the running one if it is the installed copy,
/// else the installed copy if there is one, else the running one.
pub fn choose_exe(current: &Path, installed: Option<PathBuf>) -> PathBuf {
    match installed {
        Some(installed) if installed != current && installed.is_file() => installed,
        _ => current.to_path_buf(),
    }
}

fn default_exe() -> Result<PathBuf> {
    let current = std::env::current_exe().context("could not determine the current executable")?;
    let installed = install_dir().map(|d| d.join(EXE_NAME));
    Ok(choose_exe(&current, installed))
}

/// Is Emily set to start at login?
pub fn is_enabled() -> bool {
    CURRENT_USER
        .open(RUN_KEY)
        .and_then(|key| key.get_string(VALUE_NAME))
        .is_ok()
}

/// Write the registry value for `exe`.
fn register(exe: &Path) -> Result<()> {
    let key = CURRENT_USER
        .create(RUN_KEY)
        .context("could not open the Run key in the registry")?;
    key.set_string(VALUE_NAME, run_value(exe))
        .context("could not write the login item to the registry")
}

/// Remove the registry value; a missing value is fine.
fn unregister() -> Result<()> {
    if !is_enabled() {
        return Ok(());
    }
    let key = CURRENT_USER
        .create(RUN_KEY)
        .context("could not open the Run key in the registry")?;
    key.remove_value(VALUE_NAME)
        .context("could not remove the login item from the registry")
}

/// Turn "Start at Login" on or off from the menu. It takes effect at the next login; the copy
/// that is running now is left alone.
pub fn set_enabled(enabled: bool) -> Result<()> {
    if enabled {
        register(&default_exe()?)
    } else {
        unregister()
    }
}

/// Register `exe` as the login item. (Unlike macOS, nothing is started now: `emily install`
/// starts the app itself.)
pub fn install_for(exe: &Path) -> Result<()> {
    register(exe)
}

/// Windows never had an app under the old name, so there is no old login item.
pub fn remove_legacy(_home: &Path) -> bool {
    false
}

/// Register the login item (`emily install-login-item`).
pub fn install() -> Result<()> {
    let exe = default_exe()?;
    install_for(&exe)?;
    println!("Emily will now start at login: {}", exe.display());
    Ok(())
}

/// Remove the login item.
pub fn uninstall() -> Result<()> {
    if !is_enabled() {
        println!("No login item installed.");
        return Ok(());
    }
    unregister()?;
    println!("Removed the login item.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_run_value_quotes_the_path_and_passes_run() {
        assert_eq!(
            run_value(Path::new(
                r"C:\Users\A B\AppData\Local\Programs\Emily\emily.exe"
            )),
            r#""C:\Users\A B\AppData\Local\Programs\Emily\emily.exe" run"#
        );
    }

    #[test]
    fn the_running_copy_wins_when_nothing_is_installed() {
        let current = Path::new(r"C:\work\emily.exe");
        assert_eq!(
            choose_exe(current, Some(PathBuf::from(r"C:\nowhere\emily.exe"))),
            current
        );
        assert_eq!(choose_exe(current, None), current);
    }
}
