//! Windows echo cancellation: the microphone and the speaker opened together as WASAPI
//! "communications" streams, so that the audio engine's echo canceller removes Emily's own
//! voice from what the microphone hears. This is the Windows twin of [`crate::vpio`].
//!
//! How it works:
//!
//! * Both streams are shared-mode, event-driven WASAPI streams on the default *communications*
//!   devices, marked with `AudioCategory_Communications`. For such a capture stream the
//!   endpoint's echo-cancellation effect (an audio processing object of the sound driver, on
//!   Windows 11) uses the communications render streams of the same engine as its reference.
//! * So, like the macOS unit, this source also *plays*: the render stream pulls Emily's voice
//!   from the lanes in [`crate::echo::EchoLink`] (the player queues into them while the link is
//!   active), and the capture stream is converted to the same recycled [`RawChunk`]s the plain
//!   microphone path uses, so the hub does not care which one is behind it.
//! * After the capture stream is initialised, `IAudioEffectsManager` says whether an echo
//!   cancellation effect is on for it. If Windows offers none (Windows 10, or a driver without
//!   one) opening fails with a clear message and the hub falls back to the plain microphone.
//!   Where `IAcousticEchoCancellationControl` exists, the render device we play on is named as
//!   the reference.
//!
//! One thread owns every COM object: it opens the streams, then waits on their events and
//! moves audio. Stopping is a channel being dropped; the thread notices within 50 ms.
//!
//! # Safety
//!
//! The workspace denies `unsafe_code`; this is the one module that allows it, because the Win32
//! calls are raw FFI (the macOS module needs none, its crate wraps the unit). Each `unsafe` block says why it is sound. The pure parts (sample
//! conversion, the echo-cancellation decision) live in [`crate::wasapi_glue`] and are safe and
//! tested on every platform.
//!
//! API facts used (all from learn.microsoft.com, `windows` crate 0.62):
//!
//! * `IAudioClient2::SetClientProperties` with `AudioClientProperties { eCategory:
//!   AudioCategory_Communications }`, before `Initialize`;
//! * `Initialize(AUDCLNT_SHAREMODE_SHARED, EVENTCALLBACK | AUTOCONVERTPCM |
//!   SRC_DEFAULT_QUALITY, 0, 0, format, None)`: with the event flag and shared mode the buffer
//!   duration and periodicity are 0 (the engine's period); `AUTOCONVERTPCM` lets us ask for
//!   mono `f32` at the capture mix rate whatever the device is;
//! * `IAudioClient::GetService` for `IAudioCaptureClient`, `IAudioRenderClient`,
//!   `IAudioEffectsManager` (Windows 11, only valid after `Initialize`) and
//!   `IAcousticEchoCancellationControl`.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle};

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_FAILED};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AUDCLNT_STREAMOPTIONS_NONE, AUDIO_EFFECT, AUDIO_EFFECT_STATE_ON, AudioCategory_Communications,
    AudioClientProperties, IAcousticEchoCancellationControl, IAudioCaptureClient, IAudioClient2,
    IAudioEffectsManager, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    WAVEFORMATEX, eCapture, eCommunications, eRender,
};
use windows::Win32::Media::KernelStreaming::AUDIO_EFFECT_TYPE_ACOUSTIC_ECHO_CANCELLATION;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
    WaitForMultipleObjects,
};
use windows::core::{BOOL, PCWSTR, w};

use crate::echo::EchoLink;
use crate::error::AudioError;
use crate::source::{
    DeviceSelection, Downmixer, Failure, InputSource, InputStream, JOIN_TIMEOUT, POOL,
    READY_TIMEOUT, RawChunk, chunk_frames, join_timeout, wait_ready,
};
use crate::wasapi_glue::{
    AecSupport, EffectInfo, FRAME_BYTES, aec_support, decode_packet, encode_samples, render_room,
    usable_rate,
};

/// How long the worker waits for audio before it checks whether it should stop (and services
/// both streams anyway).
const WAIT_MS: u32 = 50;
/// `WAVE_FORMAT_IEEE_FLOAT` from `mmreg.h`.
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

/// The duplex source: opens communications-mode capture and render streams on the default
/// communications devices.
pub(crate) struct WasapiSource {
    link: EchoLink,
}

impl WasapiSource {
    pub(crate) fn new(link: EchoLink) -> Self {
        Self { link }
    }
}

impl InputSource for WasapiSource {
    fn open(&self, _selection: &DeviceSelection) -> Result<InputStream, AudioError> {
        // A Bluetooth headset as the default microphone would be switched to the low-quality
        // call profile for both directions.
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
        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, AudioError>>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();

        let work = Worker {
            link: self.link.clone(),
            data_tx,
            free_rx,
            pool_tx: free_tx.clone(),
            overruns: Arc::clone(&overruns),
            failure: Arc::clone(&failure),
            ready_tx,
            stop_rx,
        };
        let thread = thread::Builder::new()
            .name("emily-wasapi".into())
            .spawn(move || work.run())
            .map_err(|e| AudioError::Thread(e.to_string()))?;
        // On error the guard is dropped here: a late-starting worker sees the closed channel and
        // exits, and is reaped (or detached if Windows audio is wedged).
        let guard = Guard {
            stop_tx: Some(stop_tx),
            thread: Some(thread),
        };
        let rate = wait_ready(&ready_rx, READY_TIMEOUT)?;

        Ok(InputStream {
            rate,
            device: "windows echo cancellation".into(),
            bluetooth: false,
            avoided_bluetooth: false,
            rx: data_rx,
            free_tx,
            overruns,
            failure,
            guard: Box::new(guard),
        })
    }
}

/// Stops the worker (which stops and releases both streams) when dropped.
struct Guard {
    stop_tx: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        drop(self.stop_tx.take());
        if let Some(h) = self.thread.take() {
            join_timeout(h, JOIN_TIMEOUT, "windows echo-cancelling streams");
        }
    }
}

fn device_error(what: &str, e: impl std::fmt::Display) -> AudioError {
    AudioError::Device(format!("windows echo cancellation: {what}: {e}"))
}

// ---------------------------------------------------------------------------------------
// Small RAII wrappers
// ---------------------------------------------------------------------------------------

/// COM initialised (multi-threaded) on this thread until dropped.
struct ComGuard(bool);

impl ComGuard {
    fn new() -> Self {
        // SAFETY: CoInitializeEx with a null reserved pointer; paired with CoUninitialize in
        // Drop only when it succeeded (S_OK or S_FALSE both need the pairing).
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self(hr.is_ok())
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances the successful CoInitializeEx on this same thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// The thread is registered with the multimedia scheduler ("Pro Audio") until dropped, so audio
/// callbacks are not starved. Best effort.
struct MmGuard(Option<HANDLE>);

impl MmGuard {
    fn new() -> Self {
        let mut index = 0u32;
        // SAFETY: a static task name and a valid pointer to a local index.
        let handle = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut index) };
        Self(handle.ok())
    }
}

impl Drop for MmGuard {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            // SAFETY: `h` came from AvSetMmThreadCharacteristicsW on this thread and is
            // reverted once.
            let _ = unsafe { AvRevertMmThreadCharacteristics(h) };
        }
    }
}

/// An auto-reset event handle, closed when dropped.
struct Event(HANDLE);

impl Event {
    fn new() -> Result<Self, AudioError> {
        // SAFETY: no security attributes and no name: nothing for the call to dereference.
        let handle = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map_err(|e| device_error("creating an event", e))?;
        Ok(Self(handle))
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the handle was created by CreateEventW and is closed exactly once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

// ---------------------------------------------------------------------------------------
// Opening the streams
// ---------------------------------------------------------------------------------------

/// Mono, 32-bit float, `rate` Hz: the one shape both streams take.
fn mono_float_format(rate: u32) -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
        nChannels: 1,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * FRAME_BYTES as u32,
        nBlockAlign: FRAME_BYTES as u16,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

fn default_device(
    enumerator: &IMMDeviceEnumerator,
    capture: bool,
) -> Result<IMMDevice, AudioError> {
    let flow = if capture { eCapture } else { eRender };
    // SAFETY: plain COM call on a live interface; both arguments are values.
    unsafe { enumerator.GetDefaultAudioEndpoint(flow, eCommunications) }.map_err(|e| {
        device_error(
            if capture {
                "finding the communications microphone"
            } else {
                "finding the communications speaker"
            },
            e,
        )
    })
}

/// An audio client on `device`, marked as a communications stream (not yet initialised).
fn communications_client(device: &IMMDevice) -> Result<IAudioClient2, AudioError> {
    // SAFETY: `Activate` with no activation parameters; the crate passes the IID of `T`.
    let client: IAudioClient2 = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| device_error("opening the audio device", e))?;
    let props = AudioClientProperties {
        cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
        bIsOffload: BOOL::from(false),
        eCategory: AudioCategory_Communications,
        Options: AUDCLNT_STREAMOPTIONS_NONE,
    };
    // SAFETY: `props` is a fully initialised struct that outlives the call.
    unsafe { client.SetClientProperties(&props) }
        .map_err(|e| device_error("marking the stream as a communications stream", e))?;
    Ok(client)
}

/// The sample rate the engine mixes this client's device at.
fn mix_rate(client: &IAudioClient2) -> Result<u32, AudioError> {
    // SAFETY: GetMixFormat returns a CoTaskMem-allocated WAVEFORMATEX (valid until freed).
    let format = unsafe { client.GetMixFormat() }
        .map_err(|e| device_error("reading the microphone format", e))?;
    if format.is_null() {
        return Err(device_error("reading the microphone format", "no format"));
    }
    // SAFETY: `format` is non-null and points at a WAVEFORMATEX; the struct is packed, so the
    // field is copied out by value (no reference to it is made). It is freed exactly once.
    let rate = unsafe {
        let rate = (*format).nSamplesPerSec;
        CoTaskMemFree(Some(format as *const c_void));
        rate
    };
    if usable_rate(rate) {
        Ok(rate)
    } else {
        Err(device_error(
            "reading the microphone format",
            format!("unusable sample rate {rate}"),
        ))
    }
}

/// Initialise `client` as a shared, event-driven stream of mono float at `rate`, signalling
/// `event`.
fn init_stream(client: &IAudioClient2, rate: u32, event: &Event) -> Result<(), AudioError> {
    let format = mono_float_format(rate);
    let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    // SAFETY: `format` is a valid WAVEFORMATEX (no extension: cbSize 0) that outlives the call;
    // the session GUID is None.
    unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, &format, None) }
        .map_err(|e| device_error("initialising a stream", e))?;
    // SAFETY: `event` is a live event handle; it outlives the client (both live in `Running`,
    // and the client is dropped first).
    unsafe { client.SetEventHandle(event.0) }
        .map_err(|e| device_error("setting a stream's event", e))
}

/// Does Windows run an echo canceller on this initialised communications capture stream?
/// Switches one on when it is off and allowed.
fn echo_canceller_on(capture: &IAudioClient2) -> bool {
    // SAFETY: GetService on an initialised client; Err(E_NOINTERFACE) before Windows 11.
    let Ok(manager) = (unsafe { capture.GetService::<IAudioEffectsManager>() }) else {
        return false;
    };
    let mut effects: *mut AUDIO_EFFECT = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: both out-pointers are valid locals.
    if unsafe { manager.GetAudioEffects(&mut effects, &mut count) }.is_err() {
        return false;
    }
    let infos: Vec<EffectInfo> = if effects.is_null() {
        Vec::new()
    } else {
        // SAFETY: on success the array holds `count` AUDIO_EFFECT values, valid until freed
        // below; they are copied into plain data before that.
        unsafe { std::slice::from_raw_parts(effects, count as usize) }
            .iter()
            .map(|e| EffectInfo {
                is_echo_cancellation: e.id == AUDIO_EFFECT_TYPE_ACOUSTIC_ECHO_CANCELLATION,
                on: e.state == AUDIO_EFFECT_STATE_ON,
                can_set_state: e.canSetState.as_bool(),
            })
            .collect()
    };
    if !effects.is_null() {
        // SAFETY: the array was allocated by the API with CoTaskMemAlloc; freed once, after the
        // last use above.
        unsafe { CoTaskMemFree(Some(effects as *const c_void)) };
    }
    match aec_support(&infos) {
        AecSupport::On => true,
        AecSupport::CanSwitchOn => {
            // SAFETY: plain COM call with value arguments.
            unsafe {
                manager.SetAudioEffectState(
                    AUDIO_EFFECT_TYPE_ACOUSTIC_ECHO_CANCELLATION,
                    AUDIO_EFFECT_STATE_ON,
                )
            }
            .is_ok()
        }
        AecSupport::Missing => false,
    }
}

/// Name the render device we play on as the echo reference (Windows 11; best effort).
fn set_reference_endpoint(capture: &IAudioClient2, render_device: &IMMDevice) {
    // SAFETY: GetService on an initialised client; an error just means the interface is absent.
    let Ok(control) = (unsafe { capture.GetService::<IAcousticEchoCancellationControl>() }) else {
        return;
    };
    // SAFETY: GetId returns a CoTaskMem-allocated, NUL-terminated string that stays valid
    // until freed; it is only read during the call and freed once afterwards.
    unsafe {
        if let Ok(id) = render_device.GetId() {
            if let Err(e) = control.SetEchoCancellationRenderEndpoint(PCWSTR(id.0)) {
                tracing::debug!(error = %e, "could not name the echo reference speaker");
            }
            CoTaskMemFree(Some(id.0 as *const c_void));
        }
    }
}

/// Everything the worker thread owns while the streams run.
struct Running {
    capture_client: IAudioClient2,
    capture: IAudioCaptureClient,
    capture_event: Event,
    render_client: IAudioClient2,
    render: IAudioRenderClient,
    render_event: Event,
    render_frames: u32,
    mixer: Downmixer,
    link: EchoLink,
    capture_samples: Vec<f32>,
    render_samples: Vec<f32>,
}

impl Running {
    /// Open, configure and start both streams. Returns them with the sample rate in use.
    fn open(
        link: &EchoLink,
        data_tx: SyncSender<RawChunk>,
        free_rx: Receiver<Vec<f32>>,
        pool_tx: &SyncSender<Vec<f32>>,
        overruns: Arc<AtomicU64>,
    ) -> Result<(Self, u32), AudioError> {
        // SAFETY: plain COM activation of the system's device enumerator, no aggregation.
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                .map_err(|e| device_error("opening the device list", e))?;
        let capture_device = default_device(&enumerator, true)?;
        let render_device = default_device(&enumerator, false)?;

        let capture_client = communications_client(&capture_device)?;
        let rate = mix_rate(&capture_client)?;
        let capture_event = Event::new()?;
        init_stream(&capture_client, rate, &capture_event)?;
        if !echo_canceller_on(&capture_client) {
            return Err(device_error(
                "no echo cancellation for the default microphone",
                "Windows offers none (it needs Windows 11 and a sound driver that provides it)",
            ));
        }
        set_reference_endpoint(&capture_client, &render_device);

        let render_client = communications_client(&render_device)?;
        let render_event = Event::new()?;
        init_stream(&render_client, rate, &render_event)?;
        // SAFETY: GetService on initialised clients, asking for the interfaces that go with them.
        let capture: IAudioCaptureClient = unsafe { capture_client.GetService() }
            .map_err(|e| device_error("getting the microphone reader", e))?;
        // SAFETY: as above.
        let render: IAudioRenderClient = unsafe { render_client.GetService() }
            .map_err(|e| device_error("getting the speaker writer", e))?;
        // SAFETY: plain query on an initialised client.
        let render_frames = unsafe { render_client.GetBufferSize() }
            .map_err(|e| device_error("sizing the speaker buffer", e))?;

        // Event-driven playback starts from a buffer full of silence.
        // SAFETY: GetBuffer for the whole buffer then ReleaseBuffer for the same count, with the
        // silent flag so the bytes are never read; the pointer is not used.
        unsafe {
            render
                .GetBuffer(render_frames)
                .map_err(|e| device_error("preparing the speaker buffer", e))?;
            render
                .ReleaseBuffer(render_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
                .map_err(|e| device_error("preparing the speaker buffer", e))?;
        }

        for _ in 0..POOL {
            // Cannot fail: the channel has capacity POOL and its receiver is alive.
            let _ = pool_tx.try_send(Vec::with_capacity(chunk_frames(rate)));
        }
        let mixer = Downmixer::new(1, rate, data_tx, free_rx, overruns);

        // SAFETY: plain COM calls on initialised clients.
        unsafe { render_client.Start() }.map_err(|e| device_error("starting the speaker", e))?;
        // SAFETY: as above.
        unsafe { capture_client.Start() }
            .map_err(|e| device_error("starting the microphone", e))?;
        link.set_rate(rate);

        let running = Self {
            capture_client,
            capture,
            capture_event,
            render_client,
            render,
            render_event,
            render_frames,
            mixer,
            link: link.clone(),
            capture_samples: Vec::with_capacity(chunk_frames(rate) * 8),
            render_samples: Vec::with_capacity(render_frames as usize),
        };
        Ok((running, rate))
    }

    /// Move every waiting microphone packet into the hub's chunks.
    fn drain_capture(&mut self) -> Result<(), AudioError> {
        loop {
            // SAFETY: plain COM query on a running client.
            let next = unsafe { self.capture.GetNextPacketSize() }
                .map_err(|e| device_error("reading the microphone", e))?;
            if next == 0 {
                return Ok(());
            }
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            // SAFETY: the out-pointers are valid locals; the position outputs are not wanted.
            unsafe {
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
            }
            .map_err(|e| device_error("reading the microphone", e))?;
            let n = frames as usize;
            let bytes: &[u8] = if data.is_null() || n == 0 {
                &[]
            } else {
                // SAFETY: GetBuffer returned `n` mono f32 frames (`n * 4` bytes) that stay valid
                // until ReleaseBuffer below; `u8` has no alignment requirement, and the bytes are
                // copied into `capture_samples` before the buffer is released.
                unsafe { std::slice::from_raw_parts(data, n * FRAME_BYTES) }
            };
            decode_packet(bytes, flags, n, &mut self.capture_samples);
            // SAFETY: releases exactly the frames just taken; `bytes` is not used afterwards.
            unsafe { self.capture.ReleaseBuffer(frames) }
                .map_err(|e| device_error("reading the microphone", e))?;
            self.mixer.process(&self.capture_samples);
        }
    }

    /// Fill the free part of the speaker buffer from Emily's playback lanes.
    fn fill_render(&mut self) -> Result<(), AudioError> {
        // SAFETY: plain COM query on a running client.
        let padding = unsafe { self.render_client.GetCurrentPadding() }
            .map_err(|e| device_error("feeding the speaker", e))?;
        let room = render_room(self.render_frames, padding);
        if room == 0 {
            return Ok(());
        }
        let n = room as usize;
        // SAFETY: asks for `room` frames, no more than the buffer has free.
        let ptr = unsafe { self.render.GetBuffer(room) }
            .map_err(|e| device_error("feeding the speaker", e))?;
        self.render_samples.clear();
        self.render_samples.resize(n, 0.0);
        self.link.playback().fill(&mut self.render_samples);
        if !ptr.is_null() {
            // SAFETY: GetBuffer returned room for `n` mono f32 frames (`n * 4` bytes), writable
            // and exclusively ours until ReleaseBuffer below; `u8` has no alignment requirement.
            let bytes = unsafe { std::slice::from_raw_parts_mut(ptr, n * FRAME_BYTES) };
            encode_samples(&self.render_samples, bytes);
        }
        // SAFETY: releases exactly the frames taken above.
        unsafe { self.render.ReleaseBuffer(room, 0) }
            .map_err(|e| device_error("feeding the speaker", e))
    }

    /// Move audio until `stop_rx` closes or a stream fails.
    fn pump(&mut self, stop_rx: &Receiver<()>, failure: &Failure) {
        loop {
            if !matches!(stop_rx.try_recv(), Err(TryRecvError::Empty)) {
                return;
            }
            let handles = [self.capture_event.0, self.render_event.0];
            // SAFETY: both handles are live events owned by `self`.
            let waited = unsafe { WaitForMultipleObjects(&handles, false, WAIT_MS) };
            if waited == WAIT_FAILED {
                failure.set(device_error("waiting for audio", "the wait failed"));
                return;
            }
            // Whatever woke us (an event, or the timeout), look at both streams.
            if let Err(e) = self.drain_capture().and_then(|()| self.fill_render()) {
                failure.set(e);
                return;
            }
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // SAFETY: plain COM calls on initialised clients; a failure to stop is harmless since
        // the clients are released right after.
        unsafe {
            let _ = self.capture_client.Stop();
            let _ = self.render_client.Stop();
        }
    }
}

/// What the worker thread needs, moved into it.
struct Worker {
    link: EchoLink,
    data_tx: SyncSender<RawChunk>,
    free_rx: Receiver<Vec<f32>>,
    pool_tx: SyncSender<Vec<f32>>,
    overruns: Arc<AtomicU64>,
    failure: Arc<Failure>,
    ready_tx: mpsc::Sender<Result<u32, AudioError>>,
    stop_rx: Receiver<()>,
}

impl Worker {
    fn run(self) {
        // Declared first so they are released last: COM objects must go before CoUninitialize.
        let _com = ComGuard::new();
        let _mm = MmGuard::new();
        match Running::open(
            &self.link,
            self.data_tx,
            self.free_rx,
            &self.pool_tx,
            self.overruns,
        ) {
            Ok((mut running, rate)) => {
                tracing::debug!(
                    sample_rate = rate,
                    "windows communications-mode echo cancellation is running"
                );
                let _ = self.ready_tx.send(Ok(rate));
                running.pump(&self.stop_rx, &self.failure);
            }
            Err(e) => {
                let _ = self.ready_tx.send(Err(e));
            }
        }
    }
}
