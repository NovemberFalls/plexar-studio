//! Port of `web/dictation.py`: local dictation, raw PCM in, text out, on this
//! machine only.
//!
//! Audio is held in memory for the length of one request and NEVER written to
//! disk. Transcript text is NEVER logged (only audio seconds, wall seconds,
//! device, model). The engine (whisper.cpp through `whisper-rs`, behind the
//! `whisper` cargo feature; see `engine`) is touched ONLY on the single worker
//! thread, so a model load or a transcription never overlaps another and
//! requests queue behind each other. The model unloads after 600 s idle.
//!
//! The Cohere models run on a second engine, transcribe.cpp (see `transcribe`),
//! chosen per model by the catalogue's `engine` marker. Only one model is held
//! at a time, so switching engines unloads the other one.
//!
//! WIRING: `dictation::router(Arc::new(DictationApi::standard(data_dir, settings_fn)))`
//! where `settings_fn` returns the settings JSON (`SettingsStore::read`). The
//! router is already wrapped in `api_guard::origin_guard_mw`.

pub mod download;
pub mod engine;
pub mod transcribe;

use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Path as UrlPath, Query, Request, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::api_guard;
use download::{Downloader, Downloads, ENGINE_TRANSCRIBE, TARGET_GPU};
use engine::{Backend, Model};

/// Twenty minutes of 16 kHz 16-bit mono is 38.4 MB; the page stops recording there.
pub const MAX_BODY_BYTES: usize = 48 * 1024 * 1024;
const MIN_RATE: i64 = 8000;
const MAX_RATE: i64 = 48000;
const DEFAULT_RATE: &str = "16000";
const TARGET_RATE: u32 = 16000;
const MIN_SECONDS: f64 = 0.3;
const SILENCE_PEAK: f32 = 0.01;
pub const IDLE_UNLOAD_S: f64 = 600.0;
const STATUS_DETECT_WAIT: Duration = Duration::from_millis(250);
const NO_GPU_LIBS: &str = "The GPU libraries are not downloaded. Download them in Settings > Dictation.";
const ENGINE_MISSING: &str = "The speech engine is not installed in this build.";
/// ggml's Vulkan init overflows small thread stacks on Windows.
const ENGINE_STACK: usize = 8 * 1024 * 1024;

pub type SettingsFn = Arc<dyn Fn() -> Value + Send + Sync>;

type GpuSig = (String, Option<String>);

#[derive(Debug, Clone, PartialEq)]
struct LoadedInfo {
    model: String,
    device: String,
    compute_type: String,
}

#[derive(Default)]
struct Shared {
    loaded: Option<LoadedInfo>,
    last: Option<Value>,
    gpu_detected: Option<bool>,
    gpu_error: Option<String>,
    /// The (device, runtime) state the GPU last failed under.
    gpu_failed_sig: Option<GpuSig>,
}

/// The GPU was required (device "gpu") and could not run, or a plain failure.
#[derive(Debug)]
enum RunErr {
    GpuFailed(String),
    Failed(String),
}

struct RunReq {
    pcm: Vec<u8>,
    rate: u32,
    model_id: String,
    device_setting: String,
    language: String,
    vocabulary: String,
}

enum Task {
    Run(RunReq, tokio::sync::oneshot::Sender<Result<Value, RunErr>>),
    Unload { model_id: Option<String>, gpu_only: bool },
    DetectGpu(tokio::sync::watch::Sender<bool>),
    /// Test barrier: replies once every earlier task has run.
    Barrier(mpsc::Sender<()>),
}

/// The engine state, owned by the worker thread.
struct Worker {
    dl: Arc<dyn Downloader>,
    backend: Arc<dyn Backend>,
    /// The transcribe.cpp engine, for models marked `engine: "transcribe"`.
    tbackend: Arc<dyn Backend>,
    shared: Arc<Mutex<Shared>>,
    model: Option<Box<dyn Model>>,
    loaded_key: Option<(String, String, GpuSig)>,
    preflight_cache: HashMap<String, Option<String>>,
    dll_dir_added: bool,
    last_used: Instant,
}

fn gpu_sig(dl: &dyn Downloader, device: &str) -> GpuSig {
    (device.to_string(), dl.cuda_dir().map(|p| p.to_string_lossy().into_owned()))
}

/// Whether the catalogue marks this model for transcribe.cpp (else whisper.cpp).
fn uses_transcribe(dl: &dyn Downloader, model_id: &str) -> bool {
    dl.catalogue().iter().any(|m| m["id"] == model_id && m["engine"] == ENGINE_TRANSCRIBE)
}

impl Worker {
    fn add_cuda_dlls(&mut self) {
        if self.dll_dir_added {
            return;
        }
        if let Some(folder) = self.dl.cuda_dir() {
            self.backend.add_cuda_dlls(&folder);
            self.dll_dir_added = true;
        }
    }

    fn preflight_once(&mut self, folder: &std::path::Path) -> Option<String> {
        let key = folder.to_string_lossy().into_owned();
        if !self.preflight_cache.contains_key(&key) {
            self.add_cuda_dlls();
            let r = self.backend.preflight_cuda(folder);
            self.preflight_cache.insert(key.clone(), r);
        }
        self.preflight_cache[&key].clone()
    }

    fn unload_locked(&mut self) {
        self.model = None;
        self.loaded_key = None;
        self.shared.lock().unwrap().loaded = None;
    }

    fn record_gpu_failure(&self, message: &str) {
        let sig = gpu_sig(self.dl.as_ref(), "auto");
        let mut s = self.shared.lock().unwrap();
        s.gpu_error = Some(message.to_string());
        s.gpu_failed_sig = Some(sig);
    }

    fn load_gpu(&mut self, path: &std::path::Path, card: Option<usize>) -> Result<(Box<dyn Model>, &'static str, String), RunErr> {
        self.add_cuda_dlls();
        let device = match card {
            Some(n) => format!("cuda:{n}"),
            None => "cuda".to_string(),
        };
        let mut last_err = String::new();
        for compute in self.backend.gpu_compute_types() {
            match self.backend.build_model(path, &device, compute) {
                Ok(m) => return Ok((m, "gpu", compute.to_string())),
                Err(e) => {
                    tracing::info!(target: "studio.dictation", "GPU load with {compute} failed: {e}");
                    last_err = e;
                }
            }
        }
        Err(RunErr::GpuFailed(if last_err.is_empty() { "the GPU could not load the model".into() } else { last_err }))
    }

    fn load_cpu(&self, path: &std::path::Path) -> Result<(Box<dyn Model>, &'static str, String), RunErr> {
        let compute = self.backend.cpu_compute_type();
        self.backend.build_model(path, "cpu", compute).map(|m| (m, "cpu", compute.to_string())).map_err(RunErr::Failed)
    }

    /// transcribe.cpp picks Vulkan or the CPU itself: no CUDA runtime, preflight or
    /// card count is involved. The device reported is "cpu" or "auto".
    fn ensure_transcribe(&mut self, model_id: &str, device_setting: &str) -> Result<String, RunErr> {
        let device = if device_setting == "cpu" { "cpu" } else { "auto" };
        let key = (model_id.to_string(), device.to_string(), (device.to_string(), None));
        if self.model.is_some() && self.loaded_key.as_ref() == Some(&key) {
            return Ok(device.to_string());
        }
        self.unload_locked();
        let path = self.dl.model_file(model_id).ok_or_else(|| RunErr::Failed("the selected model is not downloaded".into()))?;
        let model = self.tbackend.build_model(&path, device, "auto").map_err(RunErr::Failed)?;
        self.model = Some(model);
        self.loaded_key = Some(key);
        self.shared.lock().unwrap().loaded = Some(LoadedInfo { model: model_id.to_string(), device: device.to_string(), compute_type: "auto".into() });
        Ok(device.to_string())
    }

    /// Return the device in use for the wanted settings, loading if needed.
    fn ensure_model(&mut self, model_id: &str, device_setting: &str) -> Result<String, RunErr> {
        if uses_transcribe(self.dl.as_ref(), model_id) {
            return self.ensure_transcribe(model_id, device_setting);
        }
        // A build without GPU support runs every setting on the CPU (2026-12-06:
        // a saved "gpu" setting made every dictation fail on the CPU-only 3.0.0 build).
        let device_setting = if self.backend.gpu_compiled() { device_setting } else { "cpu" };
        // "gpu:1" names the SECOND card the driver reports; plain "gpu" means the first.
        let card = device_setting.strip_prefix("gpu:").and_then(|n| n.parse::<usize>().ok());
        // The CARD is part of the cache key: "gpu:0" and "gpu:1" are different loads.
        // Keying on the bare word "gpu" served the already-loaded card for both, so
        // picking the other card silently did nothing.
        let key = (model_id.to_string(), device_setting.to_string(), gpu_sig(self.dl.as_ref(), device_setting));
        let device_setting = if card.is_some() { "gpu" } else { device_setting };
        if self.model.is_some() && self.loaded_key.as_ref() == Some(&key) {
            let dev = self.shared.lock().unwrap().loaded.as_ref().map(|l| l.device.clone()).unwrap_or_default();
            return Ok(dev);
        }
        self.unload_locked();

        let path = self.dl.model_file(model_id).ok_or_else(|| RunErr::Failed("the selected model is not downloaded".into()))?;
        let loaded: (Box<dyn Model>, &'static str, String);
        if device_setting == "cpu" {
            loaded = self.load_cpu(&path)?;
        } else {
            let count = self.backend.cuda_count();
            self.shared.lock().unwrap().gpu_detected = Some(count > 0);
            let folder = self.dl.cuda_dir();
            if device_setting == "gpu" {
                let Some(folder) = folder else { return Err(RunErr::GpuFailed(NO_GPU_LIBS.into())) };
                if count == 0 {
                    return Err(RunErr::GpuFailed("No NVIDIA GPU was detected.".into()));
                }
                if let Some(err) = self.preflight_once(&folder) {
                    return Err(RunErr::GpuFailed(err));
                }
                loaded = self.load_gpu(&path, card)?;
            } else {
                // auto: no libraries means nothing went wrong, just no GPU use
                let sig = gpu_sig(self.dl.as_ref(), "auto");
                let failed_before = self.shared.lock().unwrap().gpu_failed_sig.as_ref() == Some(&sig);
                let mut got: Option<(Box<dyn Model>, &'static str, String)> = None;
                if let (Some(folder), true, false) = (folder, count > 0, failed_before) {
                    let attempt = match self.preflight_once(&folder) {
                        Some(err) => Err(RunErr::GpuFailed(err)),
                        None => self.load_gpu(&path, card),
                    };
                    match attempt {
                        Ok(m) => {
                            let mut s = self.shared.lock().unwrap();
                            s.gpu_error = None;
                            s.gpu_failed_sig = None;
                            got = Some(m);
                        }
                        Err(RunErr::GpuFailed(e)) => {
                            tracing::warn!(target: "studio.dictation", "GPU unavailable, using CPU: {e}");
                            self.record_gpu_failure(&e);
                        }
                        Err(other) => return Err(other),
                    }
                }
                loaded = match got {
                    Some(m) => m,
                    None => self.load_cpu(&path)?,
                };
            }
        }
        let (model, device, compute) = loaded;
        self.model = Some(model);
        self.loaded_key = Some(key);
        self.shared.lock().unwrap().loaded = Some(LoadedInfo { model: model_id.to_string(), device: device.to_string(), compute_type: compute });
        Ok(device.to_string())
    }

    fn decode(&mut self, samples: &[f32], language: &str, vocabulary: &str) -> Result<Vec<String>, String> {
        let model = self.model.as_mut().ok_or_else(|| "no model loaded".to_string())?;
        let segs = model.transcribe(samples, (!language.is_empty()).then_some(language), (!vocabulary.is_empty()).then_some(vocabulary))?;
        Ok(segs.into_iter().filter(|s| !(s.no_speech_prob > 0.6 && s.avg_logprob < -1.0)).map(|s| s.text).collect())
    }

    fn run(&mut self, req: RunReq) -> Result<Value, RunErr> {
        let started = Instant::now();
        let samples16: Vec<f32> = req.pcm.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).collect();
        let samples = resample(&samples16, req.rate);
        let audio_seconds = round2(samples.len() as f64 / TARGET_RATE as f64);

        // Whisper hallucinates words ("Thank you.") on silence, so decide before
        // the model is loaded or touched.
        if audio_seconds < MIN_SECONDS {
            return Ok(json!({"text": "", "empty": "too_short", "audio_seconds": audio_seconds}));
        }
        let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        if peak < SILENCE_PEAK {
            return Ok(json!({"text": "", "empty": "silence", "audio_seconds": audio_seconds}));
        }

        let mut device = self.ensure_model(&req.model_id, &req.device_setting)?;
        let parts = match self.decode(&samples, &req.language, &req.vocabulary) {
            Ok(p) => p,
            Err(e) => {
                // A missing CUDA library only surfaces while the segments are iterated.
                if device != "gpu" {
                    return Err(RunErr::Failed(e));
                }
                if req.device_setting != "auto" {
                    return Err(RunErr::GpuFailed(e));
                }
                tracing::warn!(target: "studio.dictation", "GPU transcription failed, retrying on CPU: {e}");
                self.record_gpu_failure(&e);
                self.unload_locked();
                device = self.ensure_model(&req.model_id, &req.device_setting)?;
                self.decode(&samples, &req.language, &req.vocabulary).map_err(RunErr::Failed)?
            }
        };
        let transcript = parts.join(" ").split_whitespace().collect::<Vec<_>>().join(" ");
        let seconds = round2(started.elapsed().as_secs_f64());
        self.shared.lock().unwrap().last =
            Some(json!({"audio_seconds": audio_seconds, "seconds": seconds, "device": device, "model": req.model_id}));
        tracing::info!(target: "studio.dictation", "transcribed {audio_seconds:.1}s of audio in {seconds:.1}s on {device} with {}", req.model_id);
        self.last_used = Instant::now();
        Ok(json!({"text": transcript, "audio_seconds": audio_seconds, "seconds": seconds, "device": device, "model": req.model_id}))
    }

    fn unload_engine(&mut self, model_id: Option<&str>, gpu_only: bool) {
        if self.model.is_none() {
            return;
        }
        {
            let s = self.shared.lock().unwrap();
            if let (Some(id), Some(l)) = (model_id, s.loaded.as_ref()) {
                if l.model != id {
                    return;
                }
            }
            if let (true, Some(l)) = (gpu_only, s.loaded.as_ref()) {
                if l.device != "gpu" {
                    return;
                }
            }
        }
        self.unload_locked();
        tracing::info!(target: "studio.dictation", "dictation model unloaded");
    }
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round_ties_even() / 100.0
}

/// numpy `interp` over a `linspace` grid, as the Python did.
fn resample(samples: &[f32], rate: u32) -> Vec<f32> {
    if rate == TARGET_RATE || samples.is_empty() {
        return samples.to_vec();
    }
    let n = samples.len();
    let new_n = ((n as f64 * TARGET_RATE as f64 / rate as f64).round_ties_even() as usize).max(1);
    let mut out = Vec::with_capacity(new_n);
    for i in 0..new_n {
        let pos = if new_n == 1 { 0.0 } else { i as f64 * (n - 1) as f64 / (new_n - 1) as f64 };
        let lo = pos.floor() as usize;
        let hi = (lo + 1).min(n - 1);
        let frac = pos - lo as f64;
        out.push((samples[lo] as f64 * (1.0 - frac) + samples[hi] as f64 * frac) as f32);
    }
    out
}

fn worker_loop(mut w: Worker, rx: mpsc::Receiver<Task>, idle_after: Duration) {
    loop {
        let wait = if w.model.is_some() { idle_after.saturating_sub(w.last_used.elapsed()) } else { Duration::from_secs(3600) };
        match rx.recv_timeout(wait) {
            Ok(Task::Run(req, reply)) => {
                let r = w.run(req);
                let _ = reply.send(r);
            }
            Ok(Task::Unload { model_id, gpu_only }) => w.unload_engine(model_id.as_deref(), gpu_only),
            Ok(Task::DetectGpu(done)) => {
                let count = w.backend.cuda_count();
                w.shared.lock().unwrap().gpu_detected = Some(count > 0);
                let _ = done.send(true);
            }
            Ok(Task::Barrier(r)) => {
                let _ = r.send(());
            }
            Err(RecvTimeoutError::Timeout) => {
                if w.model.is_some() && w.last_used.elapsed() >= idle_after {
                    w.unload_engine(None, false);
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

pub struct DictationApi {
    dl: Arc<dyn Downloader>,
    backend: Arc<dyn Backend>,
    tbackend: Arc<dyn Backend>,
    settings: SettingsFn,
    shared: Arc<Mutex<Shared>>,
    tx: Mutex<mpsc::Sender<Task>>,
    detect: Mutex<Option<tokio::sync::watch::Receiver<bool>>>,
    detect_submitted: AtomicBool,
}

impl DictationApi {
    /// The real downloader and this build's engine.
    pub fn standard(data_dir: PathBuf, settings: SettingsFn) -> DictationApi {
        DictationApi::with_engines(
            Downloads::new(&data_dir),
            engine::default_backend(),
            transcribe::default_backend(),
            settings,
            Duration::from_secs_f64(IDLE_UNLOAD_S),
        )
    }

    /// Whisper only; the transcribe.cpp engine reads as not installed.
    pub fn new(dl: Arc<dyn Downloader>, backend: Arc<dyn Backend>, settings: SettingsFn, idle_after: Duration) -> DictationApi {
        DictationApi::with_engines(dl, backend, Arc::new(transcribe::TranscribeBackend::new(None)), settings, idle_after)
    }

    pub fn with_engines(dl: Arc<dyn Downloader>, backend: Arc<dyn Backend>, tbackend: Arc<dyn Backend>, settings: SettingsFn, idle_after: Duration) -> DictationApi {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (tx, rx) = mpsc::channel();
        let (d2, b2, t2, s2) = (dl.clone(), backend.clone(), tbackend.clone(), shared.clone());
        // The Worker is built ON the engine thread: it owns a `Box<dyn Model>`,
        // which is deliberately not `Send`.
        std::thread::Builder::new()
            .name("dictation".into())
            .stack_size(ENGINE_STACK)
            .spawn(move || {
                let worker = Worker {
                    dl: d2,
                    backend: b2,
                    tbackend: t2,
                    shared: s2,
                    model: None,
                    loaded_key: None,
                    preflight_cache: HashMap::new(),
                    dll_dir_added: false,
                    last_used: Instant::now(),
                };
                worker_loop(worker, rx, idle_after)
            })
            .expect("spawn dictation worker");
        DictationApi { dl, backend, tbackend, settings, shared, tx: Mutex::new(tx), detect: Mutex::new(None), detect_submitted: AtomicBool::new(false) }
    }

    fn send(&self, t: Task) {
        let _ = self.tx.lock().unwrap().send(t);
    }

    /// Test helper: wait until the worker has drained every queued task.
    pub fn drain(&self) {
        let (r, rx) = mpsc::channel();
        self.send(Task::Barrier(r));
        let _ = rx.recv_timeout(Duration::from_secs(10));
    }

    fn cfg(&self) -> Value {
        (self.settings)().get("dictation").cloned().filter(Value::is_object).unwrap_or_else(|| json!({}))
    }

    /// Ask the driver once, on the engine thread, without making a status call wait long.
    async fn maybe_detect_gpu(&self) {
        if self.shared.lock().unwrap().gpu_detected.is_some() || !self.backend.available() {
            return;
        }
        if !self.detect_submitted.swap(true, Ordering::SeqCst) {
            let (tx, rx) = tokio::sync::watch::channel(false);
            *self.detect.lock().unwrap() = Some(rx);
            self.send(Task::DetectGpu(tx));
        }
        let rx = self.detect.lock().unwrap().clone();
        if let Some(mut rx) = rx {
            let _ = tokio::time::timeout(STATUS_DETECT_WAIT, rx.wait_for(|v| *v)).await;
        }
    }

    fn known_model(&self, id: &str) -> bool {
        self.dl.catalogue().iter().any(|m| m["id"] == id)
    }

    fn gpu_runtime_missing(&self) -> bool {
        // True when an NVIDIA card was detected but its runtime folder is not ready.
        if self.shared.lock().unwrap().gpu_detected != Some(true) {
            return false;
        }
        self.dl.status(TARGET_GPU)["state"] != "ready"
    }

    /// `GET /api/dictation/status` body.
    pub fn status_payload(&self) -> Value {
        let cfg = self.cfg();
        let selected = cfg.get("model").and_then(Value::as_str).unwrap_or("large-v3-turbo").to_string();
        let mut models: Vec<Value> = Vec::new();
        for entry in self.dl.catalogue() {
            let id = entry["id"].as_str().unwrap_or("").to_string();
            let st = self.dl.status(&format!("model:{id}"));
            let mut m: Map<String, Value> = entry.as_object().cloned().unwrap_or_default();
            m.insert("selected".into(), json!(id == selected));
            for (k, v) in st.as_object().cloned().unwrap_or_default() {
                m.insert(k, v);
            }
            // Per row, so the page can say why a model cannot run.
            let be = if entry["engine"] == ENGINE_TRANSCRIBE { &self.tbackend } else { &self.backend };
            let ok = be.available();
            m.insert("available".into(), json!(ok));
            if !ok {
                m.insert("error".into(), json!(be.unavailable_error()));
            }
            models.push(Value::Object(m));
        }
        let mut runtime = self.dl.status(TARGET_GPU).as_object().cloned().unwrap_or_default();
        runtime.insert("size_bytes".into(), json!(self.dl.gpu_runtime_bytes()));
        let enabled = cfg.get("enabled").map(|v| v.as_bool().unwrap_or(true)).unwrap_or(true);
        let available = self.backend.available();
        let selected_ready = models.iter().any(|m| m["selected"] == true && m["state"] == "ready" && m["available"] == true);
        let s = self.shared.lock().unwrap();
        let loaded = s.loaded.as_ref().map(|l| json!({"model": l.model, "device": l.device, "compute_type": l.compute_type}));
        json!({
            "enabled": enabled,
            "engine": {"available": available, "error": if available { Value::Null } else { json!(self.backend.unavailable_error()) }},
            "settings": {
                "model": selected,
                "device": cfg.get("device").and_then(Value::as_str).unwrap_or("auto"),
                "language": cfg.get("language").and_then(Value::as_str).unwrap_or("en"),
            },
            "models": models,
            // "supported" is about the BUILD, not the machine: a build without CUDA runs
            // every device setting on the processor, so the page must not offer the GPU.
            "gpu": {"detected": s.gpu_detected, "error": s.gpu_error, "runtime": runtime, "supported": self.backend.gpu_compiled(),
                    "devices": self.backend.cuda_device_names().into_iter().enumerate()
                        .map(|(i, name)| json!({"index": i, "name": name})).collect::<Vec<_>>()},
            "loaded": loaded,
            "last": s.last.clone(),
            "ready": enabled && selected_ready,
        })
    }
}

fn refusal(status: StatusCode, reason: &str, error: &str) -> Response {
    (status, Json(json!({"ok": false, "reason": reason, "error": error}))).into_response()
}

fn bad_model() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"error": "unknown model"}))).into_response()
}

type St = Arc<DictationApi>;

pub fn router(api: Arc<DictationApi>) -> Router {
    Router::new()
        .route("/api/dictation/status", get(status))
        .route("/api/dictation/models/{model_id}/download", post(model_download))
        .route("/api/dictation/models/{model_id}/cancel", post(model_cancel))
        .route("/api/dictation/models/{model_id}", delete(model_delete))
        .route("/api/dictation/gpu-runtime/download", post(gpu_download))
        .route("/api/dictation/gpu-runtime/cancel", post(gpu_cancel))
        .route("/api/dictation/gpu-runtime", delete(gpu_delete))
        .route("/api/dictation/transcribe", post(transcribe))
        // Audio can be 48 MB; the handler enforces its own limit while reading.
        .layer(DefaultBodyLimit::disable())
        .with_state(api)
        .layer(middleware::from_fn(api_guard::origin_guard_mw))
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}

async fn status(State(api): State<St>) -> Response {
    api.maybe_detect_gpu().await;
    match blocking(move || api.status_payload()).await {
        Some(v) => Json(v).into_response(),
        None => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "status failed"}))).into_response(),
    }
}

async fn model_action(api: St, model_id: String, action: &'static str) -> Response {
    let a = api.clone();
    let id = model_id.clone();
    if !blocking(move || a.known_model(&id)).await.unwrap_or(false) {
        return bad_model();
    }
    let a = api.clone();
    let target = format!("model:{model_id}");
    let result = blocking(move || match action {
        "start" => a.dl.start(&target),
        "cancel" => a.dl.cancel(&target),
        _ => a.dl.delete(&target),
    })
    .await;
    if action == "delete" {
        api.send(Task::Unload { model_id: Some(model_id), gpu_only: false });
    }
    match result {
        Some(v) => Json(v).into_response(),
        None => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "download action failed"}))).into_response(),
    }
}

async fn model_download(State(api): State<St>, UrlPath(id): UrlPath<String>) -> Response {
    model_action(api, id, "start").await
}
async fn model_cancel(State(api): State<St>, UrlPath(id): UrlPath<String>) -> Response {
    model_action(api, id, "cancel").await
}
async fn model_delete(State(api): State<St>, UrlPath(id): UrlPath<String>) -> Response {
    model_action(api, id, "delete").await
}

async fn gpu_action(api: St, action: &'static str) -> Response {
    let a = api.clone();
    let result = blocking(move || match action {
        "start" => a.dl.start(TARGET_GPU),
        "cancel" => a.dl.cancel(TARGET_GPU),
        _ => a.dl.delete(TARGET_GPU),
    })
    .await;
    if action == "delete" {
        api.send(Task::Unload { model_id: None, gpu_only: true });
    }
    match result {
        Some(v) => Json(v).into_response(),
        None => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "download action failed"}))).into_response(),
    }
}

async fn gpu_download(State(api): State<St>) -> Response {
    gpu_action(api, "start").await
}
async fn gpu_cancel(State(api): State<St>) -> Response {
    gpu_action(api, "cancel").await
}
async fn gpu_delete(State(api): State<St>) -> Response {
    gpu_action(api, "delete").await
}

async fn transcribe(State(api): State<St>, Query(q): Query<HashMap<String, String>>, req: Request) -> Response {
    let rate_hz: i64 = q.get("rate").map(String::as_str).unwrap_or(DEFAULT_RATE).trim().parse().unwrap_or(0);
    if !(MIN_RATE..=MAX_RATE).contains(&rate_hz) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": format!("rate must be {MIN_RATE} to {MAX_RATE}")}))).into_response();
    }
    let a = api.clone();
    let cfg = blocking(move || a.cfg()).await.unwrap_or_else(|| json!({}));
    if !cfg.get("enabled").map(|v| v.as_bool().unwrap_or(true)).unwrap_or(true) {
        return refusal(StatusCode::CONFLICT, "disabled", "Dictation is turned off in Settings.");
    }

    let too_big = || (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({"error": "audio exceeds the 20 minute limit"}))).into_response();
    if let Some(declared) = req.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<usize>().ok()) {
        if declared > MAX_BODY_BYTES {
            return too_big();
        }
    }
    let body: Body = req.into_body();
    let pcm = match axum::body::to_bytes(body, MAX_BODY_BYTES).await {
        Ok(b) => b.to_vec(),
        Err(e) => {
            return if e.to_string().to_ascii_lowercase().contains("length limit") {
                too_big()
            } else {
                (StatusCode::BAD_REQUEST, Json(json!({"error": "body must be non-empty 16-bit PCM"}))).into_response()
            };
        }
    };
    if pcm.is_empty() || pcm.len() % 2 != 0 {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "body must be non-empty 16-bit PCM"}))).into_response();
    }

    let model_id = cfg.get("model").and_then(Value::as_str).unwrap_or("large-v3-turbo").to_string();
    let a = api.clone();
    let mid = model_id.clone();
    let (ready, on_transcribe, engine_error) = blocking(move || {
        let t = uses_transcribe(a.dl.as_ref(), &mid);
        let missing = if t { (!a.tbackend.available()).then(|| a.tbackend.unavailable_error()) } else { (!a.backend.available()).then(|| ENGINE_MISSING.to_string()) };
        (a.known_model(&mid) && a.dl.status(&format!("model:{mid}"))["state"] == "ready", t, missing)
    })
    .await
    .unwrap_or((false, false, None));
    if !ready {
        return refusal(StatusCode::CONFLICT, "model_missing", "The selected dictation model is not downloaded.");
    }
    if let Some(e) = engine_error {
        return refusal(StatusCode::SERVICE_UNAVAILABLE, "engine_unavailable", &e);
    }

    let (tx, rx) = tokio::sync::oneshot::channel();
    api.send(Task::Run(
        RunReq {
            pcm,
            rate: rate_hz as u32,
            model_id: model_id.clone(),
            device_setting: cfg.get("device").and_then(Value::as_str).unwrap_or("auto").to_string(),
            language: cfg.get("language").and_then(Value::as_str).unwrap_or("en").to_string(),
            vocabulary: cfg.get("vocabulary").and_then(Value::as_str).unwrap_or("").to_string(),
        },
        tx,
    ));
    let result = match rx.await {
        Ok(r) => r,
        Err(_) => return refusal(StatusCode::INTERNAL_SERVER_ERROR, "failed", "Dictation failed: the engine thread stopped."),
    };
    match result {
        Err(RunErr::GpuFailed(e)) => {
            tracing::warn!(target: "studio.dictation", "dictation GPU failed: {e}");
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "gpu_failed", &format!("The GPU could not run dictation: {e}"))
        }
        Err(RunErr::Failed(e)) => {
            tracing::error!(target: "studio.dictation", "dictation failed: {e}");
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "failed", &format!("Dictation failed: {e}"))
        }
        Ok(result) => {
            let mut body = Map::new();
            body.insert("ok".into(), json!(true));
            for (k, v) in result.as_object().cloned().unwrap_or_default() {
                body.insert(k, v);
            }
            body.entry("seconds").or_insert(json!(0.0));
            body.entry("device").or_insert(Value::Null);
            body.entry("model").or_insert(json!(model_id));
            // A graphics card is present but its runtime was never downloaded, so
            // this ran on the processor. The page says so once, with the fix.
            // transcribe.cpp never uses that runtime, so it is never flagged.
            let is_cpu = body["device"] == "cpu" && !on_transcribe;
            let non_empty = !body.contains_key("empty");
            let missing = if is_cpu && non_empty {
                let a = api.clone();
                blocking(move || a.gpu_runtime_missing()).await.unwrap_or(false)
            } else {
                false
            };
            body.insert("gpu_runtime_missing".into(), json!(missing));
            Json(Value::Object(body)).into_response()
        }
    }
}

#[cfg(test)]
mod tests;
