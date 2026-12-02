//! [`SoundGate`]: decides when the keyword spotter needs to run at all.
//!
//! The spotter costs the same for silence as for speech, and the microphone is quiet most of
//! the day. The gate follows the room's noise floor and opens only when the sound gets clearly
//! louder than it, which every spoken wake phrase does. It stays open for [`HOLD`] after the
//! last loud chunk, so the spotter also hears the pause it waits for after a phrase.
//!
//! The gate only ever skips quiet audio: anything loud keeps it open, so a noisy room behaves
//! exactly as if there were no gate. The listener keeps [`PREROLL`] of audio while the gate is
//! closed and feeds it first when the gate opens, so the start of the phrase is never lost.

use std::time::Duration;

/// Audio kept while the gate is closed and replayed into the spotter when it opens: covers the
/// sound before the level rises (a soft "h") plus the leading context the spotter wants.
pub(crate) const PREROLL: Duration = Duration::from_millis(1_000);
/// How long the gate stays open after the last loud chunk: longer than the pause the spotter
/// needs after a phrase before it reports it. Kept short so typing or a breath that opened the
/// gate does not keep the spotter running for long.
pub(crate) const HOLD: Duration = Duration::from_millis(800);
/// How much loud audio in a row must be heard before the gate opens. A key click or a breath is
/// one or two chunks; a spoken phrase is far longer. The [`PREROLL`] replays this lead-in, so
/// waiting costs the spotter nothing.
pub(crate) const MIN_LOUD: Duration = Duration::from_millis(60);
/// How much louder than the noise floor (dB) a chunk must be to open the gate. Speech onsets are
/// typically 10–30 dB above a room's floor; chunk-to-chunk noise wobbles by 1–3 dB.
const OPEN_ABOVE_FLOOR_DB: f32 = 6.0;
/// Chunks quieter than this (dBFS) never open the gate: no voice is that quiet on a microphone.
const MIN_OPEN_DB: f32 = -65.0;
/// How fast the floor follows a steadily louder room (dB per second). Slow, so a phrase of a
/// second or two cannot raise the floor past itself; a fan turned on is followed in seconds.
const FLOOR_RISE_DB_PER_SEC: f32 = 3.0;
/// The floor never goes below this (dBFS); digital silence would otherwise pin it at -inf.
const FLOOR_MIN_DB: f32 = -90.0;

const SAMPLE_RATE: f32 = 16_000.0;

/// Open/closed decision over a stream of 16 kHz chunks (see the module docs).
#[derive(Debug, Clone)]
pub(crate) struct SoundGate {
    /// Estimated noise floor, dBFS.
    floor_db: f32,
    /// Samples since the last chunk loud enough to open the gate.
    since_loud: usize,
    /// Samples of loud audio heard in a row (reset by any quiet chunk).
    loud_run: usize,
    /// Whether at least one chunk has been seen (the first one seeds the floor).
    primed: bool,
}

impl Default for SoundGate {
    fn default() -> Self {
        Self {
            floor_db: FLOOR_MIN_DB,
            since_loud: usize::MAX,
            loud_run: 0,
            primed: false,
        }
    }
}

impl SoundGate {
    /// Take one chunk of audio; returns whether the spotter should hear it.
    pub(crate) fn update(&mut self, samples: &[f32]) -> bool {
        if samples.is_empty() {
            return self.is_open();
        }
        let level = level_db(samples);
        let secs = samples.len() as f32 / SAMPLE_RATE;
        if !self.primed {
            self.floor_db = level.max(FLOOR_MIN_DB);
            self.primed = true;
        }
        let loud = level >= MIN_OPEN_DB && level >= self.floor_db + OPEN_ABOVE_FLOOR_DB;
        if loud {
            self.loud_run = self.loud_run.saturating_add(samples.len());
            // Already open: any loud chunk extends the hold. Closed: it must be sustained.
            if self.is_open() || self.loud_run as f32 >= MIN_LOUD.as_secs_f32() * SAMPLE_RATE {
                self.since_loud = 0;
            } else {
                self.since_loud = self.since_loud.saturating_add(samples.len());
            }
        } else {
            self.loud_run = 0;
            self.since_loud = self.since_loud.saturating_add(samples.len());
        }
        // The floor drops at once to a quieter chunk and rises slowly towards a louder one.
        self.floor_db = if level < self.floor_db {
            level.max(FLOOR_MIN_DB)
        } else {
            (self.floor_db + FLOOR_RISE_DB_PER_SEC * secs).min(level)
        };
        self.is_open()
    }

    /// Whether the last chunk (or one within [`HOLD`] before it) was loud.
    pub(crate) fn is_open(&self) -> bool {
        (self.since_loud as f32) < HOLD.as_secs_f32() * SAMPLE_RATE
    }
}

/// RMS level of `samples` in dBFS (full scale = 1.0).
fn level_db(samples: &[f32]) -> f32 {
    let mean_square = samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32;
    10.0 * (mean_square + 1e-12).log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 20 ms hub chunks of a sine at `db` dBFS RMS (a stand-in for a voice or a fan).
    fn tone(db: f32, secs: f32) -> Vec<Vec<f32>> {
        let amp = 10f32.powf(db / 20.0) * std::f32::consts::SQRT_2;
        let n = (secs * SAMPLE_RATE) as usize;
        let all: Vec<f32> = (0..n)
            .map(|i| amp * (i as f32 * 2.0 * std::f32::consts::PI * 220.0 / SAMPLE_RATE).sin())
            .collect();
        all.chunks(320).map(<[f32]>::to_vec).collect()
    }

    fn run(gate: &mut SoundGate, chunks: &[Vec<f32>]) -> Vec<bool> {
        chunks.iter().map(|c| gate.update(c)).collect()
    }

    #[test]
    fn a_quiet_room_keeps_the_gate_shut() {
        let mut gate = SoundGate::default();
        assert!(run(&mut gate, &tone(-70.0, 10.0)).iter().all(|o| !o));
        let mut gate = SoundGate::default();
        assert!(
            run(&mut gate, &tone(-55.0, 10.0)).iter().all(|o| !o),
            "a steady room tone"
        );
    }

    #[test]
    fn speech_over_the_floor_opens_it_at_once_and_it_holds_after() {
        let mut gate = SoundGate::default();
        run(&mut gate, &tone(-60.0, 3.0));
        let onset = run(&mut gate, &tone(-35.0, 0.1));
        assert!(!onset[0], "one loud chunk is not enough");
        assert!(onset[2], "open after 60 ms of loud audio");
        // Still open through the pause the spotter waits for after a phrase...
        let after = run(&mut gate, &tone(-60.0, 0.7));
        assert!(after.iter().all(|o| *o));
        // ...and closed once the hold has passed.
        let later = run(&mut gate, &tone(-60.0, 0.3));
        assert!(!later.last().copied().unwrap_or(true));
    }

    #[test]
    fn a_soft_voice_a_few_db_over_a_quiet_floor_still_opens_it() {
        let mut gate = SoundGate::default();
        run(&mut gate, &tone(-62.0, 5.0));
        let open = run(&mut gate, &tone(-55.0, 0.1));
        assert!(open.last().copied().unwrap_or(false), "7 dB over the floor");
    }

    #[test]
    fn the_floor_follows_a_fan_switched_on_so_the_gate_closes_again() {
        let mut gate = SoundGate::default();
        run(&mut gate, &tone(-70.0, 3.0));
        // A fan at -45 dB: loud at first, then the floor catches up (25 dB at 3 dB/s).
        let fan = run(&mut gate, &tone(-45.0, 15.0));
        assert!(fan.iter().take(10).any(|o| *o));
        assert!(
            !fan.last().copied().unwrap_or(true),
            "settles shut over a steady fan"
        );
        // A voice over the fan opens it again.
        assert!(
            run(&mut gate, &tone(-30.0, 0.1))
                .last()
                .copied()
                .unwrap_or(false)
        );
    }

    #[test]
    fn a_click_or_a_breath_does_not_open_it() {
        let mut gate = SoundGate::default();
        run(&mut gate, &tone(-60.0, 3.0));
        // Many short bursts (two chunks, 40 ms) with quiet between: never open.
        for _ in 0..20 {
            assert!(run(&mut gate, &tone(-35.0, 0.04)).iter().all(|o| !o));
            assert!(run(&mut gate, &tone(-60.0, 0.1)).iter().all(|o| !o));
        }
    }

    #[test]
    fn a_phrase_cannot_raise_the_floor_past_itself() {
        let mut gate = SoundGate::default();
        run(&mut gate, &tone(-60.0, 3.0));
        // Two seconds of continuous speech stays open from start to end.
        let spoken = run(&mut gate, &tone(-35.0, 2.0));
        assert!(spoken[2..].iter().all(|o| *o));
    }

    #[test]
    fn digital_silence_does_not_break_the_floor() {
        let mut gate = SoundGate::default();
        let zeros = vec![vec![0.0f32; 320]; 200];
        assert!(run(&mut gate, &zeros).iter().all(|o| !o));
        assert!(
            run(&mut gate, &tone(-40.0, 0.1))
                .last()
                .copied()
                .unwrap_or(false)
        );
    }
}
