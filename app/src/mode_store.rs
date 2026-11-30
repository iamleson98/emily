//! Changing single settings in the config file without disturbing the rest of it.
//!
//! The menu writes the chosen mode back to `assistant.mode`, and `emily wake calibrate` stores
//! `assistant.wake_extra_keywords`. Both go through [`edit_config`], which edits the file as a
//! `toml_edit` document, so comments, ordering and formatting survive; follows a symlinked
//! config (dotfile repositories) to the real file and replaces *that*, not the link; and
//! writes through a temporary file next to the real target that is renamed over it, so a
//! crash cannot leave half a config behind.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use emily_core::Config;
use emily_core::config::AssistantMode;
use toml_edit::{Array, DocumentMut, Item, Value};

/// The most links followed when resolving a symlinked config (guards against loops).
const MAX_LINKS: usize = 16;

/// The file a write to `path` must replace: `path` itself, or what it points to, through any
/// number of symlinks. The target need not exist yet (a dangling link is created through).
pub fn resolve_target(path: &Path) -> Result<PathBuf> {
    let mut current = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link = std::fs::read_link(&current)
                    .with_context(|| format!("could not read the link {}", current.display()))?;
                // A relative link is relative to the directory that holds it.
                current = match current.parent() {
                    Some(dir) => dir.join(link),
                    None => link,
                };
            }
            Ok(_) => return Ok(current),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(current),
            Err(e) => {
                return Err(e).with_context(|| format!("could not inspect {}", current.display()));
            }
        }
    }
    bail!("too many symbolic links while resolving {}", path.display())
}

/// The TOML spelling of a mode (the serde name, so the config reads it back).
fn mode_name(mode: AssistantMode) -> &'static str {
    match mode {
        AssistantMode::Wake => "wake",
        AssistantMode::Click => "click",
        AssistantMode::Off => "off",
    }
}

/// Make `item` hold `value`, keeping the comment and spacing around the old value.
pub(crate) fn set_value(item: &mut Item, mut value: Value) {
    if let Some(old) = item.as_value() {
        *value.decor_mut() = old.decor().clone();
    }
    *item = Item::Value(value);
}

/// The `[assistant]` table of `doc`, created when missing.
fn assistant_table(doc: &mut DocumentMut) -> Result<&mut dyn toml_edit::TableLike> {
    let item = doc
        .entry("assistant")
        .or_insert_with(|| Item::Table(toml_edit::Table::new()));
    item.as_table_like_mut()
        .context("`assistant` in the config is not a table")
}

/// Set `assistant.mode`. Returns whether anything changed.
fn apply_mode(doc: &mut DocumentMut, mode: AssistantMode) -> Result<bool> {
    let table = assistant_table(doc)?;
    let wanted = mode_name(mode);
    if table
        .get("mode")
        .and_then(Item::as_str)
        .is_some_and(|current| current == wanted)
    {
        return Ok(false);
    }
    let slot = table.entry("mode").or_insert(Item::None);
    set_value(slot, Value::from(wanted));
    Ok(true)
}

/// Set `assistant.wake_extra_keywords`, one array element per line. Returns whether anything
/// changed.
fn apply_keywords(doc: &mut DocumentMut, lines: &[String]) -> Result<bool> {
    let table = assistant_table(doc)?;
    let unchanged = table
        .get("wake_extra_keywords")
        .and_then(Item::as_array)
        .is_some_and(|a| {
            a.len() == lines.len()
                && a.iter()
                    .zip(lines)
                    .all(|(v, l)| v.as_str() == Some(l.as_str()))
        });
    if unchanged || (lines.is_empty() && table.get("wake_extra_keywords").is_none()) {
        return Ok(false);
    }
    let mut array = Array::new();
    for line in lines {
        let mut v = Value::from(line.as_str());
        v.decor_mut().set_prefix("\n    ");
        array.push_formatted(v);
    }
    if !lines.is_empty() {
        array.set_trailing("\n");
        array.set_trailing_comma(true);
    }
    let slot = table.entry("wake_extra_keywords").or_insert(Item::None);
    set_value(slot, Value::Array(array));
    Ok(true)
}

/// Load the config text at `path` (none when the file does not exist yet).
fn read_existing(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("could not read {}", path.display())),
    }
}

/// Write `text` to `target` through a temporary file in the same folder (so the rename stays on
/// one file system), keeping the permissions of the file it replaces.
fn write_atomically(target: &Path, text: &str) -> Result<()> {
    use std::io::Write;

    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    let name = target.file_name().map_or_else(
        || "config.toml".into(),
        |n| n.to_string_lossy().into_owned(),
    );
    let tmp = dir.join(format!(".{name}.emily-{}.tmp", std::process::id()));
    let result = (|| -> Result<()> {
        let mut file = std::fs::File::create(&tmp)
            .with_context(|| format!("could not write {}", tmp.display()))?;
        file.write_all(text.as_bytes())
            .with_context(|| format!("could not write {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("could not write {}", tmp.display()))?;
        if let Ok(meta) = std::fs::metadata(target) {
            // Best effort: the replacement should be as private as the original was.
            let _ = std::fs::set_permissions(&tmp, meta.permissions());
        }
        std::fs::rename(&tmp, target)
            .with_context(|| format!("could not replace {}", target.display()))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Edit the config at `path` with `apply`, which returns whether it changed anything.
///
/// The file is parsed first (a file that is not valid TOML is reported, never overwritten),
/// and the result must still be a valid Emily config before it is written. Returns whether the
/// file changed.
pub(crate) fn edit_config(
    path: &Path,
    apply: impl FnOnce(&mut DocumentMut) -> Result<bool>,
) -> Result<bool> {
    let target = resolve_target(path)?;
    let existing = read_existing(&target)?;
    let mut doc: DocumentMut = match &existing {
        Some(text) => text
            .parse()
            .with_context(|| format!("could not parse {}", target.display()))?,
        None => DocumentMut::new(),
    };
    if !apply(&mut doc)? {
        return Ok(false);
    }
    let text = doc.to_string();
    Config::from_toml(&text).context("the edited config would not be valid; nothing was saved")?;
    write_atomically(&target, &text)?;
    Ok(true)
}

/// Set `assistant.mode` in the config file at `path`, creating the file if needed. Everything
/// else in the file is left exactly as it was. Returns whether the file changed.
pub fn persist_mode(path: &Path, mode: AssistantMode) -> Result<bool> {
    edit_config(path, |doc| apply_mode(doc, mode))
}

/// Set `assistant.wake_extra_keywords` (the lines `emily wake calibrate` learned). An empty
/// list clears them. Returns whether the file changed.
pub fn persist_wake_keywords(path: &Path, lines: &[String]) -> Result<bool> {
    edit_config(path, |doc| apply_keywords(doc, lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    #[test]
    fn creates_the_file_when_missing() {
        let d = dir();
        let path = d.path().join("nested").join("config.toml");
        assert!(persist_mode(&path, AssistantMode::Click).expect("persist"));
        let cfg = Config::load_from(&path).expect("load");
        assert_eq!(cfg.assistant.mode, AssistantMode::Click);
        assert_eq!(
            Config {
                assistant: emily_core::config::AssistantConfig {
                    mode: AssistantMode::Wake,
                    ..cfg.assistant.clone()
                },
                ..cfg
            },
            Config::default()
        );
    }

    #[test]
    fn the_mode_names_are_what_the_config_reads() {
        for mode in [
            AssistantMode::Wake,
            AssistantMode::Click,
            AssistantMode::Off,
        ] {
            let cfg = Config::from_toml(&format!("[assistant]\nmode = \"{}\"", mode_name(mode)))
                .expect("parse");
            assert_eq!(cfg.assistant.mode, mode);
        }
    }

    #[test]
    fn keeps_every_other_setting_and_every_comment() {
        let d = dir();
        let path = d.path().join("config.toml");
        let original = r#"# my settings, hand written
[hotkey]
key = "Cmd+Shift+K"   # my favourite
mode = "toggle"

[assistant]
wake_phrase = "hey computer"
mode = "wake"   # wake, click or off
follow_up_secs = 9

# audio things
[audio]
earcons = false
"#;
        std::fs::write(&path, original).expect("write");
        assert!(persist_mode(&path, AssistantMode::Off).expect("persist"));
        let text = std::fs::read_to_string(&path).expect("read");
        // Byte for byte the same apart from the one value.
        assert_eq!(
            text,
            original.replace("mode = \"wake\"   #", "mode = \"off\"   #")
        );
        let cfg = Config::load_from(&path).expect("load");
        assert_eq!(cfg.assistant.mode, AssistantMode::Off);
        assert_eq!(cfg.assistant.wake_phrase, "hey computer");
        assert_eq!(cfg.assistant.follow_up_secs, 9);
        assert!(!cfg.audio.earcons);
        let leftovers: Vec<_> = std::fs::read_dir(d.path())
            .expect("ls")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from("config.toml")]);
    }

    #[test]
    fn a_missing_mode_or_table_is_added() {
        let d = dir();
        let path = d.path().join("config.toml");
        std::fs::write(&path, "# top\n[hotkey]\nkey = \"Alt+Space\"\n").expect("write");
        assert!(persist_mode(&path, AssistantMode::Click).expect("persist"));
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(
            text.starts_with("# top\n[hotkey]\nkey = \"Alt+Space\"\n"),
            "{text}"
        );
        assert_eq!(
            Config::load_from(&path).expect("load").assistant.mode,
            AssistantMode::Click
        );

        // An [assistant] table without a mode gets one, keeping its other keys.
        std::fs::write(
            &path,
            "[assistant]\n# phrase\nwake_phrase = \"hey jarvis\"\n",
        )
        .expect("write");
        assert!(persist_mode(&path, AssistantMode::Off).expect("persist"));
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(
            text.contains("# phrase\nwake_phrase = \"hey jarvis\""),
            "{text}"
        );
        assert!(text.contains("mode = \"off\""), "{text}");
    }

    #[test]
    fn an_unchanged_mode_leaves_the_file_alone() {
        let d = dir();
        let path = d.path().join("config.toml");
        let original = "# keep me\n[assistant]\nmode = \"click\"\n";
        std::fs::write(&path, original).expect("write");
        assert!(!persist_mode(&path, AssistantMode::Click).expect("persist"));
        assert_eq!(std::fs::read_to_string(&path).expect("read"), original);
    }

    #[test]
    fn a_broken_config_is_reported_not_overwritten() {
        let d = dir();
        let path = d.path().join("config.toml");
        std::fs::write(&path, "this is [not valid").expect("write");
        assert!(persist_mode(&path, AssistantMode::Off).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            "this is [not valid"
        );
        // Valid TOML that is not a valid Emily config is not saved over either.
        let semantic = "[audio]\nbogus = 1\n";
        std::fs::write(&path, semantic).expect("write");
        assert!(persist_mode(&path, AssistantMode::Off).is_err());
        assert_eq!(std::fs::read_to_string(&path).expect("read"), semantic);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_config_is_edited_through_the_link() {
        use std::os::unix::fs::symlink;

        let d = dir();
        let repo = d.path().join("dotfiles");
        std::fs::create_dir_all(&repo).expect("mkdir");
        let real = repo.join("emily.toml");
        std::fs::write(&real, "# in my dotfiles\n[assistant]\nmode = \"wake\"\n").expect("write");
        let link = d.path().join("config.toml");
        symlink(&real, &link).expect("symlink");

        assert!(persist_mode(&link, AssistantMode::Click).expect("persist"));
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("meta")
                .file_type()
                .is_symlink(),
            "the link is still a link"
        );
        assert_eq!(
            std::fs::read_to_string(&real).expect("read"),
            "# in my dotfiles\n[assistant]\nmode = \"click\"\n"
        );
        // No temporary file was left next to the real target or the link.
        assert_eq!(std::fs::read_dir(&repo).expect("ls").count(), 1);
        assert_eq!(std::fs::read_dir(d.path()).expect("ls").count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn relative_chained_and_dangling_links_resolve() {
        use std::os::unix::fs::symlink;

        let d = dir();
        std::fs::create_dir_all(d.path().join("a")).expect("mkdir");
        std::fs::create_dir_all(d.path().join("b")).expect("mkdir");
        // config.toml -> a/one -> ../b/real.toml (relative, two hops, target missing).
        symlink("../b/real.toml", d.path().join("a/one")).expect("symlink");
        symlink("a/one", d.path().join("config.toml")).expect("symlink");
        assert!(persist_mode(&d.path().join("config.toml"), AssistantMode::Off).expect("persist"));
        let real = d.path().join("b/real.toml");
        assert!(real.is_file(), "created through the dangling link");
        assert_eq!(
            Config::load_from(&real).expect("load").assistant.mode,
            AssistantMode::Off
        );

        // A loop is an error, not a hang.
        symlink("loop2", d.path().join("loop1")).expect("symlink");
        symlink("loop1", d.path().join("loop2")).expect("symlink");
        assert!(resolve_target(&d.path().join("loop1")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn the_permissions_of_the_original_survive() {
        use std::os::unix::fs::PermissionsExt;

        let d = dir();
        let path = d.path().join("config.toml");
        std::fs::write(&path, "[assistant]\nmode = \"wake\"\n").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        persist_mode(&path, AssistantMode::Click).expect("persist");
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn wake_keywords_are_written_one_per_line_and_read_back() {
        let d = dir();
        let path = d.path().join("config.toml");
        let original = "# mine\n[assistant]\nmode = \"wake\" # keep\nwake_sensitivity = 0.6\n";
        std::fs::write(&path, original).expect("write");
        let lines = vec![
            "▁HE Y ▁EM I LY @hey_emily".to_owned(),
            "▁HI ▁EM IL Y @hey_emily".to_owned(),
        ];
        assert!(persist_wake_keywords(&path, &lines).expect("persist"));
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(
            text.starts_with("# mine\n[assistant]\nmode = \"wake\" # keep\n"),
            "{text}"
        );
        assert!(text.contains("wake_sensitivity = 0.6"), "{text}");
        assert!(
            text.contains("wake_extra_keywords = [\n    \"▁HE Y"),
            "{text}"
        );
        let cfg = Config::load_from(&path).expect("load");
        assert_eq!(cfg.assistant.wake_extra_keywords, lines);
        assert_eq!(cfg.assistant.wake_sensitivity, 0.6);

        // The same lines again change nothing; new ones replace the old.
        assert!(!persist_wake_keywords(&path, &lines).expect("persist"));
        assert!(persist_wake_keywords(&path, &lines[..1]).expect("persist"));
        assert_eq!(
            Config::load_from(&path)
                .expect("load")
                .assistant
                .wake_extra_keywords,
            lines[..1]
        );
        // And an empty list clears them (without inventing the key when it was never there).
        assert!(persist_wake_keywords(&path, &[]).expect("persist"));
        assert!(
            Config::load_from(&path)
                .expect("load")
                .assistant
                .wake_extra_keywords
                .is_empty()
        );
        let other = d.path().join("other.toml");
        assert!(!persist_wake_keywords(&other, &[]).expect("persist"));
        assert!(!other.exists(), "clearing nothing creates nothing");
    }

    #[cfg(unix)]
    #[test]
    fn wake_keywords_also_go_through_a_symlink() {
        use std::os::unix::fs::symlink;

        let d = dir();
        let real = d.path().join("real.toml");
        std::fs::write(&real, "# c\n[hotkey]\nkey = \"Alt+Space\"\n").expect("write");
        let link = d.path().join("config.toml");
        symlink(&real, &link).expect("symlink");
        persist_wake_keywords(&link, &["▁A B".to_owned()]).expect("persist");
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("meta")
                .file_type()
                .is_symlink()
        );
        let text = std::fs::read_to_string(&real).expect("read");
        assert!(
            text.starts_with("# c\n[hotkey]\nkey = \"Alt+Space\"\n"),
            "{text}"
        );
        assert!(text.contains("▁A B"));
    }
}
