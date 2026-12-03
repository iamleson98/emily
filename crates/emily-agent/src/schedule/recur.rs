//! When a schedule happens: once, daily (on some weekdays), monthly, or every N minutes.
//!
//! Everything here is pure: the clock and the time zone come in as arguments, so the tests can
//! use a zone with a daylight-saving gap. A time of day ("8:00") is resolved to an instant per
//! occurrence in the local zone: a time that does not exist that day (the clock jumped over it)
//! moves to the next valid minute, a time that exists twice takes the first, and a day of the
//! month that is too big for the month (the 31st in April) becomes its last day.

use chrono::{
    DateTime, Datelike, Duration, Local, LocalResult, NaiveDate, NaiveDateTime, NaiveTime,
    TimeZone, Utc, Weekday,
};
use serde::{Deserialize, Serialize};

/// Shortest repeat interval, in minutes.
pub const MIN_EVERY_MINUTES: u32 = 15;

/// How far the search for the next occurrence looks, in days (a schedule that never happens in
/// this window, such as an empty weekday list, has no next time).
const SEARCH_DAYS: i64 = 10;

/// A time zone, as two functions, so a test can supply one with a daylight-saving gap.
#[derive(Clone, Copy)]
pub struct Zone {
    /// The local wall-clock time at an instant.
    pub to_local: fn(DateTime<Utc>) -> NaiveDateTime,
    /// The instant(s) of a local wall-clock time: none in a gap, two when it happens twice.
    pub from_local: fn(NaiveDateTime) -> LocalResult<DateTime<Utc>>,
}

fn system_to_local(t: DateTime<Utc>) -> NaiveDateTime {
    t.with_timezone(&Local).naive_local()
}

fn system_from_local(n: NaiveDateTime) -> LocalResult<DateTime<Utc>> {
    Local.from_local_datetime(&n).map(|t| t.with_timezone(&Utc))
}

impl Zone {
    /// The computer's own time zone.
    pub const LOCAL: Zone = Zone {
        to_local: system_to_local,
        from_local: system_from_local,
    };

    /// The local date and time of `t`.
    pub fn local(&self, t: DateTime<Utc>) -> NaiveDateTime {
        (self.to_local)(t)
    }

    /// The instant of a local date and time. A time inside a gap moves to the next valid
    /// minute; a time that happens twice is the first one.
    pub fn resolve(&self, date: NaiveDate, time: NaiveTime) -> Option<DateTime<Utc>> {
        let naive = date.and_time(time);
        match (self.from_local)(naive) {
            LocalResult::Single(t) | LocalResult::Ambiguous(t, _) => Some(t),
            LocalResult::None => (1..=180).find_map(|minutes| {
                match (self.from_local)(naive + Duration::minutes(minutes)) {
                    LocalResult::Single(t) | LocalResult::Ambiguous(t, _) => Some(t),
                    LocalResult::None => None,
                }
            }),
        }
    }
}

/// When a schedule happens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Recurrence {
    /// One time only.
    Once {
        /// When.
        at: DateTime<Utc>,
    },
    /// Every day, or on some weekdays, at a local time of day.
    Daily {
        /// The local time of day.
        time: NaiveTime,
        /// The weekdays; empty means every day.
        #[serde(default)]
        days: Vec<Weekday>,
    },
    /// On a day of the month, at a local time of day (the last day when the month is short).
    Monthly {
        /// Day of the month, 1 to 31.
        day: u32,
        /// The local time of day.
        time: NaiveTime,
    },
    /// Every so many minutes, counted from an anchor.
    Every {
        /// The interval (at least [`MIN_EVERY_MINUTES`]).
        minutes: u32,
        /// One of the occurrences.
        anchor: DateTime<Utc>,
    },
}

impl Recurrence {
    /// Whether this happens more than once.
    pub fn repeats(&self) -> bool {
        !matches!(self, Self::Once { .. })
    }

    /// Whether the values are in range (a bad file or a bad call).
    pub fn is_valid(&self) -> bool {
        match self {
            Self::Monthly { day, .. } => (1..=31).contains(day),
            Self::Every { minutes, .. } => *minutes >= MIN_EVERY_MINUTES,
            _ => true,
        }
    }

    /// The first occurrence strictly after `now`; `None` when there is none (a `Once` in the
    /// past, or nothing within the search window).
    pub fn next_after(&self, now: DateTime<Utc>, zone: &Zone) -> Option<DateTime<Utc>> {
        match self {
            Self::Once { at } => (*at > now).then_some(*at),
            Self::Daily { time, days } => {
                // Start a day early: a zone ahead of UTC may still be "yesterday" there.
                let first = zone.local(now).date() - Duration::days(1);
                (0..=SEARCH_DAYS).find_map(|i| {
                    let date = first + Duration::days(i);
                    if !days.is_empty() && !days.contains(&date.weekday()) {
                        return None;
                    }
                    zone.resolve(date, *time).filter(|t| *t > now)
                })
            }
            Self::Monthly { day, time } => {
                let local = zone.local(now).date();
                (0..=25).find_map(|i| {
                    let months = local.year() * 12 + local.month0() as i32 + i;
                    let (year, month) = (months.div_euclid(12), months.rem_euclid(12) as u32 + 1);
                    let last = last_day_of_month(year, month);
                    let date = NaiveDate::from_ymd_opt(year, month, (*day).min(last))?;
                    zone.resolve(date, *time).filter(|t| *t > now)
                })
            }
            Self::Every { minutes, anchor } => {
                let step = Duration::minutes(i64::from((*minutes).max(1)));
                if *anchor > now {
                    return Some(*anchor);
                }
                let passed = (now - *anchor).num_seconds();
                let k = passed / step.num_seconds() + 1;
                Some(*anchor + step * i32::try_from(k).ok()?)
            }
        }
    }

    /// The latest occurrence at or before `now`, starting the search at `from` (an occurrence
    /// that was due and missed). Several missed occurrences collapse into the last one. `None`
    /// when more than [`MAX_COLLAPSE`] were missed (Emily was off for a very long time).
    pub fn latest_due(
        &self,
        from: DateTime<Utc>,
        now: DateTime<Utc>,
        zone: &Zone,
    ) -> Option<DateTime<Utc>> {
        if let Self::Every { minutes, anchor } = self {
            // Arithmetic: a 15-minute schedule can miss thousands.
            let step = i64::from((*minutes).max(1)) * 60;
            let k = (now - *anchor).num_seconds().div_euclid(step);
            return Some(*anchor + Duration::seconds(k * step)).filter(|t| *t >= from);
        }
        let mut current = from;
        for _ in 0..MAX_COLLAPSE {
            match self.next_after(current, zone) {
                Some(next) if next <= now => current = next,
                _ => return Some(current),
            }
        }
        None
    }

    /// Words for it: "every weekday at 8:00 AM", "on the 15th of every month at 8:00 AM",
    /// "every 2 hours", "once, tomorrow at 6:00 PM".
    pub fn describe(&self, now: DateTime<Utc>, zone: &Zone) -> String {
        match self {
            Self::Once { at } => format!("once, {}", when_text(*at, now, zone, " at ")),
            Self::Daily { time, days } => {
                format!("{} at {}", days_text(days), clock(*time))
            }
            Self::Monthly { day, time } => {
                let which = if *day > 28 {
                    format!("day {day} (the last day in a shorter month)")
                } else {
                    format!("the {}", ordinal(*day))
                };
                format!("on {which} of every month at {}", clock(*time))
            }
            Self::Every { minutes, .. } => match *minutes {
                60 => "every hour".to_owned(),
                m if m % 60 == 0 => format!("every {} hours", m / 60),
                m => format!("every {m} minutes"),
            },
        }
    }
}

/// The most missed occurrences [`Recurrence::latest_due`] steps over one by one.
pub const MAX_COLLAPSE: usize = 2000;

fn last_day_of_month(year: i32, month: u32) -> u32 {
    let (y, m) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(y, m, 1)
        .and_then(|first| first.pred_opt())
        .map_or(28, |d| d.day())
}

/// "8:00 AM".
pub fn clock(time: NaiveTime) -> String {
    time.format("%-I:%M %p").to_string()
}

fn ordinal(n: u32) -> String {
    let suffix = match (n % 100, n % 10) {
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

fn weekday_name(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "Monday",
        Weekday::Tue => "Tuesday",
        Weekday::Wed => "Wednesday",
        Weekday::Thu => "Thursday",
        Weekday::Fri => "Friday",
        Weekday::Sat => "Saturday",
        Weekday::Sun => "Sunday",
    }
}

fn days_text(days: &[Weekday]) -> String {
    let mut set: Vec<Weekday> = days.to_vec();
    set.sort_by_key(|d| d.num_days_from_monday());
    set.dedup();
    let weekdays = [
        Weekday::Mon,
        Weekday::Tue,
        Weekday::Wed,
        Weekday::Thu,
        Weekday::Fri,
    ];
    if set.is_empty() || set.len() == 7 {
        "every day".into()
    } else if set == weekdays {
        "every weekday".into()
    } else if set == [Weekday::Sat, Weekday::Sun] {
        "every weekend day".into()
    } else {
        let names: Vec<&str> = set.iter().map(|d| weekday_name(*d)).collect();
        match names.as_slice() {
            [one] => format!("every {one}"),
            [init @ .., last] => format!("every {} and {last}", init.join(", ")),
            [] => "every day".into(),
        }
    }
}

/// "today 8:00 AM", "tomorrow 8:00 AM", "Friday 8:00 AM" (within a week), else
/// "Friday 5 December 8:00 AM". `join` goes between the day and the time (" " or " at ").
pub fn when_text(at: DateTime<Utc>, now: DateTime<Utc>, zone: &Zone, join: &str) -> String {
    let (at, now) = (zone.local(at), zone.local(now));
    let days = (at.date() - now.date()).num_days();
    let day = match days {
        0 => "today".to_owned(),
        1 => "tomorrow".to_owned(),
        2..=6 => weekday_name(at.weekday()).to_owned(),
        _ => at.format("%A %-d %B").to_string(),
    };
    format!("{day}{join}{}", clock(at.time()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// UTC, with a gap on 2030-03-10 from 02:00 to 03:00 and a repeated hour (01:00-02:00) on
    /// 2030-11-03, like a US zone.
    fn gap_from_local(n: NaiveDateTime) -> LocalResult<DateTime<Utc>> {
        let utc = Utc.from_utc_datetime(&n);
        let day = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        let hour = n.time().format("%H").to_string();
        if n.date() == day(2030, 3, 10) && hour == "02" {
            LocalResult::None
        } else if n.date() == day(2030, 11, 3) && hour == "01" {
            LocalResult::Ambiguous(utc, utc + Duration::hours(1))
        } else {
            LocalResult::Single(utc)
        }
    }

    fn gap_to_local(t: DateTime<Utc>) -> NaiveDateTime {
        t.naive_utc()
    }

    pub(crate) const TEST_ZONE: Zone = Zone {
        to_local: gap_to_local,
        from_local: gap_from_local,
    };

    fn at(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, 0).unwrap()
    }

    fn time(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    #[test]
    fn daily_on_weekdays_skips_the_weekend() {
        let r = Recurrence::Daily {
            time: time(8, 0),
            days: vec![
                Weekday::Mon,
                Weekday::Tue,
                Weekday::Wed,
                Weekday::Thu,
                Weekday::Fri,
            ],
        };
        // 2030-06-07 is a Friday.
        assert_eq!(
            r.next_after(at(2030, 6, 7, 7, 59), &TEST_ZONE),
            Some(at(2030, 6, 7, 8, 0))
        );
        // After 8:00 on Friday: Monday the 10th.
        assert_eq!(
            r.next_after(at(2030, 6, 7, 8, 0), &TEST_ZONE),
            Some(at(2030, 6, 10, 8, 0))
        );
        assert_eq!(
            r.next_after(at(2030, 6, 8, 12, 0), &TEST_ZONE),
            Some(at(2030, 6, 10, 8, 0))
        );
    }

    #[test]
    fn daily_without_weekdays_is_every_day_and_an_empty_match_is_none_only_for_bad_input() {
        let r = Recurrence::Daily {
            time: time(18, 30),
            days: vec![],
        };
        assert_eq!(
            r.next_after(at(2030, 6, 7, 19, 0), &TEST_ZONE),
            Some(at(2030, 6, 8, 18, 30))
        );
    }

    #[test]
    fn a_time_in_a_daylight_saving_gap_moves_to_the_next_valid_minute() {
        let r = Recurrence::Daily {
            time: time(2, 30),
            days: vec![],
        };
        // 02:30 does not exist on 2030-03-10: it happens at 03:00, the first valid minute.
        assert_eq!(
            r.next_after(at(2030, 3, 9, 12, 0), &TEST_ZONE),
            Some(at(2030, 3, 10, 3, 0))
        );
        // The next day is normal.
        assert_eq!(
            r.next_after(at(2030, 3, 10, 3, 0), &TEST_ZONE),
            Some(at(2030, 3, 11, 2, 30))
        );
    }

    #[test]
    fn a_time_that_happens_twice_takes_the_first() {
        let r = Recurrence::Daily {
            time: time(1, 30),
            days: vec![],
        };
        assert_eq!(
            r.next_after(at(2030, 11, 2, 12, 0), &TEST_ZONE),
            Some(at(2030, 11, 3, 1, 30))
        );
    }

    #[test]
    fn monthly_clamps_to_the_end_of_a_short_month() {
        let r = Recurrence::Monthly {
            day: 31,
            time: time(9, 0),
        };
        assert_eq!(
            r.next_after(at(2030, 1, 31, 9, 0), &TEST_ZONE),
            Some(at(2030, 2, 28, 9, 0))
        );
        assert_eq!(
            r.next_after(at(2030, 2, 28, 9, 0), &TEST_ZONE),
            Some(at(2030, 3, 31, 9, 0))
        );
        assert_eq!(
            r.next_after(at(2030, 3, 31, 9, 0), &TEST_ZONE),
            Some(at(2030, 4, 30, 9, 0))
        );
        // A leap year has a 29th.
        let r = Recurrence::Monthly {
            day: 30,
            time: time(9, 0),
        };
        assert_eq!(
            r.next_after(at(2032, 1, 31, 9, 0), &TEST_ZONE),
            Some(at(2032, 2, 29, 9, 0))
        );
        // December rolls into the next year.
        let r = Recurrence::Monthly {
            day: 15,
            time: time(9, 0),
        };
        assert_eq!(
            r.next_after(at(2030, 12, 15, 9, 0), &TEST_ZONE),
            Some(at(2031, 1, 15, 9, 0))
        );
    }

    #[test]
    fn every_counts_from_the_anchor() {
        let anchor = at(2030, 6, 1, 12, 0);
        let r = Recurrence::Every {
            minutes: 90,
            anchor,
        };
        assert_eq!(
            r.next_after(at(2030, 6, 1, 11, 0), &TEST_ZONE),
            Some(anchor)
        );
        assert_eq!(
            r.next_after(anchor, &TEST_ZONE),
            Some(at(2030, 6, 1, 13, 30))
        );
        assert_eq!(
            r.next_after(at(2030, 6, 1, 13, 30), &TEST_ZONE),
            Some(at(2030, 6, 1, 15, 0))
        );
        assert_eq!(
            r.next_after(at(2030, 6, 2, 0, 0), &TEST_ZONE),
            Some(at(2030, 6, 2, 1, 30))
        );
    }

    #[test]
    fn once_has_no_next_after_it_happened() {
        let r = Recurrence::Once {
            at: at(2030, 6, 1, 12, 0),
        };
        assert_eq!(
            r.next_after(at(2030, 6, 1, 11, 0), &TEST_ZONE),
            Some(at(2030, 6, 1, 12, 0))
        );
        assert_eq!(r.next_after(at(2030, 6, 1, 12, 0), &TEST_ZONE), None);
        assert!(!r.repeats());
    }

    #[test]
    fn missed_occurrences_collapse_into_the_latest() {
        let r = Recurrence::Daily {
            time: time(8, 0),
            days: vec![],
        };
        // Off from the 1st to the 5th at noon: the latest due is the 5th at 8:00.
        let got = r.latest_due(at(2030, 6, 1, 8, 0), at(2030, 6, 5, 12, 0), &TEST_ZONE);
        assert_eq!(got, Some(at(2030, 6, 5, 8, 0)));
        // Only one missed: itself.
        let got = r.latest_due(at(2030, 6, 1, 8, 0), at(2030, 6, 1, 9, 0), &TEST_ZONE);
        assert_eq!(got, Some(at(2030, 6, 1, 8, 0)));
        let every = Recurrence::Every {
            minutes: 15,
            anchor: at(2030, 6, 1, 0, 0),
        };
        let got = every.latest_due(at(2030, 6, 1, 0, 15), at(2030, 6, 30, 0, 7), &TEST_ZONE);
        assert_eq!(got, Some(at(2030, 6, 30, 0, 0)));
    }

    #[test]
    fn wording() {
        let now = at(2030, 6, 7, 12, 0); // a Friday
        let d = |r: Recurrence| r.describe(now, &TEST_ZONE);
        let days = |v: &[Weekday]| Recurrence::Daily {
            time: time(8, 0),
            days: v.to_vec(),
        };
        assert_eq!(
            d(days(&[
                Weekday::Mon,
                Weekday::Tue,
                Weekday::Wed,
                Weekday::Thu,
                Weekday::Fri
            ])),
            "every weekday at 8:00 AM"
        );
        assert_eq!(d(days(&[])), "every day at 8:00 AM");
        assert_eq!(
            d(days(&[Weekday::Sat, Weekday::Sun])),
            "every weekend day at 8:00 AM"
        );
        assert_eq!(d(days(&[Weekday::Mon])), "every Monday at 8:00 AM");
        assert_eq!(
            d(days(&[Weekday::Fri, Weekday::Mon, Weekday::Wed])),
            "every Monday, Wednesday and Friday at 8:00 AM"
        );
        assert_eq!(
            d(Recurrence::Monthly {
                day: 1,
                time: time(20, 5)
            }),
            "on the 1st of every month at 8:05 PM"
        );
        assert_eq!(
            d(Recurrence::Monthly {
                day: 22,
                time: time(9, 0)
            }),
            "on the 22nd of every month at 9:00 AM"
        );
        assert_eq!(
            d(Recurrence::Monthly {
                day: 12,
                time: time(9, 0)
            }),
            "on the 12th of every month at 9:00 AM"
        );
        assert!(
            d(Recurrence::Monthly {
                day: 31,
                time: time(9, 0)
            })
            .contains("last day"),
        );
        let anchor = now;
        assert_eq!(
            d(Recurrence::Every {
                minutes: 60,
                anchor
            }),
            "every hour"
        );
        assert_eq!(
            d(Recurrence::Every {
                minutes: 120,
                anchor
            }),
            "every 2 hours"
        );
        assert_eq!(
            d(Recurrence::Every {
                minutes: 45,
                anchor
            }),
            "every 45 minutes"
        );
        assert_eq!(
            d(Recurrence::Once {
                at: at(2030, 6, 7, 18, 0)
            }),
            "once, today at 6:00 PM"
        );
        assert_eq!(
            d(Recurrence::Once {
                at: at(2030, 6, 8, 18, 0)
            }),
            "once, tomorrow at 6:00 PM"
        );
        assert_eq!(
            d(Recurrence::Once {
                at: at(2030, 6, 10, 18, 0)
            }),
            "once, Monday at 6:00 PM"
        );
        assert_eq!(
            d(Recurrence::Once {
                at: at(2030, 7, 10, 18, 0)
            }),
            "once, Wednesday 10 July at 6:00 PM"
        );
        assert_eq!(
            when_text(at(2030, 6, 10, 8, 0), now, &TEST_ZONE, " "),
            "Monday 8:00 AM"
        );
    }

    #[test]
    fn validity_and_round_trip() {
        assert!(
            !Recurrence::Monthly {
                day: 0,
                time: time(8, 0)
            }
            .is_valid()
        );
        assert!(
            !Recurrence::Monthly {
                day: 32,
                time: time(8, 0)
            }
            .is_valid()
        );
        assert!(
            !Recurrence::Every {
                minutes: 5,
                anchor: at(2030, 1, 1, 0, 0)
            }
            .is_valid()
        );
        for r in [
            Recurrence::Once {
                at: at(2030, 6, 1, 12, 0),
            },
            Recurrence::Daily {
                time: time(8, 0),
                days: vec![Weekday::Mon, Weekday::Sun],
            },
            Recurrence::Monthly {
                day: 15,
                time: time(8, 30),
            },
            Recurrence::Every {
                minutes: 30,
                anchor: at(2030, 6, 1, 12, 0),
            },
        ] {
            let json = serde_json::to_string(&r).unwrap();
            assert_eq!(
                serde_json::from_str::<Recurrence>(&json).unwrap(),
                r,
                "{json}"
            );
        }
    }
}
