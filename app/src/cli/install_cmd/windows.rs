//! `emily install` on Windows: copy `emily.exe` to `%LOCALAPPDATA%\Programs\Emily`, make it start
//! at login and start it now.
//!
//! Next to the executable live only the shared speech libraries (sherpa-onnx and ONNX Runtime
//! DLLs, which the build puts beside `emily.exe`); the icon is drawn in code and the models live
//! in the data folder. Installing copies the exe and those DLLs. Nothing needs administrator
//! rights.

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

/// The DLLs beside `exe` (the shared speech libraries), by file name.
fn libraries_beside(exe: &Path) -> Vec<PathBuf> {
    let Some(dir) = exe.parent() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dlls: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("dll")))
        .collect();
    dlls.sort();
    dlls
}

/// Copy the DLLs beside `source` into `dir` (replacing older copies).
fn copy_libraries(source: &Path, dir: &Path) -> Result<usize> {
    let dlls = libraries_beside(source);
    for dll in &dlls {
        if let Some(name) = dll.file_name() {
            copy_exe(dll, &dir.join(name))?;
        }
    }
    Ok(dlls.len())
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
        let n = copy_libraries(&source, &dir)?;
        println!("Installed {} (and {n} speech libraries)", dest.display());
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
    fn the_speech_libraries_are_copied_with_the_exe() {
        let src = std::env::temp_dir().join(format!("emily-inst-src-{}", std::process::id()));
        let dst = std::env::temp_dir().join(format!("emily-inst-dst-{}", std::process::id()));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("emily.exe"), b"exe").unwrap();
        std::fs::write(src.join("onnxruntime.dll"), b"a").unwrap();
        std::fs::write(src.join("sherpa-onnx-c-api.DLL"), b"b").unwrap();
        std::fs::write(src.join("notes.txt"), b"c").unwrap();
        assert_eq!(copy_libraries(&src.join("emily.exe"), &dst).unwrap(), 2);
        assert!(dst.join("onnxruntime.dll").is_file());
        assert!(dst.join("sherpa-onnx-c-api.DLL").is_file());
        assert!(!dst.join("notes.txt").exists());
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&dst);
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
