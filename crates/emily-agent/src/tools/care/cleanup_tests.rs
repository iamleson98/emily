use super::super::testkit::{Fx, ctx, file, fixture, question, say, staged, sub_agent_ctx};
use super::*;
use crate::confirm::Resolution;
use std::fs::{File, FileTimes};
use std::os::unix::fs::symlink;

fn age(path: &Path, days_old: u64) {
    let t = SystemTime::now() - days(days_old);
    File::open(path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(t).set_accessed(t))
        .unwrap();
}

/// A fixture where `osascript` runs and no app is running.
fn plain() -> Fx {
    let fx = fixture(&["osascript"]);
    fx.runner.reply("osascript", true, "");
    fx
}

fn tool(fx: &Fx) -> Cleanup {
    Cleanup::new(Arc::clone(&fx.care))
}

fn limit() -> Limit {
    Limit {
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: Default::default(),
    }
}

/// A home with something to clean in every place.
fn busy(fx: &Fx) {
    // Files cannot be given an old change time: the clock runs ahead instead, and what must
    // look recent is touched relative to that clock.
    fx.skew_days(200);
    let h = &fx.home;
    file(
        &h.join("Library/Developer/Xcode/DerivedData/App-abc/build.o"),
        400_000,
    );
    file(
        &h.join("Library/Developer/Xcode/iOS DeviceSupport/16.0/sym"),
        200_000,
    );
    file(&h.join("Library/Caches/com.other.app/blob"), 300_000);
    file(&h.join("Library/Caches/com.apple.Safari/blob"), 300_000);
    file(&h.join("Library/Caches/com.running.app/blob"), 300_000);
    file(&h.join("Library/Caches/pip/wheel"), 100_000);
    file(&h.join(".npm/_cacache/index"), 100_000);
    file(&h.join("Library/Logs/old.log"), 50_000);
    file(&h.join("Library/Logs/new.log"), 50_000);
    age(&h.join("Library/Logs/old.log"), 40);
    file(&h.join("Downloads/big.iso"), 500_000);
    file(&h.join("Downloads/recent.zip"), 500_000);
    file(&h.join("Downloads/half.iso.part"), 500_000);
    age(&h.join("Downloads/big.iso"), 120);
    age(&h.join("Downloads/half.iso.part"), 120);
    file(&h.join(".Trash/junk.bin"), 250_000);
    fx.touched(&h.join("Library/Logs/new.log"), 1);
    fx.touched(&h.join("Downloads/recent.zip"), 1);
    fx.runner
        .reply("osascript", true, "com.running.app\tRunning App\n");
    // Spotlight has nothing to say.
    fx.runner.reply("mdls", true, "(null)\0(null)\0");
}

#[tokio::test]
async fn a_scan_lists_each_place_with_its_size_and_leaves_the_rest() {
    let fx = fixture(&["osascript", "mdls"]);
    busy(&fx);
    let out = tool(&fx)
        .call(json!({"action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    for id in [
        "xcode_derived",
        "ios_device_support",
        "user_caches",
        "dev_caches",
        "old_logs",
        "old_downloads",
        "empty_trash",
    ] {
        assert!(out.contains(&format!("{id}:")), "{id} in {out}");
    }
    // Not offered: nothing to run them with.
    for id in ["brew:", "docker:", "simulators:"] {
        assert!(!out.contains(id), "{out}");
    }
    assert!(out.starts_with("I can free about "), "{out}");
    assert!(out.contains("Largest: big.iso"), "{out}");
    // The user's recent file and the unfinished download are not offered.
    assert!(
        !out.contains("recent.zip") && !out.contains("half.iso"),
        "{out}"
    );
    // One cache is left: Apple's, the running app's and pip's are not there.
    assert!(out.contains("user_caches: app caches, 3"), "{out}");
    assert!(
        out.contains("1 item in Downloads not opened for 90 days"),
        "{out}"
    );
    assert!(out.contains("log files over 30 days old"), "{out}");
}

#[tokio::test]
async fn app_caches_skip_apple_emily_running_apps_and_developer_caches() {
    let fx = fixture(&["osascript", "mdls"]);
    busy(&fx);
    file(&fx.home.join("Library/Caches/dev.emily.agent/x"), 10);
    file(&fx.home.join("Library/Caches/com.running.app.helper/x"), 10);
    file(&fx.home.join("Library/Caches/Running App/x"), 10);
    let item = discover(&fx.care, def_of("user_caches").unwrap(), &limit())
        .await
        .unwrap()
        .unwrap();
    let names: Vec<String> = item
        .targets
        .iter()
        .map(|t| t.path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["com.other.app"]);
    // When it cannot be found out which apps run, no cache is offered (here `osascript` has no
    // answer).
    let fx = fixture(&[]);
    file(&fx.home.join("Library/Caches/some.app/x"), 10);
    let none = discover(&fx.care, def_of("user_caches").unwrap(), &limit()).await;
    assert!(none.is_err());
}

fn app(id: &str, name: &str) -> super::super::RunningApp {
    super::super::RunningApp {
        id: id.into(),
        name: name.into(),
    }
}

#[test]
fn only_surely_safe_caches_are_offered_and_running_apps_protect_theirs() {
    let none: Vec<super::super::RunningApp> = vec![];
    // Reverse-DNS names of other vendors' apps, and a short list of well-known caches.
    for name in [
        "com.google.Chrome",
        "org.mozilla.firefox",
        "io.sentry.thing",
        "Google",
        "Firefox",
        "Homebrew",
        "CocoaPods",
        "typescript",
        "node-gyp",
        "electron",
    ] {
        assert!(cache_is_offered(name, &none), "{name}");
    }
    // Everything else stays: macOS services, other tools' data, Apple's, Emily's, and what
    // another item looks after.
    for name in [
        "CloudKit",
        "GeoServices",
        "FamilyCircle",
        "PassKit",
        "ms-playwright",
        "Cypress",
        "pypoetry",
        "lima",
        "colima",
        "JetBrains",
        "Mozilla",
        "com.apple.Safari",
        "COM.APPLE.Safari",
        "dev.emily.agent",
        "pip",
        "Yarn",
        "go-build",
        "Go",
        "node",
    ] {
        assert!(!cache_is_offered(name, &none), "{name}");
    }
    let chrome = vec![app("com.google.Chrome", "Google Chrome")];
    assert!(!cache_is_offered("com.google.Chrome", &chrome));
    assert!(!cache_is_offered("com.google.Chrome.helper", &chrome));
    // The folder "Google" belongs to a label of Chrome's bundle identifier.
    assert!(!cache_is_offered("Google", &chrome));
    assert!(cache_is_offered("com.google.Chromecast", &chrome));
    assert!(cache_is_offered("org.mozilla.firefox", &chrome));
    let firefox = vec![app("org.mozilla.firefox", "Firefox")];
    assert!(!cache_is_offered("Firefox", &firefox));
    assert!(cache_is_offered("Google", &firefox));
}

#[tokio::test]
async fn macos_service_caches_are_never_cleared() {
    let fx = plain();
    for name in [
        "CloudKit",
        "GeoServices",
        "FamilyCircle",
        "PassKit",
        "ms-playwright",
    ] {
        file(
            &fx.home.join("Library/Caches").join(name).join("x"),
            100_000,
        );
    }
    file(&fx.home.join("Library/Caches/com.vendor.tool/x"), 100_000);
    let item = discover(&fx.care, def_of("user_caches").unwrap(), &limit())
        .await
        .unwrap()
        .unwrap();
    let names: Vec<String> = item
        .targets
        .iter()
        .map(|t| t.path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["com.vendor.tool"]);
}

#[tokio::test]
async fn clean_asks_first_with_sizes_and_deletes_only_after_the_yes() {
    let fx = fixture(&["osascript", "mdls"]);
    busy(&fx);
    let out = tool(&fx)
        .call(
            json!({"action": "clean", "ids": ["xcode_derived", "user_caches"]}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    assert!(staged(&out), "{out}");
    let q = question(&fx);
    assert!(q.contains("Clear Xcode build data, 4"), "{q}");
    assert!(q.contains("it is rebuilt on the next build"), "{q}");
    assert!(q.contains("Clear app caches, 3"), "{q}");
    assert!(q.contains("deleted permanently"), "{q}");
    // Nothing happened yet.
    assert!(
        fx.home
            .join("Library/Developer/Xcode/DerivedData/App-abc")
            .exists()
    );
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("cleared Xcode build data, freed 4"), "{said}");
    assert!(said.contains("cleared app caches, freed 3"), "{said}");
    assert!(
        !fx.home
            .join("Library/Developer/Xcode/DerivedData/App-abc")
            .exists()
    );
    // The folder itself stays; so do the caches that were left alone.
    assert!(fx.home.join("Library/Developer/Xcode/DerivedData").is_dir());
    assert!(!fx.home.join("Library/Caches/com.other.app").exists());
    for kept in ["com.apple.Safari", "com.running.app", "pip"] {
        assert!(fx.home.join("Library/Caches").join(kept).exists(), "{kept}");
    }
    // Permanent: the Trash was not used.
    assert!(fx.trashed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn clean_needs_ids_from_the_list_and_a_way_to_ask() {
    let fx = fixture(&["osascript", "mdls"]);
    busy(&fx);
    let t = tool(&fx);
    let e = t
        .call(json!({"action": "clean", "ids": ["../etc"]}), &ctx(&fx, 0))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("not on the list"), "{e}");
    let e = t
        .call(json!({"action": "clean"}), &ctx(&fx, 0))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("say which ids"), "{e}");
    // A sub-agent can never ask, so it cannot clean: nothing is even run or measured.
    let e = t
        .call(
            json!({"action": "clean", "ids": ["xcode_derived"]}),
            &sub_agent_ctx(&fx),
        )
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains("needs the user's confirmation"),
        "{e}"
    );
    assert!(fx.runner.calls.lock().unwrap().is_empty());
    assert!(
        fx.home
            .join("Library/Developer/Xcode/DerivedData/App-abc")
            .exists()
    );
    // Nothing was staged.
    assert!(fx.reg.question().is_none());
}

#[tokio::test]
async fn links_are_never_followed_out_of_a_place() {
    let fx = plain();
    let outside = fx.root.join("outside");
    file(&outside.join("precious.txt"), 1000);
    let derived = fx.home.join("Library/Developer/Xcode/DerivedData");
    file(&derived.join("real/x.o"), 300_000);
    symlink(&outside, derived.join("sneaky")).unwrap();
    tool(&fx)
        .call(
            json!({"action": "clean", "ids": ["xcode_derived"]}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("cleared Xcode build data"), "{said}");
    assert!(outside.join("precious.txt").exists());
    assert!(!derived.join("real").exists());
    // The link itself is left alone too.
    assert!(derived.join("sneaky").symlink_metadata().is_ok());
}

#[tokio::test]
async fn a_place_that_leads_outside_home_is_not_offered() {
    let fx = plain();
    let outside = fx.root.join("outside");
    file(&outside.join("a.bin"), 100_000);
    let parent = fx.home.join("Library/Developer/Xcode");
    std::fs::create_dir_all(&parent).unwrap();
    symlink(&outside, parent.join("DerivedData")).unwrap();
    let e = tool(&fx)
        .call(
            json!({"action": "clean", "ids": ["xcode_derived"]}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap_err();
    assert!(e.to_string().contains("nothing to clean"), "{e}");
    assert!(outside.join("a.bin").exists());
}

#[tokio::test]
async fn a_place_that_changed_since_the_question_is_refused() {
    let fx = plain();
    let derived = fx.home.join("Library/Developer/Xcode/DerivedData");
    file(&derived.join("proj/x.o"), 300_000);
    tool(&fx)
        .call(
            json!({"action": "clean", "ids": ["xcode_derived"]}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    // Before the yes, the folder is swapped for a link to another folder in home.
    let other = fx.home.join("Documents/Work");
    file(&other.join("thesis.txt"), 1000);
    std::fs::remove_dir_all(&derived).unwrap();
    symlink(&other, &derived).unwrap();
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("changed since I asked"), "{said}");
    assert!(other.join("thesis.txt").exists());
}

#[tokio::test]
async fn new_files_that_appeared_after_the_question_are_not_deleted() {
    let fx = plain();
    let derived = fx.home.join("Library/Developer/Xcode/DerivedData");
    file(&derived.join("proj/x.o"), 300_000);
    tool(&fx)
        .call(
            json!({"action": "clean", "ids": ["xcode_derived"]}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    file(&derived.join("newer/y.o"), 1000);
    let Resolution::Ran(_) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(!derived.join("proj").exists());
    assert!(derived.join("newer/y.o").exists());
}

#[tokio::test]
async fn old_logs_and_dev_caches_are_deleted_for_good() {
    let fx = fixture(&["osascript", "mdls"]);
    busy(&fx);
    tool(&fx)
        .call(
            json!({"action": "clean", "ids": ["old_logs", "dev_caches"]}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("cleared old log files"), "{said}");
    assert!(!fx.home.join("Library/Logs/old.log").exists());
    assert!(fx.home.join("Library/Logs/new.log").exists());
    assert!(!fx.home.join(".npm/_cacache").exists());
    assert!(!fx.home.join("Library/Caches/pip").exists());
}

#[tokio::test]
async fn old_downloads_go_to_the_trash_with_undo_and_spotlight_can_save_a_file() {
    let fx = fixture(&["mdls"]);
    fx.skew_days(200);
    let h = &fx.home;
    file(&h.join("Downloads/old.iso"), 500_000);
    file(&h.join("Downloads/opened.pdf"), 400_000);
    for f in ["old.iso", "opened.pdf"] {
        age(&h.join("Downloads").join(f), 200);
    }
    // Spotlight: the first was never opened, the second was opened a week ago.
    let week_ago = (chrono::DateTime::<chrono::Utc>::from(fx.care.now())
        - chrono::Duration::days(7))
    .format("%Y-%m-%d %H:%M:%S +0000")
    .to_string();
    fx.runner.reply(
        "mdls",
        true,
        &format!("(null)\0(null)\0{week_ago}\0(null)\0"),
    );
    let out = tool(&fx)
        .call(
            json!({"action": "clean", "ids": ["old_downloads"]}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    assert!(staged(&out), "{out}");
    let q = question(&fx);
    assert!(
        q.contains("Move 1 item from Downloads that you have not opened for 90 days"),
        "{q}"
    );
    assert!(q.contains("to the Trash"), "{q}");
    assert!(!q.contains("deleted permanently"), "{q}");
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("moved 1 old download"), "{said}");
    assert_eq!(*fx.trashed.lock().unwrap(), [h.join("Downloads/old.iso")]);
    assert!(h.join("Downloads/opened.pdf").exists());
    assert_eq!(fx.care.journal().len(), 1, "it can be undone");
}

#[tokio::test]
async fn emptying_the_trash_says_it_cannot_be_undone() {
    let fx = fixture(&["osascript", "mdls"]);
    busy(&fx);
    tool(&fx)
        .call(
            json!({"action": "clean", "ids": ["empty_trash"]}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    let q = question(&fx);
    assert!(q.contains("Empty the Trash, 2"), "{q}");
    assert!(q.contains("permanently; this cannot be undone"), "{q}");
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("cleared the Trash, freed"), "{said}");
    assert!(!fx.home.join(".Trash/junk.bin").exists());
    assert!(fx.home.join(".Trash").is_dir());
}

#[test]
fn brew_and_simulator_output_is_read() {
    assert_eq!(
        brew_size(
            "Would remove: x\n==> This operation would free approximately 1.2GB of disk space.\n"
        ),
        Some(1_200_000_000)
    );
    assert_eq!(brew_size("nothing"), None);
    let text = "== Devices ==\n-- iOS 16.0 (unavailable, runtime path not found) --\n    iPhone 14 (AAAAAAAA-1111-2222-3333-BBBBBBBBBBBB) (Shutdown) (unavailable, x)\n    iPad (CCCCCCCC-1111-2222-3333-DDDDDDDDDDDD) (Shutdown) (unavailable, x)\n    Fine (EEEEEEEE-1111-2222-3333-FFFFFFFFFFFF) (Shutdown)\n";
    assert_eq!(unavailable_simulators(text).len(), 2);
}

#[tokio::test]
async fn homebrew_is_only_offered_when_it_exists_and_says_what_it_freed() {
    let fx = plain();
    assert!(
        !tool(&fx)
            .call(json!({"action": "scan"}), &ctx(&fx, 0))
            .await
            .unwrap()
            .contains("brew:")
    );
    let fx = fixture(&["brew"]);
    fx.runner.reply(
        "brew cleanup -n -s",
        true,
        "Would remove: x\n==> This operation would free approximately 1.2GB of disk space.\n",
    );
    fx.runner.reply(
        "brew cleanup -s",
        true,
        "==> This operation has freed approximately 1.1GB of disk space.\n",
    );
    let out = tool(&fx)
        .call(json!({"action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        out.contains("brew: Homebrew old versions and downloads, 1.2 gigabytes"),
        "{out}"
    );
    tool(&fx)
        .call(json!({"action": "clean", "ids": ["brew"]}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(question(&fx).contains("Run Homebrew cleanup, 1.2 gigabytes"));
    assert!(!fx.runner.called("brew cleanup -s"), "not before the yes");
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("freed 1.1 gigabytes"), "{said}");
    // Nothing to clean: not offered.
    let fx = fixture(&["brew"]);
    fx.runner.reply("brew cleanup -n -s", true, "");
    let out = tool(&fx)
        .call(json!({"action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(!out.contains("brew:"), "{out}");
}

#[tokio::test]
async fn docker_needs_a_running_daemon_and_only_prunes_dangling_images_and_build_cache() {
    let fx = fixture(&["docker"]);
    fx.runner.reply("docker info", false, "");
    let out = tool(&fx)
        .call(json!({"action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(!out.contains("docker:"), "{out}");
    let fx = fixture(&["docker"]);
    fx.runner.reply("docker info", true, "Server: ...");
    fx.runner.reply(
        "docker system df",
        true,
        "Images\t2.0GB (50%)\nContainers\t0B (0%)\nLocal Volumes\t9GB (10%)\nBuild Cache\t1.0GB\n",
    );
    fx.runner.reply(
        "docker image prune -f",
        true,
        "Deleted Images:\nabc\n\nTotal reclaimed space: 200MB\n",
    );
    fx.runner.reply(
        "docker builder prune -f",
        true,
        "Deleted build cache objects:\nxyz\nTotal:\t100MB\n",
    );
    let out = tool(&fx)
        .call(json!({"action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        out.contains("docker: dangling images and build cache (never volumes, containers or tagged images), up to 3 gigabytes"),
        "{out}"
    );
    tool(&fx)
        .call(json!({"action": "clean", "ids": ["docker"]}), &ctx(&fx, 0))
        .await
        .unwrap();
    let q = question(&fx);
    assert!(
        q.contains("never volumes") && q.contains("up to 3 gigabytes"),
        "{q}"
    );
    assert!(q.contains("dangling images and build cache"), "{q}");
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("freed 300 megabytes"), "{said}");
    let calls = fx.runner.calls.lock().unwrap().join("|");
    assert!(calls.contains("docker image prune -f"), "{calls}");
    assert!(calls.contains("docker builder prune -f"), "{calls}");
    assert!(
        !calls.contains("system prune") && !calls.contains("volume prune"),
        "{calls}"
    );
    assert!(!calls.contains("--volumes"), "{calls}");
    // Without a size from Docker, the size is not known.
    let fx = fixture(&["docker"]);
    fx.runner.reply("docker info", true, "Server: ...");
    let out = tool(&fx)
        .call(json!({"action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(out.contains("tagged images), size not known"), "{out}");
}

#[test]
fn docker_sizes_are_read_from_system_df() {
    assert_eq!(
        docker_reclaimable("Images\t2.0GB (50%)\nBuild Cache\t500MB\n"),
        Some(2_500_000_000)
    );
    assert_eq!(docker_reclaimable("Images\t2.0GB (50%)\n"), None);
    assert_eq!(docker_reclaimable("garbage"), None);
}

#[tokio::test]
async fn unavailable_simulators_need_the_developer_tools() {
    // `xcrun` alone is not enough: without the command line tools it would open an installer.
    let fx = fixture(&["xcrun", "xcode-select"]);
    fx.runner.reply("xcode-select -p", false, "");
    let out = tool(&fx)
        .call(json!({"action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(!out.contains("simulators:"), "{out}");
    assert!(!fx.runner.called("xcrun"));

    let fx = fixture(&["xcrun", "xcode-select"]);
    let uuid = "AAAAAAAA-1111-2222-3333-BBBBBBBBBBBB";
    file(
        &fx.home.join(format!(
            "Library/Developer/CoreSimulator/Devices/{uuid}/data/x"
        )),
        300_000,
    );
    fx.runner.reply(
        "xcode-select -p",
        true,
        "/Library/Developer/CommandLineTools",
    );
    fx.runner.reply(
        "xcrun simctl list devices unavailable",
        true,
        &format!("== Devices ==\n    iPhone ({uuid}) (Shutdown) (unavailable, x)\n"),
    );
    fx.runner.reply("xcrun simctl delete unavailable", true, "");
    let out = tool(&fx)
        .call(json!({"action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        out.contains("simulators: 1 unavailable simulators, 3"),
        "{out}"
    );
    tool(&fx)
        .call(
            json!({"action": "clean", "ids": ["simulators"]}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("cleared unavailable simulators"), "{said}");
    assert!(fx.runner.called("xcrun simctl delete unavailable"));
}

#[tokio::test]
async fn a_place_macos_will_not_open_is_named_and_not_touched() {
    use std::os::unix::fs::PermissionsExt;
    let fx = plain();
    let derived = fx.home.join("Library/Developer/Xcode/DerivedData");
    file(&derived.join("proj/x.o"), 1000);
    std::fs::set_permissions(&derived, std::fs::Permissions::from_mode(0o000)).unwrap();
    let t = tool(&fx);
    let scan = t
        .call(json!({"action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    let clean = t
        .call(
            json!({"action": "clean", "ids": ["xcode_derived"]}),
            &ctx(&fx, 0),
        )
        .await;
    std::fs::set_permissions(&derived, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        scan.contains("1 folder macOS would not let me read"),
        "{scan}"
    );
    assert!(
        scan.contains("~/Library/Developer/Xcode/DerivedData"),
        "{scan}"
    );
    let e = clean.unwrap_err();
    assert!(e.to_string().contains("nothing to clean"), "{e}");
    assert!(derived.join("proj").exists());
}

#[tokio::test]
async fn build_folders_of_idle_projects_are_deleted_for_good_and_sources_stay() {
    let fx = plain();
    fx.skew_days(200);
    let project = fx.home.join("Developer/web");
    file(&project.join("package.json"), 10);
    file(&project.join("src/index.js"), 10);
    file(&project.join("node_modules/dep/index.js"), 300_000);
    for p in [
        project.join("package.json"),
        project.join("src/index.js"),
        project.join("src"),
        project.join("node_modules/dep/index.js"),
        project.join("node_modules/dep"),
        project.join("node_modules"),
        project.clone(),
    ] {
        age(&p, 100);
    }
    // A recent project next to it.
    file(&fx.home.join("Developer/fresh/package.json"), 10);
    file(&fx.home.join("Developer/fresh/node_modules/x.js"), 300_000);
    fx.touched_tree(&fx.home.join("Developer/fresh"), 1);
    let scan = tool(&fx)
        .call(json!({"action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        scan.contains("project_builds: 1 build folder in 1 project not touched for 60 days"),
        "{scan}"
    );
    assert!(scan.contains("Biggest: ~/Developer/web"), "{scan}");
    tool(&fx)
        .call(
            json!({"action": "clean", "ids": ["project_builds"]}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    let q = question(&fx);
    assert!(q.contains("Delete 1 build folder (node_modules, target and the like) in 1 project you have not touched for 60 days"), "{q}");
    assert!(q.contains("deleted permanently"), "{q}");
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(
        said.contains("cleared old project build folders, freed 3"),
        "{said}"
    );
    assert!(!project.join("node_modules").exists());
    assert!(project.join("src/index.js").exists() && project.join("package.json").exists());
    assert!(fx.home.join("Developer/fresh/node_modules/x.js").exists());
    assert!(fx.trashed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_project_that_was_touched_after_the_question_keeps_its_build_folder() {
    let fx = plain();
    fx.skew_days(200);
    let project = fx.home.join("Developer/web");
    file(&project.join("package.json"), 10);
    file(&project.join("node_modules/dep/index.js"), 100_000);
    for p in [
        project.join("package.json"),
        project.join("node_modules/dep/index.js"),
        project.join("node_modules/dep"),
        project.join("node_modules"),
        project.clone(),
    ] {
        age(&p, 100);
    }
    tool(&fx)
        .call(
            json!({"action": "clean", "ids": ["project_builds"]}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    // Someone starts working on it before the yes.
    file(&project.join("src/new.js"), 10);
    fx.touched(&project.join("src/new.js"), 1);
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(
        said.contains("removed nothing from old project build folders"),
        "{said}"
    );
    assert!(
        said.contains("1 item left alone because they changed since I asked"),
        "{said}"
    );
    assert!(project.join("node_modules/dep/index.js").exists());
}

#[tokio::test]
async fn xcode_archives_go_to_the_trash_and_can_be_undone_as_one() {
    let fx = plain();
    file(
        &fx.home
            .join("Library/Developer/Xcode/Archives/2025-01-01/A.xcarchive/x"),
        300_000,
    );
    file(
        &fx.home
            .join("Library/Developer/Xcode/Archives/2025-02-01/B.xcarchive/x"),
        300_000,
    );
    let scan = tool(&fx)
        .call(json!({"action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        scan.contains("xcode_archives: 2 archive folders in Xcode Archives"),
        "{scan}"
    );
    // Space only comes back when the Trash is emptied: it is not in the total.
    assert!(scan.starts_with("Nothing rebuildable to clear. Items that go to the Trash free their space only after the Trash is emptied."), "{scan}");
    tool(&fx)
        .call(
            json!({"action": "clean", "ids": ["xcode_archives"]}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    let q = question(&fx);
    assert!(
        q.contains("Move 2 archive folders from Xcode Archives")
            && q.ends_with("Say yes to go ahead, or no.")
            || q.contains("to the Trash"),
        "{q}"
    );
    assert!(!q.contains("deleted permanently"), "{q}");
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("moved 2 Xcode archive folders"), "{said}");
    assert_eq!(fx.trashed.lock().unwrap().len(), 2);
    assert_eq!(fx.care.journal().len(), 2);
    // One undo brings both back.
    assert_eq!(fx.care.journal().latest(None, 1).len(), 2);
}

#[tokio::test]
async fn xcode_build_data_is_left_alone_while_xcode_runs() {
    let fx = fixture(&["osascript"]);
    fx.runner
        .reply("osascript", true, "com.apple.dt.Xcode\tXcode\n");
    file(
        &fx.home.join("Library/Developer/Xcode/DerivedData/p/x.o"),
        100_000,
    );
    let scan = tool(&fx)
        .call(json!({"action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(!scan.contains("xcode_derived: Xcode build data"), "{scan}");
    assert!(
        scan.contains("Not checked: xcode_derived: Xcode is running"),
        "{scan}"
    );
    let e = tool(&fx)
        .call(
            json!({"action": "clean", "ids": ["xcode_derived"]}),
            &ctx(&fx, 0),
        )
        .await;
    let e = e.unwrap_err().to_string();
    assert!(
        e.contains("nothing to clean: xcode_derived (Xcode is running"),
        "{e}"
    );
    assert!(fx.reg.question().is_none());
    assert!(
        fx.home
            .join("Library/Developer/Xcode/DerivedData/p/x.o")
            .exists()
    );
}

#[tokio::test]
async fn developer_caches_cover_the_wider_list_and_pnpm_is_a_command() {
    let fx = fixture(&["osascript", "pnpm", "pgrep"]);
    fx.runner.reply("osascript", true, "");
    // No Gradle daemon (pgrep finds nothing and says so with a failure).
    fx.runner.reply("pgrep -f GradleDaemon", false, "");
    // The pnpm store is measured before and after the prune; the prune empties it.
    let store = fx.home.join("Library/pnpm/store/v3");
    file(&store.join("files/aa/pkg"), 300_000);
    fx.runner
        .reply("pnpm store path", true, &format!("{}\n", store.display()));
    fx.runner
        .reply("pnpm store prune", true, "Removed 12 packages\n");
    let emptied = store.join("files");
    fx.runner.effect("pnpm store prune", move || {
        std::fs::remove_dir_all(&emptied).unwrap()
    });
    for rel in [
        "Library/Caches/Yarn/v6/x",
        ".gradle/caches/modules/x",
        ".cache/uv/x",
        "Library/Caches/go-build/aa/x",
        ".cargo/registry/src/idx/x",
        ".cargo/registry/cache/idx/x",
        "Library/Developer/CoreSimulator/Caches/x",
    ] {
        file(&fx.home.join(rel), 100_000);
    }
    let scan = tool(&fx)
        .call(json!({"action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        scan.contains("dev_caches: npm, pip, Yarn, uv, Go, Gradle and Cargo caches"),
        "{scan}"
    );
    assert!(scan.contains("pnpm_store: pnpm store, up to 3"), "{scan}");
    tool(&fx)
        .call(
            json!({"action": "clean", "ids": ["dev_caches", "pnpm_store"]}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("cleared developer caches, freed"), "{said}");
    assert!(said.contains("cleared the pnpm store, freed 3"), "{said}");
    for rel in [
        "Library/Caches/Yarn",
        ".gradle/caches",
        ".cache/uv",
        "Library/Caches/go-build",
        ".cargo/registry/src",
        ".cargo/registry/cache",
        "Library/Developer/CoreSimulator/Caches",
    ] {
        assert!(!fx.home.join(rel).exists(), "{rel}");
    }
    assert!(fx.runner.called("pnpm store prune"));
}

#[test]
fn the_report_of_a_clean_up_says_what_stopped_or_changed() {
    let def = def_of("old_logs").unwrap();
    let item = Item::new(def);
    let done = Done {
        freed: Some(2_000_000),
        removed: 5,
        changed: 2,
        failed: 1,
        stopped: true,
        ..Done::default()
    };
    let text = describe_done(&item, &done);
    assert!(
        text.starts_with("partly cleared old log files, freed 2 megabytes, then stopped as asked"),
        "{text}"
    );
    assert!(
        text.contains("2 items left alone because they changed since I asked"),
        "{text}"
    );
    assert!(text.contains("1 item could not be removed"), "{text}");
    let done = Done {
        freed: Some(0),
        removed: 1,
        ..Done::default()
    };
    assert_eq!(
        describe_done(&item, &done),
        "cleared old log files, freed 0 bytes"
    );
    // Nothing removed is never called cleared.
    let none = Done {
        freed: Some(0),
        changed: 3,
        ..Done::default()
    };
    assert_eq!(
        describe_done(&item, &none),
        "removed nothing from old log files (3 items left alone because they changed since I asked)"
    );
}

#[tokio::test]
async fn the_total_leaves_out_what_only_goes_to_the_trash() {
    let fx = fixture(&["osascript", "mdls"]);
    busy(&fx);
    let scan = tool(&fx)
        .call(json!({"action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        scan.contains(
            "Items that go to the Trash free their space only after the Trash is emptied."
        ),
        "{scan}"
    );
    let total: u64 = {
        let fx2 = fixture(&["osascript", "mdls"]);
        busy(&fx2);
        let s = scan_all(&fx2.care, &limit()).await;
        s.total()
    };
    let with_downloads: u64 = {
        let fx2 = fixture(&["osascript", "mdls"]);
        busy(&fx2);
        let s = scan_all(&fx2.care, &limit()).await;
        s.items.iter().filter_map(|i| i.bytes).sum()
    };
    assert!(with_downloads > total);
}

#[tokio::test]
async fn the_gradle_cache_stays_while_a_gradle_daemon_runs_or_when_that_cannot_be_checked() {
    for (programs, found) in [
        (vec!["osascript", "pgrep"], true),
        (vec!["osascript"], false),
    ] {
        let fx = fixture(&programs);
        fx.runner.reply("osascript", true, "");
        if found {
            fx.runner.reply("pgrep -f GradleDaemon", true, "4242\n");
        }
        file(&fx.home.join(".gradle/caches/modules/x"), 100_000);
        file(&fx.home.join(".cache/uv/x"), 100_000);
        let scan = tool(&fx)
            .call(json!({"action": "scan"}), &ctx(&fx, 0))
            .await
            .unwrap();
        assert!(scan.contains("The Gradle cache is left alone"), "{scan}");
        tool(&fx)
            .call(
                json!({"action": "clean", "ids": ["dev_caches"]}),
                &ctx(&fx, 0),
            )
            .await
            .unwrap();
        let Resolution::Ran(_) = say(&fx, 1, "yes").await else {
            panic!("did not run");
        };
        assert!(fx.home.join(".gradle/caches/modules/x").exists());
        assert!(!fx.home.join(".cache/uv").exists());
    }
}

#[test]
fn a_cache_named_by_the_front_of_a_running_bundle_id_is_running() {
    let running = vec![app("com.google.Chrome", "Google Chrome")];
    // "com.google" is not a cache name we would offer, but the rule holds for any name.
    assert!(!cache_is_offered("com.google", &running));
    let running = vec![app("com.vendor.tool.helper", "Tool Helper")];
    // A cache folder `com.vendor.tool` is the front of the helper's identifier.
    assert!(!cache_is_offered("com.vendor.tool", &running));
    assert!(cache_is_offered("com.vendor.other", &running));
}
