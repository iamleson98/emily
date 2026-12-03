//! Windows tests of `uninstall_app`: programs are listed in the test's own registry key
//! (`HKCU\Software\EmilyTest-...`, removed when the fixture is dropped), the uninstaller is a
//! fake program, and nothing real is ever run or removed.

use serde_json::json;

use super::super::testkit::{Fx, ctx, file, fixture, question, say, staged, sub_agent_ctx};
use super::*;
use crate::confirm::Resolution;
use crate::tools::Tool;

const NAME: &str = "Emily Test Tool";

fn tool(fx: &Fx) -> UninstallApp {
    UninstallApp {
        gone_wait: Duration::from_secs(2),
        ..UninstallApp::new(Arc::clone(&fx.care))
    }
}

/// The full key of the test program `key` below the fixture's own list.
fn key_path(fx: &Fx, key: &str) -> String {
    format!("{}\\{key}", fx.key.uninstall())
}

/// List a program in the fixture's registry key.
fn add_program(fx: &Fx, key: &str, texts: &[(&str, String)], numbers: &[(&str, u32)]) {
    let k = windows_registry::CURRENT_USER
        .create(key_path(fx, key))
        .unwrap();
    for (name, value) in texts {
        k.set_string(name, value).unwrap();
    }
    for (name, value) in numbers {
        k.set_u32(name, *value).unwrap();
    }
}

/// A program installed for this user in `<root>\Programs\<NAME>`, with a fake uninstaller
/// (`uninst.exe`, never really run) and two leftover folders in AppData. Returns its folder and
/// its uninstaller.
fn installed(fx: &Fx) -> (PathBuf, PathBuf) {
    let dir = fx.root.join("Programs").join(NAME);
    let exe = dir.join("uninst.exe");
    file(&exe, 10);
    file(&dir.join("tool.exe"), 10);
    add_program(
        fx,
        "EmilyTestTool",
        &[
            ("DisplayName", NAME.into()),
            ("Publisher", "Test Co".into()),
            ("UninstallString", format!("\"{}\" /S", exe.display())),
            ("InstallLocation", dir.display().to_string()),
        ],
        &[("EstimatedSize", 2048)],
    );
    file(&fx.care.win.roaming.join(NAME).join("settings.json"), 1_000);
    file(
        &fx.care
            .win
            .local
            .join("Test Co")
            .join(NAME)
            .join("cache.bin"),
        2_000,
    );
    (dir, exe)
}

/// The fake uninstaller answers with exit code `code`; with `removes`, it takes the program's
/// entry out of the list as a real one would.
fn uninstaller(fx: &Fx, exe: &Path, code: i32, removes: bool) {
    let line = format!("{} /S", exe.display());
    fx.runner.reply(&line, true, &code.to_string());
    if removes {
        let key = key_path(fx, "EmilyTestTool");
        fx.runner.effect(&line, move || {
            let _ = windows_registry::CURRENT_USER.remove_tree(&key);
        });
    }
}

#[test]
fn entries_windows_hides_or_cannot_remove_are_left_out() {
    let root = RegRoot::test("x");
    let make = |texts: Vec<(&'static str, &'static str)>, numbers: Vec<(&'static str, u32)>| {
        let text = move |n: &str| {
            texts
                .iter()
                .find(|(k, _)| *k == n)
                .map(|(_, v)| (*v).to_owned())
        };
        let number = move |n: &str| numbers.iter().find(|(k, _)| *k == n).map(|(_, v)| *v);
        entry_from(&root, "x\\Key", &text, &number)
    };
    let base = vec![("DisplayName", "App"), ("UninstallString", "C:\\A\\u.exe")];
    assert!(make(base.clone(), vec![]).is_some());
    assert!(make(base.clone(), vec![("SystemComponent", 1)]).is_none());
    assert!(make(base.clone(), vec![("NoRemove", 1)]).is_none());
    let mut update = base.clone();
    update.push(("ParentKeyName", "Office"));
    assert!(make(update, vec![]).is_none());
    let mut hotfix = base.clone();
    hotfix.push(("ReleaseType", "Security Update"));
    assert!(make(hotfix, vec![]).is_none());
    // No command at all, and not a Windows Installer program.
    assert!(make(vec![("DisplayName", "App")], vec![]).is_none());
    assert!(make(vec![("DisplayName", "App")], vec![("WindowsInstaller", 1)]).is_some());
    assert!(make(vec![("UninstallString", "C:\\A\\u.exe")], vec![]).is_none());
    let e = make(base, vec![("EstimatedSize", 10)]).unwrap();
    assert_eq!(e.key_name, "Key");
    assert_eq!(e.size_kb, Some(10));
    assert!(!e.everyone);
}

#[test]
fn uninstall_commands_are_split_without_a_shell() {
    let none = |_: &Path| false;
    assert_eq!(
        split_command("\"C:\\Program Files\\App\\unins000.exe\" /SILENT", &none),
        Some((
            PathBuf::from("C:\\Program Files\\App\\unins000.exe"),
            "/SILENT".into()
        ))
    );
    // Unquoted with spaces: the shortest part ending in .exe that exists.
    let exists = |p: &Path| p == Path::new("C:\\Program Files\\App\\uninstall.exe");
    assert_eq!(
        split_command(
            "C:\\Program Files\\App\\uninstall.exe /S _?=C:\\Program Files\\App",
            &exists
        ),
        Some((
            PathBuf::from("C:\\Program Files\\App\\uninstall.exe"),
            "/S _?=C:\\Program Files\\App".into()
        ))
    );
    assert_eq!(split_command("no program here", &none), None);
    assert_eq!(
        product_in("MsiExec.exe /X{12345678-ABCD-ABCD-ABCD-1234567890AB}"),
        Some("{12345678-ABCD-ABCD-ABCD-1234567890AB}".into())
    );
    assert!(!is_product_code("{1234}"));
    assert_eq!(
        expand_vars("%EMILY_NO_SUCH_VAR%\\x%"),
        "%EMILY_NO_SUCH_VAR%\\x%"
    );
}

fn entry(name: &str, publisher: &str, command: Option<&str>) -> Entry {
    Entry {
        hive: Hive::CurrentUser,
        everyone: false,
        key: format!("x\\{name}"),
        key_name: name.into(),
        name: name.into(),
        publisher: publisher.into(),
        location: None,
        uninstall: command.map(str::to_owned),
        quiet: None,
        msi: false,
        size_kb: None,
    }
}

#[test]
fn only_a_programs_own_exe_is_run_never_an_interpreter() {
    let all = |_: &Path| true;
    let msi = Entry {
        msi: true,
        key_name: "{12345678-ABCD-ABCD-ABCD-1234567890AB}".into(),
        ..entry("Tool", "Co", None)
    };
    assert_eq!(
        how_to_remove(&msi, &all),
        Ok(How::Msi {
            product: "{12345678-ABCD-ABCD-ABCD-1234567890AB}".into()
        })
    );
    // An msiexec command that would open the repair window (/I) is still only ever /x.
    let msi_string = entry(
        "Tool",
        "Co",
        Some("MsiExec.exe /I{12345678-ABCD-ABCD-ABCD-1234567890AB}"),
    );
    assert!(matches!(
        how_to_remove(&msi_string, &|_| false),
        Ok(How::Msi { .. })
    ));
    for bad in [
        "cmd.exe /c del C:\\x",
        "C:\\Windows\\System32\\cmd.exe /c rd /s /q C:\\x",
        "\"C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\" -c x",
        "rundll32.exe C:\\x.dll,Uninstall",
        "C:\\Windows\\System32\\rundll32.exe dfshim.dll,ShArpMaintain app.application",
        "C:\\x\\script.bat",
        "relative\\uninstall.exe",
        "\"C:\\A\\uninstall.exe\" /S\n\"C:\\B\\x.exe\"",
    ] {
        assert!(
            how_to_remove(&entry("Tool", "Co", Some(bad)), &all).is_err(),
            "{bad}"
        );
    }
    // The program must exist.
    assert!(
        how_to_remove(&entry("Tool", "Co", Some("\"C:\\A\\u.exe\" /S")), &|_| {
            false
        })
        .is_err()
    );
    // A quiet command is preferred.
    let quiet = Entry {
        quiet: Some("\"C:\\A\\u.exe\" /S".into()),
        ..entry("Tool", "Co", Some("\"C:\\A\\u.exe\""))
    };
    assert_eq!(
        how_to_remove(&quiet, &all),
        Ok(How::Exe {
            program: PathBuf::from("C:\\A\\u.exe"),
            args: "/S".into()
        })
    );
}

#[test]
fn windows_parts_drivers_and_emily_are_never_removed() {
    for (name, publisher) in [
        (
            "Microsoft Visual C++ 2015-2022 Redistributable (x64)",
            "Microsoft Corporation",
        ),
        ("Microsoft Edge WebView2 Runtime", "Microsoft Corporation"),
        ("Windows Software Development Kit", "Microsoft Corporation"),
        (
            "Microsoft .NET Runtime - 8.0.1 (x64)",
            "Microsoft Corporation",
        ),
        ("NVIDIA Graphics Driver 551.23", "NVIDIA Corporation"),
        ("Realtek Audio Driver", "Realtek"),
        ("Emily", "Emily"),
    ] {
        assert!(
            never_removed(&entry(name, publisher, Some("x"))).is_some(),
            "{name}"
        );
    }
    let emily = Entry {
        key_name: EMILY_KEY.into(),
        ..entry("Something", "x", Some("x"))
    };
    assert!(never_removed(&emily).unwrap().contains("That is me"));
    for (name, publisher) in [
        ("Slack", "Slack Technologies"),
        ("Microsoft Teams classic", "Microsoft Corporation"),
        ("Visual Studio Code", "Microsoft Corporation"),
        ("Driverpack Notes", "x"),
    ] {
        assert!(
            never_removed(&entry(name, publisher, Some("x"))).is_none(),
            "{name}"
        );
    }
}

#[test]
fn leftovers_have_exact_safe_names_only() {
    let names = leftover_names(&entry("Slack", "Slack Technologies", None));
    assert_eq!(
        names,
        [
            PathBuf::from("Slack"),
            Path::new("Slack Technologies").join("Slack")
        ]
    );
    // A name many programs share, or one that could leave the folder, gives nothing.
    for bad in ["Microsoft", "Temp", "..", "a\\b", "C:", "x", "Packages"] {
        assert!(leftover_names(&entry(bad, "Co", None)).is_empty(), "{bad}");
    }
    // A shared publisher is never a folder of its own.
    assert_eq!(
        leftover_names(&entry("Tool", "Microsoft", None)),
        [PathBuf::from("Tool")]
    );
}

#[tokio::test]
async fn programs_are_listed_from_the_registry_and_found_by_exact_name() {
    let fx = fixture(&[]);
    installed(&fx);
    add_program(
        &fx,
        "Hidden",
        &[
            ("DisplayName", "Emily Test Hidden".into()),
            ("UninstallString", "C:\\x\\u.exe".into()),
        ],
        &[("SystemComponent", 1)],
    );
    let all = list_entries(&fx.care.win.uninstall_roots);
    let names: Vec<&str> = all.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, [NAME]);
    assert_eq!(all[0].size_kb, Some(2048));
    let t = tool(&fx);
    let listed = t
        .call(json!({"action": "list"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        listed.contains("Emily Test Tool: 2.1 megabytes"),
        "{listed}"
    );
    // Exact name only; a part of it is a question for the user.
    let err = t
        .call(
            json!({"action": "scan", "name": "Emily Test"}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("Similar: Emily Test Tool"),
        "{err}"
    );
    let err = t
        .call(
            json!({"action": "scan", "name": "Nothing Like It"}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Microsoft Store app"), "{err}");
}

#[tokio::test]
async fn a_scan_names_the_uninstaller_and_the_exact_leftovers() {
    let fx = fixture(&[]);
    installed(&fx);
    file(&fx.care.win.program_data.join(NAME).join("x"), 10);
    let out = tool(&fx)
        .call(
            json!({"action": "scan", "name": "emily test tool"}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    assert!(out.contains("installed for this user"), "{out}");
    assert!(
        out.contains("runs its own uninstaller, which cannot be undone"),
        "{out}"
    );
    assert!(
        out.contains("2 leftover folders (3 kilobytes) would go to the Recycle Bin"),
        "{out}"
    );
    assert!(out.contains("AppData/Roaming/Emily Test Tool"), "{out}");
    assert!(
        out.contains("AppData/Local/Test Co/Emily Test Tool"),
        "{out}"
    );
    assert!(out.contains("ProgramData/Emily Test Tool"), "{out}");
    // A scan runs nothing.
    assert!(fx.runner.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn removing_asks_first_runs_the_uninstaller_checks_it_is_gone_then_moves_leftovers() {
    let fx = fixture(&[]);
    let (_, exe) = installed(&fx);
    uninstaller(&fx, &exe, 0, true);
    let out = tool(&fx)
        .call(json!({"action": "remove", "name": NAME}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(staged(&out), "{out}");
    let q = question(&fx);
    assert!(
        q.contains("runs its own uninstaller, which cannot be undone and may show its own windows"),
        "{q}"
    );
    assert!(q.contains("2 leftover folders of its data"), "{q}");
    assert!(q.contains("Recycle Bin"), "{q}");
    // Nothing ran before the yes.
    assert!(fx.runner.calls.lock().unwrap().is_empty());
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(
        said.contains("uninstalled Emily Test Tool with its own uninstaller and moved 2 of its 2 leftover folders (3 kilobytes) to the Recycle Bin"),
        "{said}"
    );
    assert!(fx.runner.called(&format!("{} /S", exe.display())));
    assert!(!fx.care.win.roaming.join(NAME).exists());
    assert!(!fx.care.win.local.join("Test Co").join(NAME).exists());
    // The Test Co folder itself is not the program's: it stays.
    assert!(fx.care.win.local.join("Test Co").exists());
    assert_eq!(fx.trashed.lock().unwrap().len(), 2);
    assert_eq!(fx.care.journal().len(), 2);
}

#[tokio::test]
async fn an_uninstall_that_leaves_the_program_listed_touches_nothing_else() {
    let fx = fixture(&[]);
    let (_, exe) = installed(&fx);
    // The uninstaller ends, but the program is still there (cancelled in its own window).
    uninstaller(&fx, &exe, 0, false);
    tool(&fx)
        .call(json!({"action": "remove", "name": NAME}), &ctx(&fx, 0))
        .await
        .unwrap();
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(
        said.contains("is still installed, so I touched nothing else"),
        "{said}"
    );
    assert!(!said.contains("uninstalled"), "{said}");
    assert!(fx.care.win.roaming.join(NAME).exists());
    assert!(fx.trashed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn when_windows_wants_administrator_rights_nothing_is_raised() {
    let fx = fixture(&[]);
    let (_, exe) = installed(&fx);
    uninstaller(&fx, &exe, 740, false);
    tool(&fx)
        .call(json!({"action": "remove", "name": NAME}), &ctx(&fx, 0))
        .await
        .unwrap();
    let Resolution::Ran(said) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(
        said.contains("needs administrator rights, which I never ask for"),
        "{said}"
    );
    assert!(said.contains("Settings, Apps"), "{said}");
    assert!(fx.care.win.roaming.join(NAME).exists());
}

#[tokio::test]
async fn a_program_installed_for_everyone_is_handed_to_settings() {
    let fx = fixture(&["explorer.exe"]);
    installed(&fx);
    let t = UninstallApp {
        roots: vec![RegRoot {
            everyone: true,
            ..RegRoot::test(&fx.key.uninstall())
        }],
        ..tool(&fx)
    };
    let err = t
        .call(json!({"action": "remove", "name": NAME}), &ctx(&fx, 0))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains(
            "installed for everyone on this PC, so removing it needs administrator rights"
        ),
        "{err}"
    );
    assert!(fx.reg.question().is_none());
    fx.runner
        .reply("explorer.exe ms-settings:appsfeatures", false, "");
    let out = t
        .call(json!({"action": "settings"}), &ctx(&fx, 2))
        .await
        .unwrap();
    assert!(out.contains("Settings, Apps"), "{out}");
    assert!(fx.runner.called("explorer.exe ms-settings:appsfeatures"));
}

#[tokio::test]
async fn a_running_program_or_unknown_processes_stop_it() {
    let fx = fixture(&[]);
    let (dir, _) = installed(&fx);
    *fx.procs.lock().unwrap() = Some(vec![RunningApp {
        id: dir.join("tool.exe").display().to_string(),
        name: "tool.exe".into(),
    }]);
    let err = tool(&fx)
        .call(json!({"action": "remove", "name": NAME}), &ctx(&fx, 0))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("is running (\"tool.exe\")"),
        "{err}"
    );
    // Windows does not say where a process is from: its name is enough.
    *fx.procs.lock().unwrap() = Some(vec![RunningApp {
        id: String::new(),
        name: "TOOL.EXE".into(),
    }]);
    assert!(
        tool(&fx)
            .call(json!({"action": "remove", "name": NAME}), &ctx(&fx, 0))
            .await
            .is_err()
    );
    *fx.procs.lock().unwrap() = None;
    let err = tool(&fx)
        .call(json!({"action": "remove", "name": NAME}), &ctx(&fx, 0))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("so I will not go on"), "{err}");
    assert!(fx.reg.question().is_none());
}

#[tokio::test]
async fn emily_and_a_sub_agent_are_refused() {
    let fx = fixture(&[]);
    add_program(
        &fx,
        EMILY_KEY,
        &[
            ("DisplayName", "Emily".into()),
            ("UninstallString", "\"C:\\x\\unins000.exe\"".into()),
        ],
        &[],
    );
    let err = tool(&fx)
        .call(json!({"action": "remove", "name": "Emily"}), &ctx(&fx, 0))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("That is me"), "{err}");
    installed(&fx);
    let err = tool(&fx)
        .call(
            json!({"action": "remove", "name": NAME}),
            &sub_agent_ctx(&fx),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("confirmation"), "{err}");
}

#[tokio::test]
async fn an_uninstall_can_be_undone_with_undo_change() {
    use crate::tools::file_ops::{FileEnv, FileOps};
    use crate::tools::undo::UndoChange;
    let fx = fixture(&[]);
    let (_, exe) = installed(&fx);
    uninstaller(&fx, &exe, 0, true);
    // The file tools' own bin and journal (a fake bin), shared with computer care.
    let env = Arc::new(FileEnv::new(&fx.home, &[], fx.root.join("backups")));
    let bin = fx.root.join("UndoBin");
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
            Ok(Some(crate::tools::undo::TrashPlace::Path(to)))
        })
    }));
    let w = &fx.care.win;
    let care = Arc::new(Care {
        trash: Arc::clone(ops.trash()),
        journal: Arc::clone(ops.journal()),
        home: fx.care.home.clone(),
        runner: Arc::clone(&fx.care.runner),
        win: super::super::WinEnv {
            local: w.local.clone(),
            roaming: w.roaming.clone(),
            program_data: w.program_data.clone(),
            system_root: w.system_root.clone(),
            system_drive: w.system_drive.clone(),
            procs: Arc::clone(&w.procs),
            bin: Arc::clone(&w.bin),
            drives: Arc::clone(&w.drives),
            uninstall_roots: w.uninstall_roots.clone(),
            software: w.software.clone(),
        },
        space: Arc::clone(&fx.care.space),
        jobs: crate::jobs::JobRegistry::new(),
        usage: Default::default(),
        project: Default::default(),
        clock: Arc::clone(&fx.care.clock),
    });
    UninstallApp::new(care)
        .call(json!({"action": "remove", "name": NAME}), &ctx(&fx, 0))
        .await
        .unwrap();
    let Resolution::Ran(_) = say(&fx, 1, "yes").await else {
        panic!("did not run");
    };
    assert!(!fx.care.win.roaming.join(NAME).exists());
    UndoChange(ops).call(json!({}), &ctx(&fx, 2)).await.unwrap();
    let Resolution::Ran(said) = say(&fx, 3, "yes").await else {
        panic!("did not run");
    };
    assert!(said.contains("put Emily Test Tool leftover"), "{said}");
    assert!(
        fx.care
            .win
            .roaming
            .join(NAME)
            .join("settings.json")
            .exists()
    );
    assert!(
        fx.care
            .win
            .local
            .join("Test Co")
            .join(NAME)
            .join("cache.bin")
            .exists()
    );
}
