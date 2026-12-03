//! Well-known locations on disk.

use std::path::{Path, PathBuf};

use crate::error::CoreError;

/// The user's home folder: `$HOME` on macOS, `%USERPROFILE%` on Windows.
fn home() -> Result<PathBuf, CoreError> {
    #[cfg(windows)]
    let var = "USERPROFILE";
    #[cfg(not(windows))]
    let var = "HOME";
    std::env::var_os(var)
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or(CoreError::NoHome)
}

/// A folder from a Windows environment variable such as `%APPDATA%`, falling back to the same
/// place under the home folder when the variable is missing.
#[cfg(windows)]
fn windows_dir(var: &str, fallback: &[&str]) -> Result<PathBuf, CoreError> {
    if let Some(p) = std::env::var_os(var).filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    let mut p = home()?;
    p.extend(fallback);
    Ok(p)
}

/// `~/.config/emily/config.toml` (Windows: `%APPDATA%\emily\config.toml`), or `$EMILY_CONFIG`
/// if set.
pub fn config_file() -> Result<PathBuf, CoreError> {
    if let Some(p) = std::env::var_os("EMILY_CONFIG").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    #[cfg(windows)]
    {
        Ok(windows_dir("APPDATA", &["AppData", "Roaming"])?
            .join("emily")
            .join("config.toml"))
    }
    #[cfg(not(windows))]
    {
        Ok(home()?.join(".config").join("emily").join("config.toml"))
    }
}

/// `~/Library/Application Support/emily` (Windows: `%APPDATA%\emily`), or `$EMILY_DATA_DIR`
/// if set.
pub fn data_dir() -> Result<PathBuf, CoreError> {
    if let Some(p) = std::env::var_os("EMILY_DATA_DIR").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    #[cfg(windows)]
    {
        Ok(windows_dir("APPDATA", &["AppData", "Roaming"])?.join("emily"))
    }
    #[cfg(not(windows))]
    {
        Ok(home()?
            .join("Library")
            .join("Application Support")
            .join("emily"))
    }
}

/// Directory holding downloaded models.
pub fn models_dir() -> Result<PathBuf, CoreError> {
    Ok(data_dir()?.join("models"))
}

/// Files the app can rebuild at will, such as synthesised phrases: `~/Library/Caches/emily`
/// (Windows: `%LOCALAPPDATA%\emily\cache`), or `$EMILY_CACHE_DIR` if set. The system may
/// delete them; nothing here is ever the only copy.
pub fn cache_dir() -> Result<PathBuf, CoreError> {
    if let Some(p) = std::env::var_os("EMILY_CACHE_DIR").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    #[cfg(windows)]
    {
        Ok(windows_dir("LOCALAPPDATA", &["AppData", "Local"])?
            .join("emily")
            .join("cache"))
    }
    #[cfg(not(windows))]
    {
        Ok(home()?.join("Library").join("Caches").join("emily"))
    }
}

/// `~/Library/Logs/emily` (Windows: `%LOCALAPPDATA%\emily\logs`).
pub fn log_dir() -> Result<PathBuf, CoreError> {
    #[cfg(windows)]
    {
        Ok(windows_dir("LOCALAPPDATA", &["AppData", "Local"])?
            .join("emily")
            .join("logs"))
    }
    #[cfg(not(windows))]
    {
        Ok(home()?.join("Library").join("Logs").join("emily"))
    }
}

/// Create a directory (and parents) if missing, returning it.
pub fn ensure_dir(path: &Path) -> Result<PathBuf, CoreError> {
    std::fs::create_dir_all(path).map_err(|source| CoreError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(path.to_path_buf())
}

/// Expand a leading `~` or `~/` to the home directory. Other paths are returned unchanged.
pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        return home().unwrap_or_else(|_| PathBuf::from(path));
    }
    let rest = path.strip_prefix("~/");
    #[cfg(windows)]
    let rest = rest.or_else(|| path.strip_prefix("~\\"));
    if let Some(rest) = rest
        && let Ok(h) = home()
    {
        return h.join(rest);
    }
    PathBuf::from(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tilde_expansion() {
        let h = home().unwrap();
        assert_eq!(expand_tilde("~"), h);
        assert_eq!(expand_tilde("~/x/y"), h.join("x/y"));
        assert_eq!(expand_tilde("/abs"), PathBuf::from("/abs"));
        assert_eq!(expand_tilde("~other"), PathBuf::from("~other"));
    }
}
