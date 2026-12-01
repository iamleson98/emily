//! The only `unsafe` code of the VOICEVOX backend: the C API of `voicevox_core`, loaded at run
//! time with `dlopen`, behind small safe handles.
//!
//! Why a dynamic load: VOICEVOX ships its own onnxruntime, which cannot be linked next to the
//! statically linked sherpa-onnx (Kokoro). Loading it by path keeps the two apart, and a machine
//! without VOICEVOX installed just fails to load instead of failing to start.
//!
//! Soundness rules kept here:
//! - every handle owns what the C library returned and frees it with the library's own function;
//! - every string or byte buffer the library returns is copied and freed at once;
//! - the library is loaded once per process and never unloaded (`&'static Core`), so handles can
//!   never outlive the code they call, and an idle-unloaded engine reloads quickly;
//! - the C API documents its objects as thread safe, so the handles are `Send + Sync`.
#![allow(unsafe_code)]

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::Path;
use std::sync::Mutex;

use libloading::Library;

type Code = i32;
type Opaque = c_void;

/// `VOICEVOX_RESULT_OK`.
const OK: Code = 0;
/// `VOICEVOX_ACCELERATION_MODE_CPU`.
const ACCELERATION_CPU: i32 = 1;
/// `VOICEVOX_ON_EXISTING_VOICE_MODEL_ID_SKIP`.
const ON_EXISTING_SKIP: i32 = 2;

#[repr(C)]
struct LoadOnnxruntimeOptions {
    filename: *const c_char,
}
#[repr(C)]
struct InitializeOptions {
    acceleration_mode: i32,
    cpu_num_threads: u16,
}
#[repr(C)]
struct LoadVoiceModelOptions {
    on_existing: i32,
}
#[repr(C)]
struct SynthesisOptions {
    enable_interrogative_upspeak: bool,
}

/// `char *fn(...)`-style outputs are written through `*mut *mut c_char`.
type JsonOut = *mut *mut c_char;

/// The functions of `libvoicevox_core`, resolved once.
pub(super) struct Core {
    /// Keeps the library mapped; never dropped (see the module docs).
    _lib: Library,
    onnxruntime: *const Opaque,
    error_message: unsafe extern "C" fn(Code) -> *const c_char,
    string_free: unsafe extern "C" fn(*mut c_char),
    bytes_free: unsafe extern "C" fn(*mut u8),
    open_jtalk_new: unsafe extern "C" fn(*const c_char, *mut *mut Opaque) -> Code,
    open_jtalk_delete: unsafe extern "C" fn(*mut Opaque),
    model_open: unsafe extern "C" fn(*const c_char, *mut *mut Opaque) -> Code,
    model_metas: unsafe extern "C" fn(*const Opaque) -> *mut c_char,
    model_delete: unsafe extern "C" fn(*mut Opaque),
    synth_new: unsafe extern "C" fn(
        *const Opaque,
        *const Opaque,
        InitializeOptions,
        *mut *mut Opaque,
    ) -> Code,
    synth_delete: unsafe extern "C" fn(*mut Opaque),
    synth_load_model:
        unsafe extern "C" fn(*const Opaque, *const Opaque, LoadVoiceModelOptions) -> Code,
    synth_audio_query: unsafe extern "C" fn(*const Opaque, *const c_char, u32, JsonOut) -> Code,
    synth_accent_phrases: unsafe extern "C" fn(*const Opaque, *const c_char, u32, JsonOut) -> Code,
    synth_replace_mora_data:
        unsafe extern "C" fn(*const Opaque, *const c_char, u32, JsonOut) -> Code,
    synth_synthesis: unsafe extern "C" fn(
        *const Opaque,
        *const c_char,
        u32,
        SynthesisOptions,
        *mut usize,
        *mut *mut u8,
    ) -> Code,
    query_from_phrases: unsafe extern "C" fn(*const c_char, JsonOut) -> Code,
}

// SAFETY: the raw pointer is the process-wide onnxruntime handle, which the C API documents as
// shareable between threads; the rest are plain function pointers.
unsafe impl Send for Core {}
unsafe impl Sync for Core {}

/// The core loaded in this process (first successful load wins).
static CORE: Mutex<Option<&'static Core>> = Mutex::new(None);

fn c_path(p: &Path) -> Result<CString, String> {
    let s = p
        .to_str()
        .ok_or_else(|| format!("path is not valid UTF-8: {}", p.display()))?;
    c_str(s)
}

fn c_str(s: &str) -> Result<CString, String> {
    CString::new(s).map_err(|_| "text contains a NUL character".to_owned())
}

impl Core {
    /// Load `core_lib` and VOICEVOX's onnxruntime `ort_lib` (once per process; later calls return
    /// the first load, whatever the paths).
    pub(super) fn get(core_lib: &Path, ort_lib: &Path) -> Result<&'static Core, String> {
        let mut slot = CORE
            .lock()
            .map_err(|_| "VOICEVOX loader poisoned".to_owned())?;
        if let Some(core) = *slot {
            return Ok(core);
        }
        // SAFETY: loading the VOICEVOX core runs its initialisers; it is a plain C-ABI library
        // that the user installed with `emily models download voicevox`.
        let core: &'static Core = Box::leak(Box::new(unsafe { Core::load(core_lib, ort_lib)? }));
        *slot = Some(core);
        Ok(core)
    }

    /// # Safety
    /// `core_lib` must be a `voicevox_core` build matching the signatures below (0.17.x).
    unsafe fn load(core_lib: &Path, ort_lib: &Path) -> Result<Core, String> {
        // SAFETY: see the function contract; every symbol type below is copied from the C header
        // of 0.17.1.
        unsafe {
            let lib = Library::new(core_lib)
                .map_err(|e| format!("cannot load {}: {e}", core_lib.display()))?;
            macro_rules! sym {
                ($name:literal) => {
                    *lib.get(concat!($name, "\0").as_bytes())
                        .map_err(|e| format!("{} lacks {}: {e}", core_lib.display(), $name))?
                };
            }
            let load_once: unsafe extern "C" fn(
                LoadOnnxruntimeOptions,
                *mut *const Opaque,
            ) -> Code = sym!("voicevox_onnxruntime_load_once");
            let error_message: unsafe extern "C" fn(Code) -> *const c_char =
                sym!("voicevox_error_result_to_message");
            let ort_path = c_path(ort_lib)?;
            let mut onnxruntime = std::ptr::null();
            let code = load_once(
                LoadOnnxruntimeOptions {
                    filename: ort_path.as_ptr(),
                },
                &mut onnxruntime,
            );
            if code != OK {
                return Err(format!(
                    "cannot load {}: {}",
                    ort_lib.display(),
                    message(error_message, code)
                ));
            }
            Ok(Core {
                onnxruntime,
                error_message,
                string_free: sym!("voicevox_string_free"),
                bytes_free: sym!("voicevox_bytes_free"),
                open_jtalk_new: sym!("voicevox_open_jtalk_rc_new"),
                open_jtalk_delete: sym!("voicevox_open_jtalk_rc_delete"),
                model_open: sym!("voicevox_voice_model_file_open"),
                model_metas: sym!("voicevox_voice_model_file_create_metas_json"),
                model_delete: sym!("voicevox_voice_model_file_delete"),
                synth_new: sym!("voicevox_synthesizer_new"),
                synth_delete: sym!("voicevox_synthesizer_delete"),
                synth_load_model: sym!("voicevox_synthesizer_load_voice_model"),
                synth_audio_query: sym!("voicevox_synthesizer_create_audio_query"),
                synth_accent_phrases: sym!("voicevox_synthesizer_create_accent_phrases"),
                synth_replace_mora_data: sym!("voicevox_synthesizer_replace_mora_data"),
                synth_synthesis: sym!("voicevox_synthesizer_synthesis"),
                query_from_phrases: sym!("voicevox_audio_query_create_from_accent_phrases"),
                _lib: lib,
            })
        }
    }

    fn check(&self, code: Code) -> Result<(), String> {
        if code == OK {
            Ok(())
        } else {
            Err(message(self.error_message, code))
        }
    }

    /// Copy a returned JSON string and free it.
    fn take_string(&self, ptr: *mut c_char) -> String {
        if ptr.is_null() {
            return String::new();
        }
        // SAFETY: `ptr` is a NUL-terminated string the library just returned and nobody else
        // holds; it is freed exactly once with the matching function.
        unsafe {
            let s = CStr::from_ptr(ptr).to_string_lossy().into_owned();
            (self.string_free)(ptr);
            s
        }
    }

    /// Copy a returned byte buffer and free it.
    fn take_bytes(&self, ptr: *mut u8, len: usize) -> Vec<u8> {
        // An empty result is the library's shared `voicevox_empty_bytes`, which must not be freed.
        if ptr.is_null() || len == 0 {
            return Vec::new();
        }
        // SAFETY: `ptr` points to `len` bytes the library just returned; freed exactly once.
        unsafe {
            let v = std::slice::from_raw_parts(ptr, len).to_vec();
            (self.bytes_free)(ptr);
            v
        }
    }

    /// `voicevox_audio_query_create_from_accent_phrases`: a default audio query for phrases.
    pub(super) fn audio_query_from_phrases(&self, phrases_json: &str) -> Result<String, String> {
        let json = c_str(phrases_json)?;
        let mut out = std::ptr::null_mut();
        // SAFETY: valid NUL-terminated input and a valid output slot.
        self.check(unsafe { (self.query_from_phrases)(json.as_ptr(), &mut out) })?;
        Ok(self.take_string(out))
    }
}

fn message(f: unsafe extern "C" fn(Code) -> *const c_char, code: Code) -> String {
    // SAFETY: returns a pointer to a static NUL-terminated string (or null).
    let p = unsafe { f(code) };
    if p.is_null() {
        return format!("VOICEVOX error code {code}");
    }
    // SAFETY: non-null static C string.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

/// The Open JTalk text analyser with its dictionary.
pub(super) struct OpenJtalk {
    core: &'static Core,
    ptr: *mut Opaque,
}

// SAFETY: the C API documents `OpenJtalkRc` as usable from several threads.
unsafe impl Send for OpenJtalk {}
unsafe impl Sync for OpenJtalk {}

impl OpenJtalk {
    pub(super) fn new(core: &'static Core, dict_dir: &Path) -> Result<Self, String> {
        let dir = c_path(dict_dir)?;
        let mut ptr = std::ptr::null_mut();
        // SAFETY: valid NUL-terminated path and output slot.
        core.check(unsafe { (core.open_jtalk_new)(dir.as_ptr(), &mut ptr) })
            .map_err(|e| format!("cannot open the dictionary {}: {e}", dict_dir.display()))?;
        Ok(Self { core, ptr })
    }
}

impl Drop for OpenJtalk {
    fn drop(&mut self) {
        // SAFETY: `ptr` came from `open_jtalk_new` and is deleted once.
        unsafe { (self.core.open_jtalk_delete)(self.ptr) }
    }
}

/// A `.vvm` voice model file.
pub(super) struct VoiceModelFile {
    core: &'static Core,
    ptr: *mut Opaque,
}

// SAFETY: documented thread safe; only read through `&self`.
unsafe impl Send for VoiceModelFile {}
unsafe impl Sync for VoiceModelFile {}

impl VoiceModelFile {
    pub(super) fn open(core: &'static Core, path: &Path) -> Result<Self, String> {
        let p = c_path(path)?;
        let mut ptr = std::ptr::null_mut();
        // SAFETY: valid NUL-terminated path and output slot.
        core.check(unsafe { (core.model_open)(p.as_ptr(), &mut ptr) })
            .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        Ok(Self { core, ptr })
    }

    /// The speakers and styles in the file, as the library's JSON.
    pub(super) fn metas_json(&self) -> String {
        // SAFETY: `ptr` is a live model file.
        let p = unsafe { (self.core.model_metas)(self.ptr) };
        self.core.take_string(p)
    }
}

impl Drop for VoiceModelFile {
    fn drop(&mut self) {
        // SAFETY: `ptr` came from `model_open` and is deleted once.
        unsafe { (self.core.model_delete)(self.ptr) }
    }
}

/// The neural synthesizer (CPU mode).
pub(super) struct Synthesizer {
    core: &'static Core,
    ptr: *mut Opaque,
}

// SAFETY: documented thread safe (the Rust API behind it is `Sync`).
unsafe impl Send for Synthesizer {}
unsafe impl Sync for Synthesizer {}

impl Synthesizer {
    /// `threads` = 0 lets VOICEVOX choose. `jtalk` must stay alive as long as the synthesizer
    /// is used (the library keeps its own reference; the caller keeps ours anyway).
    pub(super) fn new(
        core: &'static Core,
        jtalk: &OpenJtalk,
        threads: u16,
    ) -> Result<Self, String> {
        let mut ptr = std::ptr::null_mut();
        // SAFETY: live onnxruntime and open_jtalk handles, valid output slot.
        core.check(unsafe {
            (core.synth_new)(
                core.onnxruntime,
                jtalk.ptr,
                InitializeOptions {
                    acceleration_mode: ACCELERATION_CPU,
                    cpu_num_threads: threads,
                },
                &mut ptr,
            )
        })
        .map_err(|e| format!("cannot create the synthesizer: {e}"))?;
        Ok(Self { core, ptr })
    }

    pub(super) fn load_model(&self, model: &VoiceModelFile) -> Result<(), String> {
        // SAFETY: both handles are live.
        self.core.check(unsafe {
            (self.core.synth_load_model)(
                self.ptr,
                model.ptr,
                LoadVoiceModelOptions {
                    on_existing: ON_EXISTING_SKIP,
                },
            )
        })
    }

    /// Shared body of the three "text and style in, JSON out" calls.
    fn json_call(
        &self,
        f: unsafe extern "C" fn(*const Opaque, *const c_char, u32, JsonOut) -> Code,
        input: &str,
        style: u32,
    ) -> Result<String, String> {
        let input = c_str(input)?;
        let mut out = std::ptr::null_mut();
        // SAFETY: live synthesizer, valid NUL-terminated input and output slot.
        self.core
            .check(unsafe { f(self.ptr, input.as_ptr(), style, &mut out) })?;
        Ok(self.core.take_string(out))
    }

    /// Default audio query (JSON) for `text` in `style`.
    pub(super) fn audio_query(&self, text: &str, style: u32) -> Result<String, String> {
        self.json_call(self.core.synth_audio_query, text, style)
    }

    /// Accent phrases (JSON array) for `text`, with pitch and lengths for `style`.
    pub(super) fn accent_phrases(&self, text: &str, style: u32) -> Result<String, String> {
        self.json_call(self.core.synth_accent_phrases, text, style)
    }

    /// Recompute pitch and lengths of edited accent phrases (JSON array).
    pub(super) fn replace_mora_data(&self, phrases: &str, style: u32) -> Result<String, String> {
        self.json_call(self.core.synth_replace_mora_data, phrases, style)
    }

    /// Render an audio query (JSON) to WAV bytes.
    pub(super) fn synthesis(&self, query: &str, style: u32) -> Result<Vec<u8>, String> {
        let query = c_str(query)?;
        let (mut len, mut out) = (0usize, std::ptr::null_mut());
        // SAFETY: live synthesizer, valid input and output slots.
        self.core.check(unsafe {
            (self.core.synth_synthesis)(
                self.ptr,
                query.as_ptr(),
                style,
                SynthesisOptions {
                    enable_interrogative_upspeak: true,
                },
                &mut len,
                &mut out,
            )
        })?;
        Ok(self.core.take_bytes(out, len))
    }
}

impl Drop for Synthesizer {
    fn drop(&mut self) {
        // SAFETY: `ptr` came from `synth_new` and is deleted once.
        unsafe { (self.core.synth_delete)(self.ptr) }
    }
}
