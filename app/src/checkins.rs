//! Emily's check-ins: short fixed sentences she may say on her own. They cost no tokens.
//!
//! This file decides *what* may be said now: which kinds are allowed (config), not muted by the
//! user, not already waiting, inside their hours and within the daily limit and backoff kept by
//! the schedule registry ([`emily_agent::schedule::checkin`]). *When* and *whether it is really
//! spoken is the gate in [`crate::orchestrator::proactive`].
//!
//! | kind | fires when | limit |
//! |---|---|---|
//! | `tutor_due` | the tutor says reviews are due and none were practised today, 09:00-21:00 | once a day |
//! | `low_disk` | free space is below 10 GB (it re-arms above 15 GB) | once per 72 hours |
//!
//! `calendar_soon` is not built yet.

use std::time::Duration;

use chrono::{NaiveTime, Timelike};
use emily_agent::ScheduleRegistry;
use emily_core::config::ProactiveConfig;
use emily_plugin::CheckIn;

/// Below this many free bytes the disk check-in fires.
pub const LOW_DISK_BELOW: u64 = 10_000_000_000;
/// At or above this many free bytes the disk check-in is armed again.
pub const LOW_DISK_REARM: u64 = 15_000_000_000;
/// How often the disk is looked at.
pub const DISK_CHECK_EVERY: Duration = Duration::from_secs(10 * 60);
/// The hours (local) in which the tutor may check in: from 09:00 up to, not including, 21:00.
const TUTOR_HOURS: std::ops::Range<u32> = 9..21;

/// Free disk space, behind a trait so tests never read the real disk.
pub trait DiskProbe: Send + Sync {
    /// Free bytes on the volume of the home folder; `None` when it cannot be told.
    fn free_bytes(&self) -> Option<u64>;
}

/// The real disk.
pub struct SystemDisk;

impl DiskProbe for SystemDisk {
    fn free_bytes(&self) -> Option<u64> {
        emily_agent::schedule::checkin::free_space_of_home()
    }
}

/// "Your disk is nearly full: only about 8 GB is free. ..."
pub fn low_disk_text(free: u64) -> String {
    format!(
        "Your disk is nearly full: only about {} GB is free. Want me to look at what takes the space?",
        free / 1_000_000_000
    )
}

/// What the rules need to know.
pub struct Inputs<'a> {
    /// The `[proactive]` settings.
    pub cfg: &'a ProactiveConfig,
    /// Holds the mutes and the history.
    pub reg: &'a ScheduleRegistry,
    /// What the plugins would like to say.
    pub plugin: Vec<CheckIn>,
    /// Free disk space, when it was looked at.
    pub disk_free: Option<u64>,
    /// The local time of day now.
    pub local: NaiveTime,
    /// Whether it is quiet hours now.
    pub quiet: bool,
    /// Kinds that are already waiting to be spoken.
    pub waiting: &'a [String],
}

/// The check-in to make now, if any: at most one, and only one the rules allow.
pub fn pick(inputs: &Inputs<'_>) -> Option<CheckIn> {
    let Inputs {
        cfg,
        reg,
        disk_free,
        ..
    } = inputs;
    if let Some(free) = disk_free
        && *free >= LOW_DISK_REARM
    {
        reg.rearm_checkin("low_disk");
    }
    if !cfg.enabled || inputs.quiet {
        return None;
    }
    let mut candidates = inputs.plugin.clone();
    if let Some(free) = disk_free
        && *free < LOW_DISK_BELOW
    {
        candidates.push(CheckIn {
            kind: "low_disk",
            text: low_disk_text(*free),
        });
    }
    candidates.into_iter().find(|c| {
        cfg.checkins.allows(c.kind)
            && !reg.is_muted(c.kind)
            && !inputs.waiting.iter().any(|w| w == c.kind)
            && (c.kind != "tutor_due" || TUTOR_HOURS.contains(&inputs.local.hour()))
            && reg
                .checkin_allowed(c.kind, cfg.max_checkins_per_day)
                .is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg() -> ScheduleRegistry {
        ScheduleRegistry::in_memory()
    }

    fn tutor() -> CheckIn {
        CheckIn {
            kind: "tutor_due",
            text: "You have 6 Japanese reviews waiting. Want a quick practice?".into(),
        }
    }

    fn inputs<'a>(
        cfg: &'a ProactiveConfig,
        reg: &'a ScheduleRegistry,
        plugin: Vec<CheckIn>,
        disk_free: Option<u64>,
        hour: u32,
    ) -> Inputs<'a> {
        Inputs {
            cfg,
            reg,
            plugin,
            disk_free,
            local: NaiveTime::from_hms_opt(hour, 0, 0).unwrap(),
            quiet: false,
            waiting: &[],
        }
    }

    #[test]
    fn nothing_to_say_means_no_check_in() {
        let (cfg, reg) = (ProactiveConfig::default(), reg());
        assert_eq!(
            pick(&inputs(&cfg, &reg, vec![], Some(50_000_000_000), 12)),
            None
        );
        assert_eq!(pick(&inputs(&cfg, &reg, vec![], None, 12)), None);
    }

    #[test]
    fn the_tutor_speaks_between_nine_and_nine() {
        let (cfg, reg) = (ProactiveConfig::default(), reg());
        for (hour, ok) in [(8, false), (9, true), (20, true), (21, false)] {
            let got = pick(&inputs(&cfg, &reg, vec![tutor()], None, hour));
            assert_eq!(got.is_some(), ok, "{hour}:00");
        }
    }

    #[test]
    fn low_disk_fires_below_ten_gb_with_english_text() {
        let (cfg, reg) = (ProactiveConfig::default(), reg());
        // The disk check-in has no hours of its own (quiet hours are a separate flag).
        let got = pick(&inputs(&cfg, &reg, vec![], Some(8_400_000_000), 23)).unwrap();
        assert_eq!(got.kind, "low_disk");
        assert!(
            got.text
                .starts_with("Your disk is nearly full: only about 8 GB is free.")
        );
        assert!(got.text.is_ascii());
        assert!(pick(&inputs(&cfg, &reg, vec![], Some(10_000_000_000), 12)).is_none());
    }

    #[test]
    fn quiet_hours_the_master_switch_the_config_and_the_mute_stop_it() {
        let reg = reg();
        let cfg = ProactiveConfig::default();
        let mut quiet = inputs(&cfg, &reg, vec![tutor()], None, 12);
        quiet.quiet = true;
        assert_eq!(pick(&quiet), None);
        let off = ProactiveConfig {
            enabled: false,
            ..ProactiveConfig::default()
        };
        assert_eq!(pick(&inputs(&off, &reg, vec![tutor()], None, 12)), None);
        let mut no_tutor = ProactiveConfig::default();
        no_tutor.checkins.tutor_due = false;
        assert_eq!(
            pick(&inputs(&no_tutor, &reg, vec![tutor()], None, 12)),
            None
        );
        reg.set_checkin_muted("tutor_due", true);
        assert_eq!(pick(&inputs(&cfg, &reg, vec![tutor()], None, 12)), None);
        reg.set_checkin_muted("tutor_due", false);
        assert!(pick(&inputs(&cfg, &reg, vec![tutor()], None, 12)).is_some());
        // An unknown kind from a plugin is never spoken.
        let odd = CheckIn {
            kind: "gossip",
            text: "hi".into(),
        };
        assert_eq!(pick(&inputs(&cfg, &reg, vec![odd], None, 12)), None);
    }

    #[test]
    fn a_waiting_one_is_not_made_twice_and_the_daily_cap_holds() {
        let (cfg, reg) = (ProactiveConfig::default(), reg());
        let mut waiting = inputs(&cfg, &reg, vec![tutor()], None, 12);
        let held = ["tutor_due".to_owned()];
        waiting.waiting = &held;
        assert_eq!(pick(&waiting), None);
        // After it was spoken, the tutor waits for tomorrow, and the disk for 90 minutes.
        reg.checkin_spoke("tutor_due");
        assert_eq!(pick(&inputs(&cfg, &reg, vec![tutor()], None, 12)), None);
        let capped = ProactiveConfig {
            max_checkins_per_day: 0,
            ..ProactiveConfig::default()
        };
        let fresh = self::reg();
        assert_eq!(
            pick(&inputs(&capped, &fresh, vec![tutor()], None, 12)),
            None
        );
    }

    #[test]
    fn plenty_of_space_re_arms_the_disk_check_in() {
        let (cfg, reg) = (ProactiveConfig::default(), reg());
        reg.checkin_spoke("low_disk");
        // Too soon after the one just spoken (the 90 minute gap also applies to every kind).
        assert!(pick(&inputs(&cfg, &reg, vec![], Some(5_000_000_000), 12)).is_none());
        // The disk is fine again.
        assert!(pick(&inputs(&cfg, &reg, vec![], Some(20_000_000_000), 12)).is_none());
        let rearmed = reg.with_checkins(|s| {
            s.kinds
                .get("low_disk")
                .is_some_and(|k| k.last_day.is_some())
        });
        assert!(!rearmed);
    }
}
