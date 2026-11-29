//! `emily install`: put `Emily.app` in Applications and make it start at login.
//!
//! Build the bundle first with `scripts/bundle.sh` (it produces `dist/Emily.app`). This copies
//! it to `/Applications`, or to `~/Applications` when `/Applications` is not writable, then
//! registers the bundle's own binary as the login item, which also starts it right away.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use emily_core::legacy;

use crate::cli::InstallArgs;
use crate::cli::login_item::{self, BUNDLE_NAME, LEGACY_BUNDLE_EXE, LEGACY_BUNDLE_NAME};
use crate::instance::{self, STOP_TIMEOUT};

/// Where the bundle is looked for when `--bundle` is not given: the bundle this binary runs
/// from, then `dist/Emily.app` under the working directory.
pub fn find_bundle(explicit: Option<&Path>, current_exe: &Path, cwd: &Path) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.to_path_buf());
    }
    let enclosing = current_exe
        .ancestors()
        .find(|a| a.extension().is_some_and(|e| e == "app"))
        .map(Path::to_path_buf);
    enclosing.or_else(|| {
        let dist = cwd.join("dist").join(BUNDLE_NAME);
        dist.is_dir().then_some(dist)
    })
}

/// Where the bundle goes: `/Applications` if it can be written to, else `~/Applications`.
pub fn destination(system_writable: bool, home: &Path) -> PathBuf {
    if system_writable {
        Path::new("/Applications").join(BUNDLE_NAME)
    } else {
        home.join("Applications").join(BUNDLE_NAME)
    }
}

/// The app of the assistant's old name next to `dest` (`/Applications/Javis.app` when `dest` is
/// `/Applications/Emily.app`): the one exact path `install` replaces.
pub fn legacy_bundle(dest: &Path) -> Option<PathBuf> {
    dest.parent().map(|dir| dir.join(LEGACY_BUNDLE_NAME))
}

/// Remove the old `Javis.app` beside `dest`, if it is there and is an app bundle of ours (it has
/// our executable). Anything else at that path is left alone. Returns whether one was removed.
fn remove_legacy_bundle(dest: &Path) -> bool {
    let Some(old) = legacy_bundle(dest) else {
        return false;
    };
    if old == dest || !old.join(LEGACY_BUNDLE_EXE).is_file() {
        return false;
    }
    match std::fs::remove_dir_all(&old) {
        Ok(()) => true,
        Err(e) => {
            eprintln!(
                "Could not remove the old {} ({e}); delete it yourself so there is a single app.",
                old.display()
            );
            false
        }
    }
}

/// Is the file at `path` the command-line tool of the old name, built from this project? A
/// symlink counts when it points at an app bundle's executable or at a file named like ours;
/// a regular file when it carries the old LaunchAgent label, which the tool embeds.
fn is_legacy_binary(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        let Ok(target) = std::fs::read_link(path) else {
            return false;
        };
        let name = target.file_name().and_then(|n| n.to_str()).unwrap_or("");
        return name == legacy::OLD_BINARY_NAME
            || name == "emily"
            || target.ends_with(LEGACY_BUNDLE_EXE)
            || target.ends_with("Contents/MacOS/emily");
    }
    if !meta.is_file() {
        return false;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let needle = legacy::OLD_LAUNCH_AGENT_LABEL.as_bytes();
    bytes.windows(needle.len()).any(|w| w == needle)
}

/// Remove `~/.local/bin/javis` (the old command-line tool), if it is ours. Returns whether one
/// was removed. Anything else at that path is left alone.
fn remove_legacy_cli(home: &Path) -> bool {
    let old = home
        .join(".local")
        .join("bin")
        .join(legacy::OLD_BINARY_NAME);
    if !is_legacy_binary(&old) {
        return false;
    }
    match std::fs::remove_file(&old) {
        Ok(()) => true,
        Err(e) => {
            eprintln!(
                "Could not remove the old {} ({e}); delete it yourself.",
                old.display()
            );
            false
        }
    }
}

/// Point `~/.local/bin/emily` at the installed app's executable, so `emily` works in a terminal.
/// An existing link of ours is replaced; any other file at that path is left alone.
fn link_cli(home: &Path, exe: &Path) -> Result<PathBuf, String> {
    let bin = home.join(".local").join("bin");
    let link = bin.join("emily");
    if std::fs::read_link(&link).ok().as_deref() == Some(exe) {
        return Ok(link);
    }
    if std::fs::symlink_metadata(&link).is_ok() {
        if !is_legacy_binary(&link) {
            return Err(format!("{} exists and is not ours", link.display()));
        }
        std::fs::remove_file(&link)
            .map_err(|e| format!("could not replace {}: {e}", link.display()))?;
    }
    std::fs::create_dir_all(&bin)
        .map_err(|e| format!("could not create {}: {e}", bin.display()))?;
    std::os::unix::fs::symlink(exe, &link)
        .map_err(|e| format!("could not create {}: {e}", link.display()))?;
    Ok(link)
}

/// Can files be created in `dir`? (Checked by trying: group permissions and ACLs make the mode
/// bits unreliable, and `/Applications` is writable for administrators only.)
fn is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".emily-write-test-{}", std::process::id()));
    match std::fs::File::create(&probe) {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Copy a bundle with `ditto`, which keeps code signatures, extended attributes and symlinks
/// intact (a plain recursive copy can break the signature).
fn copy_bundle(from: &Path, to: &Path) -> Result<()> {
    if to.exists() {
        std::fs::remove_dir_all(to)
            .with_context(|| format!("could not remove the old {}", to.display()))?;
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    let status = Command::new("ditto")
        .arg(from)
        .arg(to)
        .status()
        .context("could not run `ditto`")?;
    if !status.success() {
        bail!(
            "`ditto` failed to copy {} to {}",
            from.display(),
            to.display()
        );
    }
    Ok(())
}

/// Run `emily install`.
pub fn run(args: InstallArgs) -> Result<()> {
    let current = std::env::current_exe().context("could not determine the current executable")?;
    let cwd = std::env::current_dir().context("could not determine the working directory")?;
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .context("HOME is not set")?;

    let Some(bundle) = find_bundle(args.bundle.as_deref(), &current, &cwd) else {
        bail!(
            "no Emily.app to install. Build it first with `scripts/bundle.sh` (it creates dist/Emily.app), then run `emily install` from the same folder, or pass `--bundle <PATH>`."
        );
    };
    if !bundle.join("Contents/MacOS/emily").is_file() {
        bail!("{} is not an Emily app bundle", bundle.display());
    }

    // A running Emily holds the old bundle open and the microphone and the lock: ask it to quit
    // (it saves its memories first) before anything is replaced.
    // A copy started under the old name holds the lock file of the old name (in the old or the
    // new data folder). All of them are stopped before `copy_bundle` replaces any bundle.
    let mut locks = vec![instance::lock_path()?];
    locks.extend(instance::legacy_lock_paths());
    for pid in instance::stop_all(&locks, STOP_TIMEOUT, instance::sigterm)? {
        println!("Asked the running Emily (pid {pid}) to quit.");
    }

    let dest = destination(is_writable(Path::new("/Applications")), &home);
    if bundle.canonicalize().ok() == dest.canonicalize().ok() && dest.exists() {
        println!("{} is already installed.", dest.display());
    } else {
        copy_bundle(&bundle, &dest)?;
        println!("Installed {}", dest.display());
    }

    if remove_legacy_bundle(&dest) {
        println!("Removed the old {LEGACY_BUNDLE_NAME} (the app is now called Emily).");
    }

    if login_item::remove_legacy(&home) {
        println!("Removed the old login item (it is now registered under the new name).");
    }
    if remove_legacy_cli(&home) {
        println!("Removed the old ~/.local/bin/javis (the command is now `emily`).");
    }

    let exe = dest.join("Contents/MacOS/emily");
    match link_cli(&home, &exe) {
        Ok(link) => {
            println!("The `emily` command is {}.", link.display());
            let bin = link.parent().map(Path::to_path_buf).unwrap_or_default();
            let on_path = std::env::var_os("PATH")
                .is_some_and(|p| std::env::split_paths(&p).any(|d| d == bin));
            if !on_path {
                println!(
                    "Add it to your PATH: echo 'export PATH=\"$HOME/.local/bin:$PATH\"' >> ~/.zshrc"
                );
            }
        }
        Err(e) => eprintln!(
            "Could not add the `emily` command ({e}). Run {} instead.",
            exe.display()
        ),
    }
    match login_item::install_for(&exe) {
        Ok(()) => println!("Emily will start at every login (and is starting now)."),
        Err(e) => {
            eprintln!("Could not register the login item: {e:#}");
            // Still useful: start it once.
            let _ = Command::new("open").arg(&dest).status();
        }
    }
    println!(
        "macOS will ask for microphone access the first time. Click the Emily icon in the menu bar to talk, or say \"Hey Emily\"."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_links_to_the_app_and_leaves_foreign_files_alone() {
        let home = tempfile::tempdir().expect("tempdir");
        let exe = home.path().join("Emily.app/Contents/MacOS/emily");
        let link = link_cli(home.path(), &exe).expect("link");
        assert_eq!(std::fs::read_link(&link).expect("read_link"), exe);
        // Again: still fine, same target.
        assert_eq!(link_cli(home.path(), &exe).expect("relink"), link);
        // An old link of ours is replaced.
        std::fs::remove_file(&link).expect("rm");
        std::os::unix::fs::symlink("/old/Emily.app/Contents/MacOS/emily", &link).expect("symlink");
        link_cli(home.path(), &exe).expect("replace");
        assert_eq!(std::fs::read_link(&link).expect("read_link"), exe);
        // Someone else's file stays.
        std::fs::remove_file(&link).expect("rm");
        std::fs::write(&link, "#!/bin/sh\n").expect("write");
        assert!(link_cli(home.path(), &exe).is_err());
        assert!(link.is_file());
    }

    #[test]
    fn the_old_app_is_found_next_to_the_new_one_only() {
        assert_eq!(
            legacy_bundle(Path::new("/Applications/Emily.app")),
            Some(PathBuf::from("/Applications/Javis.app"))
        );
    }

    #[test]
    fn only_a_bundle_of_ours_at_the_old_path_is_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("Emily.app");
        let old = dir.path().join("Javis.app");
        // Nothing there.
        assert!(!remove_legacy_bundle(&dest));
        // A folder that is not our app bundle is left alone.
        std::fs::create_dir_all(old.join("Contents")).expect("mkdir");
        assert!(!remove_legacy_bundle(&dest));
        assert!(old.exists());
        // Our old app goes; the new one is untouched.
        std::fs::create_dir_all(old.join("Contents/MacOS")).expect("mkdir");
        std::fs::write(old.join(LEGACY_BUNDLE_EXE), "x").expect("write");
        std::fs::create_dir_all(&dest).expect("mkdir");
        assert!(remove_legacy_bundle(&dest));
        assert!(!old.exists());
        assert!(dest.exists());
    }

    #[test]
    fn only_our_old_command_line_tool_is_removed() {
        let home = tempfile::tempdir().expect("tempdir");
        let bin = home.path().join(".local/bin");
        std::fs::create_dir_all(&bin).expect("mkdir");
        let old = bin.join("javis");
        // Nothing there.
        assert!(!remove_legacy_cli(home.path()));
        // Somebody else's file of that name is left alone.
        std::fs::write(&old, "#!/bin/sh\necho hi\n").expect("write");
        assert!(!remove_legacy_cli(home.path()));
        assert!(old.exists());
        // Our binary goes.
        std::fs::write(&old, "\0\0dev.javis.agent\0\0").expect("write");
        assert!(remove_legacy_cli(home.path()));
        assert!(!old.exists());
        // So does a symlink to an app bundle's executable, but not one to something unrelated.
        std::os::unix::fs::symlink("/Applications/Emily.app/Contents/MacOS/javis", &old)
            .expect("symlink");
        assert!(remove_legacy_cli(home.path()));
        std::os::unix::fs::symlink("/usr/bin/true", &old).expect("symlink");
        assert!(!remove_legacy_cli(home.path()));
        assert!(old.symlink_metadata().is_ok());
    }

    #[test]
    fn the_destination_falls_back_to_the_users_applications() {
        let home = Path::new("/Users/me");
        assert_eq!(
            destination(true, home),
            PathBuf::from("/Applications/Emily.app")
        );
        assert_eq!(
            destination(false, home),
            PathBuf::from("/Users/me/Applications/Emily.app")
        );
    }

    #[test]
    fn an_explicit_bundle_wins() {
        let found = find_bundle(
            Some(Path::new("/tmp/My.app")),
            Path::new("/Applications/Emily.app/Contents/MacOS/emily"),
            Path::new("/work"),
        );
        assert_eq!(found, Some(PathBuf::from("/tmp/My.app")));
    }

    #[test]
    fn running_from_a_bundle_installs_that_bundle() {
        let found = find_bundle(
            None,
            Path::new("/Volumes/Emily/Emily.app/Contents/MacOS/emily"),
            Path::new("/work"),
        );
        assert_eq!(found, Some(PathBuf::from("/Volumes/Emily/Emily.app")));
    }

    #[test]
    fn otherwise_dist_in_the_working_directory_is_used() {
        let dir = tempfile::tempdir().expect("tempdir");
        let loose = Path::new("/usr/local/bin/emily");
        assert_eq!(find_bundle(None, loose, dir.path()), None);
        std::fs::create_dir_all(dir.path().join("dist/Emily.app")).expect("mkdir");
        assert_eq!(
            find_bundle(None, loose, dir.path()),
            Some(dir.path().join("dist/Emily.app"))
        );
    }

    #[test]
    fn writability_is_probed_not_guessed() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(is_writable(dir.path()));
        assert!(!is_writable(&dir.path().join("missing")));
        // The probe leaves nothing behind.
        assert_eq!(std::fs::read_dir(dir.path()).expect("ls").count(), 0);
    }
}
