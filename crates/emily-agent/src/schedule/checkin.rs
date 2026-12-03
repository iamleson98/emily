//! The rules that keep Emily's own check-ins from being annoying: how many a day, how far
//! apart, how often each kind, and slowing down for a kind the user keeps ignoring.
//!
//! Only data and rules live here (and are saved in `schedules.json` with the schedules). What
//! triggers a check-in, and what it says, is in the app.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

/// The check-in kinds Emily knows.
pub const KINDS: [&str; 3] = ["tutor_due", "low_disk", "calendar_soon"];

/// Spoken check-ins are at least this far apart, whatever their kind.
pub const MIN_GAP: Duration = Duration::minutes(90);

/// A check-in that three times in a row got no answer waits twice as long.
pub const IGNORED_BEFORE_BACKOFF: u32 = 3;

/// The longest wait between two check-ins of one kind, in days.
pub const MAX_INTERVAL_DAYS: i64 = 7;

/// The most the wait is doubled.
const MAX_FACTOR: u32 = 8;

/// Free bytes on the volume of the user's home folder; `None` when it cannot be told. Slow
/// (it starts a program): call it from a blocking thread, and rarely.
///
/// On macOS and Linux this asks `df` about the home folder, which names the volume that holds
/// it (on an APFS Mac the shared container's free space, as Finder shows it). Elsewhere it asks
/// the system's disk list.
pub fn free_space_of_home() -> Option<u64> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    #[cfg(unix)]
    {
        let out = std::process::Command::new("df")
            .arg("-Pk")
            .arg(&home)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| parse_df(&String::from_utf8_lossy(&out.stdout)))
            .flatten()
    }
    #[cfg(not(unix))]
    {
        let home = std::path::PathBuf::from(home);
        let disks = sysinfo::Disks::new_with_refreshed_list();
        disks
            .list()
            .iter()
            .filter(|d| home.starts_with(d.mount_point()))
            .max_by_key(|d| d.mount_point().as_os_str().len())
            .map(|d| d.available_space())
    }
}

/// The "Available" column (1 KiB blocks) of POSIX `df -Pk` output, in bytes.
#[cfg(any(unix, test))]
pub fn parse_df(output: &str) -> Option<u64> {
    let line = output.lines().nth(1)?;
    let fields: Vec<&str> = line.split_whitespace().collect();
    // Filesystem, 1024-blocks, Used, Available, Capacity, Mounted on (the last may hold spaces).
    let kib: u64 = fields.get(3)?.parse().ok()?;
    kib.checked_mul(1024)
}

/// Whether `kind` is a check-in kind.
pub fn is_kind(kind: &str) -> bool {
    KINDS.contains(&kind)
}

/// Days between two check-ins of one kind, before any backoff: "once a day", "once per 72 h".
fn base_days(kind: &str) -> i64 {
    match kind {
        "low_disk" => 3,
        _ => 1,
    }
}

/// Why a check-in may not be spoken now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// Today's limit was reached.
    DailyCap,
    /// Another one was spoken less than [`MIN_GAP`] ago.
    TooSoon,
    /// This kind was spoken too recently (its interval, with backoff).
    Interval,
}

/// What is remembered about one kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KindState {
    /// The local day it was last spoken.
    #[serde(default)]
    pub last_day: Option<NaiveDate>,
    /// Spoken in a row without any answer.
    #[serde(default)]
    pub ignored_streak: u32,
    /// How many times longer the wait is (1, 2, 4, 8).
    #[serde(default = "one")]
    pub factor: u32,
}

fn one() -> u32 {
    1
}

impl Default for KindState {
    fn default() -> Self {
        Self {
            last_day: None,
            ignored_streak: 0,
            factor: 1,
        }
    }
}

/// The check-in history.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckinState {
    /// Per kind.
    #[serde(default)]
    pub kinds: BTreeMap<String, KindState>,
    /// The local day `spoken_today` counts.
    #[serde(default)]
    pub day: Option<NaiveDate>,
    /// Spoken on `day`.
    #[serde(default)]
    pub spoken_today: u32,
    /// When the last one (of any kind) was spoken.
    #[serde(default)]
    pub last_spoken: Option<DateTime<Utc>>,
}

impl CheckinState {
    /// The days to wait between two check-ins of `kind` now (with backoff, at most a week).
    pub fn interval_days(&self, kind: &str) -> i64 {
        let factor = self
            .kinds
            .get(kind)
            .map_or(1, |k| i64::from(k.factor.max(1)));
        (base_days(kind) * factor).min(MAX_INTERVAL_DAYS)
    }

    /// May a check-in of `kind` be spoken at `now` (local day `today`)?
    pub fn allowed(
        &self,
        kind: &str,
        now: DateTime<Utc>,
        today: NaiveDate,
        max_per_day: u32,
    ) -> Result<(), Refused> {
        let spoken_today = if self.day == Some(today) {
            self.spoken_today
        } else {
            0
        };
        if spoken_today >= max_per_day {
            return Err(Refused::DailyCap);
        }
        if self.last_spoken.is_some_and(|t| now - t < MIN_GAP) {
            return Err(Refused::TooSoon);
        }
        let recent = self
            .kinds
            .get(kind)
            .and_then(|k| k.last_day)
            .is_some_and(|d| (today - d).num_days() < self.interval_days(kind));
        if recent {
            return Err(Refused::Interval);
        }
        Ok(())
    }

    /// Note that a check-in was spoken.
    pub fn spoke(&mut self, kind: &str, now: DateTime<Utc>, today: NaiveDate) {
        if self.day != Some(today) {
            self.day = Some(today);
            self.spoken_today = 0;
        }
        self.spoken_today += 1;
        self.last_spoken = Some(now);
        self.kinds.entry(kind.to_owned()).or_default().last_day = Some(today);
    }

    /// The user did not react to the last check-in of `kind`. Returns whether the wait for this
    /// kind just doubled.
    pub fn ignored(&mut self, kind: &str) -> bool {
        let k = self.kinds.entry(kind.to_owned()).or_default();
        k.ignored_streak += 1;
        if k.ignored_streak >= IGNORED_BEFORE_BACKOFF {
            k.ignored_streak = 0;
            let doubled = (k.factor.max(1) * 2).min(MAX_FACTOR);
            let grew = doubled != k.factor;
            k.factor = doubled;
            return grew;
        }
        false
    }

    /// The user reacted (spoke within a few minutes): the streak and the backoff start over.
    pub fn answered(&mut self, kind: &str) {
        if let Some(k) = self.kinds.get_mut(kind) {
            k.ignored_streak = 0;
            k.factor = 1;
        }
    }

    /// The reason for the last check-in of `kind` is gone (the disk has room again): the next
    /// time it comes back it may be spoken at once.
    pub fn rearm(&mut self, kind: &str) {
        if let Some(k) = self.kinds.get_mut(kind) {
            k.last_day = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn on(d: u32, h: u32, m: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2030, 6, d, h, m, 0).unwrap()
    }

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2030, 6, d).unwrap()
    }

    #[test]
    fn df_output_is_read_as_bytes() {
        let out = "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                   /dev/disk3s5 482797652 411000000 31457280 93% /System/Volumes/Data\n";
        assert_eq!(parse_df(out), Some(31_457_280 * 1024));
        assert_eq!(parse_df(""), None);
        assert_eq!(parse_df("header only\n"), None);
        assert_eq!(parse_df("h\nfs 1 2 notanumber 4 /x\n"), None);
    }

    #[test]
    fn a_fresh_history_allows_everything() {
        let s = CheckinState::default();
        for kind in KINDS {
            assert_eq!(s.allowed(kind, on(3, 10, 0), day(3), 3), Ok(()), "{kind}");
        }
        assert!(is_kind("low_disk") && !is_kind("nope"));
    }

    #[test]
    fn at_most_three_a_day_and_ninety_minutes_apart() {
        let mut s = CheckinState::default();
        s.spoke("tutor_due", on(3, 9, 0), day(3));
        // Too soon for any kind.
        assert_eq!(
            s.allowed("low_disk", on(3, 10, 29), day(3), 3),
            Err(Refused::TooSoon)
        );
        assert_eq!(s.allowed("low_disk", on(3, 10, 30), day(3), 3), Ok(()));
        s.spoke("low_disk", on(3, 10, 30), day(3));
        s.spoke("calendar_soon", on(3, 12, 0), day(3));
        assert_eq!(s.spoken_today, 3);
        assert_eq!(
            s.allowed("calendar_soon", on(3, 20, 0), day(3), 3),
            Err(Refused::DailyCap)
        );
        // A new day starts the count again.
        assert_eq!(s.allowed("tutor_due", on(4, 9, 0), day(4), 3), Ok(()));
        // A limit of zero means never.
        assert_eq!(
            s.allowed("tutor_due", on(9, 9, 0), day(9), 0),
            Err(Refused::DailyCap)
        );
    }

    #[test]
    fn each_kind_has_its_own_interval() {
        let mut s = CheckinState::default();
        s.spoke("tutor_due", on(3, 9, 0), day(3));
        s.spoke("low_disk", on(3, 9, 0), day(3));
        // Once a day: not again the same day, fine the next.
        assert_eq!(
            s.allowed("tutor_due", on(3, 20, 0), day(3), 9),
            Err(Refused::Interval)
        );
        assert_eq!(s.allowed("tutor_due", on(4, 9, 0), day(4), 9), Ok(()));
        // Disk: every third day.
        assert_eq!(
            s.allowed("low_disk", on(5, 9, 0), day(5), 9),
            Err(Refused::Interval)
        );
        assert_eq!(s.allowed("low_disk", on(6, 9, 0), day(6), 9), Ok(()));
        // The disk is fine again: a new drop may speak at once.
        s.rearm("low_disk");
        assert_eq!(s.allowed("low_disk", on(3, 20, 0), day(3), 9), Ok(()));
    }

    #[test]
    fn three_ignored_in_a_row_double_the_interval_up_to_a_week() {
        let mut s = CheckinState::default();
        assert!(!s.ignored("tutor_due"));
        assert!(!s.ignored("tutor_due"));
        assert!(s.ignored("tutor_due"));
        assert_eq!(s.interval_days("tutor_due"), 2);
        s.spoke("tutor_due", on(3, 9, 0), day(3));
        assert_eq!(
            s.allowed("tutor_due", on(4, 9, 0), day(4), 9),
            Err(Refused::Interval)
        );
        assert_eq!(s.allowed("tutor_due", on(5, 9, 0), day(5), 9), Ok(()));
        for _ in 0..3 {
            s.ignored("tutor_due");
        }
        assert_eq!(s.interval_days("tutor_due"), 4);
        for _ in 0..3 {
            s.ignored("tutor_due");
        }
        assert_eq!(s.interval_days("tutor_due"), 7, "8 days capped at a week");
        for _ in 0..30 {
            s.ignored("tutor_due");
        }
        assert_eq!(s.interval_days("tutor_due"), 7);
        // The user answers once: back to normal.
        s.answered("tutor_due");
        assert_eq!(s.interval_days("tutor_due"), 1);
        assert_eq!(s.kinds["tutor_due"].ignored_streak, 0);
        // The disk kind starts at three days and caps at a week as well.
        for _ in 0..3 {
            s.ignored("low_disk");
        }
        assert_eq!(s.interval_days("low_disk"), 6);
        for _ in 0..3 {
            s.ignored("low_disk");
        }
        assert_eq!(s.interval_days("low_disk"), 7);
    }

    #[test]
    fn the_history_round_trips_and_reads_an_old_file() {
        let mut s = CheckinState::default();
        s.spoke("low_disk", on(3, 9, 0), day(3));
        s.ignored("low_disk");
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<CheckinState>(&json).unwrap(), s);
        assert_eq!(
            serde_json::from_str::<CheckinState>("{}").unwrap(),
            CheckinState::default()
        );
    }
}
