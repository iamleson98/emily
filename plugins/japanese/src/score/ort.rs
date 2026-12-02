//! The few ONNX Runtime calls the scorer needs, made through the runtime Emily already has:
//! sherpa-onnx's ONNX Runtime 1.17. On macOS it is linked in statically; on Windows it is the
//! `onnxruntime.dll` next to `emily.exe` (sherpa-onnx's own copy), loaded by its full path and
//! never unloaded. No second runtime, no download.
//!
//! The C API is a table of function pointers that only ever grows at the end, so a slot number
//! never changes. The numbers below were counted from `onnxruntime_c_api.h` of v1.17.1
//! (`struct OrtApi`); API version 17 is asked for, which that runtime serves.
#![allow(unsafe_code)]

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::Path;
use std::ptr;

use anyhow::{Context, Result, bail};
// Keeps sherpa-onnx (and with it ONNX Runtime) on the link line.
#[cfg(not(windows))]
use sherpa_rs_sys as _;

/// `ORT_API_VERSION` of ONNX Runtime 1.17.
const API_VERSION: u32 = 17;

// Slots in `struct OrtApi` (0-based).
const GET_ERROR_MESSAGE: usize = 2;
const CREATE_ENV: usize = 3;
const CREATE_SESSION: usize = 7;
const RUN: usize = 9;
const CREATE_SESSION_OPTIONS: usize = 10;
const DISABLE_CPU_MEM_ARENA: usize = 19;
const SET_GRAPH_OPTIMIZATION_LEVEL: usize = 23;
const SET_INTRA_OP_NUM_THREADS: usize = 24;
const CREATE_TENSOR_WITH_DATA: usize = 49;
const GET_TENSOR_MUTABLE_DATA: usize = 51;
const GET_DIMENSIONS_COUNT: usize = 61;
const GET_DIMENSIONS: usize = 62;
const GET_TENSOR_TYPE_AND_SHAPE: usize = 65;
const CREATE_CPU_MEMORY_INFO: usize = 69;
const RELEASE_ENV: usize = 92;
const RELEASE_STATUS: usize = 93;
const RELEASE_MEMORY_INFO: usize = 94;
const RELEASE_SESSION: usize = 95;
const RELEASE_VALUE: usize = 96;
const RELEASE_TENSOR_TYPE_AND_SHAPE_INFO: usize = 99;
const RELEASE_SESSION_OPTIONS: usize = 100;
/// Slots used, so the table is never read past what 1.17 has (it has 276).
const SLOTS: usize = 101;

const LOGGING_LEVEL_ERROR: i32 = 3;
const ENABLE_ALL: i32 = 99;
const ARENA_ALLOCATOR: i32 = 1;
const MEM_TYPE_DEFAULT: i32 = 0;
const ELEMENT_FLOAT: i32 = 1;

type Status = *mut c_void;

#[repr(C)]
struct ApiBase {
    get_api: unsafe extern "C" fn(u32) -> *const c_void,
    get_version_string: unsafe extern "C" fn() -> *const c_char,
}

#[cfg(not(windows))]
unsafe extern "C" {
    /// The runtime's entry point (in sherpa-onnx's static `libonnxruntime.a`).
    fn OrtGetApiBase() -> *const ApiBase;
}

/// The runtime's `ApiBase`, from the statically linked runtime.
#[cfg(not(windows))]
fn api_base() -> Result<*const ApiBase> {
    // SAFETY: OrtGetApiBase has no preconditions and returns a static table.
    Ok(unsafe { OrtGetApiBase() })
}

/// The runtime's file name on Windows.
#[cfg(windows)]
const RUNTIME_DLL: &str = "onnxruntime.dll";

/// How many folders are searched for [`RUNTIME_DLL`], starting with the program's own. A
/// shipped `emily.exe` has it right beside it, so only that folder is searched. A test
/// program in `target\debug\build\<crate>\<hash>\out` finds the DLL the build put in
/// `target\debug`, four folders up. Never the system's folders: Windows may carry an older ONNX
/// Runtime of its own there.
#[cfg(windows)]
const SEARCHED_FOLDERS: usize = if cfg!(test) { 5 } else { 1 };

/// Where to look for [`RUNTIME_DLL`]: the program's folder and `folders - 1` above it.
#[cfg(windows)]
fn runtime_candidates(exe: &Path, folders: usize) -> Vec<std::path::PathBuf> {
    exe.ancestors()
        .skip(1)
        .take(folders)
        .map(|dir| dir.join(RUNTIME_DLL))
        .collect()
}

/// The runtime's `ApiBase`, from `onnxruntime.dll` next to the program. The library is loaded
/// once and kept for the life of the process, so the table never dangles.
#[cfg(windows)]
fn api_base() -> Result<*const ApiBase> {
    use std::sync::OnceLock;
    static RUNTIME: OnceLock<std::result::Result<libloading::Library, String>> = OnceLock::new();
    let library = RUNTIME
        .get_or_init(|| {
            let exe = std::env::current_exe().map_err(|e| format!("no program path: {e}"))?;
            let path = runtime_candidates(&exe, SEARCHED_FOLDERS)
                .into_iter()
                .find(|p| p.is_file())
                .ok_or_else(|| format!("{RUNTIME_DLL} is not next to {}", exe.display()))?;
            // SAFETY: loading sherpa-onnx's own ONNX Runtime by its full path; its start-up
            // code has no requirements of ours. It is never unloaded.
            unsafe { libloading::Library::new(&path) }
                .map_err(|e| format!("could not load {}: {e}", path.display()))
        })
        .as_ref()
        .map_err(|e| anyhow::anyhow!("ONNX Runtime: {e}"))?;
    // SAFETY: `OrtGetApiBase` is the runtime's exported entry point with exactly this
    // signature (`onnxruntime_c_api.h`).
    let get: libloading::Symbol<'_, unsafe extern "C" fn() -> *const ApiBase> =
        unsafe { library.get(b"OrtGetApiBase\0") }
            .context("onnxruntime.dll has no OrtGetApiBase")?;
    // SAFETY: as above; no preconditions, returns a static table.
    Ok(unsafe { get() })
}

/// The model path as `ORTCHAR_T*` wants it: UTF-8 on macOS, UTF-16 on Windows. Both end with
/// a zero.
#[cfg(not(windows))]
fn model_path(path: &Path) -> Result<Vec<u8>> {
    let c = CString::new(path.to_str().context("model path is not UTF-8")?)?;
    Ok(c.into_bytes_with_nul())
}

/// The model path as `ORTCHAR_T*` wants it: UTF-8 on macOS, UTF-16 on Windows. Both end with
/// a zero.
#[cfg(windows)]
fn model_path(path: &Path) -> Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        bail!("model path has a zero in it");
    }
    Ok(wide.into_iter().chain(std::iter::once(0)).collect())
}

/// The API table.
#[derive(Clone, Copy)]
struct Api(*const *const c_void);

// SAFETY: the table is static, read-only data owned by the runtime.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

impl Api {
    fn get() -> Result<Self> {
        let base = api_base()?;
        if base.is_null() {
            bail!("ONNX Runtime is missing");
        }
        // SAFETY: `base` points at the runtime's static ApiBase.
        let table = unsafe { ((*base).get_api)(API_VERSION) };
        if table.is_null() {
            // SAFETY: as above; the version string is static.
            let version = unsafe { CStr::from_ptr(((*base).get_version_string)()) };
            bail!(
                "ONNX Runtime {} does not serve API version {API_VERSION}",
                version.to_string_lossy()
            );
        }
        Ok(Self(table.cast()))
    }

    /// The function in `slot`, as `F`.
    ///
    /// # Safety
    /// `F` must be the slot's exact C signature.
    unsafe fn f<F: Copy>(self, slot: usize) -> F {
        debug_assert!(slot < SLOTS);
        debug_assert_eq!(size_of::<F>(), size_of::<*const c_void>());
        // SAFETY: the table has more than SLOTS entries; the caller names the right type.
        unsafe {
            let p = *self.0.add(slot);
            std::mem::transmute_copy::<*const c_void, F>(&p)
        }
    }

    /// `Ok` for a null status, else its message (and the status is released).
    fn check(self, status: Status) -> Result<()> {
        if status.is_null() {
            return Ok(());
        }
        // SAFETY: slots 2 and 93 are GetErrorMessage and ReleaseStatus.
        unsafe {
            let message: unsafe extern "C" fn(Status) -> *const c_char = self.f(GET_ERROR_MESSAGE);
            let text = CStr::from_ptr(message(status))
                .to_string_lossy()
                .into_owned();
            let release: unsafe extern "C" fn(Status) = self.f(RELEASE_STATUS);
            release(status);
            bail!("ONNX Runtime: {text}")
        }
    }

    /// Release `object` with the release function in `slot`.
    fn release(self, slot: usize, object: *mut c_void) {
        if object.is_null() {
            return;
        }
        // SAFETY: `slot` is a Release* slot taking one pointer of the object's type.
        unsafe {
            let release: unsafe extern "C" fn(*mut c_void) = self.f(slot);
            release(object);
        }
    }
}

/// A loaded ONNX model with one float input and one float output.
pub struct Session {
    api: Api,
    env: *mut c_void,
    session: *mut c_void,
    memory: *mut c_void,
    input: CString,
    output: CString,
}

// SAFETY: OrtSession::Run is thread-safe; the other handles are only read after creation.
unsafe impl Send for Session {}
unsafe impl Sync for Session {}

impl Session {
    /// Load the model at `path` with `threads` threads, reading `input` and giving `output`.
    pub fn load(path: &Path, threads: i32, input: &str, output: &str) -> Result<Self> {
        let api = Api::get()?;
        let mut this = Self {
            api,
            env: ptr::null_mut(),
            session: ptr::null_mut(),
            memory: ptr::null_mut(),
            input: CString::new(input)?,
            output: CString::new(output)?,
        };
        let path_c = model_path(path)?;
        let log_id = CString::new("emily-japanese")?;
        let mut options: *mut c_void = ptr::null_mut();
        // SAFETY: each call below is the C function in its documented slot, with valid
        // pointers; every created object is released in Drop (or right after use).
        unsafe {
            let create_env: unsafe extern "C" fn(i32, *const c_char, *mut *mut c_void) -> Status =
                api.f(CREATE_ENV);
            api.check(create_env(
                LOGGING_LEVEL_ERROR,
                log_id.as_ptr(),
                &mut this.env,
            ))?;
            let create_options: unsafe extern "C" fn(*mut *mut c_void) -> Status =
                api.f(CREATE_SESSION_OPTIONS);
            api.check(create_options(&mut options))?;
            let configured = (|| {
                let threads_fn: unsafe extern "C" fn(*mut c_void, i32) -> Status =
                    api.f(SET_INTRA_OP_NUM_THREADS);
                api.check(threads_fn(options, threads))?;
                let level: unsafe extern "C" fn(*mut c_void, i32) -> Status =
                    api.f(SET_GRAPH_OPTIMIZATION_LEVEL);
                api.check(level(options, ENABLE_ALL))?;
                // Give memory back between calls instead of keeping an arena.
                let arena: unsafe extern "C" fn(*mut c_void) -> Status =
                    api.f(DISABLE_CPU_MEM_ARENA);
                api.check(arena(options))?;
                // The path is `const ORTCHAR_T*`: char on macOS, wchar_t on Windows.
                let create_session: unsafe extern "C" fn(
                    *const c_void,
                    *const c_void,
                    *const c_void,
                    *mut *mut c_void,
                ) -> Status = api.f(CREATE_SESSION);
                api.check(create_session(
                    this.env,
                    path_c.as_ptr().cast(),
                    options,
                    &mut this.session,
                ))?;
                let memory: unsafe extern "C" fn(i32, i32, *mut *mut c_void) -> Status =
                    api.f(CREATE_CPU_MEMORY_INFO);
                api.check(memory(ARENA_ALLOCATOR, MEM_TYPE_DEFAULT, &mut this.memory))
            })();
            api.release(RELEASE_SESSION_OPTIONS, options);
            configured?;
        }
        Ok(this)
    }

    /// Run on `input` shaped `[1, input.len()]`; returns the output's shape and values.
    pub fn run(&self, input: &mut [f32]) -> Result<(Vec<i64>, Vec<f32>)> {
        let api = self.api;
        let shape = [1_i64, i64::try_from(input.len())?];
        let mut tensor: *mut c_void = ptr::null_mut();
        let mut out: *mut c_void = ptr::null_mut();
        let mut info: *mut c_void = ptr::null_mut();
        // SAFETY: slots as named; `input` outlives the tensor that borrows it (released below
        // before returning); output pointers are read within the bounds the shape gives.
        let result = unsafe {
            (|| {
                let create: unsafe extern "C" fn(
                    *const c_void,
                    *mut c_void,
                    usize,
                    *const i64,
                    usize,
                    i32,
                    *mut *mut c_void,
                ) -> Status = api.f(CREATE_TENSOR_WITH_DATA);
                api.check(create(
                    self.memory,
                    input.as_mut_ptr().cast(),
                    std::mem::size_of_val(input),
                    shape.as_ptr(),
                    shape.len(),
                    ELEMENT_FLOAT,
                    &mut tensor,
                ))?;
                let run: unsafe extern "C" fn(
                    *mut c_void,
                    *const c_void,
                    *const *const c_char,
                    *const *const c_void,
                    usize,
                    *const *const c_char,
                    usize,
                    *mut *mut c_void,
                ) -> Status = api.f(RUN);
                let inputs = [self.input.as_ptr()];
                let values = [tensor.cast_const()];
                let outputs = [self.output.as_ptr()];
                api.check(run(
                    self.session,
                    ptr::null(),
                    inputs.as_ptr(),
                    values.as_ptr(),
                    1,
                    outputs.as_ptr(),
                    1,
                    &mut out,
                ))?;
                let type_and_shape: unsafe extern "C" fn(
                    *const c_void,
                    *mut *mut c_void,
                ) -> Status = api.f(GET_TENSOR_TYPE_AND_SHAPE);
                api.check(type_and_shape(out, &mut info))?;
                let count_fn: unsafe extern "C" fn(*const c_void, *mut usize) -> Status =
                    api.f(GET_DIMENSIONS_COUNT);
                let mut count = 0usize;
                api.check(count_fn(info, &mut count))?;
                let mut dims = vec![0_i64; count];
                let dims_fn: unsafe extern "C" fn(*const c_void, *mut i64, usize) -> Status =
                    api.f(GET_DIMENSIONS);
                api.check(dims_fn(info, dims.as_mut_ptr(), count))?;
                let len = dims
                    .iter()
                    .try_fold(1_usize, |n, &d| n.checked_mul(usize::try_from(d).ok()?))
                    .context("bad output shape")?;
                let data_fn: unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> Status =
                    api.f(GET_TENSOR_MUTABLE_DATA);
                let mut data: *mut c_void = ptr::null_mut();
                api.check(data_fn(out, &mut data))?;
                if data.is_null() && len > 0 {
                    bail!("ONNX Runtime gave no output data");
                }
                let values = if len == 0 {
                    Vec::new()
                } else {
                    std::slice::from_raw_parts(data.cast::<f32>(), len).to_vec()
                };
                Ok((dims, values))
            })()
        };
        api.release(RELEASE_TENSOR_TYPE_AND_SHAPE_INFO, info);
        api.release(RELEASE_VALUE, out);
        api.release(RELEASE_VALUE, tensor);
        result
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.api.release(RELEASE_MEMORY_INFO, self.memory);
        self.api.release(RELEASE_SESSION, self.session);
        self.api.release(RELEASE_ENV, self.env);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Protocol buffer helpers, enough to write a tiny ONNX model by hand.
    fn varint(mut v: u64, out: &mut Vec<u8>) {
        while v >= 0x80 {
            out.push((v as u8) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }

    fn int_field(field: u64, v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        varint(field << 3, &mut out);
        varint(v, &mut out);
        out
    }

    fn bytes_field(field: u64, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        varint((field << 3) | 2, &mut out);
        varint(bytes.len() as u64, &mut out);
        out.extend_from_slice(bytes);
        out
    }

    /// A float tensor value named `name`, shaped `[1, n]`.
    fn value_info(name: &str) -> Vec<u8> {
        let dims = [
            bytes_field(1, &int_field(1, 1)),      // dim { dim_value: 1 }
            bytes_field(1, &bytes_field(2, b"n")), // dim { dim_param: "n" }
        ]
        .concat();
        let tensor = [int_field(1, 1), bytes_field(2, &dims)].concat(); // FLOAT, shape
        let ty = bytes_field(1, &tensor); // tensor_type
        [bytes_field(1, name.as_bytes()), bytes_field(2, &ty)].concat()
    }

    /// `logits = Identity(input_values)`: the scorer's input and output names, no weights.
    fn identity_model() -> Vec<u8> {
        let node = [
            bytes_field(1, b"input_values"),
            bytes_field(2, b"logits"),
            bytes_field(4, b"Identity"),
        ]
        .concat();
        let graph = [
            bytes_field(1, &node),
            bytes_field(2, b"tiny"),
            bytes_field(11, &value_info("input_values")),
            bytes_field(12, &value_info("logits")),
        ]
        .concat();
        let opset = [bytes_field(1, b""), int_field(2, 13)].concat();
        [
            int_field(1, 7), // ir_version
            bytes_field(7, &graph),
            bytes_field(8, &opset),
        ]
        .concat()
    }

    /// Runs on every system, the Windows CI runner included: the runtime is found (on Windows
    /// the DLL next to the test program), a model loads from a path with a space and a
    /// non-ASCII letter, and a run gives the input back with its shape.
    #[test]
    fn the_runtime_runs_a_tiny_model() {
        let dir = tempfile::tempdir().expect("tempdir");
        let folder = dir.path().join("models ä");
        std::fs::create_dir_all(&folder).expect("folder");
        let path = folder.join("identity.onnx");
        std::fs::write(&path, identity_model()).expect("write");
        let session = Session::load(&path, 1, "input_values", "logits").expect("load");
        let mut input = vec![0.5_f32, -1.0, 2.0];
        let (shape, values) = session.run(&mut input).expect("run");
        assert_eq!(shape, [1, 3]);
        assert_eq!(values, [0.5, -1.0, 2.0]);
        // A missing file is an error, not a crash.
        assert!(Session::load(&folder.join("none.onnx"), 1, "input_values", "logits").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn the_shipped_program_looks_for_the_runtime_beside_itself_only() {
        // emily.exe: only its own folder.
        assert_eq!(
            runtime_candidates(Path::new(r"C:\Emily\emily.exe"), 1),
            [Path::new(r"C:\Emily\onnxruntime.dll")]
        );
        // A test program also looks a few folders up, where the build put the DLL.
        let c = runtime_candidates(Path::new(r"C:\t\debug\build\j\h\out\x.exe"), 5);
        assert_eq!(c[0], Path::new(r"C:\t\debug\build\j\h\out\onnxruntime.dll"));
        assert_eq!(c[4], Path::new(r"C:\t\debug\onnxruntime.dll"));
    }
}
