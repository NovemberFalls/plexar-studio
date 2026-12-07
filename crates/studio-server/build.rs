//! Link rules for the GPU dictation build.
//!
//! With the `cuda` feature the sidecar imports three NVIDIA DLLs. A plain import is
//! resolved by Windows BEFORE `main`: a missing DLL is a system error box and the
//! sidecar, which owns every session, never starts (3.0.3 shipped exactly that).
//!
//! - `cudart64_12.dll` (~0.5 MB) stays a normal import and is BUNDLED beside the
//!   exe by the installer scripts: whisper.cpp asks it for the device count while
//!   it registers its backends, on the processor path too.
//! - `cublas64_12.dll` (~560 MB with its companion) is DELAY-loaded: it is only
//!   touched when a model is built on a card, and by then `dictation` has loaded it
//!   from the downloaded runtime folder. A machine without it runs on the processor.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let cuda = std::env::var_os("CARGO_FEATURE_CUDA").is_some();
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").map(|e| e == "msvc").unwrap_or(false);
    if cuda && msvc {
        println!("cargo:rustc-link-arg=/DELAYLOAD:cublas64_12.dll");
        // The NVIDIA DRIVER's own DLL: absent on a machine with no NVIDIA card,
        // where cudart reports zero devices and nothing calls into it.
        println!("cargo:rustc-link-arg=/DELAYLOAD:nvcuda.dll");
        println!("cargo:rustc-link-lib=dylib=delayimp");
    }
}
