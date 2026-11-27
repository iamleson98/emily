//! Detection of digital silence at the start of a stream.

/// How much leading exact-zero input is treated as "permission denied".
pub(crate) const ZERO_PROBE_MS: usize = 500;

/// Detects an all-zero start of stream, which is how macOS reports a denied microphone.
pub(crate) struct ZeroProbe {
    remaining: usize,
    all_zero: bool,
}

impl ZeroProbe {
    /// A probe over the first [`ZERO_PROBE_MS`] of a stream sampled at `rate` Hz.
    pub(crate) fn new(rate: u32) -> Self {
        Self {
            remaining: rate as usize * ZERO_PROBE_MS / 1000,
            all_zero: true,
        }
    }

    /// Feed raw mono samples; returns `true` exactly once, when the probe window has elapsed
    /// and every sample in it was exactly zero.
    pub(crate) fn feed(&mut self, chunk: &[f32]) -> bool {
        if self.remaining == 0 {
            return false;
        }
        if self.all_zero && chunk.iter().any(|&s| s != 0.0) {
            self.all_zero = false;
        }
        self.remaining = self.remaining.saturating_sub(chunk.len());
        self.remaining == 0 && self.all_zero
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fires_once_on_all_zeros() {
        let mut p = ZeroProbe::new(16_000);
        assert!(!p.feed(&[0.0; 4000]));
        assert!(p.feed(&[0.0; 4000]));
        assert!(!p.feed(&[0.0; 4000]));
    }

    #[test]
    fn quiet_on_real_signal() {
        let mut p = ZeroProbe::new(16_000);
        assert!(!p.feed(&[0.0; 4000]));
        assert!(!p.feed(&[0.0001; 4000]));
        assert!(!p.feed(&[0.0; 4000]));
    }
}
