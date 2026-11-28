//! The macOS Voice-Processing I/O unit: the microphone and the speaker in one audio unit, so
//! that the system can remove Emily's own voice from what the microphone hears.
//!
//! The unit's echo canceller only knows about audio played through the same unit, so while it
//! runs, playback is rendered by the unit's output callback from the lanes in
//! [`crate::echo::EchoLink`] and the microphone arrives through its input callback, converted
//! to the same recycled [`RawChunk`]s the plain microphone path uses (so the hub's pump,
//! ring buffer and subscribers do not care which one is behind them).
//!
//! No `unsafe` is needed here: `coreaudio-rs` wraps the unit, its callbacks and its properties.
//!
//! Property ids and values come from `AudioToolbox/AudioUnitProperties.h` (macOS SDK):
//!
//! * `kAudioOutputUnitProperty_EnableIO` = 2003, `UInt32`, per bus (input bus is element 1,
//!   output bus is element 0);
//! * `kAUVoiceIOProperty_VoiceProcessingEnableAGC` = 2101, `UInt32`, global scope: automatic
//!   gain control on the processed microphone signal (on by default);
//! * `kAUVoiceIOProperty_OtherAudioDuckingConfiguration` = 2108, global scope, value
//!   `AUVoiceIOOtherAudioDuckingConfiguration { Boolean mEnableAdvancedDucking;
//!   AUVoiceIOOtherAudioDuckingLevel mDuckingLevel; }` (macOS 14 and later), with
//!   `kAUVoiceIOOtherAudioDuckingLevelMin` = 10.

use std::sync::atomic::AtomicU64;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;

use coreaudio::audio_unit::audio_format::LinearPcmFlags;
use coreaudio::audio_unit::render_callback::{Args, data::NonInterleaved};
use coreaudio::audio_unit::{AudioUnit, Element, IOType, SampleFormat, Scope, StreamFormat};

use crate::echo::EchoLink;
use crate::error::AudioError;
use crate::source::{
    DeviceSelection, Downmixer, Failure, InputSource, InputStream, POOL, READY_TIMEOUT, RawChunk,
    chunk_frames, lock, wait_ready,
};

/// `kAudioOutputUnitProperty_EnableIO`.
const ENABLE_IO: u32 = 2003;
/// `kAUVoiceIOProperty_VoiceProcessingEnableAGC`.
const VOICE_ENABLE_AGC: u32 = 2101;
/// `kAUVoiceIOProperty_OtherAudioDuckingConfiguration`.
const VOICE_DUCKING_CONFIGURATION: u32 = 2108;
/// `kAUVoiceIOOtherAudioDuckingLevelMin`.
const DUCKING_LEVEL_MIN: u32 = 10;

/// `AUVoiceIOOtherAudioDuckingConfiguration`: a `Boolean` (one byte) then a `UInt32`.
#[repr(C)]
struct DuckingConfiguration {
    enable_advanced_ducking: u8,
    ducking_level: u32,
}

/// The duplex source: opens a voice-processing unit on the default input and output devices.
pub(crate) struct VpioSource {
    link: EchoLink,
}

impl VpioSource {
    pub(crate) fn new(link: EchoLink) -> Self {
        Self { link }
    }
}

impl InputSource for VpioSource {
    fn open(&self, _selection: &DeviceSelection) -> Result<InputStream, AudioError> {
        // The unit binds to the default devices; a Bluetooth headset there would be switched
        // to the low-quality call profile for both directions.
        let default_input = crate::devices::select_input_avoiding(None, false)?;
        if default_input.bluetooth {
            return Err(AudioError::Device(format!(
                "the default microphone ({}) is Bluetooth; echo cancellation would switch the \
                 headphones to the hands-free profile",
                default_input.name
            )));
        }

        let (data_tx, data_rx) = mpsc::sync_channel::<RawChunk>(POOL);
        let (free_tx, free_rx) = mpsc::sync_channel::<Vec<f32>>(POOL);
        let overruns = Arc::new(AtomicU64::new(0));
        let failure = Arc::new(Failure::default());

        // Creating the unit talks to coreaudiod and can hang when it is wedged: build it on a
        // thread we can give up on.
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(AudioUnit, u32), AudioError>>();
        let build_link = self.link.clone();
        let build_overruns = Arc::clone(&overruns);
        let pool_tx = free_tx.clone();
        thread::Builder::new()
            .name("emily-vpio-open".into())
            .spawn(move || {
                let built = build_unit(&build_link, data_tx, free_rx, &pool_tx, build_overruns);
                // If the opener gave up, the unit is dropped (and stopped) here.
                let _ = ready_tx.send(built);
            })
            .map_err(|e| AudioError::Thread(e.to_string()))?;
        let (unit, rate) = wait_ready(&ready_rx, READY_TIMEOUT)?;

        Ok(InputStream {
            rate,
            device: "voice processing".into(),
            bluetooth: false,
            avoided_bluetooth: false,
            rx: data_rx,
            free_tx,
            overruns,
            failure,
            guard: Box::new(UnitGuard {
                unit: Mutex::new(Some(unit)),
            }),
        })
    }
}

/// Stops and releases the unit when dropped.
struct UnitGuard {
    unit: Mutex<Option<AudioUnit>>,
}

impl Drop for UnitGuard {
    fn drop(&mut self) {
        if let Some(mut unit) = lock(&self.unit).take() {
            if let Err(e) = unit.stop() {
                tracing::debug!(error = %e, "stopping the voice-processing unit failed");
            }
            drop(unit);
        }
    }
}

fn device_error(what: &str, e: impl std::fmt::Display) -> AudioError {
    AudioError::Device(format!("voice-processing unit: {what}: {e}"))
}

/// Mono, packed, non-interleaved 32-bit float at `rate`: the one shape both callbacks take.
fn mono_format(rate: f64) -> StreamFormat {
    StreamFormat {
        sample_rate: rate,
        sample_format: SampleFormat::F32,
        flags: LinearPcmFlags::IS_FLOAT
            | LinearPcmFlags::IS_PACKED
            | LinearPcmFlags::IS_NON_INTERLEAVED,
        channels: 1,
    }
}

/// Create, configure and start the unit. Returns it with the sample rate both directions use.
fn build_unit(
    link: &EchoLink,
    data_tx: mpsc::SyncSender<RawChunk>,
    free_rx: mpsc::Receiver<Vec<f32>>,
    pool_tx: &mpsc::SyncSender<Vec<f32>>,
    overruns: Arc<AtomicU64>,
) -> Result<(AudioUnit, u32), AudioError> {
    let mut unit = AudioUnit::new_uninitialized(IOType::VoiceProcessingIO)
        .map_err(|e| device_error("creating it", e))?;

    // Input on bus 1, output on bus 0 (both are the unit's defaults; said explicitly).
    for (scope, element) in [
        (Scope::Input, Element::Input),
        (Scope::Output, Element::Output),
    ] {
        unit.set_property(ENABLE_IO, scope, element, Some(&1u32))
            .map_err(|e| device_error("enabling its input/output", e))?;
    }

    // Natural levels for the speech recogniser and the wake-word spotter.
    if let Err(e) = unit.set_property(
        VOICE_ENABLE_AGC,
        Scope::Global,
        Element::Output,
        Some(&0u32),
    ) {
        tracing::debug!(error = %e, "could not turn off the unit's automatic gain control");
    }
    // Duck other apps' audio as little as possible (macOS 14 and later; older ones refuse).
    let ducking = DuckingConfiguration {
        enable_advanced_ducking: 1,
        ducking_level: DUCKING_LEVEL_MIN,
    };
    if let Err(e) = unit.set_property(
        VOICE_DUCKING_CONFIGURATION,
        Scope::Global,
        Element::Output,
        Some(&ducking),
    ) {
        tracing::debug!(error = %e, "could not lower the unit's ducking of other audio");
    }

    // Both directions at the rate the microphone side already runs at.
    let native = unit
        .input_stream_format()
        .map_err(|e| device_error("reading the microphone format", e))?;
    let rate = native.sample_rate.round();
    if !(8_000.0..=192_000.0).contains(&rate) {
        return Err(device_error(
            "reading the microphone format",
            format!("unusable sample rate {rate}"),
        ));
    }
    let format = mono_format(rate);
    unit.set_stream_format(format, Scope::Output, Element::Input)
        .map_err(|e| device_error("setting the microphone format", e))?;
    unit.set_stream_format(format, Scope::Input, Element::Output)
        .map_err(|e| device_error("setting the speaker format", e))?;
    let rate_hz = rate as u32;

    for _ in 0..POOL {
        // Cannot fail: the channel has capacity POOL and its receiver is alive.
        let _ = pool_tx.try_send(Vec::with_capacity(chunk_frames(rate_hz)));
    }
    let mut mixer = Downmixer::new(1, rate_hz, data_tx, free_rx, overruns);
    unit.set_input_callback(move |args: Args<NonInterleaved<f32>>| {
        let data = args.data;
        if let Some(mono) = data.channels().next() {
            mixer.process(mono);
        }
        Ok(())
    })
    .map_err(|e| device_error("installing the microphone callback", e))?;

    let playback = link.clone();
    unit.set_render_callback(move |args: Args<NonInterleaved<f32>>| {
        let mut data = args.data;
        if let Some(out) = data.channels_mut().next() {
            playback.playback().fill(out);
        }
        Ok(())
    })
    .map_err(|e| device_error("installing the speaker callback", e))?;

    unit.initialize()
        .map_err(|e| device_error("initialising it", e))?;
    unit.start().map_err(|e| device_error("starting it", e))?;
    link.set_rate(rate_hz);
    Ok((unit, rate_hz))
}
