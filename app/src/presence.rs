//! Is the user here and free to be spoken to? Asked only while Emily has something she would
//! like to say unprompted (a schedule, a check-in), never otherwise.
//!
//! The question goes through a trait ([`PresenceProbe`]) so the rules can be tested with a fake
//! one. **Unknown always means "not busy"**: a probe that cannot tell must never silence a
//! reminder. The macOS probe reads four things, each with plain C calls that cannot open the
//! microphone, play a sound or show anything:
//!
//! - another app is recording from the microphone (a call): CoreAudio's per-process
//!   `IsRunningInput`, leaving out Emily's own process (her wake word keeps the microphone
//!   open);
//! - the display is mirrored (a presentation);
//! - the display is asleep;
//! - the keyboard and mouse have been idle for [`AWAY_AFTER`].
//!
//! Windows has no probe yet: it reports nothing, so a schedule there speaks when Emily is idle.

use std::time::Duration;

/// No keyboard or mouse for this long means the user has gone away.
pub const AWAY_AFTER: Duration = Duration::from_secs(10 * 60);

/// What a probe found out. `false` and `None` mean "no" or "could not tell".
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Signals {
    /// Another program is recording from the microphone.
    pub mic_in_use: bool,
    /// The display is mirrored to another screen.
    pub mirrored: bool,
    /// The display is asleep.
    pub display_asleep: bool,
    /// How long since the last key or mouse movement.
    pub idle: Option<Duration>,
}

/// What the signals add up to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    /// At the computer, free: speaking is fine.
    Here,
    /// In a call or presenting: wait.
    Busy,
    /// Gone (idle for a long time, or the display is asleep): wait.
    Away,
}

impl Signals {
    /// The verdict. Away wins over busy.
    pub fn presence(&self) -> Presence {
        if self.display_asleep || self.idle.is_some_and(|d| d >= AWAY_AFTER) {
            Presence::Away
        } else if self.mic_in_use || self.mirrored {
            Presence::Busy
        } else {
            Presence::Here
        }
    }
}

/// Reads the signals. May take a few milliseconds; call it from a blocking context.
pub trait PresenceProbe: Send + Sync {
    /// The signals now.
    fn signals(&self) -> Signals;
}

/// The probe of this system.
pub fn system() -> std::sync::Arc<dyn PresenceProbe> {
    #[cfg(target_os = "macos")]
    {
        std::sync::Arc::new(mac::MacProbe)
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::sync::Arc::new(Unknown)
    }
}

/// A probe that cannot tell anything: always [`Presence::Here`].
#[cfg(any(not(target_os = "macos"), test))]
#[derive(Debug, Clone, Copy, Default)]
pub struct Unknown;

#[cfg(any(not(target_os = "macos"), test))]
impl PresenceProbe for Unknown {
    fn signals(&self) -> Signals {
        Signals::default()
    }
}

#[cfg(target_os = "macos")]
mod mac {
    //! The macOS probe. The only unsafe code is the call into CoreAudio and CoreGraphics below;
    //! every failure code is read as "could not tell".
    #![allow(unsafe_code)]

    use std::ffi::c_void;
    use std::time::Duration;

    use super::{PresenceProbe, Signals};

    #[repr(C)]
    struct PropertyAddress {
        selector: u32,
        scope: u32,
        element: u32,
    }

    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectGetPropertyDataSize(
            object: u32,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            size: *mut u32,
        ) -> i32;
        fn AudioObjectGetPropertyData(
            object: u32,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            size: *mut u32,
            data: *mut c_void,
        ) -> i32;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGMainDisplayID() -> u32;
        fn CGDisplayIsAsleep(display: u32) -> u32;
        fn CGDisplayIsInMirrorSet(display: u32) -> u32;
        fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
    }

    const fn four(code: &[u8; 4]) -> u32 {
        u32::from_be_bytes(*code)
    }

    /// `kAudioObjectSystemObject`.
    const SYSTEM_OBJECT: u32 = 1;
    /// `kAudioHardwarePropertyProcessObjectList`.
    const PROCESS_LIST: u32 = four(b"prs#");
    /// `kAudioProcessPropertyPID`.
    const PROCESS_PID: u32 = four(b"ppid");
    /// `kAudioProcessPropertyIsRunningInput`.
    const PROCESS_RUNNING_INPUT: u32 = four(b"piri");
    /// `kAudioObjectPropertyScopeGlobal`.
    const SCOPE_GLOBAL: u32 = four(b"glob");

    fn address(selector: u32) -> PropertyAddress {
        PropertyAddress {
            selector,
            scope: SCOPE_GLOBAL,
            element: 0,
        }
    }

    /// A 32-bit property of `object`; `None` when CoreAudio says no.
    fn read_u32(object: u32, selector: u32) -> Option<u32> {
        let addr = address(selector);
        let mut value = 0u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        // SAFETY: `addr`, `size` and `value` outlive the call and `size` is the size of `value`.
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                &addr,
                0,
                std::ptr::null(),
                &mut size,
                (&mut value as *mut u32).cast(),
            )
        };
        (status == 0 && size as usize == std::mem::size_of::<u32>()).then_some(value)
    }

    /// The pid of the last other recorder that was logged, so a program that records all day is
    /// named once, not every half minute.
    static LOGGED_RECORDER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    /// The pid of a process other than ours that is recording from a microphone, if any.
    fn other_recorder() -> Option<u32> {
        let addr = address(PROCESS_LIST);
        let mut size = 0u32;
        // SAFETY: the pointers are valid for the call.
        let status = unsafe {
            AudioObjectGetPropertyDataSize(SYSTEM_OBJECT, &addr, 0, std::ptr::null(), &mut size)
        };
        if status != 0 || size == 0 || size > 1 << 20 {
            return None;
        }
        // Whole 32-bit ids only: a size that is not a multiple of four has a stray tail.
        let words = size as usize / std::mem::size_of::<u32>();
        let mut objects = vec![0u32; words];
        let mut got = (words * std::mem::size_of::<u32>()) as u32;
        // SAFETY: `objects` has room for `size` bytes and `got` says so.
        let status = unsafe {
            AudioObjectGetPropertyData(
                SYSTEM_OBJECT,
                &addr,
                0,
                std::ptr::null(),
                &mut got,
                objects.as_mut_ptr().cast(),
            )
        };
        if status != 0 {
            return None;
        }
        objects.truncate(got as usize / std::mem::size_of::<u32>());
        let me = std::process::id();
        objects.into_iter().find_map(|object| {
            read_u32(object, PROCESS_RUNNING_INPUT).filter(|running| *running != 0)?;
            read_u32(object, PROCESS_PID).filter(|pid| *pid != me)
        })
    }

    /// The probe of a Mac.
    pub struct MacProbe;

    impl PresenceProbe for MacProbe {
        fn signals(&self) -> Signals {
            // SAFETY: plain queries with no pointers; they work without a window or a session.
            let (asleep, mirrored, idle) = unsafe {
                let display = CGMainDisplayID();
                (
                    CGDisplayIsAsleep(display) != 0,
                    CGDisplayIsInMirrorSet(display) != 0,
                    // Combined session state, any input event type.
                    CGEventSourceSecondsSinceLastEventType(0, u32::MAX),
                )
            };
            let recorder = other_recorder();
            if let Some(pid) = recorder
                && LOGGED_RECORDER.swap(pid, std::sync::atomic::Ordering::Relaxed) != pid
            {
                tracing::info!(pid, "another program is recording from a microphone");
            }
            Signals {
                mic_in_use: recorder.is_some(),
                mirrored,
                display_asleep: asleep,
                idle: (idle.is_finite() && idle >= 0.0).then(|| Duration::from_secs_f64(idle)),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Reads the real signals once (no sound, no microphone, nothing shown). Run by hand:
        /// `cargo test -p emily presence -- --ignored --nocapture`.
        #[test]
        #[ignore = "reads the real machine"]
        fn the_real_probe_answers() {
            let s = MacProbe.signals();
            eprintln!("{s:?} -> {:?}", s.presence());
            assert!(s.idle.is_some(), "the idle time should be readable");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Option<Duration> {
        Some(Duration::from_secs(n))
    }

    #[test]
    fn nothing_known_means_here() {
        assert_eq!(Signals::default().presence(), Presence::Here);
        assert_eq!(Unknown.signals().presence(), Presence::Here);
    }

    #[test]
    fn a_call_or_a_presentation_is_busy() {
        let call = Signals {
            mic_in_use: true,
            ..Signals::default()
        };
        assert_eq!(call.presence(), Presence::Busy);
        let mirror = Signals {
            mirrored: true,
            idle: secs(5),
            ..Signals::default()
        };
        assert_eq!(mirror.presence(), Presence::Busy);
    }

    #[test]
    fn a_long_idle_or_a_sleeping_display_is_away_and_wins_over_busy() {
        let idle = |n| Signals {
            idle: secs(n),
            ..Signals::default()
        };
        assert_eq!(idle(599).presence(), Presence::Here);
        assert_eq!(idle(600).presence(), Presence::Away);
        let asleep = Signals {
            display_asleep: true,
            mic_in_use: true,
            ..Signals::default()
        };
        assert_eq!(asleep.presence(), Presence::Away);
    }
}
