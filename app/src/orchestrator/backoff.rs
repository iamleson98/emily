//! How long to wait before the wake word is tried again after it failed.
//!
//! A denied microphone does not fix itself: retrying every 30 seconds forever would be noise in
//! the log and a needless stream open each time, so the delay grows (30 s, 2 min, 10 min) and
//! stays at the last step. A failed model download backs off too (the network may be down for
//! a while). Anything else keeps the short delay (usually a headset being plugged in), but a
//! wedged audio system (`Stuck`) grows too and must not be hammered all night.
//! The counters start over when the user changes something (the mode, the config) or when the
//! failure has demonstrably gone away.

use std::time::Duration;

/// Why the wake word is down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The microphone is denied (or delivers only silence).
    Permission,
    /// The model could not be downloaded.
    Download,
    /// Anything else (no input device, the stream died): retried at a flat 30 s, because it is
    /// usually a headset being plugged in.
    Other,
    /// The audio system is not answering (an open timed out or is still stuck): backs off.
    Stuck,
}

impl Failure {
    const COUNT: usize = 4;

    fn index(self) -> usize {
        match self {
            Failure::Permission => 0,
            Failure::Download => 1,
            Failure::Other => 2,
            Failure::Stuck => 3,
        }
    }

    /// The delays, in order; the last one repeats.
    pub fn schedule(self) -> &'static [Duration] {
        const PERMISSION: [Duration; 3] = [
            Duration::from_secs(30),
            Duration::from_secs(2 * 60),
            Duration::from_secs(10 * 60),
        ];
        const DOWNLOAD: [Duration; 4] = [
            Duration::from_secs(30),
            Duration::from_secs(60),
            Duration::from_secs(2 * 60),
            Duration::from_secs(5 * 60),
        ];
        const OTHER: [Duration; 1] = [Duration::from_secs(30)];
        // A wedged audio system (CoreAudio not answering): a retry every 30 s for hours piled
        // up stuck threads, so this one grows.
        const STUCK: [Duration; 3] = [
            Duration::from_secs(30),
            Duration::from_secs(2 * 60),
            Duration::from_secs(10 * 60),
        ];
        match self {
            Failure::Permission => &PERMISSION,
            Failure::Download => &DOWNLOAD,
            Failure::Other => &OTHER,
            Failure::Stuck => &STUCK,
        }
    }
}

/// Counts failures per kind and hands out the next delay.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Backoff {
    failures: [u32; Failure::COUNT],
}

impl Backoff {
    /// Record a failure of `kind` and return how long to wait before the next try.
    pub fn next_delay(&mut self, kind: Failure) -> Duration {
        let schedule = kind.schedule();
        let count = &mut self.failures[kind.index()];
        let step = (*count as usize).min(schedule.len() - 1);
        *count = count.saturating_add(1);
        schedule[step]
    }

    /// How many failures of `kind` in a row.
    #[cfg(test)]
    pub fn count(&self, kind: Failure) -> u32 {
        self.failures[kind.index()]
    }

    /// Forget one kind of failure (it went away).
    pub fn clear(&mut self, kind: Failure) {
        self.failures[kind.index()] = 0;
    }

    /// Forget everything (the user changed something).
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(d: Duration) -> u64 {
        d.as_secs()
    }

    #[test]
    fn a_denied_microphone_is_retried_after_30_seconds_then_2_minutes_then_every_10() {
        let mut b = Backoff::default();
        let delays: Vec<u64> = (0..6)
            .map(|_| secs(b.next_delay(Failure::Permission)))
            .collect();
        assert_eq!(delays, vec![30, 120, 600, 600, 600, 600]);
        assert_eq!(b.count(Failure::Permission), 6);
    }

    #[test]
    fn a_failed_download_backs_off_to_five_minutes() {
        let mut b = Backoff::default();
        let delays: Vec<u64> = (0..6)
            .map(|_| secs(b.next_delay(Failure::Download)))
            .collect();
        assert_eq!(delays, vec![30, 60, 120, 300, 300, 300]);
    }

    #[test]
    fn a_missing_device_stays_at_thirty_seconds() {
        let mut b = Backoff::default();
        for _ in 0..5 {
            assert_eq!(secs(b.next_delay(Failure::Other)), 30);
        }
    }

    #[test]
    fn a_stuck_audio_system_backs_off_to_ten_minutes_and_resets_on_success() {
        let mut b = Backoff::default();
        let delays: Vec<u64> = (0..5).map(|_| secs(b.next_delay(Failure::Stuck))).collect();
        assert_eq!(delays, vec![30, 120, 600, 600, 600]);
        b.clear(Failure::Stuck);
        assert_eq!(secs(b.next_delay(Failure::Stuck)), 30);
    }

    #[test]
    fn each_kind_counts_on_its_own_and_can_be_cleared() {
        let mut b = Backoff::default();
        b.next_delay(Failure::Permission);
        b.next_delay(Failure::Permission);
        assert_eq!(
            secs(b.next_delay(Failure::Download)),
            30,
            "a different failure starts over"
        );
        assert_eq!(secs(b.next_delay(Failure::Permission)), 600);
        b.clear(Failure::Permission);
        assert_eq!(b.count(Failure::Permission), 0);
        assert_eq!(secs(b.next_delay(Failure::Permission)), 30);
        assert_eq!(
            b.count(Failure::Download),
            1,
            "the other counter is untouched"
        );
        b.reset();
        assert_eq!(b, Backoff::default());
    }

    #[test]
    fn every_schedule_is_non_empty_and_never_decreases() {
        for kind in [
            Failure::Permission,
            Failure::Download,
            Failure::Other,
            Failure::Stuck,
        ] {
            let s = kind.schedule();
            assert!(!s.is_empty());
            assert!(s.windows(2).all(|w| w[0] <= w[1]), "{kind:?}");
        }
    }

    #[test]
    fn many_failures_do_not_overflow() {
        let mut b = Backoff {
            failures: [u32::MAX; Failure::COUNT],
        };
        assert_eq!(secs(b.next_delay(Failure::Permission)), 600);
        assert_eq!(b.count(Failure::Permission), u32::MAX);
    }
}
