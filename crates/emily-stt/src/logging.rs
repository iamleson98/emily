//! Routes whisper.cpp / ggml log output to `tracing` at `trace` level.
//!
//! `whisper_rs::install_logging_hooks` forwards at the original levels (and chattily at
//! `info`), so we install our own callbacks instead. Errors are surfaced at `warn`
//! because they usually explain a failed load.

#![allow(unsafe_code)] // FFI callback registration; the only unsafe in this crate.

use std::ffi::{CStr, c_char, c_void};
use std::sync::Once;

use whisper_rs::whisper_rs_sys as sys;

static INSTALL: Once = Once::new();

/// Install the hooks once per process. Safe to call repeatedly.
pub(crate) fn install() {
    INSTALL.call_once(|| {
        // SAFETY: the callback is `extern "C"`, never unwinds, and ignores `user_data`.
        unsafe {
            sys::whisper_log_set(Some(trampoline), std::ptr::null_mut());
            sys::ggml_log_set(Some(trampoline), std::ptr::null_mut());
        }
    });
}

unsafe extern "C" fn trampoline(
    level: sys::ggml_log_level,
    text: *const c_char,
    _user: *mut c_void,
) {
    if text.is_null() {
        return;
    }
    // SAFETY: whisper.cpp/ggml pass a valid NUL-terminated string that outlives this call.
    let msg = unsafe { CStr::from_ptr(text) }.to_string_lossy();
    let msg = msg.trim();
    if msg.is_empty() {
        return;
    }
    if level == sys::ggml_log_level_GGML_LOG_LEVEL_ERROR && crate::abort::aborted_here() {
        // The run was stopped on purpose (speech resumed, the user interrupted): whisper
        // reports that as a failure to encode. Not a problem.
        tracing::debug!(target: "whisper", "{msg} (the run was cancelled)");
    } else if level == sys::ggml_log_level_GGML_LOG_LEVEL_ERROR {
        tracing::warn!(target: "whisper", "{msg}");
    } else {
        tracing::trace!(target: "whisper", "{msg}");
    }
}
