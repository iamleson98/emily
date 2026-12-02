//! Sizes in words a voice can say ("1.2 gigabytes", "340 items"), and a bounded walk that adds
//! up a folder without following links.

use std::path::Path;
use std::time::{Duration, Instant};

/// Entries a folder walk looks at before it gives up and reports "at least".
pub const WALK_MAX_ENTRIES: usize = 200_000;
/// Time a folder walk may take before it gives up and reports "at least".
pub const WALK_MAX_TIME: Duration = Duration::from_secs(2);

const KILO: f64 = 1000.0;

/// A size as a person says it: "12 bytes", "3.4 kilobytes", "340 megabytes", "1.2 gigabytes".
/// Decimal units (thousands), one decimal below ten, none above.
pub fn human_size(bytes: u64) -> String {
    if bytes == 1 {
        return "1 byte".into();
    }
    if bytes < 1000 {
        return format!("{bytes} bytes");
    }
    let mut value = bytes as f64;
    let mut unit = "bytes";
    for next in ["kilobytes", "megabytes", "gigabytes", "terabytes"] {
        value /= KILO;
        unit = next;
        if value < 999.5 {
            break;
        }
    }
    let number = if value < 9.95 {
        let text = format!("{value:.1}");
        text.strip_suffix(".0").unwrap_or(&text).to_owned()
    } else {
        format!("{value:.0}")
    };
    // "1 kilobyte", not "1 kilobytes".
    let unit = if number == "1" {
        unit.trim_end_matches('s')
    } else {
        unit
    };
    format!("{number} {unit}")
}

/// What a folder walk found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeSize {
    /// Files, folders and links below the folder (the folder itself not counted).
    pub items: u64,
    /// Total size of the files and links found.
    pub bytes: u64,
    /// The walk stopped early: the real numbers are at least these.
    pub capped: bool,
}

impl TreeSize {
    /// "340 items, 1.2 gigabytes"; with "at least" in front of both when the walk was capped.
    /// An empty folder is "empty".
    pub fn describe(&self) -> String {
        if self.items == 0 && !self.capped {
            return "empty".into();
        }
        let items = if self.items == 1 { "item" } else { "items" };
        let least = if self.capped { "at least " } else { "" };
        format!(
            "{least}{} {items}, {least}{}",
            self.items,
            human_size(self.bytes)
        )
    }
}

/// Add up everything below `dir`, never following links or junctions, and stop after
/// `max_entries` entries or `max_time`.
pub fn tree_size(dir: &Path, max_entries: usize, max_time: Duration) -> TreeSize {
    let started = Instant::now();
    let mut out = TreeSize {
        items: 0,
        bytes: 0,
        capped: false,
    };
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            if out.items as usize >= max_entries || started.elapsed() > max_time {
                out.capped = true;
                return out;
            }
            out.items += 1;
            // `symlink_metadata`: a link counts as itself, and its target is not entered.
            let Ok(meta) = entry.path().symlink_metadata() else {
                continue;
            };
            if super::platform_paths::is_link_like(&meta) {
                out.bytes += meta.len();
            } else if meta.is_dir() {
                stack.push(entry.path());
            } else {
                out.bytes += meta.len();
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_said_in_words() {
        assert_eq!(human_size(0), "0 bytes");
        assert_eq!(human_size(1), "1 byte");
        assert_eq!(human_size(999), "999 bytes");
        assert_eq!(human_size(1_000), "1 kilobyte");
        assert_eq!(human_size(1_234), "1.2 kilobytes");
        assert_eq!(human_size(12_345), "12 kilobytes");
        assert_eq!(human_size(340_000_000), "340 megabytes");
        assert_eq!(human_size(1_200_000_000), "1.2 gigabytes");
        assert_eq!(human_size(2_500_000_000_000), "2.5 terabytes");
        // Rounding up into the next unit.
        assert_eq!(human_size(999_999), "1 megabyte");
    }

    #[test]
    fn a_folder_is_counted_without_following_links() {
        let tmp = crate::testutil::TempDir::new("size-walk");
        let dir = tmp.path().join("d");
        std::fs::create_dir_all(dir.join("inner")).unwrap();
        std::fs::write(dir.join("a.txt"), "12345").unwrap();
        std::fs::write(dir.join("inner/b.txt"), "123").unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("big.bin"), vec![0u8; 5000]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();
        let t = tree_size(&dir, WALK_MAX_ENTRIES, WALK_MAX_TIME);
        assert!(!t.capped);
        #[cfg(unix)]
        {
            // a.txt, inner, inner/b.txt, link (itself, not its 5,000-byte target).
            assert_eq!(t.items, 4);
            assert!(t.bytes < 1000, "{t:?}");
        }
        #[cfg(not(unix))]
        assert_eq!((t.items, t.bytes), (3, 8));
    }

    #[test]
    fn a_capped_walk_says_at_least() {
        let tmp = crate::testutil::TempDir::new("size-cap");
        for i in 0..10 {
            std::fs::write(tmp.path().join(format!("f{i}")), "x").unwrap();
        }
        let t = tree_size(tmp.path(), 4, WALK_MAX_TIME);
        assert!(t.capped && t.items == 4);
        assert!(
            t.describe().starts_with("at least 4 items, at least "),
            "{}",
            t.describe()
        );
        let all = tree_size(tmp.path(), 100, WALK_MAX_TIME);
        assert_eq!(all.describe(), "10 items, 10 bytes");
        let none = tmp.path().join("empty");
        std::fs::create_dir_all(&none).unwrap();
        assert_eq!(tree_size(&none, 100, WALK_MAX_TIME).describe(), "empty");
    }

    #[test]
    fn a_zero_time_budget_also_caps() {
        let tmp = crate::testutil::TempDir::new("size-time");
        std::fs::write(tmp.path().join("a"), "x").unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let t = tree_size(tmp.path(), 100, Duration::ZERO);
        assert!(t.capped);
    }
}
