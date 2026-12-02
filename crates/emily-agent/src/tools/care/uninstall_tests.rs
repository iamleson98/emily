use std::collections::BTreeSet;
use std::os::unix::fs::symlink;

use super::super::Runner;
use super::super::testkit::{Fx, ctx, file, fixture, question, say, staged, sub_agent_ctx};
use super::*;
use crate::confirm::Resolution;
use crate::jobs::JobRegistry;

const SLACK: &str = "com.tinyspeck.slackmacgap";

fn tool(fx: &Fx) -> UninstallApp {
    UninstallApp::new(Arc::clone(&fx.care))
}

/// An app in the fake /Applications, with the identity `plutil` will report for it.
fn make_app(fx: &Fx, dir: &Path, name: &str, id: &str) -> PathBuf {
    let app = dir.join(format!("{name}.app"));
    file(&app.join("Contents/MacOS/bin"), 300_000);
    file(&app.join("Contents/Info.plist"), 100);
    let plist = app.canonicalize().unwrap().join("Contents/Info.plist");
    fx.runner.reply(
        &format!(
            "plutil -extract CFBundleIdentifier raw -o - {}",
            plist.display()
        ),
        true,
        &format!("{id}\n"),
    );
    app.canonicalize().unwrap()
}

/// Everything of Slack's in ~/Library that must be found, and near misses that must not.
fn slack_library(fx: &Fx) -> BTreeSet<String> {
    let lib = fx.home.join("Library");
    let mut expected = BTreeSet::new();
    for (path, is_match) in [
        (format!("Application Support/{SLACK}/db"), true),
        ("Application Support/Slack/db".to_owned(), true),
        ("Application Support/Slack Helper/db".to_owned(), false),
        ("Application Support/SlackX/db".to_owned(), false),
        ("Application Support/slack-backup/db".to_owned(), false),
        (format!("Caches/{SLACK}/c"), true),
        (format!("Caches/{SLACK}.ShipIt/c"), false),
        (format!("Caches/{SLACK}2/c"), false),
        (format!("Preferences/{SLACK}.plist"), true),
        (format!("Preferences/{SLACK}.helper.plist"), false),
        ("Preferences/com.apple.finder.plist".to_owned(), false),
        (
            format!("Saved Application State/{SLACK}.savedState/w"),
            true,
        ),
        (format!("Saved Application State/{SLACK}.old/w"), false),
        (format!("Containers/{SLACK}/c"), true),
        (format!("Containers/{SLACK}.helper/c"), false),
        (format!("Group Containers/BQR82RBBHL.{SLACK}/g"), true),
        (format!("Group Containers/x{SLACK}/g"), false),
        (format!("Group Containers/group.{SLACK}.shared/g"), false),
        (format!("HTTPStorages/{SLACK}/h"), true),
        (format!("HTTPStorages/{SLACK}.binarycookies"), true),
        (format!("HTTPStorages/{SLACK}.x/h"), false),
        (format!("WebKit/{SLACK}/w"), true),
        ("Logs/Slack/l".to_owned(), true),
        ("Logs/Slack.old/l".to_owned(), false),
        (format!("LaunchAgents/{SLACK}.plist"), true),
        (format!("LaunchAgents/{SLACK}.helper.plist"), true),
        (format!("LaunchAgents/{SLACK}.beta.plist"), false),
        ("LaunchAgents/com.tinyspeck.slack.plist".to_owned(), false),
    ] {
        file(&lib.join(&path), 100_000);
        if is_match {
            // The entry directly in the library folder.
            let mut parts = path.splitn(3, '/');
            let (folder, entry) = (parts.next().unwrap(), parts.next().unwrap());
            expected.insert(format!("{folder}/{entry}"));
        }
    }
    expected
}

fn limit() -> Limit {
    Limit {
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: Default::default(),
    }
}

fn slack(fx: &Fx) -> App {
    App {
        path: fx.root.join("Applications/Slack.app"),
        name: "Slack".into(),
        id: SLACK.into(),
    }
}

#[test]
fn leftovers_are_exact_matches_only() {
    let fx = fixture(&[]);
    let expected = slack_library(&fx);
    let found: BTreeSet<String> = find_leftovers(&fx.home, &slack(&fx), &limit())
        .into_iter()
        .map(|l| l.shown)
        .collect();
    assert_eq!(found, expected);
    assert_eq!(found.len(), 13);
}

#[test]
fn a_library_folder_that_is_a_link_out_of_library_is_not_entered() {
    let fx = fixture(&[]);
    let outside = fx.root.join("outside");
    file(&outside.join(SLACK).join("x"), 1000);
    std::fs::remove_dir_all(fx.home.join("Library/Caches")).unwrap();
    symlink(&outside, fx.home.join("Library/Caches")).unwrap();
    // An entry that is a link is not taken either.
    symlink(
        &outside,
        fx.home.join("Library/Application Support").join(SLACK),
    )
    .unwrap();
    assert!(find_leftovers(&fx.home, &slack(&fx), &limit()).is_empty());
}

#[tokio::test]
async fn the_app_is_found_by_name_ignoring_case_and_ambiguity_is_listed() {
    let fx = fixture(&["plutil"]);
    make_app(&fx, &fx.root.join("Applications"), "Slack", SLACK);
    make_app(
        &fx,
        &fx.root.join("Applications"),
        "Slack Helper Tool",
        "com.x.helper",
    );
    for said in ["Slack", "slack", "SLACK.app", " Slack "] {
        let app = tool(&fx).find_app(said).await.unwrap();
        assert_eq!(
            (app.name.as_str(), app.id.as_str()),
            ("Slack", SLACK),
            "{said}"
        );
    }
    let e = tool(&fx).find_app("Sla").await.unwrap_err().to_string();
    assert!(e.contains("Similar apps: Slack, Slack Helper Tool"), "{e}");
    let e = tool(&fx).find_app("Zoom").await.unwrap_err().to_string();
    assert!(e.contains("found no app called Zoom"), "{e}");
    // The same app in two places: the user decides.
    make_app(&fx, &fx.home.join("Applications"), "Slack", SLACK);
    let e = tool(&fx).find_app("Slack").await.unwrap_err().to_string();
    assert!(e.contains("more than one app is called Slack"), "{e}");
    assert!(e.contains("~/Applications/Slack.app"), "{e}");
    for bad in ["", "../Slack", "a/b"] {
        assert!(tool(&fx).find_app(bad).await.is_err(), "{bad:?}");
    }
}

#[tokio::test]
async fn apple_apps_emily_and_system_apps_are_refused() {
    let fx = fixture(&["plutil", "osascript"]);
    fx.runner.reply("osascript", true, "");
    let apps = fx.root.join("Applications");
    make_app(&fx, &apps, "Safari", "com.apple.Safari");
    make_app(&fx, &apps, "Emily", EMILY_BUNDLE_ID);
    make_app(&fx, &apps, "Other Name", "DEV.EMILY.AGENT");
    for (name, why) in [
        ("Safari", "Apple app"),
        ("Emily", "That is me"),
        ("Other Name", "That is me"),
    ] {
        for action in ["scan", "remove"] {
            let e = tool(&fx)
                .call(json!({"name": name, "action": action}), &ctx(&fx, 0))
                .await
                .unwrap_err();
            assert!(e.to_string().contains(why), "{name} {action}: {e}");
        }
    }
    assert!(fx.reg.question().is_none());
    assert!(fx.trashed.lock().unwrap().is_empty());
    // Under /System: refused whatever its identity says (the real, read-only folder).
    let calc = Path::new("/System/Applications/Calculator.app");
    if calc.exists() {
        let mut care = fixture(&["plutil"]).care;
        let plist = calc.canonicalize().unwrap().join("Contents/Info.plist");
        let runner = calc_runner(&plist);
        Arc::get_mut(&mut care).unwrap().runner = runner;
        Arc::get_mut(&mut care).unwrap().app_dirs = vec![PathBuf::from("/System/Applications")];
        let e = UninstallApp::new(care)
            .find_app("Calculator")
            .await
            .unwrap_err();
        assert!(e.to_string().contains("part of macOS"), "{e}");
    }
}

/// A runner that answers `plutil` for one plist with a non-Apple id.
fn calc_runner(plist: &Path) -> Arc<dyn Runner> {
    let r = super::super::testkit::FakeRunner::new(&["plutil"]);
    r.reply(
        &format!(
            "plutil -extract CFBundleIdentifier raw -o - {}",
            plist.display()
        ),
        true,
        "com.example.calc\n",
    );
    r
}

#[tokio::test]
async fn a_scan_reports_sizes_and_the_exact_leftovers() {
    let fx = fixture(&["plutil", "osascript"]);
    fx.runner.reply("osascript", true, "com.other\tOther\n");
    make_app(&fx, &fx.root.join("Applications"), "Slack", SLACK);
    slack_library(&fx);
    let out = tool(&fx)
        .call(json!({"name": "Slack", "action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(out.starts_with("Slack takes 3"), "{out}");
    assert!(out.contains("plus 1"), "{out}");
    assert!(out.contains("in 13 leftover items"), "{out}");
    assert!(out.contains("- Application Support/Slack: 1"), "{out}");
    assert!(!out.contains("Slack Helper"), "{out}");
    assert!(!out.contains("ShipIt"), "{out}");
    assert!(out.contains("and 1 more"), "twelve are named: {out}");
}

#[tokio::test]
async fn a_running_app_is_not_touched_and_the_user_is_offered_to_quit_it() {
    let fx = fixture(&["plutil", "osascript"]);
    fx.runner.reply(
        "osascript",
        true,
        &format!("{SLACK}\tSlack\ncom.apple.finder\tFinder\n"),
    );
    make_app(&fx, &fx.root.join("Applications"), "Slack", SLACK);
    slack_library(&fx);
    let scan = tool(&fx)
        .call(json!({"name": "Slack", "action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        scan.contains("Slack is running") && scan.contains("offer to quit it"),
        "{scan}"
    );
    let e = tool(&fx)
        .call(json!({"name": "Slack", "action": "remove"}), &ctx(&fx, 0))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("is running"), "{e}");
    assert!(fx.reg.question().is_none());
    assert!(fx.trashed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn when_it_cannot_be_checked_whether_the_app_runs_nothing_happens() {
    // `osascript` is not available here.
    let fx = fixture(&["plutil"]);
    make_app(&fx, &fx.root.join("Applications"), "Slack", SLACK);
    let e = tool(&fx)
        .call(json!({"name": "Slack", "action": "remove"}), &ctx(&fx, 0))
        .await
        .unwrap_err();
    assert!(
        e.to_string()
            .contains("could not check which apps are running"),
        "{e}"
    );
    assert!(fx.reg.question().is_none());
}

#[tokio::test]
async fn removing_asks_first_then_trashes_the_app_and_leftovers_with_undo() {
    let fx = fixture(&["plutil", "osascript"]);
    fx.runner.reply("osascript", true, "com.other\tOther\n");
    let app = make_app(&fx, &fx.root.join("Applications"), "Slack", SLACK);
    let expected = slack_library(&fx);
    let out = tool(&fx)
        .call(json!({"name": "slack", "action": "remove"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(staged(&out), "{out}");
    let q = question(&fx);
    assert!(
        q.contains("Uninstall Slack: move the app, 3") && q.contains("and 13 leftover items, 1"),
        "{q}"
    );
    assert!(q.contains("to the Trash"), "{q}");
    assert!(
        fx.trashed.lock().unwrap().is_empty() && app.exists(),
        "not before the yes"
    );
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("moved Slack to the Trash"), "{said}");
    assert!(said.contains("moved 13 of its 13 leftover items"), "{said}");
    let trashed = fx.trashed.lock().unwrap().clone();
    assert_eq!(trashed.len(), 14);
    assert_eq!(trashed[0], app);
    assert!(!app.exists());
    // The near misses are still there.
    for kept in [
        "Application Support/Slack Helper",
        &format!("Caches/{SLACK}.ShipIt"),
    ] {
        assert!(fx.home.join("Library").join(kept).exists(), "{kept}");
    }
    let moved: BTreeSet<String> = trashed[1..]
        .iter()
        .map(|p| {
            let rel = p.strip_prefix(fx.home.join("Library")).unwrap();
            rel.to_string_lossy().into_owned()
        })
        .collect();
    assert_eq!(moved, expected);
    // Every move is in the undo journal.
    assert_eq!(fx.care.journal().len(), 14);
}

#[tokio::test]
async fn an_uninstall_can_be_undone_with_undo_change() {
    use crate::tools::file_ops::{FileEnv, FileOps};
    use crate::tools::undo::UndoChange;
    let fx = fixture(&["plutil", "osascript"]);
    fx.runner.reply("osascript", true, "");
    let app = make_app(&fx, &fx.root.join("Applications"), "Slack", SLACK);
    file(&fx.home.join(format!("Library/Caches/{SLACK}/c")), 1000);
    // The file tools' own Trash and journal (a fake Trash), shared with computer care.
    let env = Arc::new(FileEnv::new(&fx.home, &[], fx.root.join("backups")));
    let bin = fx.root.join("UndoTrash");
    std::fs::create_dir_all(&bin).unwrap();
    let ops = FileOps::new(env).with_trash(Arc::new(move |p: PathBuf| {
        let bin = bin.clone();
        Box::pin(async move {
            let to = bin.join(format!(
                "{}-{}",
                p.components().count(),
                p.file_name().unwrap().to_string_lossy()
            ));
            std::fs::rename(&p, &to)?;
            Ok(Some(to))
        })
    }));
    let care = Arc::new(Care {
        trash: Arc::clone(ops.trash()),
        journal: Arc::clone(ops.journal()),
        home: fx.care.home.clone(),
        runner: Arc::clone(&fx.care.runner),
        app_dirs: fx.care.app_dirs.clone(),
        caskrooms: vec![],
        space: Arc::clone(&fx.care.space),
        jobs: JobRegistry::new(),
        usage: Default::default(),
    });
    UninstallApp::new(care)
        .call(json!({"name": "Slack", "action": "remove"}), &ctx(&fx, 0))
        .await
        .unwrap();
    say(&fx, 1, "yes").await;
    assert!(!app.exists());
    assert!(!fx.home.join(format!("Library/Caches/{SLACK}")).exists());
    // Undo both: the app in /Applications and the folder in ~/Library come back (the user says yes).
    UndoChange(ops)
        .call(json!({"count": 2}), &ctx(&fx, 2))
        .await
        .unwrap();
    let Resolution::Ran(said) = say(&fx, 3, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("put Slack back from the Trash"), "{said}");
    assert!(app.join("Contents/Info.plist").exists());
    assert!(fx.home.join(format!("Library/Caches/{SLACK}/c")).exists());
}

#[tokio::test]
async fn a_leftover_swapped_for_a_link_after_the_question_is_not_followed() {
    let fx = fixture(&["plutil", "osascript"]);
    fx.runner.reply("osascript", true, "");
    make_app(&fx, &fx.root.join("Applications"), "Slack", SLACK);
    file(&fx.home.join(format!("Library/Caches/{SLACK}/c")), 1000);
    file(&fx.home.join("Library/Logs/Slack/l"), 1000);
    tool(&fx)
        .call(json!({"name": "Slack", "action": "remove"}), &ctx(&fx, 0))
        .await
        .unwrap();
    let precious = fx.home.join("Documents/precious");
    file(&precious.join("thesis.txt"), 1000);
    let cache = fx.home.join(format!("Library/Caches/{SLACK}"));
    std::fs::remove_dir_all(&cache).unwrap();
    symlink(&precious, &cache).unwrap();
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("1 leftover could not be moved"), "{said}");
    assert!(precious.join("thesis.txt").exists());
    assert!(cache.symlink_metadata().is_ok());
    let trashed = fx.trashed.lock().unwrap().clone();
    assert!(!trashed.contains(&cache), "{trashed:?}");
    assert!(trashed.contains(&fx.home.join("Library/Logs/Slack")));
}

#[tokio::test]
async fn an_app_that_changed_since_the_question_is_refused() {
    let fx = fixture(&["plutil", "osascript"]);
    fx.runner.reply("osascript", true, "");
    let app = make_app(&fx, &fx.root.join("Applications"), "Slack", SLACK);
    tool(&fx)
        .call(json!({"name": "Slack", "action": "remove"}), &ctx(&fx, 0))
        .await
        .unwrap();
    // The app is replaced by a link to somewhere else before the yes.
    std::fs::remove_dir_all(&app).unwrap();
    let elsewhere = fx.root.join("elsewhere/Real.app");
    file(&elsewhere.join("Contents/x"), 10);
    symlink(&elsewhere, fx.root.join("Applications/Slack.app")).unwrap();
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("is a link"), "{said}");
    assert!(elsewhere.exists());
    assert!(fx.trashed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_running_app_at_the_time_of_the_yes_is_refused_too() {
    let fx = fixture(&["plutil", "osascript"]);
    let app = make_app(&fx, &fx.root.join("Applications"), "Slack", SLACK);
    // Not running when asked; running when the yes comes.
    fx.runner.reply("osascript", true, "");
    tool(&fx)
        .call(json!({"name": "Slack", "action": "remove"}), &ctx(&fx, 0))
        .await
        .unwrap();
    fx.runner.replies_clear();
    fx.runner
        .reply("osascript", true, &format!("{SLACK}\tSlack\n"));
    let plist = app.join("Contents/Info.plist");
    fx.runner.reply(
        &format!(
            "plutil -extract CFBundleIdentifier raw -o - {}",
            plist.display()
        ),
        true,
        &format!("{SLACK}\n"),
    );
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("is running now"), "{said}");
    assert!(app.exists());
}

#[tokio::test]
async fn a_homebrew_cask_is_removed_with_brew_and_the_leftovers_go_to_the_trash() {
    let fx = fixture(&["plutil", "osascript", "brew"]);
    fx.runner.reply("osascript", true, "");
    fx.runner.reply("brew list --cask", true, "iterm2\nslack\n");
    fx.runner.reply(
        "brew uninstall --cask slack",
        true,
        "==> Uninstalling Cask slack\n",
    );
    let app = make_app(&fx, &fx.root.join("Applications"), "Slack", SLACK);
    file(&fx.home.join(format!("Library/Caches/{SLACK}/c")), 100_000);
    // Without a Caskroom folder it is not a cask install.
    let out = tool(&fx)
        .call(json!({"name": "Slack", "action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(!out.contains("Homebrew"), "{out}");
    std::fs::create_dir_all(fx.root.join("Caskroom/slack/1.0")).unwrap();
    let out = tool(&fx)
        .call(json!({"name": "Slack", "action": "scan"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        out.contains("installed with Homebrew (cask slack)"),
        "{out}"
    );
    tool(&fx)
        .call(json!({"name": "Slack", "action": "remove"}), &ctx(&fx, 0))
        .await
        .unwrap();
    let q = question(&fx);
    assert!(
        q.contains("remove the app with Homebrew (brew uninstall --cask slack)"),
        "{q}"
    );
    assert!(
        q.contains("cannot be undone") && q.contains("move 1 leftover folder"),
        "{q}"
    );
    assert!(!fx.runner.called("brew uninstall"), "not before the yes");
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("removed Slack with Homebrew"), "{said}");
    assert!(fx.runner.called("brew uninstall --cask slack"));
    // Homebrew did the app (the fake did not delete it); the Trash only took the leftover.
    assert_eq!(
        *fx.trashed.lock().unwrap(),
        [fx.home.join(format!("Library/Caches/{SLACK}"))]
    );
    assert!(app.exists());
}

#[tokio::test]
async fn when_brew_fails_nothing_else_is_touched() {
    let fx = fixture(&["plutil", "osascript", "brew"]);
    fx.runner.reply("osascript", true, "");
    fx.runner.reply("brew list --cask", true, "slack\n");
    fx.runner.reply("brew uninstall --cask slack", false, "");
    make_app(&fx, &fx.root.join("Applications"), "Slack", SLACK);
    std::fs::create_dir_all(fx.root.join("Caskroom/slack")).unwrap();
    file(&fx.home.join(format!("Library/Caches/{SLACK}/c")), 1000);
    tool(&fx)
        .call(json!({"name": "Slack", "action": "remove"}), &ctx(&fx, 0))
        .await
        .unwrap();
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("brew could not remove Slack"), "{said}");
    assert!(fx.trashed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_sub_agent_cannot_uninstall_and_nothing_is_looked_at() {
    let fx = fixture(&["plutil", "osascript"]);
    make_app(&fx, &fx.root.join("Applications"), "Slack", SLACK);
    let calls_before = fx.runner.calls.lock().unwrap().len();
    let e = tool(&fx)
        .call(
            json!({"name": "Slack", "action": "remove"}),
            &sub_agent_ctx(&fx),
        )
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains("needs the user's confirmation"),
        "{e}"
    );
    assert_eq!(fx.runner.calls.lock().unwrap().len(), calls_before);
    assert!(fx.trashed.lock().unwrap().is_empty());
}

#[test]
fn cask_names_are_slugs() {
    assert_eq!(cask_slug("Visual Studio Code"), "visual-studio-code");
    assert_eq!(cask_slug("Slack"), "slack");
    assert_eq!(cask_slug("1Password 7"), "1password-7");
}

#[test]
fn bundle_ids_are_checked() {
    assert!(valid_bundle_id("com.tinyspeck.slackmacgap"));
    assert!(!valid_bundle_id(""));
    assert!(!valid_bundle_id("nodots"));
    assert!(!valid_bundle_id("com.x/../y"));
    assert!(!valid_bundle_id("com.x*"));
}
