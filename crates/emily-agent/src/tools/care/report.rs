//! Things that take space but that Emily only reports: iPhone and iPad backups, Hugging Face
//! models, Docker's disk image and Time Machine's local snapshots. None of them is ever offered
//! for deletion: they hold things that cannot be rebuilt, or macOS looks after them itself.

use std::path::PathBuf;
use std::time::Duration;

use super::walk::{Limit, allocated, measure_many};
use super::{Care, count_of};
use crate::tools::size::human_size;
use crate::tools::summary_excerpt;

/// Report-only lines for `disk_usage`.
#[derive(Debug, Default)]
pub(super) struct Report {
    /// One short line each.
    pub lines: Vec<String>,
    /// Folders macOS would not let me read.
    pub unreadable: Vec<PathBuf>,
    /// Measuring stopped early.
    pub partial: bool,
}

/// Look at all of them.
pub(super) async fn report(care: &Care, limit: &Limit) -> Report {
    let mut out = Report::default();
    backups(care, limit, &mut out).await;
    let home = care.home.clone();
    let lim = limit.clone();
    let found = tokio::task::spawn_blocking(move || files_and_folders(&home, &lim))
        .await
        .unwrap_or_default();
    out.lines.extend(found.lines);
    out.unreadable.extend(found.unreadable);
    out.partial |= found.partial;
    snapshots(care, &mut out).await;
    out
}

/// iPhone and iPad backups: one folder per device.
async fn backups(care: &Care, limit: &Limit, out: &mut Report) {
    let dir = care
        .home
        .join("Library/Application Support/MobileSync/Backup");
    let children: Vec<PathBuf> = match std::fs::read_dir(&dir) {
        Ok(entries) => entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.symlink_metadata().is_ok_and(|m| m.is_dir()))
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(_) => {
            out.unreadable.push(dir);
            return;
        }
    };
    if children.is_empty() {
        return;
    }
    let (paths, lim) = (children.clone(), limit.clone());
    let sizes = tokio::task::spawn_blocking(move || measure_many(&paths, None, &lim))
        .await
        .unwrap_or_default();
    let mut rows = Vec::new();
    for (path, measured) in children.iter().zip(sizes) {
        out.unreadable.extend(measured.unreadable.iter().cloned());
        out.partial |= measured.partial;
        let name = device_name(care, path).await.unwrap_or_else(|| {
            let id = path
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
            format!("backup {}", id.chars().take(8).collect::<String>())
        });
        rows.push((
            measured.bytes,
            format!(
                "{} {}",
                summary_excerpt(&name, 30),
                human_size(measured.bytes)
            ),
        ));
    }
    rows.sort_by_key(|(bytes, _)| std::cmp::Reverse(*bytes));
    let list: Vec<String> = rows.into_iter().take(4).map(|(_, text)| text).collect();
    out.lines.push(format!(
        "{} (report only; remove them in Finder's Manage Backups): {}",
        count_of(
            children.len(),
            "iPhone or iPad backup",
            "iPhone or iPad backups"
        ),
        list.join(", ")
    ));
}

/// The device name in a backup's `Info.plist`, when it can be read.
async fn device_name(care: &Care, backup: &std::path::Path) -> Option<String> {
    let plist = backup.join("Info.plist");
    let out = care
        .exec(
            "plutil",
            &[
                "-extract",
                "Device Name",
                "raw",
                "-o",
                "-",
                &plist.to_string_lossy(),
            ],
            Duration::from_secs(5),
        )
        .await
        .ok()?;
    let name = out.stdout.trim();
    (out.ok && !name.is_empty()).then(|| name.to_owned())
}

#[derive(Default)]
struct Found {
    lines: Vec<String>,
    unreadable: Vec<PathBuf>,
    partial: bool,
}

/// Hugging Face models and Docker's disk image.
fn files_and_folders(home: &std::path::Path, limit: &Limit) -> Found {
    let mut found = Found::default();
    let models = home.join(".cache/huggingface");
    if models.is_dir() {
        let m = super::walk::measure(&models, None, limit);
        found.unreadable.extend(m.unreadable.iter().cloned());
        found.partial |= m.partial;
        if m.bytes > 0 {
            found.lines.push(format!(
                "Hugging Face models in ~/.cache/huggingface: {} (report only)",
                size_text(m.bytes, m.partial)
            ));
        }
    }
    for name in ["Docker.raw", "Docker.qcow2"] {
        let image = home
            .join("Library/Containers/com.docker.docker/Data/vms/0/data")
            .join(name);
        if let Ok(meta) = image.symlink_metadata()
            && meta.is_file()
            && allocated(&meta) > 0
        {
            found.lines.push(format!(
                "Docker's disk image takes {} (report only; it shrinks only from Docker's settings)",
                human_size(allocated(&meta))
            ));
            break;
        }
    }
    found
}

fn size_text(bytes: u64, partial: bool) -> String {
    if partial {
        format!("at least {}", human_size(bytes))
    } else {
        human_size(bytes)
    }
}

/// Time Machine's local snapshots: macOS removes them itself when it needs the space.
async fn snapshots(care: &Care, out: &mut Report) {
    if !care.has("tmutil") {
        return;
    }
    let Ok(listed) = care
        .exec(
            "tmutil",
            &["listlocalsnapshots", "/"],
            Duration::from_secs(15),
        )
        .await
    else {
        return;
    };
    if !listed.ok {
        return;
    }
    let count = listed
        .stdout
        .lines()
        .filter(|l| l.trim().starts_with("com.apple.TimeMachine."))
        .count();
    if count > 0 {
        out.lines.push(format!(
            "{} (macOS frees these itself when it needs the space; I do not touch them)",
            count_of(
                count,
                "Time Machine local snapshot",
                "Time Machine local snapshots"
            )
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::{file, fixture};
    use super::*;
    use std::time::Instant;

    fn limit() -> Limit {
        Limit {
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: Default::default(),
        }
    }

    #[tokio::test]
    async fn backups_models_the_docker_image_and_snapshots_are_reported_not_offered() {
        let fx = fixture(&["plutil", "tmutil"]);
        let backup = fx
            .home
            .join("Library/Application Support/MobileSync/Backup/00008030-ABC");
        file(&backup.join("Manifest.db"), 400_000);
        file(&backup.join("Info.plist"), 10);
        fx.runner.reply(
            &format!(
                "plutil -extract Device Name raw -o - {}",
                backup.join("Info.plist").display()
            ),
            true,
            "Anna's iPhone\n",
        );
        file(&fx.home.join(".cache/huggingface/hub/model.bin"), 300_000);
        file(
            &fx.home
                .join("Library/Containers/com.docker.docker/Data/vms/0/data/Docker.raw"),
            200_000,
        );
        fx.runner.reply(
            "tmutil listlocalsnapshots /",
            true,
            "Snapshots for disk /:\ncom.apple.TimeMachine.2026-12-01-101010.local\ncom.apple.TimeMachine.2026-12-02-101010.local\n",
        );
        let got = report(&fx.care, &limit()).await;
        let all = got.lines.join("\n");
        assert!(
            all.contains("1 iPhone or iPad backup (report only"),
            "{all}"
        );
        assert!(all.contains("Anna's iPhone 4"), "{all}");
        assert!(
            all.contains("Hugging Face models in ~/.cache/huggingface: 3"),
            "{all}"
        );
        assert!(all.contains("Docker's disk image takes 2"), "{all}");
        assert!(
            all.contains("2 Time Machine local snapshots (macOS frees these itself"),
            "{all}"
        );
        // Nothing was offered or removed.
        assert!(backup.exists() && fx.trashed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn without_a_readable_name_the_backup_is_called_by_its_id() {
        let fx = fixture(&["plutil"]);
        let backup = fx
            .home
            .join("Library/Application Support/MobileSync/Backup/ABCDEF1234");
        file(&backup.join("Manifest.db"), 10);
        fx.runner.reply("plutil -extract Device Name", false, "");
        let got = report(&fx.care, &limit()).await;
        assert!(got.lines[0].contains("backup ABCDEF12"), "{:?}", got.lines);
    }

    #[tokio::test]
    async fn a_backup_folder_macos_will_not_open_is_named() {
        use std::os::unix::fs::PermissionsExt;
        let fx = fixture(&[]);
        let dir = fx
            .home
            .join("Library/Application Support/MobileSync/Backup");
        file(&dir.join("x/y"), 10);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let got = report(&fx.care, &limit()).await;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(got.unreadable, vec![dir]);
        assert!(got.lines.is_empty());
    }
}
