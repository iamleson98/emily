//! Windows tests of `disk_usage`: file sizes add up in a fake home under `EMILY_TEST_TMP`,
//! `AppData` is one line, other drives are named, and OneDrive's online-only files are never
//! opened.

use std::os::windows::fs::OpenOptionsExt;

use super::super::Drive;
use super::super::testkit::{Fx, ctx, file, fixture};
use super::*;

fn tool(fx: &Fx) -> DiskUsage {
    DiskUsage::with_limits(
        Arc::clone(&fx.care),
        Duration::from_secs(20),
        200_000,
        2_000_000,
    )
}

#[tokio::test]
async fn usage_adds_up_file_sizes_shows_appdata_as_one_line_and_names_other_drives() {
    let fx = fixture(&[]);
    file(&fx.home.join("Videos").join("b.mp4"), 500_000);
    file(&fx.home.join("Documents").join("a.bin"), 300_000);
    file(&fx.home.join("Documents").join("sub").join("c.bin"), 50_000);
    file(
        &fx.home.join("AppData").join("Local").join("x.bin"),
        100_000,
    );
    file(&fx.home.join("loose.txt"), 1_000);
    *fx.drives.lock().unwrap() = vec![
        Drive {
            name: "C:\\".into(),
            free: 1,
            total: 2,
        },
        Drive {
            name: "D:\\".into(),
            free: 120_000_000_000,
            total: 500_000_000_000,
        },
    ];
    let out = tool(&fx).call(json!({}), &ctx(&fx, 0)).await.unwrap();
    assert!(
        out.starts_with(
            "You have 100 gigabytes free of 460. Biggest: Videos 500 kilobytes, Documents 350 kilobytes, AppData 100 kilobytes."
        ),
        "{out}"
    );
    assert!(out.contains("Largest folders in ~ (file sizes):"), "{out}");
    assert!(
        out.contains("Loose files in ~: 1 kilobyte (1 file)"),
        "{out}"
    );
    assert!(
        out.contains("Other drives: D:\\ 120 gigabytes free of 500."),
        "{out}"
    );
    // macOS's permission note is not said on Windows; the size note is.
    assert!(!out.contains("macOS"), "{out}");
    assert!(out.contains("OneDrive"), "{out}");
}

#[tokio::test]
async fn appdata_and_places_outside_home_are_not_listed_inside() {
    let fx = fixture(&[]);
    file(&fx.home.join("AppData").join("Local").join("x.bin"), 100);
    let t = tool(&fx);
    for path in ["AppData/Local", "~\\AppData", "appdata"] {
        let err = t
            .call(json!({"path": path}), &ctx(&fx, 0))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("AppData holds apps' own data"),
            "{path}: {err}"
        );
    }
    let err = t
        .call(json!({"path": fx.root.display().to_string()}), &ctx(&fx, 0))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("outside your home folder"),
        "{err}"
    );
    // A folder in home is fine, with `\` or `/`.
    file(&fx.home.join("Documents").join("a.bin"), 300_000);
    let out = t
        .call(json!({"path": "~\\Documents"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(
        out.contains("Largest folders in ~/Documents")
            || out.contains("Loose files in ~/Documents"),
        "{out}"
    );
}

#[tokio::test]
async fn an_online_only_file_is_never_opened_or_compared() {
    let fx = fixture(&[]);
    let docs = fx.home.join("Documents");
    file(&docs.join("a.iso"), 3_000_000);
    file(&docs.join("copy of a.iso"), 3_000_000);
    // A file marked as kept elsewhere (the offline attribute, as cloud placeholders have).
    let cloud = docs.join("cloud.iso");
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .attributes(0x1000)
            .open(&cloud)
            .unwrap();
        f.write_all(&vec![7u8; 3_000_000]).unwrap();
    }
    let meta = cloud.symlink_metadata().unwrap();
    let out = tool(&fx)
        .call(json!({"action": "duplicates"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(out.contains("I found 1 group of identical files"), "{out}");
    if super::super::meta::not_local(&meta) {
        assert!(
            out.contains("1 OneDrive file that is only online was not compared."),
            "{out}"
        );
        assert_eq!(super::super::walk::allocated(&meta), 0);
    } else {
        crate::testutil::skipped(
            "an_online_only_file_is_never_opened_or_compared",
            "Windows did not keep the offline attribute on a test file",
        );
    }
    let big = tool(&fx)
        .call(json!({"action": "largest_files"}), &ctx(&fx, 0))
        .await
        .unwrap();
    assert!(big.contains("a.iso"), "{big}");
    assert!(big.contains("AppData and hidden folders"), "{big}");
    assert!(big.contains("it goes to the Recycle Bin"), "{big}");
}
