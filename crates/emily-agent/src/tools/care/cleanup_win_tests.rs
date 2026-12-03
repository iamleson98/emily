//! Windows tests of `cleanup` with the Windows list: a fake home under `EMILY_TEST_TMP`, fake
//! programs, a fake Recycle Bin and a fake list of running programs. Nothing real is cleaned.

use std::os::windows::fs::OpenOptionsExt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;

use super::super::cleanup::{Cleanup, def_of, safe_root};
use super::super::testkit::{Fx, ctx, file, fixture, question, say, staged, sub_agent_ctx};
use super::super::walk::Limit;
use super::super::{RunningApp, Tool};
use super::*;
use crate::confirm::Resolution;
use crate::testutil::make_link;

fn tool(fx: &Fx) -> Cleanup {
    Cleanup::new(Arc::clone(&fx.care))
}

fn limit() -> Limit {
    Limit {
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: Default::default(),
    }
}

/// `~/<rel>` with `/` between the parts.
fn at(fx: &Fx, rel: &str) -> PathBuf {
    rel.split('/').fold(fx.home.clone(), |p, part| p.join(part))
}

fn bin_item(id: &str, bytes: u64) -> BinItem {
    BinItem {
        id: id.into(),
        bytes: Some(bytes),
    }
}

/// A home with something to clean in every place. The clock of `care` runs 200 days ahead, so
/// whatever is not marked as recent is old.
fn busy(fx: &Fx) {
    fx.skew_days(200);
    for (rel, bytes) in [
        ("AppData/Local/Temp/old.tmp", 100_000),
        ("AppData/Local/Temp/new.tmp", 100_000),
        ("AppData/Local/CrashDumps/app.exe.123.dmp", 200_000),
        (
            "AppData/Local/Microsoft/Windows/WER/ReportArchive/AppCrash_1/Report.wer",
            50_000,
        ),
        (
            "AppData/Local/Microsoft/Edge/User Data/Default/Cache/Cache_Data/f_0001",
            300_000,
        ),
        (
            "AppData/Local/Microsoft/Edge/User Data/Default/Cookies",
            1_000,
        ),
        (
            "AppData/Local/Microsoft/Edge/User Data/Default/History",
            1_000,
        ),
        (
            "AppData/Local/Google/Chrome/User Data/Profile 1/Code Cache/js/x",
            100_000,
        ),
        ("AppData/Roaming/Code/CachedData/abc/x", 100_000),
        ("AppData/Roaming/Code/User/settings.json", 100),
        ("AppData/Local/npm-cache/_cacache/index-v5/x", 100_000),
        ("AppData/Roaming/Code/logs/20250101/old.log", 10_000),
        ("AppData/Roaming/Code/logs/20251230/new.log", 10_000),
        ("Downloads/big.iso", 500_000),
        ("Downloads/recent.zip", 500_000),
        ("Downloads/half.iso.crdownload", 500_000),
    ] {
        file(&at(fx, rel), bytes);
    }
    // Windows' own hidden file in Downloads: never offered.
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .attributes(0x2 | 0x4)
        .open(at(fx, "Downloads/desktop.ini"))
        .unwrap();
    for recent in [
        "AppData/Local/Temp/new.tmp",
        "AppData/Roaming/Code/logs/20251230/new.log",
        "Downloads/recent.zip",
    ] {
        fx.touched(&at(fx, recent), 1);
    }
    *fx.bin.items.lock().unwrap() = vec![bin_item("C:\\$Recycle.Bin\\S-1\\$R1.txt", 250_000)];
}

#[tokio::test]
async fn a_scan_lists_each_windows_place_with_its_size() {
    let fx = fixture(&[]);
    busy(&fx);
    let out = tool(&fx)
        .call(json!({"action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    for id in [
        "user_temp: 1 item in your Temp folder",
        "crash_dumps: crash dumps and error reports, 250 kilobytes",
        "browser_caches: caches of closed browsers (never profiles, cookies or history), 400 kilobytes",
        "app_caches: caches of closed apps, 100 kilobytes",
        "dev_caches:",
        "old_logs: log files over 30 days old, 10 kilobytes",
        "old_downloads: 1 item in Downloads",
        "recycle_bin: the Recycle Bin, 1 item, 250 kilobytes; emptying it cannot be undone",
    ] {
        assert!(out.contains(id), "{id} missing in: {out}");
    }
    // Programs that are not installed are not offered.
    for id in ["docker", "pnpm_store", "scoop"] {
        assert!(!out.contains(&format!("{id}:")), "{out}");
    }
    assert!(out.contains("storage_sense"), "{out}");
    assert!(
        out.contains("Recycle Bin free their space only after"),
        "{out}"
    );
    // A scan removes nothing.
    assert!(at(&fx, "AppData/Local/Temp/old.tmp").exists());
    assert!(fx.trashed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn temp_files_in_use_or_recent_and_hidden_downloads_are_never_offered() {
    let fx = fixture(&[]);
    busy(&fx);
    let names = |id: &str| {
        let fx = &fx;
        let id = id.to_owned();
        async move {
            discover(&fx.care, def_of(&id).unwrap(), &limit())
                .await
                .unwrap()
                .unwrap()
                .targets
                .iter()
                .map(|t| t.path.file_name().unwrap().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(names("user_temp").await, ["old.tmp"]);
    assert_eq!(names("old_downloads").await, ["big.iso"]);
    let mut caches = names("browser_caches").await;
    caches.sort();
    assert_eq!(caches, ["Cache", "Code Cache"]);
}

#[tokio::test]
async fn clean_asks_first_and_deletes_only_after_the_yes() {
    let fx = fixture(&[]);
    busy(&fx);
    let out = tool(&fx)
        .call(
            json!({"action": "clean", "ids": ["user_temp", "crash_dumps", "browser_caches", "app_caches", "dev_caches", "old_logs"]}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    assert!(staged(&out), "{out}");
    let q = question(&fx);
    assert!(q.contains("Delete 1 item from your Temp folder"), "{q}");
    assert!(q.contains("profiles, cookies and history stay"), "{q}");
    assert!(
        q.contains("This is deleted permanently, not moved to the Recycle Bin"),
        "{q}"
    );
    // Nothing happens before the yes.
    assert!(at(&fx, "AppData/Local/Temp/old.tmp").exists());
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(
        said.contains("cleared old temporary files, freed 100 kilobytes"),
        "{said}"
    );
    for gone in [
        "AppData/Local/Temp/old.tmp",
        "AppData/Local/CrashDumps/app.exe.123.dmp",
        "AppData/Local/Microsoft/Edge/User Data/Default/Cache",
        "AppData/Local/Google/Chrome/User Data/Profile 1/Code Cache",
        "AppData/Roaming/Code/CachedData",
        "AppData/Local/npm-cache/_cacache",
        "AppData/Roaming/Code/logs/20250101/old.log",
    ] {
        assert!(!at(&fx, gone).exists(), "{gone} is still there");
    }
    for kept in [
        "AppData/Local/Temp/new.tmp",
        "AppData/Local/Microsoft/Edge/User Data/Default/Cookies",
        "AppData/Local/Microsoft/Edge/User Data/Default/History",
        "AppData/Roaming/Code/User/settings.json",
        "AppData/Roaming/Code/logs/20251230/new.log",
        "Downloads/big.iso",
    ] {
        assert!(at(&fx, kept).exists(), "{kept} was removed");
    }
}

#[tokio::test]
async fn an_open_browser_or_app_keeps_its_cache_and_unknown_programs_keep_all() {
    let fx = fixture(&[]);
    busy(&fx);
    *fx.procs.lock().unwrap() = Some(vec![
        RunningApp {
            id: "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe".into(),
            name: "msedge.exe".into(),
        },
        RunningApp {
            id: String::new(),
            name: "Code.exe".into(),
        },
    ]);
    let item = discover(&fx.care, def_of("browser_caches").unwrap(), &limit())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(item.targets.len(), 1, "{:?}", item.targets);
    assert!(item.targets[0].path.ends_with("Profile 1\\Code Cache"));
    assert!(item.detail.contains("Edge is open"), "{}", item.detail);
    // VS Code runs and is the only app with a cache: nothing is offered, and why is said.
    let err = discover(&fx.care, def_of("app_caches").unwrap(), &limit())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("VS Code is running"), "{err}");
    // Which programs run cannot be found out: no browser or app cache is touched.
    *fx.procs.lock().unwrap() = None;
    assert!(
        discover(&fx.care, def_of("browser_caches").unwrap(), &limit())
            .await
            .is_err()
    );
    let out = tool(&fx)
        .call(json!({"action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        out.contains("Not checked: browser_caches: I could not check which apps are running"),
        "{out}"
    );
    // The Gradle cache stays too when that cannot be checked.
    file(&at(&fx, ".gradle/caches/modules/x"), 1_000);
    let dev = discover(&fx.care, def_of("dev_caches").unwrap(), &limit())
        .await
        .unwrap()
        .unwrap();
    assert!(
        !dev.targets.iter().any(|t| t.path.ends_with("caches")
            && t.path.parent().is_some_and(|p| p.ends_with(".gradle")))
    );
}

#[tokio::test]
async fn emptying_the_recycle_bin_says_it_cannot_be_undone_and_takes_only_what_was_named() {
    let fx = fixture(&[]);
    busy(&fx);
    tool(&fx)
        .call(
            json!({"action": "clean", "ids": ["recycle_bin"]}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    let q = question(&fx);
    assert!(
        q.contains(
            "Empty the Recycle Bin, 1 item, 250 kilobytes, permanently; this cannot be undone"
        ),
        "{q}"
    );
    // Something is deleted after the question: it stays in the bin.
    fx.bin
        .items
        .lock()
        .unwrap()
        .push(bin_item("C:\\$Recycle.Bin\\S-1\\$R2.doc", 10));
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(
        said.contains("cleared the Recycle Bin, freed 250 kilobytes"),
        "{said}"
    );
    let left: Vec<OsString> = fx
        .bin
        .items
        .lock()
        .unwrap()
        .iter()
        .map(|i| i.id.clone())
        .collect();
    assert_eq!(left, [OsString::from("C:\\$Recycle.Bin\\S-1\\$R2.doc")]);
}

#[tokio::test]
async fn a_recycle_bin_that_cannot_be_read_is_not_offered() {
    let fx = fixture(&[]);
    fx.bin
        .broken
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let out = tool(&fx)
        .call(json!({"action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(out.contains("Not checked: recycle_bin"), "{out}");
}

#[tokio::test]
async fn old_downloads_go_to_the_recycle_bin_with_undo() {
    let fx = fixture(&[]);
    busy(&fx);
    tool(&fx)
        .call(
            json!({"action": "clean", "ids": ["old_downloads"]}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    let q = question(&fx);
    assert!(q.contains("to the Recycle Bin"), "{q}");
    assert!(!q.contains("permanently"), "{q}");
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(
        said.contains("moved 1 old download (500 kilobytes) to the Recycle Bin"),
        "{said}"
    );
    assert_eq!(fx.trashed.lock().unwrap().len(), 1);
    assert_eq!(fx.care.journal().len(), 1);
    assert!(at(&fx, "Downloads/desktop.ini").exists());
    assert!(at(&fx, "Downloads/recent.zip").exists());
}

#[tokio::test]
async fn every_place_on_the_list_resolves_under_home_and_a_link_out_is_refused() {
    let fx = fixture(&[]);
    let mut rels: Vec<String> = Vec::new();
    rels.extend(CRASH_FOLDERS.iter().map(|r| (*r).to_owned()));
    rels.extend(CHROMIUM.iter().map(|(_, _, r)| (*r).to_owned()));
    rels.push("AppData/Local/Mozilla/Firefox/Profiles".into());
    rels.extend(APPS.iter().map(|(_, _, r, _)| (*r).to_owned()));
    rels.extend(DEV_CACHES.iter().map(|r| (*r).to_owned()));
    rels.extend(LOG_FOLDERS.iter().map(|r| (*r).to_owned()));
    rels.push("AppData/Local/Temp".into());
    rels.push("Downloads".into());
    for rel in &rels {
        std::fs::create_dir_all(at(&fx, rel)).unwrap();
        let root = safe_root(&fx.home, rel).unwrap_or_else(|| panic!("{rel}"));
        assert!(root.starts_with(&fx.home), "{rel}: {}", root.display());
        assert!(!rel.to_lowercase().contains("windows/winsxs"));
    }
    // A crash folder that is a link (or junction) to somewhere outside home is not used.
    let outside = fx.root.join("outside");
    file(&outside.join("precious.dmp"), 1_000);
    let crash = at(&fx, "AppData/Local/CrashDumps");
    std::fs::remove_dir_all(&crash).unwrap();
    make_link(&outside, &crash).unwrap();
    assert!(safe_root(&fx.home, "AppData/Local/CrashDumps").is_none());
    let item = discover(&fx.care, def_of("crash_dumps").unwrap(), &limit())
        .await
        .unwrap()
        .unwrap();
    assert!(
        item.targets.iter().all(|t| !t.path.starts_with(&outside)),
        "{:?}",
        item.targets
    );
}

#[tokio::test]
async fn storage_sense_is_opened_never_run() {
    let fx = fixture(&["explorer.exe"]);
    fx.runner
        .reply("explorer.exe ms-settings:storagesense", false, "");
    let out = tool(&fx)
        .call(json!({"action": "storage_sense"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(out.contains("I opened Storage Sense"), "{out}");
    assert!(fx.runner.called("explorer.exe ms-settings:storagesense"));
    // Nothing else ran: no DISM, no clean-up of Windows' files.
    assert_eq!(fx.runner.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn scoop_and_docker_run_their_own_commands_after_the_yes() {
    let fx = fixture(&["scoop", "docker"]);
    file(&at(&fx, "scoop/cache/app#1.0#x.zip"), 100_000);
    std::fs::create_dir_all(at(&fx, "scoop/apps/app/1.0")).unwrap();
    fx.runner.reply("docker info", true, "ok");
    fx.runner.reply(
        "docker system df",
        true,
        "Images\t1.2GB (40%)\nContainers\t0B (0%)\nLocal Volumes\t3GB (100%)\nBuild Cache\t300MB\n",
    );
    fx.runner.reply("scoop cleanup *", true, "");
    fx.runner.reply("scoop cache rm *", true, "");
    fx.runner.reply(
        "docker image prune -f",
        true,
        "Total reclaimed space: 1GB\n",
    );
    fx.runner
        .reply("docker builder prune -f", true, "Total: 200MB\n");
    let out = tool(&fx)
        .call(json!({"action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        out.contains("scoop: Scoop's download cache, 100 kilobytes, and old app versions"),
        "{out}"
    );
    assert!(
        out.contains("docker: dangling images and build cache"),
        "{out}"
    );
    tool(&fx)
        .call(
            json!({"action": "clean", "ids": ["scoop", "docker"]}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    assert!(!fx.runner.called("scoop cleanup"));
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(fx.runner.called("scoop cleanup *"));
    assert!(fx.runner.called("scoop cache rm *"));
    assert!(fx.runner.called("docker image prune -f"));
    assert!(!fx.runner.called("docker system prune"));
    assert!(!fx.runner.called("docker volume"));
    assert!(
        said.contains("cleared unused Docker data, freed 1.2 gigabytes"),
        "{said}"
    );
}

#[tokio::test]
async fn a_sub_agent_cannot_clean() {
    let fx = fixture(&[]);
    busy(&fx);
    let err = tool(&fx)
        .call(
            json!({"action": "clean", "ids": ["user_temp"]}),
            &sub_agent_ctx(&fx),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("confirmation"), "{err}");
    assert!(at(&fx, "AppData/Local/Temp/old.tmp").exists());
}

#[test]
fn the_list_holds_only_the_safe_ids() {
    let ids: Vec<&str> = CATALOGUE.iter().map(|d| d.id).collect();
    assert_eq!(
        ids,
        [
            "user_temp",
            "crash_dumps",
            "browser_caches",
            "app_caches",
            "dev_caches",
            "pnpm_store",
            "project_builds",
            "old_logs",
            "docker",
            "scoop",
            "old_downloads",
            "recycle_bin",
        ]
    );
    // Nothing on the list reaches Windows' own folders or Program Files.
    for rel in CRASH_FOLDERS
        .iter()
        .chain(DEV_CACHES.iter())
        .chain(LOG_FOLDERS.iter())
    {
        assert!(!rel.contains(':') && !rel.starts_with('/'), "{rel}");
        let lower = rel.to_lowercase();
        for bad in [
            "winsxs",
            "softwaredistribution",
            "program files",
            "programdata",
        ] {
            assert!(!lower.contains(bad), "{rel}");
        }
    }
    assert_eq!(commands_of("scoop")[0].1, ["cleanup", "*"]);
    assert!(!description().contains("brew"));
}
