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
