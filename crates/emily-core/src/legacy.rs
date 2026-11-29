//! One-time migration from the assistant's old name.
//!
//! The assistant used to be called "javis". Its folders, Keychain items and memory index carried
//! that name; this module moves them to the new names so an existing installation keeps its
//! settings, models, memories, wake-word calibration and API keys. This is the only place in the
//! workspace that spells the old name, apart from the code that removes the old installation.
//!
//! Nothing here deletes user data: folders are renamed (same volume, instant), a folder whose
//! new name already exists is left alone, and an old Keychain item is deleted only after its
//! value was stored under the new service.

use std::path::{Path, PathBuf};

/// The old name, as used in folder and file names.
const OLD_NAME: &str = "javis";
/// The new name, as used in folder and file names.
const NEW_NAME: &str = "emily";

/// The Keychain service the assistant stored its keys under before the rename.
pub const KEYCHAIN_SERVICE: &str = "javis";
/// The memory index file name before the rename.
pub const OLD_INDEX_FILE: &str = ".javis-index.sqlite";
/// The lock file name in the data folder before the rename. A copy of the assistant started
/// under the old name still holds it, and `emily install` asks that copy to quit.
pub const OLD_LOCK_FILE: &str = "javis.lock";
/// The workspace folder (under `~`) the assistant used before the rename; it holds the user's
/// own files and is never moved or touched, only used when it already exists.
pub const OLD_WORKSPACE: &str = "~/Documents/Javis";
/// The LaunchAgent label (and bundle identifier) before the rename.
pub const OLD_LAUNCH_AGENT_LABEL: &str = "dev.javis.agent";
/// The command-line tool's file name before the rename.
pub const OLD_BINARY_NAME: &str = "javis";

/// What happened to one folder or file that carries the old name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing to migrate: the old one does not exist, or the new one is already in place and
    /// the old one is not there.
    Nothing,
    /// The old one was renamed to the new name.
    Moved {
        /// Where it was.
        from: PathBuf,
        /// Where it is now.
        to: PathBuf,
    },
    /// Both exist; neither was touched.
    BothExist {
        /// The old one.
        old: PathBuf,
        /// The new one.
        new: PathBuf,
    },
    /// The rename failed; nothing was changed.
    Failed {
        /// The old one.
        old: PathBuf,
        /// Why.
        reason: String,
    },
}

impl Outcome {
    /// A line for the log, or `None` when there is nothing to say.
    pub fn message(&self) -> Option<String> {
        match self {
            Self::Nothing => None,
            Self::Moved { from, to } => {
                Some(format!("moved {} to {}", from.display(), to.display()))
            }
            Self::BothExist { old, new } => Some(format!(
                "both {} and {} exist; using the new one and leaving the old one alone (merge or delete it yourself)",
                old.display(),
                new.display()
            )),
            Self::Failed { old, reason } => Some(format!(
                "could not move {} to its new name: {reason}",
                old.display()
            )),
        }
    }

    /// Is this a problem worth a warning (rather than a note)?
    pub fn is_warning(&self) -> bool {
        matches!(self, Self::BothExist { .. } | Self::Failed { .. })
    }
}

/// Rename `old` to `new` when `old` exists and `new` does not.
pub fn migrate_path(old: &Path, new: &Path) -> Outcome {
    // `symlink_metadata`: a dangling or symlinked old path still counts as there.
    if old.symlink_metadata().is_err() {
        return Outcome::Nothing;
    }
    if new.symlink_metadata().is_ok() {
        return Outcome::BothExist {
            old: old.to_path_buf(),
            new: new.to_path_buf(),
        };
    }
    if let Some(parent) = new.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        return Outcome::Failed {
            old: old.to_path_buf(),
            reason: e.to_string(),
        };
    }
    match std::fs::rename(old, new) {
        Ok(()) => Outcome::Moved {
            from: old.to_path_buf(),
            to: new.to_path_buf(),
        },
        Err(e) => Outcome::Failed {
            old: old.to_path_buf(),
            reason: e.to_string(),
        },
    }
}

/// The three folders of one installation: where each lives under `home`.
fn locations(home: &Path, name: &str) -> [PathBuf; 3] {
    [
        home.join(".config").join(name),
        home.join("Library").join("Application Support").join(name),
        home.join("Library").join("Logs").join(name),
    ]
}

/// Migrate the config, data and log folders under `home`, then the files inside them that carry
/// the old name. `config_overridden` / `data_overridden` skip the folder whose location the
/// user set by hand (environment variable); the old default is then left alone.
pub fn migrate_in(home: &Path, config_overridden: bool, data_overridden: bool) -> Vec<Outcome> {
    let old = locations(home, OLD_NAME);
    let new = locations(home, NEW_NAME);
    let mut out = Vec::new();
    // Which of config / data / logs actually moved (the config's paths are only rewritten for
    // those: a folder that was left alone still has its old name).
    let mut moved = [false; 3];
    for (i, (old, new)) in old.iter().zip(&new).enumerate() {
        let skip = (i == 0 && config_overridden) || (i == 1 && data_overridden);
        if !skip {
            let outcome = migrate_path(old, new);
            moved[i] = matches!(outcome, Outcome::Moved { .. });
            out.push(outcome);
        }
    }
    // Only after every move was attempted, so the file is rewritten once and a failed move
    // cannot leave it pointing at a folder that is not there.
    if moved[0] {
        out.extend(rewrite_config_paths(&new[0].join("config.toml"), moved));
    }
    if !data_overridden {
        out.extend(migrate_index_files(&new[1].join("memory")));
        // The log files carry the name too (`javis.log.2026-...`).
        out.extend(migrate_log_files(&new[2]));
    }
    out.retain(|o| *o != Outcome::Nothing);
    out
}

/// Point the paths in a migrated config file at the renamed folders (a `python = "~/Library/
/// Application Support/javis/..."` would otherwise lead nowhere). `moved` says which of the
/// config, data and log folders was renamed; only the prefixes of those are rewritten. The file
/// is kept as `config.toml.before-rename` first. Returns a note when the file was rewritten.
fn rewrite_config_paths(file: &Path, moved: [bool; 3]) -> Option<Outcome> {
    let text = std::fs::read_to_string(file).ok()?;
    let mut fixed = text.clone();
    let prefixes = [
        (moved[0], ".config"),
        (moved[1], "Application Support"),
        (moved[2], "Library/Logs"),
    ];
    for (did_move, prefix) in prefixes {
        if did_move {
            fixed = fixed.replace(
                &format!("{prefix}/{OLD_NAME}"),
                &format!("{prefix}/{NEW_NAME}"),
            );
        }
    }
    if fixed == text {
        return None;
    }
    let backup = file.with_extension("toml.before-rename");
    let result = std::fs::write(&backup, &text).and_then(|()| std::fs::write(file, &fixed));
    Some(match result {
        Ok(()) => Outcome::Moved {
            from: backup,
            to: file.to_path_buf(),
        },
        Err(e) => Outcome::Failed {
            old: file.to_path_buf(),
            reason: format!("could not update the folder names inside the config: {e}"),
        },
    })
}

/// The lock files an Emily of the old name may hold under `home`: in the old data folder, and
/// in the new one (a copy that kept running while the folder was renamed under it still holds
/// the file by its old name, now inside the new folder).
pub fn old_lock_files(home: &Path) -> [PathBuf; 2] {
    [
        locations(home, OLD_NAME)[1].join(OLD_LOCK_FILE),
        locations(home, NEW_NAME)[1].join(OLD_LOCK_FILE),
    ]
}

/// Rename `.javis-index.sqlite` (and its `-wal` / `-shm` siblings) in `dir` to the new name,
/// for each one whose new name is missing.
pub fn migrate_index_files(dir: &Path) -> Vec<Outcome> {
    let new_index = new_index_file();
    let mut out = Vec::new();
    for suffix in ["", "-wal", "-shm"] {
        let old = dir.join(format!("{OLD_INDEX_FILE}{suffix}"));
        let new = dir.join(format!("{new_index}{suffix}"));
        // The siblings only make sense next to their database: when the new database exists
        // already, an old one is left alone and not reported as a conflict (it is derived data,
        // rebuilt from the memory files).
        if new.symlink_metadata().is_ok() {
            continue;
        }
        out.push(migrate_path(&old, &new));
    }
    out
}

/// The memory index file name now: the old one with the new name.
fn new_index_file() -> String {
    OLD_INDEX_FILE.replace(OLD_NAME, NEW_NAME)
}

/// Rename `javis.log*` files in a log folder to `emily.log*`.
fn migrate_log_files(dir: &Path) -> Vec<Outcome> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let prefix = format!("{OLD_NAME}.log");
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(rest) = name.strip_prefix(&prefix) {
            out.push(migrate_path(
                &entry.path(),
                &dir.join(format!("{NEW_NAME}.log{rest}")),
            ));
        }
    }
    out
}

/// Migrate the real folders (`~/.config`, `~/Library/...`) once, early at startup and before the
/// configuration is read. Returns what happened, for the caller to log once logging is up.
pub fn migrate_all() -> Vec<Outcome> {
    // The old name only ever shipped on macOS, so there is nothing to migrate elsewhere.
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
    #[cfg(target_os = "macos")]
    migrate_all_macos()
}

#[cfg(target_os = "macos")]
fn migrate_all_macos() -> Vec<Outcome> {
    let Some(home) = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
    else {
        return Vec::new();
    };
    let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    migrate_in(&home, set("EMILY_CONFIG"), set("EMILY_DATA_DIR"))
}

/// A Keychain service's items, by account. [`crate::secrets`] runs on the real Keychain; tests
/// use an in-memory one.
pub trait KeyStore {
    /// The secret stored for `account` under `service`, if any.
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, String>;
    /// Store a secret, replacing any existing value.
    fn set(&self, service: &str, account: &str, value: &str) -> Result<(), String>;
    /// Delete a secret; a missing one is not an error.
    fn delete(&self, service: &str, account: &str) -> Result<(), String>;
}

/// Read a secret from `service`; when it is missing there, look under the old service and, if
/// found, move it: store it under `service`, delete the old item, return the value. When the
/// value cannot be stored under the new service the old item is kept (and still returned).
pub fn get_with_fallback(
    store: &dyn KeyStore,
    service: &str,
    account: &str,
) -> Result<Option<String>, String> {
    if let Some(v) = store.get(service, account)? {
        return Ok(Some(v));
    }
    // A failing lookup under the old name (a denied prompt, say) is no reason to fail.
    let Some(value) = store
        .get(KEYCHAIN_SERVICE, account)
        .ok()
        .flatten()
        .filter(|v| !v.trim().is_empty())
    else {
        return Ok(None);
    };
    match store.set(service, account, &value) {
        Ok(()) => {
            if let Err(e) = store.delete(KEYCHAIN_SERVICE, account) {
                tracing::warn!("could not delete the old Keychain item for `{account}`: {e}");
            }
        }
        Err(e) => tracing::warn!("could not move the Keychain item for `{account}`: {e}"),
    }
    Ok(Some(value))
}

/// Delete a secret from `service` and from the old service, so a removed key does not come back
/// from the old item.
pub fn delete_everywhere(store: &dyn KeyStore, service: &str, account: &str) -> Result<(), String> {
    store.delete(service, account)?;
    store.delete(KEYCHAIN_SERVICE, account)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    #[derive(Default)]
    struct Mem {
        items: RefCell<HashMap<(String, String), String>>,
        fail_set: bool,
    }

    impl Mem {
        fn with(items: &[(&str, &str, &str)]) -> Self {
            let m = Self::default();
            for (s, a, v) in items {
                m.items
                    .borrow_mut()
                    .insert(((*s).into(), (*a).into()), (*v).into());
            }
            m
        }
        fn has(&self, s: &str, a: &str) -> bool {
            self.items.borrow().contains_key(&(s.into(), a.into()))
        }
    }

    impl KeyStore for Mem {
        fn get(&self, s: &str, a: &str) -> Result<Option<String>, String> {
            Ok(self.items.borrow().get(&(s.into(), a.into())).cloned())
        }
        fn set(&self, s: &str, a: &str, v: &str) -> Result<(), String> {
            if self.fail_set {
                return Err("denied".into());
            }
            self.items
                .borrow_mut()
                .insert((s.into(), a.into()), v.into());
            Ok(())
        }
        fn delete(&self, s: &str, a: &str) -> Result<(), String> {
            self.items.borrow_mut().remove(&(s.into(), a.into()));
            Ok(())
        }
    }

    #[test]
    fn a_key_under_the_new_service_is_used_and_the_old_one_untouched() {
        let m = Mem::with(&[("emily", "openai", "new"), ("javis", "openai", "old")]);
        assert_eq!(
            get_with_fallback(&m, "emily", "openai").unwrap().as_deref(),
            Some("new")
        );
        assert!(m.has("javis", "openai"));
    }

    #[test]
    fn a_key_only_under_the_old_service_is_moved() {
        let m = Mem::with(&[("javis", "openai", "old")]);
        assert_eq!(
            get_with_fallback(&m, "emily", "openai").unwrap().as_deref(),
            Some("old")
        );
        assert!(m.has("emily", "openai"));
        assert!(!m.has("javis", "openai"));
        // The next read does not need the fallback.
        assert_eq!(
            get_with_fallback(&m, "emily", "openai").unwrap().as_deref(),
            Some("old")
        );
    }

    #[test]
    fn a_missing_key_stays_missing() {
        let m = Mem::default();
        assert_eq!(get_with_fallback(&m, "emily", "openai").unwrap(), None);
    }

    #[test]
    fn the_old_item_is_kept_when_it_cannot_be_stored_under_the_new_service() {
        let mut m = Mem::with(&[("javis", "openai", "old")]);
        m.fail_set = true;
        assert_eq!(
            get_with_fallback(&m, "emily", "openai").unwrap().as_deref(),
            Some("old")
        );
        assert!(m.has("javis", "openai"));
        assert!(!m.has("emily", "openai"));
    }

    #[test]
    fn removing_a_key_removes_the_old_item_too() {
        let m = Mem::with(&[("emily", "openai", "new"), ("javis", "openai", "old")]);
        delete_everywhere(&m, "emily", "openai").unwrap();
        assert!(!m.has("emily", "openai") && !m.has("javis", "openai"));
        assert_eq!(get_with_fallback(&m, "emily", "openai").unwrap(), None);
    }

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "emily-legacy-test-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn put(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn old_folders_are_renamed_with_their_contents() {
        let home = tmp("move");
        let [oc, od, ol] = locations(&home, OLD_NAME);
        put(&oc.join("config.toml"), "cfg");
        put(&od.join("models/m.bin"), "model");
        put(&od.join("memory").join(OLD_INDEX_FILE), "idx");
        put(
            &od.join("memory").join(format!("{OLD_INDEX_FILE}-wal")),
            "w",
        );
        put(&od.join("memory/a.md"), "mem");
        put(&ol.join("javis.log.2026-01-01"), "log");
        let out = migrate_in(&home, false, false);
        assert!(out.iter().all(|o| !o.is_warning()), "{out:?}");
        let [nc, nd, nl] = locations(&home, NEW_NAME);
        assert_eq!(
            std::fs::read_to_string(nc.join("config.toml")).unwrap(),
            "cfg"
        );
        assert_eq!(
            std::fs::read_to_string(nd.join("models/m.bin")).unwrap(),
            "model"
        );
        assert_eq!(
            std::fs::read_to_string(nd.join("memory/a.md")).unwrap(),
            "mem"
        );
        assert_eq!(
            std::fs::read_to_string(nd.join("memory/.emily-index.sqlite")).unwrap(),
            "idx"
        );
        assert!(nd.join("memory/.emily-index.sqlite-wal").exists());
        assert!(!nd.join("memory").join(OLD_INDEX_FILE).exists());
        assert!(nl.join("emily.log.2026-01-01").exists());
        assert!(!oc.exists() && !od.exists() && !ol.exists());
        // Running it again changes nothing.
        assert!(migrate_in(&home, false, false).is_empty());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn paths_inside_a_moved_config_follow_the_renamed_folders() {
        let home = tmp("cfgpaths");
        let [oc, od, _] = locations(&home, OLD_NAME);
        put(
            &oc.join("config.toml"),
            "python = \"~/Library/Application Support/javis/vieneu/bin/python\"\n",
        );
        put(&od.join("vieneu/bin/python"), "py");
        migrate_in(&home, false, false);
        let [nc, _, _] = locations(&home, NEW_NAME);
        assert_eq!(
            std::fs::read_to_string(nc.join("config.toml")).unwrap(),
            "python = \"~/Library/Application Support/emily/vieneu/bin/python\"\n"
        );
        assert!(nc.join("config.toml.before-rename").exists());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn only_the_prefixes_of_folders_that_moved_are_rewritten() {
        let home = tmp("cfgprefix");
        let [oc, od, _] = locations(&home, OLD_NAME);
        let [_, nd, _] = locations(&home, NEW_NAME);
        let text = "a = \"~/Library/Application Support/javis/x\"\nb = \"~/.config/javis/y\"\n";
        put(&oc.join("config.toml"), text);
        // The data folder exists under both names: it is left alone, so its prefix stays.
        put(&od.join("x"), "old data");
        put(&nd.join("x"), "new data");
        let out = migrate_in(&home, false, false);
        assert!(out.iter().any(|o| matches!(o, Outcome::BothExist { .. })));
        let [nc, _, _] = locations(&home, NEW_NAME);
        assert_eq!(
            std::fs::read_to_string(nc.join("config.toml")).unwrap(),
            "a = \"~/Library/Application Support/javis/x\"\nb = \"~/.config/emily/y\"\n"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn the_old_lock_files_are_looked_for_in_both_data_folders() {
        let [a, b] = old_lock_files(Path::new("/h"));
        assert_eq!(
            a,
            Path::new("/h/Library/Application Support/javis/javis.lock")
        );
        assert_eq!(
            b,
            Path::new("/h/Library/Application Support/emily/javis.lock")
        );
    }

    #[test]
    fn when_both_exist_the_old_folder_is_left_alone() {
        let home = tmp("both");
        let [oc, od, _] = locations(&home, OLD_NAME);
        let [nc, _, _] = locations(&home, NEW_NAME);
        put(&oc.join("config.toml"), "old");
        put(&nc.join("config.toml"), "new");
        put(&od.join("x"), "data");
        let out = migrate_in(&home, false, false);
        assert!(out.iter().any(|o| matches!(o, Outcome::BothExist { .. })));
        assert_eq!(
            std::fs::read_to_string(oc.join("config.toml")).unwrap(),
            "old"
        );
        assert_eq!(
            std::fs::read_to_string(nc.join("config.toml")).unwrap(),
            "new"
        );
        // The data folder, with no new one, still moved.
        assert!(!od.exists());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_folder_the_user_placed_by_hand_is_not_moved() {
        let home = tmp("override");
        let [oc, od, _] = locations(&home, OLD_NAME);
        put(&oc.join("config.toml"), "c");
        put(&od.join("x"), "d");
        migrate_in(&home, true, true);
        assert!(oc.exists() && od.exists());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_fresh_home_has_nothing_to_migrate() {
        let home = tmp("fresh");
        assert!(migrate_in(&home, false, false).is_empty());
        assert!(!home.join(".config").exists());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn an_existing_new_index_keeps_the_old_one_untouched() {
        let dir = tmp("index");
        put(&dir.join(OLD_INDEX_FILE), "old");
        put(&dir.join(".emily-index.sqlite"), "new");
        assert!(
            migrate_index_files(&dir)
                .iter()
                .all(|o| *o == Outcome::Nothing)
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(".emily-index.sqlite")).unwrap(),
            "new"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
