//! The transcribe.cpp 0.6 engine (MIT, github.com/handy-computer/transcribe.cpp),
//! which runs the Cohere models.
//!
//! It is a prebuilt C library (`transcribe.dll` plus `ggml*.dll`) LOADED AT RUN
//! TIME, never linked: a missing or wrong library only marks its models
//! unavailable, it never stops the sidecar, which owns every terminal session.
//! Windows only; elsewhere the engine reports unavailable.
//!
//! Struct layouts are the 0.6.0 binding's `_generated.js`. Each params struct is a
//! zeroed, 8-aligned buffer of `transcribe_abi_struct_size(id)` bytes filled by its
//! `*_init`, then ONLY the fields named below are written.

use super::engine::{Backend, Model, Segment};
use std::ffi::{c_char, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

const DLL: &str = "transcribe.dll";
const DIR_ENV: &str = "PLEXAR_TRANSCRIBE_DLL_DIR";

const TRANSCRIBE_OK: i32 = 0;
const TRANSCRIBE_ERR_BACKEND: i32 = 8;
const TRANSCRIBE_ABI_MODEL_LOAD_PARAMS: i32 = 0;
const TRANSCRIBE_ABI_SESSION_PARAMS: i32 = 1;
const TRANSCRIBE_ABI_RUN_PARAMS: i32 = 2;
const TRANSCRIBE_BACKEND_AUTO: i32 = 0;
const TRANSCRIBE_BACKEND_CPU: i32 = 1;
const TRANSCRIBE_FEATURE_CONTEXT_PROMPT: i32 = 8;

// transcribe_model_load_params.backend (int)
const LOAD_BACKEND: usize = 8;
// transcribe_run_params.language and .prompt (char *)
const RUN_LANGUAGE: usize = 32;
const RUN_PROMPT: usize = 88;
/// Smallest size each struct must report for the fields above to exist.
const MIN_SIZES: [usize; 3] = [LOAD_BACKEND + 4, 8, RUN_PROMPT + 8];

type Handle = *mut c_void;

struct Lib {
    version: String,
    dir: CString,
    sizes: [usize; 3],
    status_string: unsafe extern "C" fn(i32) -> *const c_char,
    init_backends: unsafe extern "C" fn(*const c_char) -> i32,
    init_backends_default: unsafe extern "C" fn() -> i32,
    device_count: unsafe extern "C" fn() -> i32,
    model_load_params_init: unsafe extern "C" fn(*mut c_void),
    model_load_file: unsafe extern "C" fn(*const c_char, *const c_void, *mut Handle) -> i32,
    model_free: unsafe extern "C" fn(Handle),
    model_supports: unsafe extern "C" fn(Handle, i32) -> bool,
    session_params_init: unsafe extern "C" fn(*mut c_void),
    session_init: unsafe extern "C" fn(Handle, *const c_void, *mut Handle) -> i32,
    session_free: unsafe extern "C" fn(Handle),
    run_params_init: unsafe extern "C" fn(*mut c_void),
    run: unsafe extern "C" fn(Handle, *const f32, i32, *const c_void) -> i32,
    full_text: unsafe extern "C" fn(Handle) -> *const c_char,
    /// Backend init is once per process: the library says a failure is not retryable.
    backends: OnceLock<Result<(), String>>,
}

/// Copy a library-owned C string (never freed here).
fn copy_str(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: the library returns NUL-terminated strings it keeps alive.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

macro_rules! sym {
    ($h:expr, $name:literal) => {{
        let p = super::engine::symbol($h, $name);
        if p.is_null() {
            return Err(format!("{DLL} has no {}; it is not transcribe.cpp 0.6.", $name.to_string_lossy()));
        }
        // SAFETY: the field's type is the binding's ffi.js declaration of this export.
        unsafe { as_fn(p) }
    }};
}

/// SAFETY: `F` must be the export's real signature, as an `extern "C" fn` pointer.
unsafe fn as_fn<F: Copy>(p: *const c_void) -> F {
    assert_eq!(std::mem::size_of::<F>(), std::mem::size_of::<*const c_void>());
    std::mem::transmute_copy(&p)
}

fn load(dir: &Path) -> Result<Lib, String> {
    if !cfg!(windows) {
        return Err("The speech engine for the Cohere models (transcribe.cpp) is only available on Windows.".to_string());
    }
    let dll = dir.join(DLL);
    if !dll.is_file() {
        return Err(format!("The speech engine for the Cohere models (transcribe.cpp) is not installed: {} was not found.", dll.display()));
    }
    // transcribe.dll imports ggml.dll and friends from its own folder.
    super::engine::add_dll_dir(dir);
    let h = super::engine::load_library(&dll).map_err(|e| format!("{DLL} could not be loaded: {e}"))?;
    let version_fn: unsafe extern "C" fn() -> *const c_char = sym!(h, c"transcribe_version");
    // SAFETY: no arguments; returns a static string.
    let version = copy_str(unsafe { version_fn() });
    if !version.starts_with("0.6.") {
        return Err(format!("transcribe.cpp {version} is installed, but this build needs 0.6."));
    }
    let abi_size: unsafe extern "C" fn(i32) -> usize = sym!(h, c"transcribe_abi_struct_size");
    let ids = [TRANSCRIBE_ABI_MODEL_LOAD_PARAMS, TRANSCRIBE_ABI_SESSION_PARAMS, TRANSCRIBE_ABI_RUN_PARAMS];
    // SAFETY: plain integer in, size out.
    let sizes = ids.map(|id| unsafe { abi_size(id) });
    if sizes.iter().zip(MIN_SIZES).any(|(have, need)| *have < need) {
        return Err(format!("transcribe.cpp {version} reports struct sizes {sizes:?}, which do not match the 0.6 layout."));
    }
    Ok(Lib {
        version,
        dir: CString::new(dir.to_string_lossy().into_owned()).map_err(|_| "the engine folder path contains a NUL".to_string())?,
        sizes,
        status_string: sym!(h, c"transcribe_status_string"),
        init_backends: sym!(h, c"transcribe_init_backends"),
        init_backends_default: sym!(h, c"transcribe_init_backends_default"),
        device_count: sym!(h, c"transcribe_device_count"),
        model_load_params_init: sym!(h, c"transcribe_model_load_params_init"),
        model_load_file: sym!(h, c"transcribe_model_load_file"),
        model_free: sym!(h, c"transcribe_model_free"),
        model_supports: sym!(h, c"transcribe_model_supports"),
        session_params_init: sym!(h, c"transcribe_session_params_init"),
        session_init: sym!(h, c"transcribe_session_init"),
        session_free: sym!(h, c"transcribe_session_free"),
        run_params_init: sym!(h, c"transcribe_run_params_init"),
        run: sym!(h, c"transcribe_run"),
        full_text: sym!(h, c"transcribe_full_text"),
        backends: OnceLock::new(),
    })
}

impl Lib {
    fn status(&self, st: i32) -> String {
        // SAFETY: any int is accepted; returns a static string.
        format!("{} (status {st})", copy_str(unsafe { (self.status_string)(st) }))
    }

    /// The binding's order: the shipped folder first, then the compiled-in default;
    /// zero devices after an OK init is still a failure.
    fn ready(&self) -> Result<(), String> {
        self.backends
            .get_or_init(|| {
                // SAFETY: a NUL-terminated folder path; the rest take no arguments.
                let mut st = unsafe { (self.init_backends)(self.dir.as_ptr()) };
                if st != TRANSCRIBE_OK {
                    st = unsafe { (self.init_backends_default)() };
                }
                if st == TRANSCRIBE_OK && unsafe { (self.device_count)() } <= 0 {
                    st = TRANSCRIBE_ERR_BACKEND;
                }
                if st == TRANSCRIBE_OK {
                    tracing::info!(target: "studio.dictation", "transcribe.cpp {} backends ready", self.version);
                    Ok(())
                } else {
                    Err(format!("transcribe.cpp found no usable compute device: {}", self.status(st)))
                }
            })
            .clone()
    }
}

/// A zeroed, 8-aligned params buffer, filled with the library's defaults.
struct Params(Vec<u64>);

impl Params {
    fn new(size: usize, init: unsafe extern "C" fn(*mut c_void)) -> Params {
        let mut buf = vec![0u64; size.div_ceil(8)];
        // SAFETY: the buffer is the size the library reported for this struct.
        unsafe { init(buf.as_mut_ptr().cast()) };
        Params(buf)
    }
    fn write<T: Copy>(&mut self, offset: usize, value: T) {
        assert!(offset + std::mem::size_of::<T>() <= self.0.len() * 8, "field outside the struct");
        // SAFETY: bounds checked above; the offsets are naturally aligned in the C layout.
        unsafe { self.0.as_mut_ptr().cast::<u8>().add(offset).cast::<T>().write_unaligned(value) }
    }
    fn ptr(&self) -> *const c_void {
        self.0.as_ptr().cast()
    }
}

pub struct TranscribeBackend {
    dir: Option<PathBuf>,
    lib: OnceLock<Result<Arc<Lib>, String>>,
}

impl TranscribeBackend {
    /// `dir` holds `transcribe.dll`; `None` means it was not found anywhere.
    pub fn new(dir: Option<PathBuf>) -> TranscribeBackend {
        TranscribeBackend { dir, lib: OnceLock::new() }
    }

    fn lib(&self) -> Result<Arc<Lib>, String> {
        self.lib
            .get_or_init(|| match &self.dir {
                Some(d) => load(d).map(Arc::new),
                None => Err("The speech engine for the Cohere models (transcribe.cpp) is not installed.".to_string()),
            })
            .clone()
    }
}

/// `PLEXAR_TRANSCRIBE_DLL_DIR`, then `<exe dir>/transcribe`: the first that holds
/// the DLL wins. With neither, the exe folder (so the error names where it belongs).
pub fn default_dir() -> Option<PathBuf> {
    let env = std::env::var_os(DIR_ENV).map(PathBuf::from);
    let beside_exe = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("transcribe")));
    let candidates: Vec<PathBuf> = env.into_iter().chain(beside_exe.clone()).collect();
    candidates.into_iter().find(|d| d.join(DLL).is_file()).or(beside_exe)
}

pub fn default_backend() -> Arc<dyn Backend> {
    Arc::new(TranscribeBackend::new(default_dir()))
}

impl Backend for TranscribeBackend {
    fn available(&self) -> bool {
        self.lib().is_ok()
    }

    fn unavailable_error(&self) -> String {
        self.lib().err().unwrap_or_default()
    }

    /// `device` "cpu" forces the CPU backend; anything else lets the library pick
    /// (Vulkan when a GPU works, else the CPU). `compute` is unused.
    fn build_model(&self, weights: &Path, device: &str, _compute: &str) -> Result<Box<dyn Model>, String> {
        let lib = self.lib()?;
        lib.ready()?;
        let path = CString::new(weights.to_str().ok_or_else(|| "model path is not valid UTF-8".to_string())?).map_err(|_| "model path contains a NUL".to_string())?;
        let mut p = Params::new(lib.sizes[0], lib.model_load_params_init);
        p.write::<i32>(LOAD_BACKEND, if device == "cpu" { TRANSCRIBE_BACKEND_CPU } else { TRANSCRIBE_BACKEND_AUTO });
        let mut model: Handle = std::ptr::null_mut();
        // SAFETY: NUL-terminated path, a params buffer from its init, an out handle.
        let st = unsafe { (lib.model_load_file)(path.as_ptr(), p.ptr(), &mut model) };
        if st != TRANSCRIBE_OK || model.is_null() {
            if !model.is_null() {
                // SAFETY: a handle the library just returned.
                unsafe { (lib.model_free)(model) };
            }
            return Err(format!("transcribe.cpp could not load the model: {}", lib.status(st)));
        }
        // From here on, Drop frees whatever was created.
        // SAFETY: a live model handle.
        let prompt_ok = unsafe { (lib.model_supports)(model, TRANSCRIBE_FEATURE_CONTEXT_PROMPT) };
        let mut m = TranscribeModel { lib: lib.clone(), model, session: std::ptr::null_mut(), prompt_ok };
        let sp = Params::new(lib.sizes[1], lib.session_params_init);
        // SAFETY: a live model handle, a params buffer from its init, an out handle.
        let st = unsafe { (lib.session_init)(m.model, sp.ptr(), &mut m.session) };
        if st != TRANSCRIBE_OK || m.session.is_null() {
            return Err(format!("transcribe.cpp could not open a session: {}", lib.status(st)));
        }
        Ok(Box::new(m))
    }

    fn cuda_count(&self) -> usize {
        0
    }

    fn gpu_compiled(&self) -> bool {
        false
    }
}

struct TranscribeModel {
    lib: Arc<Lib>,
    model: Handle,
    session: Handle,
    /// Whether this model family takes a context prompt (the vocabulary hint).
    prompt_ok: bool,
}

impl Drop for TranscribeModel {
    fn drop(&mut self) {
        // SAFETY: handles from the library, freed once, session before its model.
        unsafe {
            if !self.session.is_null() {
                (self.lib.session_free)(self.session);
            }
            (self.lib.model_free)(self.model);
        }
    }
}

impl Model for TranscribeModel {
    fn transcribe(&mut self, samples: &[f32], language: Option<&str>, vocabulary: Option<&str>) -> Result<Vec<Segment>, String> {
        let n = i32::try_from(samples.len()).map_err(|_| "the audio is too long".to_string())?;
        let cstring = |s: &str| CString::new(s).map_err(|_| "a setting contains a NUL".to_string());
        let language = language.map(cstring).transpose()?;
        let prompt = vocabulary.filter(|v| self.prompt_ok && !v.is_empty()).map(cstring).transpose()?;
        let mut p = Params::new(self.lib.sizes[2], self.lib.run_params_init);
        // The CStrings outlive the run call below; the library copies what it keeps.
        if let Some(l) = &language {
            p.write::<*const c_char>(RUN_LANGUAGE, l.as_ptr());
        }
        if let Some(v) = &prompt {
            p.write::<*const c_char>(RUN_PROMPT, v.as_ptr());
        }
        // SAFETY: a live session, `n` samples of 16 kHz mono f32, a params buffer.
        let st = unsafe { (self.lib.run)(self.session, samples.as_ptr(), n, p.ptr()) };
        if st != TRANSCRIBE_OK {
            return Err(format!("transcribe.cpp could not transcribe: {}", self.lib.status(st)));
        }
        // SAFETY: a live session after a successful run.
        let text = copy_str(unsafe { (self.lib.full_text)(self.session) });
        // No per-segment confidence here: 0.0 passes the no-speech filter in mod.rs.
        Ok(vec![Segment { text, no_speech_prob: 0.0, avg_logprob: 0.0 }])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Loads the REAL library and model. Opt-in:
    /// `PLEXAR_TRANSCRIBE_DLL_DIR=... PLEXAR_TRANSCRIBE_MODEL=...gguf
    ///  cargo test -p studio-server --lib real_transcribe_engine_loads_and_runs -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_transcribe_engine_loads_and_runs() {
        // ggml Vulkan init overflows small stacks on Windows, as on the engine thread.
        std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(|| {
                let dir = PathBuf::from(std::env::var(DIR_ENV).expect("PLEXAR_TRANSCRIBE_DLL_DIR"));
                let model = std::env::var("PLEXAR_TRANSCRIBE_MODEL").expect("PLEXAR_TRANSCRIBE_MODEL");
                let be = TranscribeBackend::new(Some(dir));
                let lib = be.lib().expect("load transcribe.dll");
                println!("transcribe.cpp {}", lib.version);
                let mut m = be.build_model(Path::new(&model), "cpu", "").expect("load the model");
                let silence = vec![0.0f32; 32000];
                let tone: Vec<f32> = (0..32000).map(|i| 0.3 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 16000.0).sin()).collect();
                for (name, samples) in [("silence", &silence), ("tone", &tone)] {
                    let segs = m.transcribe(samples, Some("en"), None).unwrap_or_else(|e| panic!("{name}: {e}"));
                    println!("{name}: {:?}", segs.iter().map(|s| s.text.as_str()).collect::<Vec<_>>());
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
