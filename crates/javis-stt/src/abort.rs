//! Wiring of a cancel flag into whisper.cpp's abort callback.
//!
//! `FullParams::set_abort_callback_safe` leaks the boxed closure it is given (it is turned into
//! a raw pointer and never freed), which would leak one `Arc` per transcription. So the raw API
//! is used instead, with the user-data pointing straight at the caller's `AtomicBool`.
#![allow(unsafe_code)] // FFI callback registration.

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use whisper_rs::FullParams;

/// Whether `flag` is set.
pub(crate) fn is_cancelled(flag: Option<&Arc<AtomicBool>>) -> bool {
    flag.is_some_and(|f| f.load(Ordering::Relaxed))
}

unsafe extern "C" fn trampoline(user_data: *mut c_void) -> bool {
    // SAFETY: `install` stores a pointer to a live `AtomicBool` that the `Guard` keeps borrowed
    // (via its `Arc`) until after `whisper_full` returns.
    let flag = unsafe { &*user_data.cast::<AtomicBool>() };
    flag.load(Ordering::Relaxed)
}

/// Keeps the flag alive for as long as whisper may call the callback.
pub(crate) struct Guard {
    _flag: Arc<AtomicBool>,
}

/// Register `flag` as `params`' abort condition. The returned guard must outlive the `full` call
/// that consumes `params`.
pub(crate) fn install(params: &mut FullParams<'_, '_>, flag: &Arc<AtomicBool>) -> Guard {
    let ptr = Arc::as_ptr(flag).cast_mut().cast::<c_void>();
    // SAFETY: `trampoline` only reads through the pointer, which stays valid because the guard
    // holds an `Arc` clone; whisper only invokes the callback during `full`.
    unsafe {
        params.set_abort_callback(Some(trampoline));
        params.set_abort_callback_user_data(ptr);
    }
    Guard {
        _flag: Arc::clone(flag),
    }
}
