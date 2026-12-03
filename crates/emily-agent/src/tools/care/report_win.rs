//! Windows: things that take space but that Emily only reports, never offers to delete:
//! Windows' own files (the hibernation and page files, an old Windows in `Windows.old`, the
//! component store `WinSxS`, the Windows Update download cache), the disks of WSL and Docker,
//! and Hugging Face models. Windows looks after its own files (Storage Sense); the disks and the
//! models hold things that cannot be rebuilt.

use std::path::{Path, PathBuf};

use super::Care;
use super::walk::{Limit, measure};
use crate::tools::size::human_size;

/// Report-only lines for `disk_usage`.
#[derive(Debug, Default)]
pub(super) struct Report {
    /// One short line each.
    pub lines: Vec<String>,
    /// Folders Windows would not let me read.
    pub unreadable: Vec<PathBuf>,
    /// Measuring stopped early.
    pub partial: bool,
}

/// Look at all of them.
pub(super) async fn report(care: &Care, limit: &Limit) -> Report {
    let (home, drive, windows, lim) = (
        care.home.clone(),
        care.win.system_drive.clone(),
        care.win.system_root.clone(),
        limit.clone(),
    );
    tokio::task::spawn_blocking(move || look(&home, &drive, &windows, &lim))
        .await
        .unwrap_or_default()
}

/// The size of a file, when it is one (`pagefile.sys` is read from the folder listing, so it
/// is never opened).
fn file_size(path: &Path) -> Option<u64> {
    let meta = path.symlink_metadata().ok()?;
    (meta.is_file() && meta.len() > 0).then_some(meta.len())
}

fn is_dir(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.is_dir() && !crate::tools::platform_paths::is_link_like(&m))
}

fn look(home: &Path, drive: &Path, windows: &Path, limit: &Limit) -> Report {
    let mut out = Report::default();

    // Windows' own big files at the root of its drive.
    let system: Vec<String> = [
        ("hiberfil.sys", "the hibernation file"),
        ("pagefile.sys", "the page file"),
        ("swapfile.sys", "the swap file"),
    ]
    .iter()
    .filter_map(|(name, what)| {
        file_size(&drive.join(name)).map(|b| format!("{what} {}", human_size(b)))
    })
    .collect();
    if !system.is_empty() {
        out.lines.push(format!(
            "Windows' own files: {} (report only; Windows manages them)",
            system.join(", ")
        ));
    }
    if is_dir(&drive.join("Windows.old")) {
        out.lines.push(
            "An earlier Windows is kept in Windows.old (report only; Storage Sense can remove it)"
                .into(),
        );
    }
    // The Windows Update download cache: measured when it can be read, never touched.
    let updates = windows.join("SoftwareDistribution").join("Download");
    if is_dir(&updates) {
        let m = measure(&updates, None, limit);
        if m.unreadable.is_empty() && m.bytes > 0 {
            out.partial |= m.partial;
            out.lines.push(format!(
                "Windows Update downloads: {} (report only; Storage Sense cleans them)",
                size_text(m.bytes, m.partial)
            ));
        }
    }
    if is_dir(&windows.join("WinSxS")) {
        out.lines.push(
            "Windows' component store (WinSxS) is managed by Windows alone; I never touch it, and Explorer shows it bigger than it is".into(),
        );
    }

    // Virtual disks: WSL distributions and Docker.
    let local = home.join("AppData").join("Local");
    let mut disks: Vec<(String, u64)> = Vec::new();
    if let Ok(packages) = std::fs::read_dir(local.join("Packages")) {
        for entry in packages.flatten() {
            let vhdx = entry.path().join("LocalState").join("ext4.vhdx");
            if let Some(b) = file_size(&vhdx) {
                let name = entry.file_name().to_string_lossy().into_owned();
                let short = name.split('_').next().unwrap_or(&name).to_owned();
                disks.push((format!("WSL {short}"), b));
            }
        }
    }
    for rel in [
        "Docker/wsl/data/ext4.vhdx",
        "Docker/wsl/disk/docker_data.vhdx",
        "Docker/wsl/main/ext4.vhdx",
    ] {
        if let Some(b) = file_size(&local.join(rel)) {
            disks.push(("Docker".into(), b));
        }
    }
    if !disks.is_empty() {
        disks.sort_by_key(|(_, b)| std::cmp::Reverse(*b));
        let list: Vec<String> = disks
            .iter()
            .take(4)
            .map(|(name, b)| format!("{name} {}", human_size(*b)))
            .collect();
        out.lines.push(format!(
            "Virtual disks: {} (report only; they shrink only from WSL or Docker themselves)",
            list.join(", ")
        ));
    }

    // Hugging Face models.
    let models = home.join(".cache").join("huggingface");
    if is_dir(&models) {
        let m = measure(&models, None, limit);
        out.unreadable.extend(m.unreadable.iter().cloned());
        out.partial |= m.partial;
        if m.bytes > 0 {
            out.lines.push(format!(
                "Hugging Face models in ~/.cache/huggingface: {} (report only)",
                size_text(m.bytes, m.partial)
            ));
        }
    }
    out
}

fn size_text(bytes: u64, partial: bool) -> String {
    if partial {
        format!("at least {}", human_size(bytes))
    } else {
        human_size(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::{file, fixture};
    use super::*;
    use std::time::{Duration, Instant};

    fn limit() -> Limit {
        Limit {
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: Default::default(),
        }
    }

    #[tokio::test]
    async fn windows_files_virtual_disks_and_models_are_reported_not_offered() {
        let fx = fixture(&[]);
        let drive = fx.root.join("drive");
        file(&drive.join("hiberfil.sys"), 300_000);
        file(&drive.join("pagefile.sys"), 200_000);
        file(&drive.join("Windows.old").join("x"), 10);
        let windows = fx.root.join("Windows");
        file(
            &windows
                .join("SoftwareDistribution")
                .join("Download")
                .join("u.cab"),
            400_000,
        );
        file(&windows.join("WinSxS").join("a.dll"), 10);
        let local = fx.home.join("AppData").join("Local");
        file(
            &local
                .join("Packages")
                .join("CanonicalGroupLimited.Ubuntu_79rhkp1fndgsc")
                .join("LocalState")
                .join("ext4.vhdx"),
            500_000,
        );
        file(
            &local
                .join("Docker")
                .join("wsl")
                .join("disk")
                .join("docker_data.vhdx"),
            600_000,
        );
        file(
            &fx.home
                .join(".cache")
                .join("huggingface")
                .join("hub")
                .join("model.bin"),
            300_000,
        );
        let got = report(&fx.care, &limit()).await;
        let all = got.lines.join("\n");
        assert!(
            all.contains("the hibernation file 300 kilobytes, the page file 200 kilobytes"),
            "{all}"
        );
        assert!(all.contains("Windows.old"), "{all}");
        assert!(
            all.contains("Windows Update downloads: 400 kilobytes"),
            "{all}"
        );
        assert!(all.contains("WinSxS"), "{all}");
        assert!(
            all.contains("Virtual disks: Docker 600 kilobytes, WSL CanonicalGroupLimited.Ubuntu 500 kilobytes"),
            "{all}"
        );
        assert!(
            all.contains("Hugging Face models in ~/.cache/huggingface: 300 kilobytes"),
            "{all}"
        );
        // Nothing was offered or removed.
        assert!(drive.join("hiberfil.sys").exists());
        assert!(fx.trashed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn nothing_to_report_is_no_lines() {
        let fx = fixture(&[]);
        let got = report(&fx.care, &limit()).await;
        assert!(got.lines.is_empty(), "{:?}", got.lines);
    }
}
