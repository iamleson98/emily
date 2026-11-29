//! `emily config`: show the path, print the effective config, or edit it.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use emily_core::Config;

use super::{ConfigCmd, Ctx};

/// Run a `config` subcommand.
pub fn run(cmd: ConfigCmd, ctx: &Ctx) -> Result<()> {
    match cmd {
        ConfigCmd::Path => {
            println!("{}", ctx.config_path.display());
            Ok(())
        }
        ConfigCmd::Show => show(ctx),
        ConfigCmd::Edit => edit(ctx),
    }
}

fn show(ctx: &Ctx) -> Result<()> {
    let cfg = ctx.load_config()?;
    let origin = if ctx.config_path.exists() {
        ""
    } else {
        " (file not found; showing defaults)"
    };
    println!("# {}{origin}", ctx.config_path.display());
    print!("{}", cfg.to_toml()?);
    Ok(())
}

fn edit(ctx: &Ctx) -> Result<()> {
    ensure_exists(&ctx.config_path)?;
    open_in_editor(&ctx.config_path)?;
    match Config::load_from(&ctx.config_path) {
        Ok(_) => println!(
            "Config is valid. Choose \"Reload Config\" in the menu (or restart Emily) to apply it."
        ),
        Err(e) => println!("Warning: the config does not load yet: {e}"),
    }
    Ok(())
}

/// Create the config file with the default settings if it does not exist.
pub fn ensure_exists(path: &Path) -> Result<()> {
    if !path.exists() {
        Config::default()
            .save_to(path)
            .with_context(|| format!("could not create {}", path.display()))?;
    }
    Ok(())
}

/// How to open a file for editing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorCommand {
    /// Run the editor setting (`code -w`, `vim`) with the path added.
    Shell(String),
    /// macOS `open -t` (TextEdit or the default text editor).
    OpenText,
}

/// Choose the editor from `$VISUAL`, then `$EDITOR`, falling back to `open -t`.
pub fn pick_editor(visual: Option<&str>, editor: Option<&str>) -> EditorCommand {
    [visual, editor]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map_or(EditorCommand::OpenText, |s| {
            EditorCommand::Shell(s.to_owned())
        })
}

/// `$EDITOR path` through `sh -c`, so that editors with arguments (`code -w`) work. The path is
/// the script's `$1`, never spliced into it.
#[cfg(not(windows))]
fn shell_editor(editor: &str, path: &Path) -> Command {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(format!("{editor} \"$1\""))
        .arg("emily-edit")
        .arg(path);
    cmd
}

/// `$EDITOR path` on Windows, without a shell: the editor setting is split at spaces (so
/// `code -w` works, but a program path with spaces does not) and the path is the last argument.
#[cfg(windows)]
fn shell_editor(editor: &str, path: &Path) -> Command {
    let mut words = editor.split_whitespace();
    let mut cmd = Command::new(words.next().unwrap_or("notepad.exe"));
    cmd.args(words).arg(path);
    cmd
}

/// The system's text editor: TextEdit through `open -t`, or Notepad.
#[cfg(not(windows))]
fn text_editor(path: &Path) -> Command {
    let mut cmd = Command::new("open");
    cmd.arg("-t").arg(path);
    cmd
}

/// The system's text editor on Windows: Notepad.
#[cfg(windows)]
fn text_editor(path: &Path) -> Command {
    let mut cmd = Command::new("notepad.exe");
    cmd.arg(path);
    cmd
}

/// Open `path` in the user's editor and wait for terminal editors to exit.
pub fn open_in_editor(path: &Path) -> Result<()> {
    let visual = std::env::var("VISUAL").ok();
    let editor = std::env::var("EDITOR").ok();
    let mut cmd = match pick_editor(visual.as_deref(), editor.as_deref()) {
        EditorCommand::Shell(editor) => shell_editor(&editor, path),
        EditorCommand::OpenText => text_editor(path),
    };
    let status = cmd
        .status()
        .with_context(|| format!("could not start the editor for {}", path.display()))?;
    if !status.success() {
        bail!("the editor exited with {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_selection() {
        assert_eq!(
            pick_editor(Some("code -w"), Some("vim")),
            EditorCommand::Shell("code -w".into())
        );
        assert_eq!(
            pick_editor(None, Some("vim")),
            EditorCommand::Shell("vim".into())
        );
        assert_eq!(
            pick_editor(Some("  "), Some("nano")),
            EditorCommand::Shell("nano".into())
        );
        assert_eq!(pick_editor(None, None), EditorCommand::OpenText);
        assert_eq!(pick_editor(Some(""), Some("")), EditorCommand::OpenText);
    }

    #[test]
    fn ensure_exists_writes_loadable_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("config.toml");
        ensure_exists(&path).expect("create");
        assert_eq!(Config::load_from(&path).expect("load"), Config::default());
        // An existing file is left alone.
        std::fs::write(&path, "[hotkey]\nmode = \"toggle\"\n").expect("write");
        ensure_exists(&path).expect("noop");
        assert!(
            std::fs::read_to_string(&path)
                .expect("read")
                .contains("toggle")
        );
    }
}
