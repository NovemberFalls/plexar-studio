//! The speech engine seam, and the whisper.cpp implementation behind a cargo
//! feature.
//!
//! `Backend` / `Model` mirror the Python `_build_model` / `_cuda_count` /
//! `_preflight_cuda` seams so `dictation::Dictation` can be tested with fakes and
//! the heavy engine is touched ONLY on the single worker thread.
//!
//! Cargo features (declared in `studio-server/Cargo.toml` by the integrator, see
//! the wiring notes):
//!
//! * `whisper` -- links `whisper-rs` (whisper.cpp), CPU. Needs `cmake` and
//!   `libclang` at build time. Off by default: CI and tests never need either.
//! * `cuda` -- implies `whisper`, builds whisper.cpp with CUDA. The engine still
//!   refuses to TRY the GPU until the downloaded runtime folder is complete and
//!   every DLL in it test-loads (`Backend::preflight_cuda`).

use std::path::Path;
use std::sync::Arc;

/// One decoded segment.
#[derive(Debug, Clone)]
pub struct Segment {
    pub text: String,
    pub no_speech_prob: f32,
    pub avg_logprob: f32,
}

/// A loaded model. Created and used on the engine thread only.
pub trait Model {
    /// `language = None` means detect. `vocabulary` is a hint prompt.
    fn transcribe(&mut self, samples: &[f32], language: Option<&str>, vocabulary: Option<&str>) -> Result<Vec<Segment>, String>;
}

pub trait Backend: Send + Sync {
    /// Whether an engine is compiled into this build.
    fn available(&self) -> bool;
    /// Text shown when it is not.
    fn unavailable_error(&self) -> String {
        "The speech engine (whisper.cpp) is not available in this build.".to_string()
    }
    /// `device` is `"cpu"`, `"cuda"` (the driver's first device) or `"cuda:<n>"`
    /// for one named card; `compute` is one of the types below.
    fn build_model(&self, weights: &Path, device: &str, compute: &str) -> Result<Box<dyn Model>, String>;
    /// NVIDIA devices the driver reports (0 when there is no driver).
    fn cuda_count(&self) -> usize;
    /// Each NVIDIA device's name, in driver order. Empty when there is no driver.
    /// The index into this list is the index `build_model` takes as "cuda:<n>".
    fn cuda_device_names(&self) -> Vec<String> {
        (0..self.cuda_count()).map(|i| format!("GPU {i}")).collect()
    }
    /// Whether this build can run on the GPU at all. When false, every device
    /// setting runs on the CPU: a "gpu" setting saved by a GPU build (or the 2.x
    /// app) must not make every dictation fail.
    fn gpu_compiled(&self) -> bool {
        true
    }
    /// Compute types tried in order on the GPU.
    fn gpu_compute_types(&self) -> Vec<&'static str> {
        vec!["float16", "int8_float32", "float32"]
    }
    fn cpu_compute_type(&self) -> &'static str {
        "int8"
    }
    /// Load every DLL in the GPU runtime folder; an error text or None. CUDA is
    /// only attempted after each library is proven loadable here, because a
    /// missing CUDA library can abort the whole process, and this process owns
    /// every terminal session.
    fn preflight_cuda(&self, folder: &Path) -> Option<String> {
        preflight_dlls(folder)
    }
    /// Make the downloaded NVIDIA libraries loadable, once per process.
    fn add_cuda_dlls(&self, folder: &Path) {
        add_dll_dir(folder)
    }
}

/// The default backend of this build.
pub fn default_backend() -> Arc<dyn Backend> {
    #[cfg(feature = "whisper")]
    {
        Arc::new(whisper::WhisperBackend)
    }
    #[cfg(not(feature = "whisper"))]
    {
        Arc::new(NoEngine)
    }
}

/// No engine compiled in: dictation reports `engine_unavailable` honestly.
pub struct NoEngine;

impl Backend for NoEngine {
    fn available(&self) -> bool {
        false
    }
    fn build_model(&self, _w: &Path, _d: &str, _c: &str) -> Result<Box<dyn Model>, String> {
        Err(self.unavailable_error())
    }
    fn cuda_count(&self) -> usize {
        0
    }
}

// ------------------------------------------------------------------ windows

#[cfg(windows)]
mod sys {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(name: *const u16) -> isize;
        fn GetProcAddress(module: isize, name: *const std::ffi::c_char) -> *const std::ffi::c_void;
        fn SetDllDirectoryW(path: *const u16) -> i32;
        fn AddDllDirectory(path: *const u16) -> *const std::ffi::c_void;
    }

    fn wide(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
    }

    pub fn load(path: &Path) -> Result<isize, String> {
        let w = wide(path);
        // SAFETY: NUL-terminated wide string; the module stays loaded on purpose.
        let h = unsafe { LoadLibraryW(w.as_ptr()) };
        if h == 0 {
            Err(std::io::Error::last_os_error().to_string())
        } else {
            Ok(h)
        }
    }

    pub fn symbol(module: isize, name: &std::ffi::CStr) -> *const std::ffi::c_void {
        // SAFETY: a module handle from `load` and a NUL-terminated name.
        unsafe { GetProcAddress(module, name.as_ptr()) }
    }

    pub fn add_dir(folder: &Path) {
        let w = wide(folder);
        // SAFETY: NUL-terminated wide string.
        unsafe {
            AddDllDirectory(w.as_ptr());
            SetDllDirectoryW(w.as_ptr());
        }
        let cur = std::env::var_os("PATH").unwrap_or_default();
        let mut parts = vec![folder.to_path_buf()];
        parts.extend(std::env::split_paths(&cur));
        if let Ok(joined) = std::env::join_paths(parts) {
            std::env::set_var("PATH", joined);
        }
    }

    /// Devices the NVIDIA driver reports, via the driver API (`nvcuda.dll`), so no
    /// CUDA toolkit is needed to ask. 0 when the driver is absent.
    /// Each device's name, in driver order, via the same driver API.
    pub fn nvidia_device_names() -> Vec<String> {
        let name: Vec<u16> = "nvcuda.dll".encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: LoadLibrary/GetProcAddress of documented driver entry points; the
        // name buffer is sized by us and NUL-terminated by the driver.
        unsafe {
            let h = LoadLibraryW(name.as_ptr());
            if h == 0 {
                return Vec::new();
            }
            let (init, get, get_name) = (
                GetProcAddress(h, c"cuInit".as_ptr()),
                GetProcAddress(h, c"cuDeviceGet".as_ptr()),
                GetProcAddress(h, c"cuDeviceGetName".as_ptr()),
            );
            if init.is_null() || get.is_null() || get_name.is_null() {
                return Vec::new();
            }
            let init: extern "system" fn(u32) -> i32 = std::mem::transmute(init);
            let get: extern "system" fn(*mut i32, i32) -> i32 = std::mem::transmute(get);
            let get_name: extern "system" fn(*mut u8, i32, i32) -> i32 = std::mem::transmute(get_name);
            if init(0) != 0 {
                return Vec::new();
            }
            let mut out = Vec::new();
            for i in 0..nvidia_devices() as i32 {
                let mut dev = 0i32;
                if get(&mut dev, i) != 0 {
                    break;
                }
                let mut buf = [0u8; 128];
                if get_name(buf.as_mut_ptr(), buf.len() as i32 - 1, dev) != 0 {
                    break;
                }
                let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
                out.push(String::from_utf8_lossy(&buf[..end]).into_owned());
            }
            out
        }
    }

    pub fn nvidia_devices() -> usize {
        let name: Vec<u16> = "nvcuda.dll".encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: standard LoadLibrary/GetProcAddress of two documented driver entry points.
        unsafe {
            let h = LoadLibraryW(name.as_ptr());
            if h == 0 {
                return 0;
            }
            let init = GetProcAddress(h, c"cuInit".as_ptr());
            let count = GetProcAddress(h, c"cuDeviceGetCount".as_ptr());
            if init.is_null() || count.is_null() {
                return 0;
            }
            let init: extern "system" fn(u32) -> i32 = std::mem::transmute(init);
            let count: extern "system" fn(*mut i32) -> i32 = std::mem::transmute(count);
            if init(0) != 0 {
                return 0;
            }
            let mut n = 0i32;
            if count(&mut n) != 0 {
                return 0;
            }
            n.max(0) as usize
        }
    }
}

#[cfg(not(windows))]
mod sys {
    use std::path::Path;
    pub fn load(_p: &Path) -> Result<isize, String> {
        Ok(0)
    }
    pub fn symbol(_m: isize, _n: &std::ffi::CStr) -> *const std::ffi::c_void {
        std::ptr::null()
    }
    pub fn add_dir(_f: &Path) {}
    pub fn nvidia_device_names() -> Vec<String> {
        Vec::new()
    }
    pub fn nvidia_devices() -> usize {
        0
    }
}

/// Windows: LoadLibrary every `*.dll` in `folder`; elsewhere nothing to prove.
pub fn preflight_dlls(folder: &Path) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let mut dlls: Vec<_> = std::fs::read_dir(folder)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().map(|x| x.eq_ignore_ascii_case("dll")).unwrap_or(false))
        .collect();
    dlls.sort();
    for dll in dlls {
        if let Err(e) = sys::load(&dll) {
            return Some(format!("{} could not be loaded: {e}", dll.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
        }
    }
    None
}

pub fn add_dll_dir(folder: &Path) {
    sys::add_dir(folder)
}

/// Load a DLL and keep it loaded for the life of the process; its module handle.
pub fn load_library(path: &Path) -> Result<isize, String> {
    sys::load(path)
}

/// An exported symbol of a module from [`load_library`], or null.
pub fn symbol(module: isize, name: &std::ffi::CStr) -> *const std::ffi::c_void {
    sys::symbol(module, name)
}

pub fn nvidia_device_count() -> usize {
    sys::nvidia_devices()
}

pub fn nvidia_device_names() -> Vec<String> {
    sys::nvidia_device_names()
}

// ------------------------------------------------------------------ whisper.cpp

#[cfg(feature = "whisper")]
pub mod whisper {
    use super::{Backend, Model, Segment};
    use std::path::Path;
    use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

    pub struct WhisperBackend;

    /// whisper.cpp spin-waits at its thread barriers, so more threads than the
    /// machine has free cores collapses (measured here: a 7 s clip on 32 threads
    /// under load burned 4500 CPU-seconds without finishing). Cap the default.
    pub fn default_threads(logical_cpus: usize) -> i32 {
        (logical_cpus / 2).clamp(2, 8) as i32
    }

    struct WhisperModel {
        ctx: WhisperContext,
        threads: i32,
    }

    impl Backend for WhisperBackend {
        fn available(&self) -> bool {
            true
        }

        fn build_model(&self, weights: &Path, device: &str, _compute: &str) -> Result<Box<dyn Model>, String> {
            let want_gpu = device == "cuda" || device.starts_with("cuda:");
            if want_gpu && !cfg!(feature = "cuda") {
                return Err("This build of Plexar Studio Rust has no GPU support compiled in.".to_string());
            }
            let mut params = WhisperContextParameters::default();
            params.use_gpu(want_gpu);
            // "cuda:1" means the SECOND card the driver reports. A machine with two
            // cards must not silently get whichever one happens to be index 0.
            if let Some(index) = device.strip_prefix("cuda:").and_then(|n| n.parse::<i32>().ok()) {
                params.gpu_device(index);
            }
            let path = weights.to_str().ok_or_else(|| "model path is not valid UTF-8".to_string())?;
            let ctx = WhisperContext::new_with_params(path, params).map_err(|e| e.to_string())?;
            let threads = std::env::var("PLEXAR_WHISPER_THREADS")
                .ok()
                .and_then(|v| v.parse::<i32>().ok())
                .filter(|n| *n > 0)
                .unwrap_or_else(|| default_threads(std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4)));
            Ok(Box::new(WhisperModel { ctx, threads }))
        }

        fn cuda_count(&self) -> usize {
            super::nvidia_device_count()
        }

        fn cuda_device_names(&self) -> Vec<String> {
            super::nvidia_device_names()
        }

        fn gpu_compiled(&self) -> bool {
            cfg!(feature = "cuda")
        }

        fn gpu_compute_types(&self) -> Vec<&'static str> {
            // whisper.cpp has no compute-type choice; the model file fixes it.
            vec!["f16"]
        }

        fn cpu_compute_type(&self) -> &'static str {
            "f16"
        }
    }

    impl Model for WhisperModel {
        fn transcribe(&mut self, samples: &[f32], language: Option<&str>, vocabulary: Option<&str>) -> Result<Vec<Segment>, String> {
            let mut state = self.ctx.create_state().map_err(|e| e.to_string())?;
            let mut params = FullParams::new(SamplingStrategy::BeamSearch { beam_size: 5, patience: -1.0 });
            params.set_language(language);
            params.set_n_threads(self.threads);
            params.set_print_special(false);
            params.set_print_progress(false);
            params.set_print_realtime(false);
            params.set_print_timestamps(false);
            // condition_on_previous_text=False in the Python.
            params.set_no_context(true);
            if let Some(v) = vocabulary {
                if !v.is_empty() {
                    params.set_initial_prompt(v);
                }
            }
            state.full(params, samples).map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for seg in state.as_iter() {
                let text = seg.to_str_lossy().map_err(|e| e.to_string())?.into_owned();
                let n = seg.n_tokens();
                let mut sum = 0.0f32;
                let mut cnt = 0;
                for i in 0..n {
                    if let Some(t) = seg.get_token(i) {
                        let p = t.token_probability();
                        if p > 0.0 {
                            sum += p.ln();
                            cnt += 1;
                        }
                    }
                }
                out.push(Segment {
                    text,
                    no_speech_prob: seg.no_speech_probability(),
                    avg_logprob: if cnt > 0 { sum / cnt as f32 } else { 0.0 },
                });
            }
            Ok(out)
        }
    }
}
