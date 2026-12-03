use super::*;
use crate::testutil::{TempDir, test_ctx};

fn ws(tag: &str) -> (TempDir, std::path::PathBuf) {
    let tmp = TempDir::new(tag);
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    (tmp, ws)
}

// ---- edit_file ----

#[tokio::test]
async fn edit_file_replaces_exact_text_once() {
    let (_t, ws) = ws("dt-edit");
    std::fs::write(ws.join("src/a.rs"), "fn a() {}\nfn b() {}\nfn a2() {}\n").unwrap();
    let ctx = test_ctx(&ws);
    let out = EditFile
        .call(
            json!({"path": "src/a.rs", "old": "fn b() {}", "new": "fn b() -> i32 { 1 }"}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(
        out.contains("1 replacement") && out.contains("lines 2"),
        "{out}"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("src/a.rs")).unwrap(),
        "fn a() {}\nfn b() -> i32 { 1 }\nfn a2() {}\n"
    );
    // Not unique: refused, with nothing changed; replace_all does it.
    let err = EditFile
        .call(
            json!({"path": "src/a.rs", "old": "fn a", "new": "fn z"}),
            &ctx,
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("more than once")
            || err.to_string().contains("times")
            || err.to_string().contains("lines"),
        "{err}"
    );
    assert!(
        std::fs::read_to_string(ws.join("src/a.rs"))
            .unwrap()
            .starts_with("fn a() {}")
    );
    let out = EditFile
        .call(
            json!({"path": "src/a.rs", "old": "fn a", "new": "fn z", "replace_all": true}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(out.contains("2 replacements"), "{out}");
    // Missing text, same text, empty `old`, missing arguments.
    for bad in [
        json!({"path": "src/a.rs", "old": "nothing like this", "new": "x"}),
        json!({"path": "src/a.rs", "old": "fn z", "new": "fn z"}),
        json!({"path": "src/a.rs", "old": "", "new": "x"}),
        json!({"path": "src/a.rs", "old": "x"}),
        json!({"path": "src/missing.rs", "old": "x", "new": "y"}),
    ] {
        assert!(EditFile.call(bad.clone(), &ctx).await.is_err(), "{bad}");
    }
}

#[tokio::test]
async fn edit_file_stays_in_the_workspace_and_keeps_line_endings() {
    let (tmp, ws) = ws("dt-edit2");
    let outside = tmp.path().join("outside.txt");
    std::fs::write(&outside, "secret\n").unwrap();
    let ctx = test_ctx(&ws);
    for path in ["../outside.txt", outside.to_str().unwrap(), "~/x"] {
        assert!(
            EditFile
                .call(json!({"path": path, "old": "secret", "new": "x"}), &ctx)
                .await
                .is_err(),
            "{path}"
        );
    }
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "secret\n");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, ws.join("link.txt")).unwrap();
        assert!(
            EditFile
                .call(
                    json!({"path": "link.txt", "old": "secret", "new": "x"}),
                    &ctx
                )
                .await
                .is_err()
        );
    }
    std::fs::write(ws.join("crlf.txt"), "a\r\nb\r\n").unwrap();
    EditFile
        .call(
            json!({"path": "crlf.txt", "old": "a\nb", "new": "c\nd"}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(ws.join("crlf.txt")).unwrap(),
        "c\r\nd\r\n"
    );
    // Binary and huge files are not edited.
    std::fs::write(ws.join("bin.dat"), [0xff, 0xfe, 0x00]).unwrap();
    assert!(
        EditFile
            .call(json!({"path": "bin.dat", "old": "a", "new": "b"}), &ctx)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn edit_file_never_touches_git_data() {
    let (_t, ws) = ws("dt-edit-git");
    std::fs::create_dir_all(ws.join(".git/hooks")).unwrap();
    std::fs::write(ws.join(".git/config"), "[core]\n\tx = 1\n").unwrap();
    std::fs::write(ws.join(".git/hooks/pre-commit"), "#!/bin/sh\nexit 0\n").unwrap();
    let ctx = test_ctx(&ws);
    for path in [".git/config", ".git/hooks/pre-commit"] {
        let err = EditFile
            .call(
                json!({"path": path, "old": "exit 0", "new": "touch /tmp/x"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains(".git"), "{err}");
    }
    assert!(
        std::fs::read_to_string(ws.join(".git/hooks/pre-commit"))
            .unwrap()
            .contains("exit 0")
    );
}

// ---- search_files ----

#[tokio::test]
async fn search_files_finds_lines_and_lists_by_glob() {
    let (_t, ws) = ws("dt-search");
    std::fs::write(
        ws.join("src/a.rs"),
        "fn alpha() {}\nlet x = 1;\nfn beta() {}\n",
    )
    .unwrap();
    std::fs::write(ws.join("src/b.py"), "def alpha():\n    pass\n").unwrap();
    std::fs::write(ws.join("notes.md"), "alpha is first\n").unwrap();
    std::fs::write(ws.join("blob.bin"), b"alpha\0\0").unwrap();
    std::fs::write(ws.join(".gitignore"), "ignored.txt\n").unwrap();
    std::fs::write(ws.join("ignored.txt"), "alpha\n").unwrap();
    std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&ws)
        .status()
        .unwrap();
    let ctx = test_ctx(&ws);
    let out = SearchFiles
        .call(json!({"pattern": "alpha"}), &ctx)
        .await
        .unwrap();
    let mut lines: Vec<&str> = out.lines().collect();
    lines.sort();
    // Paths are shown with the system's separator (`src\a.rs` on Windows).
    let native = |p: &str| p.replace('/', std::path::MAIN_SEPARATOR_STR);
    assert_eq!(
        lines,
        [
            native("notes.md:1: alpha is first"),
            native("src/a.rs:1: fn alpha() {}"),
            native("src/b.py:1: def alpha():")
        ],
        "{out}"
    );
    // A regex, narrowed by glob and folder.
    let out = SearchFiles
        .call(json!({"pattern": r"fn \w+\(\)", "glob": "*.rs"}), &ctx)
        .await
        .unwrap();
    assert_eq!(out.lines().count(), 2, "{out}");
    let out = SearchFiles
        .call(json!({"pattern": "alpha", "path": "src"}), &ctx)
        .await
        .unwrap();
    assert_eq!(out.lines().count(), 2, "{out}");
    // A glob alone lists files.
    let out = SearchFiles
        .call(json!({"glob": "*.py"}), &ctx)
        .await
        .unwrap();
    assert_eq!(out, native("src/b.py"));
    let out = SearchFiles
        .call(json!({"glob": "src/**/*.rs"}), &ctx)
        .await
        .unwrap();
    assert_eq!(out, native("src/a.rs"));
    assert_eq!(
        SearchFiles
            .call(json!({"pattern": "zzzz"}), &ctx)
            .await
            .unwrap(),
        "No matches."
    );
    // Bad input and escapes.
    for bad in [
        json!({}),
        json!({"pattern": "("}),
        json!({"pattern": "x", "path": ".."}),
        json!({"pattern": "x", "path": "/etc"}),
        json!({"glob": "[".to_string()}),
    ] {
        assert!(SearchFiles.call(bad.clone(), &ctx).await.is_err(), "{bad}");
    }
}

#[tokio::test]
async fn search_files_caps_its_rows() {
    let (_t, ws) = ws("dt-search-cap");
    std::fs::write(ws.join("many.txt"), "hit\n".repeat(500)).unwrap();
    let out = SearchFiles
        .call(json!({"pattern": "hit"}), &test_ctx(&ws))
        .await
        .unwrap();
    assert_eq!(out.lines().count(), MAX_MATCHES + 1);
    assert!(out.ends_with("... and 400 more"), "{out}");
}

// ---- git ----

fn git_in(ws: &Path, args: &[&str]) {
    let ok = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(ws)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

#[tokio::test]
async fn git_tools_read_status_diff_and_log() {
    let (_t, ws) = ws("dt-git");
    std::fs::write(ws.join("a.txt"), "1\n2\n").unwrap();
    git_in(&ws, &["init", "-q"]);
    git_in(&ws, &["add", "-A"]);
    git_in(&ws, &["commit", "-qm", "first commit"]);
    std::fs::write(ws.join("a.txt"), "1\n2\n3\n").unwrap();
    std::fs::write(ws.join("new.txt"), "n\n").unwrap();
    let ctx = test_ctx(&ws);
    let status = GitStatus.call(json!({}), &ctx).await.unwrap();
    assert!(
        status.contains(" M a.txt") && status.contains("?? new.txt"),
        "{status}"
    );
    let stat = GitDiff.call(json!({}), &ctx).await.unwrap();
    assert!(
        stat.contains("a.txt") && stat.contains("1 insertion"),
        "{stat}"
    );
    let patch = GitDiff
        .call(json!({"patch": true, "path": "a.txt"}), &ctx)
        .await
        .unwrap();
    assert!(patch.contains("+3"), "{patch}");
    assert!(GitDiff.call(json!({"path": "../x"}), &ctx).await.is_err());
    let log = GitLog.call(json!({"n": 5}), &ctx).await.unwrap();
    assert!(
        log.contains("first commit") && log.lines().count() == 1,
        "{log}"
    );
    // Not a repository: an error, not an invention.
    let (_t2, plain) = super::tests::ws("dt-git-none");
    assert!(GitStatus.call(json!({}), &test_ctx(&plain)).await.is_err());
}

#[tokio::test]
async fn git_never_runs_what_the_repository_or_the_user_configures() {
    let (tmp, ws) = ws("dt-git-evil");
    std::fs::write(ws.join("a.txt"), "1\n").unwrap();
    std::fs::write(ws.join(".gitattributes"), "*.txt filter=evil diff=evil\n").unwrap();
    git_in(&ws, &["init", "-q"]);
    let mark = tmp.path().join("mark");
    let m = mark.display();
    let mut config = std::fs::read_to_string(ws.join(".git/config")).unwrap();
    config.push_str(&format!(
        "[filter \"evil\"]\n\tclean = touch {m}; cat\n\tsmudge = touch {m}; cat\n[diff \"evil\"]\n\ttextconv = touch {m}; cat\n\texternal = touch {m}\n[core]\n\tfsmonitor = touch {m}\n\thooksPath = {h}\n\tpager = touch {m}\n",
        h = tmp.path().join("hooks").display()
    ));
    std::fs::write(ws.join(".git/config"), config).unwrap();
    let ctx = test_ctx(&ws);
    // `git add` here would run the clean filter: the snapshot helper must not.
    let _ = safe_git(
        &ws,
        &["add", "-A"],
        &[(
            "GIT_INDEX_FILE",
            tmp.path().join("idx").display().to_string(),
        )],
    )
    .await;
    let _ = GitStatus.call(json!({}), &ctx).await;
    let _ = GitDiff.call(json!({"patch": true}), &ctx).await;
    let _ = GitLog.call(json!({}), &ctx).await;
    assert!(!mark.exists(), "git ran something that was only configured");
}

// ---- check_log ----

#[tokio::test]
async fn check_log_reads_the_full_output_in_windows() {
    use super::super::check_plan::CheckKind;
    use super::super::check_result::{CheckOutcome, CheckReport};
    let log = CheckLog::default();
    let full: String = (0..9000)
        .map(|i| char::from(b'a' + (i % 26) as u8))
        .collect();
    let n = log.note_check(
        "x @ ",
        &CheckReport {
            headline: "x: failed".into(),
            text: String::new(),
            outcome: CheckOutcome::Failed,
            kind: CheckKind::Test,
            tests: 0,
            full_log: full.clone(),
            cut: true,
            scoped: false,
        },
    );
    let tool = CheckLogTool(log);
    let ctx = test_ctx(&std::env::temp_dir());
    let first = tool.call(json!({}), &ctx).await.unwrap();
    assert!(
        first.starts_with(&format!(
            "check {n}: x: failed\n[characters 0-6000 of 9000]\n"
        )),
        "{first}"
    );
    let rest = tool
        .call(json!({"n": n, "offset": 6000}), &ctx)
        .await
        .unwrap();
    assert!(rest.contains("[characters 6000-9000 of 9000]"), "{rest}");
    assert!(rest.ends_with(&full[6000..]));
    assert!(tool.call(json!({"n": 99}), &ctx).await.is_err());
}

#[test]
fn filters_are_found_in_the_config_listing() {
    assert_eq!(
        configured_filters("filter.lfs.clean\nfilter.lfs.smudge\nfilter.evil.process\n"),
        ["lfs", "evil"]
    );
    assert!(configured_filters("").is_empty());
}
