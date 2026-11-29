//! `emily install` on Windows: copy `emily.exe` to `%LOCALAPPDATA%\Programs\Emily`, make it start
//! at login and start it now.
//!
//! Emily has no files next to the executable (the icon is drawn in code and the models live in
//! the data folder), so installing is copying one file. Nothing needs administrator rights.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::cli::InstallArgs;
use crate::cli::login_item::{self, EXE_NAME};
use crate::instance::{self, STOP_TIMEOUT};

/// DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP: the started Emily outlives this command and
/// shares no console with it.
const DETACHED: u32 = 0x0000_0008 | 0x0000_0200;

/// Where the executable goes: `<install dir>\emily.exe`.
pub fn destination(install_dir: &Path) -> PathBuf {
    install_dir.join(EXE_NAME)
}

/// Are `a` and `b` the same existing file?
fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Copy `from` to `to`, creating the folder. The old copy must not be running (Windows locks a
/// running executable); `run` stops it first.
fn copy_exe(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    std::fs::copy(from, to)
        .with_context(|| format!("could not copy {} to {}", from.display(), to.display()))?;
    Ok(())
}

/// Run `emily install`. `--bundle` names the `emily.exe` to install (default: this one).
pub fn run(args: InstallArgs) -> Result<()> {
    let current = std::env::current_exe().context("could not determine the current executable")?;
    let source = args.bundle.unwrap_or_else(|| current.clone());
    if !source.is_file() {
        bail!(
            "{} is not a file; pass the path of emily.exe",
            source.display()
        );
    }
    let dir = login_item::install_dir().context("LOCALAPPDATA is not set")?;
    let dest = destination(&dir);

    // A running Emily holds its own executable, the microphone and the lock: ask it to quit
    // (it saves its memories first) before the file is replaced.
    let mut locks = vec![instance::lock_path()?];
    locks.extend(instance::legacy_lock_paths());
    for pid in instance::stop_all(&locks, STOP_TIMEOUT, instance::sigterm)? {
        println!("Asked the running Emily (pid {pid}) to quit.");
    }

    if same_file(&source, &dest) {
        println!("{} is already installed.", dest.display());
    } else {
        copy_exe(&source, &dest)?;
        println!("Installed {}", dest.display());
    }

    match login_item::install_for(&dest) {
        Ok(()) => println!("Emily will start at every login."),
        Err(e) => eprintln!("Could not register the login item: {e:#}"),
    }

    match Command::new(&dest)
        .arg("run")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED)
        .spawn()
    {
        Ok(_) => println!("Emily is starting: look for her icon in the notification area."),
        Err(e) => eprintln!(
            "Could not start Emily ({e}). Run {} run yourself.",
            dest.display()
        ),
    }
    println!(
        "To use the `emily` command in a terminal, add {} to your PATH.",
        dir.display()
    );
    println!(
        "Windows will ask for microphone access the first time (Settings > Privacy > Microphone). Click the Emily icon to talk, or say \"Hey Emily\"."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_exe_goes_into_the_install_folder() {
        assert_eq!(
            destination(Path::new(r"C:\Users\me\AppData\Local\Programs\Emily")),
            PathBuf::from(r"C:\Users\me\AppData\Local\Programs\Emily\emily.exe")
        );
    }

    #[test]
    fn copying_creates_the_folder_and_replaces_the_old_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let from = dir.path().join("new.exe");
        let to = dir.path().join("Programs").join("Emily").join("emily.exe");
        std::fs::write(&from, "new").expect("write");
        copy_exe(&from, &to).expect("first copy");
        std::fs::write(&from, "newer").expect("write");
        copy_exe(&from, &to).expect("second copy");
        assert_eq!(std::fs::read_to_string(&to).expect("read"), "newer");
        assert!(same_file(&to, &to));
        assert!(!same_file(&from, &to));
    }
}
