//! Well-known locations on disk.

use std::path::{Path, PathBuf};

use crate::error::CoreError;

fn home() -> Result<PathBuf, CoreError> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or(CoreError::NoHome)
}

/// `~/.config/javis/config.toml`, or `$JAVIS_CONFIG` if set.
pub fn config_file() -> Result<PathBuf, CoreError> {
    if let Some(p) = std::env::var_os("JAVIS_CONFIG").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    Ok(home()?.join(".config").join("javis").join("config.toml"))
}

/// `~/Library/Application Support/javis`, or `$JAVIS_DATA_DIR` if set.
pub fn data_dir() -> Result<PathBuf, CoreError> {
    if let Some(p) = std::env::var_os("JAVIS_DATA_DIR").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    Ok(home()?
        .join("Library")
        .join("Application Support")
        .join("javis"))
}

/// Directory holding downloaded models.
pub fn models_dir() -> Result<PathBuf, CoreError> {
    Ok(data_dir()?.join("models"))
}

/// `~/Library/Logs/javis`.
pub fn log_dir() -> Result<PathBuf, CoreError> {
    Ok(home()?.join("Library").join("Logs").join("javis"))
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
    if let Some(rest) = path.strip_prefix("~/")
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
