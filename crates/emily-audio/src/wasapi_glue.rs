//! The platform-neutral half of the Windows echo canceller (`wasapi_aec`): the plain
//! functions that turn WASAPI's raw buffers into samples and back, size the playback fill, and
//! decide whether Windows can cancel echo for a microphone at all.
//!
//! They hold no Windows types, so they are tested on every platform.

// Only the Windows module calls these outside of tests.
#![cfg_attr(not(windows), allow(dead_code))]

/// `AUDCLNT_BUFFERFLAGS_SILENT`: the capture buffer holds no real data; treat it as zeros.
pub(crate) const BUFFER_FLAG_SILENT: u32 = 0x2;

/// Bytes in one mono 32-bit float frame.
pub(crate) const FRAME_BYTES: usize = std::mem::size_of::<f32>();

/// One audio effect Windows reports for a stream, reduced to what the decision needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EffectInfo {
    /// It is the acoustic echo cancellation effect.
    pub is_echo_cancellation: bool,
    /// The effect is switched on for the stream.
    pub on: bool,
    /// The application may switch it.
    pub can_set_state: bool,
}

/// What Windows can do about echo on a microphone stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AecSupport {
    /// An echo canceller is on for the stream.
    On,
    /// There is one but it is off, and we may switch it on.
    CanSwitchOn,
    /// Windows does not offer echo cancellation for this microphone.
    Missing,
}

/// Look through the effects of a communications-mode capture stream for echo cancellation.
pub(crate) fn aec_support(effects: &[EffectInfo]) -> AecSupport {
    let mut found = AecSupport::Missing;
    for e in effects.iter().filter(|e| e.is_echo_cancellation) {
        if e.on {
            return AecSupport::On;
        }
        if e.can_set_state {
            found = AecSupport::CanSwitchOn;
        }
    }
    found
}

/// The captured frames of one packet as `f32` in `out` (cleared first). `bytes` is the
/// packet's raw little-endian float data; it is ignored (zeros are produced) when the packet is
/// flagged silent, and short data is padded with zeros so the frame count is always exact.
pub(crate) fn decode_packet(bytes: &[u8], flags: u32, frames: usize, out: &mut Vec<f32>) {
    out.clear();
    if flags & BUFFER_FLAG_SILENT != 0 {
        out.resize(frames, 0.0);
        return;
    }
    let whole = bytes.len() / FRAME_BYTES;
    out.extend((0..whole.min(frames)).map(|i| {
        let at = i * FRAME_BYTES;
        f32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
    }));
    out.resize(frames, 0.0);
}

/// Write `samples` into a render buffer as little-endian floats. Buffer bytes beyond the
/// samples (if any) are zeroed.
pub(crate) fn encode_samples(samples: &[f32], bytes: &mut [u8]) {
    let whole = (bytes.len() / FRAME_BYTES).min(samples.len());
    for (i, s) in samples.iter().take(whole).enumerate() {
        bytes[i * FRAME_BYTES..(i + 1) * FRAME_BYTES].copy_from_slice(&s.to_le_bytes());
    }
    bytes[whole * FRAME_BYTES..].fill(0);
}

/// Frames the render stream can take now: what is free in its buffer.
pub(crate) fn render_room(buffer_frames: u32, padding_frames: u32) -> u32 {
    buffer_frames.saturating_sub(padding_frames)
}

/// A sample rate worth opening a stream at (the same range the macOS unit accepts).
pub(crate) fn usable_rate(rate: u32) -> bool {
    (8_000..=192_000).contains(&rate)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fx(aec: bool, on: bool, can_set: bool) -> EffectInfo {
        EffectInfo {
            is_echo_cancellation: aec,
            on,
            can_set_state: can_set,
        }
    }

    #[test]
    fn no_effects_means_no_echo_cancellation() {
        assert_eq!(aec_support(&[]), AecSupport::Missing);
        // Other effects (noise suppression, ...) do not count.
        assert_eq!(aec_support(&[fx(false, true, true)]), AecSupport::Missing);
    }

    #[test]
    fn an_effect_that_is_on_is_enough() {
        let effects = [fx(false, true, false), fx(true, true, false)];
        assert_eq!(aec_support(&effects), AecSupport::On);
    }

    #[test]
    fn an_effect_that_is_off_is_used_only_if_we_may_switch_it() {
        assert_eq!(
            aec_support(&[fx(true, false, true)]),
            AecSupport::CanSwitchOn
        );
        assert_eq!(aec_support(&[fx(true, false, false)]), AecSupport::Missing);
        // An echo canceller that is on wins over one that is off.
        assert_eq!(
            aec_support(&[fx(true, false, true), fx(true, true, false)]),
            AecSupport::On
        );
    }

    #[test]
    fn packets_decode_to_floats() {
        let mut bytes = Vec::new();
        for s in [0.5f32, -0.25, 1.0] {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        let mut out = vec![9.0; 10];
        decode_packet(&bytes, 0, 3, &mut out);
        assert_eq!(out, vec![0.5, -0.25, 1.0]);
    }

    #[test]
    fn silent_packets_decode_to_zeros_whatever_the_bytes() {
        let bytes = 0.7f32.to_le_bytes().repeat(4);
        let mut out = Vec::new();
        decode_packet(&bytes, BUFFER_FLAG_SILENT, 4, &mut out);
        assert_eq!(out, vec![0.0; 4]);
        // The silent flag with no data at all still gives the frames.
        decode_packet(&[], BUFFER_FLAG_SILENT | 0x1, 6, &mut out);
        assert_eq!(out, vec![0.0; 6]);
    }

    #[test]
    fn short_or_long_data_gives_exactly_the_frame_count() {
        let bytes = 0.5f32.to_le_bytes().repeat(2);
        let mut out = Vec::new();
        decode_packet(&bytes, 0, 4, &mut out);
        assert_eq!(out, vec![0.5, 0.5, 0.0, 0.0]);
        decode_packet(&bytes, 0, 1, &mut out);
        assert_eq!(out, vec![0.5]);
    }

    #[test]
    fn samples_encode_and_decode_back() {
        let samples = [0.1f32, -0.2, 0.3, 0.0];
        let mut bytes = vec![0xAA; samples.len() * FRAME_BYTES];
        encode_samples(&samples, &mut bytes);
        let mut back = Vec::new();
        decode_packet(&bytes, 0, samples.len(), &mut back);
        assert_eq!(back, samples);
    }

    #[test]
    fn leftover_buffer_bytes_are_zeroed() {
        let mut bytes = vec![0xAA; 3 * FRAME_BYTES];
        encode_samples(&[1.0], &mut bytes);
        assert_eq!(&bytes[..4], &1.0f32.to_le_bytes());
        assert!(bytes[4..].iter().all(|b| *b == 0));
    }

    #[test]
    fn render_room_never_goes_negative() {
        assert_eq!(render_room(480, 100), 380);
        assert_eq!(render_room(480, 480), 0);
        assert_eq!(render_room(480, 500), 0);
    }

    #[test]
    fn unusable_rates_are_refused() {
        assert!(usable_rate(48_000) && usable_rate(16_000) && usable_rate(44_100));
        assert!(!usable_rate(0) && !usable_rate(4_000) && !usable_rate(400_000));
    }
}
