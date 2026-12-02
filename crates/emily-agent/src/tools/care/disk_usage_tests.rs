use super::super::testkit::{Fx, ctx, file, fixture};
use super::*;
use std::os::unix::fs::symlink;

fn tool(fx: &Fx) -> DiskUsage {
    DiskUsage::new(Arc::clone(&fx.care))
}

#[tokio::test]
async fn the_first_line_can_be_spoken_and_the_biggest_folders_follow() {
    let fx = fixture(&[]);
    file(&fx.home.join("Movies/a.mov"), 900_000);
    file(&fx.home.join("Documents/b.pdf"), 300_000);
    file(&fx.home.join("Music/c.mp3"), 100_000);
    file(&fx.home.join("Desktop/d.txt"), 10);
    let out = tool(&fx).call(json!({}), &ctx(&fx, 0)).await.unwrap();
    let first = out.lines().next().unwrap();
    assert!(
        first.starts_with("You have 100 gigabytes free of 460. Biggest: Movies 9"),
        "{first}"
    );
    assert!(first.matches(',').count() == 2, "three names: {first}");
    assert!(out.contains("1. Movies: 9"), "{out}");
    assert!(out.contains("Largest folders in ~"), "{out}");
    assert!(out.len() <= MAX_CHARS, "{}", out.len());
}

#[tokio::test]
async fn at_most_twelve_folders_and_fifteen_hundred_characters() {
    let fx = fixture(&["osascript"]);
    for i in 0..40 {
        file(
            &fx.home
                .join(format!("Folder number {i} with a rather long name/f")),
            1000 + i,
        );
    }
    let out = tool(&fx).call(json!({}), &ctx(&fx, 0)).await.unwrap();
    assert!(out.contains("12. "), "{out}");
    assert!(!out.contains("13. "), "{out}");
    assert!(out.chars().count() <= MAX_CHARS, "{}", out.chars().count());
}

#[tokio::test]
async fn the_answer_is_reused_for_ten_minutes() {
    let fx = fixture(&[]);
    file(&fx.home.join("Movies/a.mov"), 10_000);
    let first = tool(&fx).call(json!({}), &ctx(&fx, 0)).await.unwrap();
    file(&fx.home.join("Zebra/big.bin"), 5_000_000);
    let again = tool(&fx).call(json!({}), &ctx(&fx, 0)).await.unwrap();
    assert_eq!(first, again);
    fx.care.forget();
    let fresh = tool(&fx).call(json!({}), &ctx(&fx, 0)).await.unwrap();
    assert!(fresh.contains("Zebra"), "{fresh}");
}

#[tokio::test]
async fn folders_that_cannot_be_read_are_counted_and_named() {
    use std::os::unix::fs::PermissionsExt;
    let fx = fixture(&[]);
    for name in ["Mail", "Safari", "Messages", "Photos"] {
        let dir = fx.home.join(name);
        file(&dir.join("x"), 10);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    }
    let out = tool(&fx).call(json!({}), &ctx(&fx, 0)).await;
    for name in ["Mail", "Safari", "Messages", "Photos"] {
        std::fs::set_permissions(fx.home.join(name), std::fs::Permissions::from_mode(0o755))
            .unwrap();
    }
    let out = out.unwrap();
    assert!(
        out.contains("4 folders macOS would not let me read, not counted: "),
        "{out}"
    );
    assert!(out.contains("and 1 more"), "{out}");
}

#[tokio::test]
async fn only_folders_under_home_and_links_are_not_followed() {
    let fx = fixture(&[]);
    let outside = fx.root.join("outside");
    file(&outside.join("huge.bin"), 3_000_000);
    symlink(&outside, fx.home.join("Elsewhere")).unwrap();
    file(&fx.home.join("Documents/sub/a.txt"), 1000);
    let t = tool(&fx);
    let out = t.call(json!({}), &ctx(&fx, 0)).await.unwrap();
    assert!(!out.contains("Elsewhere"), "{out}");
    let sub = t
        .call(json!({"path": "~/Documents"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(sub.contains("Largest folders in ~/Documents"), "{sub}");
    assert!(sub.contains("1. sub: "), "{sub}");
    for bad in ["/", "/etc", "~/../..", "../outside", "~/Elsewhere"] {
        let e = t.call(json!({"path": bad}), &ctx(&fx, 0)).await;
        assert!(e.is_err(), "{bad} should be refused");
    }
}

#[tokio::test]
async fn the_cleanup_catalogue_is_part_of_the_answer() {
    let fx = fixture(&["osascript"]);
    fx.runner.reply("osascript", true, "");
    file(
        &fx.home.join("Library/Developer/Xcode/DerivedData/p/x.o"),
        400_000,
    );
    let out = tool(&fx).call(json!({}), &ctx(&fx, 0)).await.unwrap();
    assert!(out.contains("cleanup could free about "), "{out}");
    assert!(out.contains("xcode_derived 4"), "{out}");
}

#[tokio::test]
async fn a_cancelled_call_stops() {
    let fx = fixture(&[]);
    file(&fx.home.join("Movies/a.mov"), 1000);
    let c = ctx(&fx, 0);
    c.cancel.cancel();
    let e = tool(&fx).call(json!({}), &c).await.unwrap_err();
    assert!(matches!(e, AgentError::Cancelled), "{e}");
}

#[test]
fn free_space_drops_a_repeated_unit() {
    assert_eq!(
        free_of_total(22_000_000_000, 460_000_000_000),
        "22 gigabytes free of 460"
    );
    assert_eq!(
        free_of_total(900_000_000, 460_000_000_000),
        "900 megabytes free of 460 gigabytes"
    );
}

fn limited(fx: &Fx, limit: Duration, big: u64, dup: u64) -> DiskUsage {
    DiskUsage::with_limits(Arc::clone(&fx.care), limit, big, dup)
}

#[tokio::test]
async fn a_walk_that_ran_out_of_time_says_so_and_is_not_remembered() {
    let fx = fixture(&[]);
    file(&fx.home.join("Movies/a.mov"), 100_000);
    let t = limited(&fx, Duration::ZERO, BIG_FILE, DUPLICATE_MIN);
    let first = t.call(json!({}), &ctx(&fx, 0)).await.unwrap();
    assert!(
        first.contains("I stopped measuring after 0 seconds"),
        "{first}"
    );
    assert!(first.contains("Movies not measured"), "{first}");
    // Not cached: a second call, with time, measures properly.
    let fast = DiskUsage::new(Arc::clone(&fx.care));
    let again = fast.call(json!({}), &ctx(&fx, 0)).await.unwrap();
    assert!(!again.contains("stopped measuring"), "{again}");
    assert!(again.contains("1. Movies: 1"), "{again}");
    // A complete answer is remembered.
    file(&fx.home.join("Zebra/x"), 100_000);
    assert_eq!(fast.call(json!({}), &ctx(&fx, 0)).await.unwrap(), again);
}

#[test]
fn partly_measured_sizes_say_at_least() {
    let m = Measured {
        bytes: 5_000_000,
        partial: true,
        ..Measured::default()
    };
    assert_eq!(size_words(&m), "at least 5 megabytes");
    let none = Measured {
        partial: true,
        ..Measured::default()
    };
    assert_eq!(size_words(&none), "not measured");
    assert_eq!(size_words(&Measured::default()), "0 bytes");
}

#[tokio::test]
async fn loose_files_and_report_only_items_are_part_of_the_overview_of_home() {
    let fx = fixture(&["tmutil", "plutil"]);
    file(&fx.home.join("notes.txt"), 200_000);
    file(&fx.home.join("big.zip"), 300_000);
    file(&fx.home.join("Movies/a.mov"), 100_000);
    file(&fx.home.join(".cache/huggingface/m.bin"), 400_000);
    fx.runner.reply(
        "tmutil listlocalsnapshots /",
        true,
        "Snapshots for disk /:\ncom.apple.TimeMachine.2026-12-01-101010.local\n",
    );
    let t = DiskUsage::new(Arc::clone(&fx.care));
    let out = t.call(json!({}), &ctx(&fx, 0)).await.unwrap();
    assert!(out.contains("Loose files in ~: "), "{out}");
    assert!(out.contains("(2 files)"), "{out}");
    assert!(
        out.contains("Hugging Face models in ~/.cache/huggingface"),
        "{out}"
    );
    assert!(
        out.contains("1 Time Machine local snapshot (macOS frees these itself"),
        "{out}"
    );
    assert!(
        out.contains("Free space is what is free right now; macOS may free more by itself."),
        "{out}"
    );
    assert!(
        out.contains("Copies that share space (clones) may be counted twice."),
        "{out}"
    );
    // The report-only items are for the whole home folder, not a subfolder.
    let sub = t
        .call(json!({"path": "~/Movies"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        !sub.contains("Hugging Face") && !sub.contains("Time Machine"),
        "{sub}"
    );
    // Report only: nothing was offered or staged.
    assert!(fx.reg.question().is_none());
}

#[tokio::test]
async fn the_permission_note_comes_once() {
    let fx = fixture(&[]);
    file(&fx.home.join("Movies/a.mov"), 100);
    let t = DiskUsage::new(Arc::clone(&fx.care));
    let first = t.call(json!({}), &ctx(&fx, 0)).await.unwrap();
    assert!(
        first.contains("macOS may ask permission to look in some folders"),
        "{first}"
    );
    fx.care.forget();
    let second = t.call(json!({}), &ctx(&fx, 0)).await.unwrap();
    assert!(!second.contains("macOS may ask permission"), "{second}");
}

#[tokio::test]
async fn the_overview_leaves_out_optional_lines_before_it_cuts_anything_important() {
    use std::os::unix::fs::PermissionsExt;
    let fx = fixture(&["osascript"]);
    for i in 0..40 {
        file(
            &fx.home
                .join(format!("Folder number {i} with a rather long name/f")),
            1000,
        );
    }
    // A folder macOS would not let me read must still be named.
    let dir = fx.home.join("Photos");
    file(&dir.join("x"), 10);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    let out = DiskUsage::new(Arc::clone(&fx.care))
        .call(json!({}), &ctx(&fx, 0))
        .await
        .unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(out.chars().count() <= MAX_CHARS, "{}", out.chars().count());
    assert!(
        out.contains("1 folder macOS would not let me read, not counted: ~/Photos"),
        "{out}"
    );
    assert!(
        out.starts_with("You have 100 gigabytes free of 460."),
        "{out}"
    );
}

#[tokio::test]
async fn the_largest_files_are_listed_with_their_last_use() {
    let fx = fixture(&["mdls"]);
    file(&fx.home.join("Movies/a.mov"), 3_000_000);
    file(&fx.home.join("Documents/b.bin"), 2_000_000);
    file(&fx.home.join("Documents/small.bin"), 10_000);
    file(&fx.home.join("Library/Caches/huge.bin"), 5_000_000);
    file(&fx.home.join(".hidden/huge.bin"), 5_000_000);
    fx.runner
        .reply("mdls", true, "2025-03-04 10:00:00 +0000\0(null)\0");
    let t = limited(&fx, LIMIT, 1_000_000, DUPLICATE_MIN);
    let out = t
        .call(json!({"action": "largest_files"}), &ctx(&fx, 0))
        .await
        .unwrap();
    let lines: Vec<&str> = out.lines().collect();
    assert!(
        lines[0].starts_with("The biggest file is ~/Movies/a.mov, 3"),
        "{out}"
    );
    assert!(out.contains("1. ~/Movies/a.mov: 3"), "{out}");
    assert!(out.contains("last used 2025-03-04"), "{out}");
    assert!(out.contains("2. ~/Documents/b.bin: 2"), "{out}");
    assert!(
        out.contains("last opened ") && out.contains(" by the file times"),
        "{out}"
    );
    assert!(
        !out.contains("small.bin") && !out.contains("huge.bin"),
        "{out}"
    );
    assert!(out.contains("use delete_file"), "{out}");
    assert!(out.chars().count() <= MAX_CHARS);
    // Nothing is removed or staged by looking.
    assert!(fx.reg.question().is_none() && fx.trashed.lock().unwrap().is_empty());
    // Nothing found.
    let none = limited(&fx, LIMIT, 50_000_000, DUPLICATE_MIN)
        .call(
            json!({"action": "largest_files", "path": "~/Documents"}),
            &ctx(&fx, 0),
        )
        .await
        .unwrap();
    assert!(
        none.starts_with("I found no files of 50 megabytes or more under ~/Documents"),
        "{none}"
    );
}

#[tokio::test]
async fn duplicate_files_are_reported_never_removed() {
    let fx = fixture(&[]);
    let body = vec![9u8; 3_000_000];
    for p in [
        "Downloads/a.iso",
        "Documents/old/a copy.iso",
        "Desktop/other.dmg",
    ] {
        let path = fx.home.join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &body).unwrap();
    }
    file(&fx.home.join("Documents/unique.bin"), 3_000_000);
    let t = limited(&fx, LIMIT, BIG_FILE, 2_000_000);
    let out = t
        .call(json!({"action": "duplicates"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        out.starts_with(
            "I found 1 group of identical files; removing the extra copies would free up to 6"
        ),
        "{out}"
    );
    assert!(out.contains("1. 3 copies of 3 megabytes each: "), "{out}");
    assert!(
        out.contains("~/Downloads/a.iso") && out.contains("~/Documents/old/a copy.iso"),
        "{out}"
    );
    assert!(!out.contains("unique.bin"), "{out}");
    assert!(out.contains("I only report"), "{out}");
    for p in [
        "Downloads/a.iso",
        "Documents/old/a copy.iso",
        "Desktop/other.dmg",
    ] {
        assert!(fx.home.join(p).exists());
    }
    assert!(fx.trashed.lock().unwrap().is_empty());
    fx.care.forget();
    let none = limited(&fx, LIMIT, BIG_FILE, 100_000_000)
        .call(json!({"action": "duplicates"}), &ctx(&fx, 1))
        .await
        .unwrap();
    assert!(
        none.starts_with(
            "I found no identical files of 100 megabytes or more in ~/Downloads, ~/Documents, ~/Desktop"
        ),
        "{none}"
    );
}

#[tokio::test]
async fn an_unknown_action_is_refused() {
    let fx = fixture(&[]);
    let e = DiskUsage::new(Arc::clone(&fx.care))
        .call(json!({"action": "wipe"}), &ctx(&fx, 0))
        .await
        .unwrap_err();
    assert!(
        e.to_string()
            .contains("action must be usage, largest_files or duplicates"),
        "{e}"
    );
}

#[tokio::test]
async fn files_that_are_only_in_the_cloud_are_counted_and_not_compared() {
    let fx = fixture(&[]);
    for p in ["Downloads/a.iso", "Documents/a copy.iso"] {
        let path = fx.home.join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![5u8; 3_000_000]).unwrap();
    }
    // Two files that claim 3 MB and hold nothing here (like iCloud files not downloaded).
    for p in ["Documents/cloud1.iso", "Desktop/cloud2.iso"] {
        let path = fx.home.join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::File::create(&path)
            .unwrap()
            .set_len(3_000_000)
            .unwrap();
    }
    let out = limited(&fx, LIMIT, BIG_FILE, 2_000_000)
        .call(json!({"action": "duplicates"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        out.contains("2 files whose content is not stored on this Mac (such as iCloud files) were not compared."),
        "{out}"
    );
    assert!(out.contains("would free up to 3"), "{out}");
    assert!(!out.contains("cloud1") && !out.contains("cloud2"), "{out}");
}
