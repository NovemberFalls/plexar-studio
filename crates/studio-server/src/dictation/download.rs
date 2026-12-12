//! Port of `web/dictation_download.py`: downloads for desktop dictation, the
//! Whisper models and the NVIDIA runtime.
//!
//! Layout under `<data dir>/dictation/`:
//!
//! ```text
//! models/<id>/   model file(s), plus `.complete` written LAST once every file verified
//! cuda/          flat folder of DLLs, plus `.complete`
//! tmp/           `.part` files (resumable)
//! ```
//!
//! Every file is pinned by size and sha256 at a fixed Hugging Face COMMIT (never
//! a branch). The GPU runtime is DLLs that Studio later loads into its own
//! process, so a wheel is verified over the WHOLE file before a single member is
//! extracted, and members are written by basename only. That ordering is the
//! point of the module, not polish.
//!
//! Like the Python, each download is one dedicated thread (here with its own
//! single-threaded tokio runtime for `reqwest`), cancellable at the next chunk.
//! Everything in this file is BLOCKING: the routes call it from
//! `spawn_blocking`.
//!
//! The Python catalogue pinned CTranslate2 (faster-whisper) model folders. This
//! engine is whisper.cpp, which reads single-file GGML models, so the Rust
//! catalogue pins `ggerganov/whisper.cpp` GGML files instead (same four ids),
//! plus two Cohere GGUF models that only the transcribe.cpp engine runs.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const TARGET_GPU: &str = "gpu-runtime";
const MODEL_PREFIX: &str = "model:";
pub const COMPLETE: &str = ".complete";
const MAX_REDIRECTS: usize = 10;
const SPACE_MARGIN: f64 = 1.10;

#[derive(Debug, Clone)]
pub struct FileSpec {
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone)]
pub struct ModelSpec {
    pub id: String,
    pub label: String,
    pub note: String,
    pub repo: String,
    pub revision: String,
    pub files: Vec<FileSpec>,
    /// Which engine runs it: [`ENGINE_WHISPER`] or [`ENGINE_TRANSCRIBE`].
    pub engine: &'static str,
}

pub const ENGINE_WHISPER: &str = "whisper";
pub const ENGINE_TRANSCRIBE: &str = "transcribe";

#[derive(Debug, Clone)]
pub struct WheelSpec {
    pub name: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
}

/// The `ggerganov/whisper.cpp` commit every model file is pinned to.
pub const WHISPER_CPP_REVISION: &str = "5359861c739e955e79d9a303bcbc70fb988958b1";

fn ggml(id: &str, label: &str, note: &str, file: &str, size: u64, sha256: &str) -> ModelSpec {
    ModelSpec {
        id: id.into(),
        label: label.into(),
        note: note.into(),
        repo: "ggerganov/whisper.cpp".into(),
        revision: WHISPER_CPP_REVISION.into(),
        files: vec![FileSpec { name: file.into(), size, sha256: sha256.into() }],
        engine: ENGINE_WHISPER,
    }
}

/// A transcribe.cpp GGUF model, pinned to its own repo commit.
fn gguf(id: &str, label: &str, note: &str, repo: &str, revision: &str, (file, size, sha256): (&str, u64, &str)) -> ModelSpec {
    ModelSpec {
        id: id.into(),
        label: label.into(),
        note: note.into(),
        repo: repo.into(),
        revision: revision.into(),
        files: vec![FileSpec { name: file.into(), size, sha256: sha256.into() }],
        engine: ENGINE_TRANSCRIBE,
    }
}

/// Pinned catalogue. Insertion order is display order. Sizes and sha256 are the
/// Hugging Face LFS pointers at [`WHISPER_CPP_REVISION`].
pub fn default_models() -> Vec<ModelSpec> {
    vec![
        ggml(
            "large-v3-turbo",
            "Large v3 Turbo",
            "Most accurate for its speed. Recommended. Needs a GPU to feel instant.",
            "ggml-large-v3-turbo.bin",
            1_624_555_275,
            "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69",
        ),
        ggml(
            "large-v3",
            "Large v3",
            "Slightly more accurate than Turbo, about twice as slow and twice the size.",
            "ggml-large-v3.bin",
            3_095_033_483,
            "64d182b440b98d5203c4f9bd541544d84c605196c4f7b845dfa11fb23594d1e2",
        ),
        ggml(
            "small",
            "Small",
            "Runs acceptably without a GPU. Noticeably less accurate, especially on technical words.",
            "ggml-small.bin",
            487_601_967,
            "1be3a9b2063867b937e64e2ec7483364a79917e157fa98c5d94b5c1fffea987b",
        ),
        ggml(
            "base",
            "Base",
            "Fastest and least accurate. For slow machines.",
            "ggml-base.bin",
            147_951_465,
            "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe",
        ),
        gguf(
            "cohere-transcribe-2",
            "Cohere Transcribe 2",
            "Cohere's large model. Very accurate; uses any GPU through Vulkan, no NVIDIA download needed.",
            "handy-computer/cohere-transcribe-2.0-gguf",
            "c5ee570b152bafdede71a08da15a10526d889209",
            ("cohere-transcribe-2.0-Q8_0.gguf", 2_352_361_856, "5541edf296d1c2eac72aa299d653ad750dc1161c8986e1a3df560c3f1507d9ca"),
        ),
        gguf(
            "cohere-transcribe-2-nano",
            "Cohere Transcribe 2 Nano",
            "Small and fast with good accuracy. Runs well without a GPU.",
            "handy-computer/cohere-transcribe-2.0-nano-gguf",
            "e964315c3683c5c767418452ccce0819f455ac11",
            ("cohere-transcribe-2.0-nano-Q8_0.gguf", 527_797_280, "2afb16bce03e75f2c25aefc3dbc0eaba8734a98a6ddb3bba50147d6b6fcbcd89"),
        ),
    ]
}

/// Windows x64 only: the NVIDIA libraries whisper.cpp's CUDA backend loads at run
/// time, pinned to the toolkit this app is COMPILED against (12.8).
///
/// 2026-12-06: these were the Python app's pins, cuBLAS 12.4 and cuDNN 9.5, which
/// belonged to its ctranslate2 engine. whisper.cpp needs neither of those: it needs
/// cuBLAS matching its own toolkit. Downloading 565 MB of cuDNN that nothing loads
/// is why the GPU path could not work.
///
/// The CUDA runtime (`cudart64_12.dll`) is NOT here: the sidecar imports it at
/// process start, so it ships beside the exe (see `build.rs`). A second copy loaded
/// from this folder would be a second, unused instance of the same library.
pub fn default_gpu_runtime() -> Vec<WheelSpec> {
    vec![
        WheelSpec {
            name: "cublas".into(),
            url: "https://files.pythonhosted.org/packages/74/65/d9db5b0754559f6ed279c4a6cf1192dbf581f7d01e5d3d2882f577936049/nvidia_cublas_cu12-12.8.5.5-py3-none-win_amd64.whl".into(),
            size: 567_543_364,
            sha256: "1e272895b82946b4db6f592d9080291fb60f78c9fe253a5c71ba5ebb74864c3e".into(),
        },
    ]
}

// ------------------------------------------------------------------ http seam

/// One streamed HTTP response.
pub trait Body {
    fn status(&self) -> u16;
    fn header(&self, name: &str) -> Option<String>;
    /// Next chunk, `None` at the end.
    fn next_chunk(&mut self) -> std::io::Result<Option<Vec<u8>>>;
}

/// A client that NEVER follows redirects (the caller refuses non-https hops).
/// Created and used on one download thread.
pub trait Http {
    /// `range_from > 0` asks for `Range: bytes=<n>-`.
    fn get(&mut self, url: &str, range_from: u64) -> std::io::Result<Box<dyn Body>>;
}

pub type MakeClient = Arc<dyn Fn() -> Box<dyn Http> + Send + Sync>;

/// reqwest-backed client on a private current-thread runtime, so a download
/// thread is independent of the server's runtime (as the Python daemon thread was).
pub struct ReqwestHttp {
    rt: Arc<tokio::runtime::Runtime>,
    client: reqwest::Client,
}

fn io_err<E: std::fmt::Display>(e: E) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

impl ReqwestHttp {
    pub fn new() -> std::io::Result<Self> {
        let rt = Arc::new(tokio::runtime::Builder::new_current_thread().enable_all().build()?);
        // The connector needs a reactor at construction time, so build inside it.
        let client = {
            let _enter = rt.enter();
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(15))
                .read_timeout(Duration::from_secs(60))
                .user_agent("plexar-studio-rust-dictation")
                .build()
                .map_err(io_err)?
        };
        Ok(ReqwestHttp { rt, client })
    }
}

struct ReqwestBody {
    rt: Arc<tokio::runtime::Runtime>,
    resp: reqwest::Response,
}

impl Body for ReqwestBody {
    fn status(&self) -> u16 {
        self.resp.status().as_u16()
    }
    fn header(&self, name: &str) -> Option<String> {
        self.resp.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string)
    }
    fn next_chunk(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        let resp = &mut self.resp;
        self.rt.block_on(async { resp.chunk().await }).map(|c| c.map(|b| b.to_vec())).map_err(io_err)
    }
}

impl Http for ReqwestHttp {
    fn get(&mut self, url: &str, range_from: u64) -> std::io::Result<Box<dyn Body>> {
        let mut req = self.client.get(url);
        if range_from > 0 {
            req = req.header("Range", format!("bytes={range_from}-"));
        }
        // `send()` builds its timers eagerly, so it must be CALLED inside the runtime.
        let resp = self.rt.block_on(async { req.send().await }).map_err(io_err)?;
        Ok(Box::new(ReqwestBody { rt: self.rt.clone(), resp }))
    }
}

struct Broken(String);
impl Http for Broken {
    fn get(&mut self, _u: &str, _r: u64) -> std::io::Result<Box<dyn Body>> {
        Err(std::io::Error::other(self.0.clone()))
    }
}

// ------------------------------------------------------------------ errors

#[derive(Debug)]
enum DlError {
    /// A failure with a message fit to show the user.
    Download(String),
    Cancelled,
    Io(std::io::Error),
}

impl From<std::io::Error> for DlError {
    fn from(e: std::io::Error) -> Self {
        DlError::Io(e)
    }
}

fn dl(msg: impl Into<String>) -> DlError {
    DlError::Download(msg.into())
}

// ------------------------------------------------------------------ jobs

struct Job {
    state: Mutex<&'static str>,
    done: AtomicU64,
    total: u64,
    cancel: AtomicBool,
    finished: AtomicBool,
}

impl Job {
    fn set_state(&self, s: &'static str) {
        *self.state.lock().unwrap() = s;
    }
    fn state(&self) -> &'static str {
        *self.state.lock().unwrap()
    }
    fn alive(&self) -> bool {
        !self.finished.load(Ordering::SeqCst)
    }
    fn snapshot(&self) -> Value {
        status_dict(self.state(), self.done.load(Ordering::SeqCst), self.total, None)
    }
}

#[derive(Default)]
struct Inner {
    jobs: HashMap<String, Arc<Job>>,
    /// Last failure per target, kept until the next start or delete.
    errors: HashMap<String, String>,
}

pub fn status_dict(state: &str, done: u64, total: u64, error: Option<&str>) -> Value {
    json!({"state": state, "done_bytes": done, "total_bytes": total, "error": error})
}

/// The downloader the routes and engine talk to (a trait so the dictation tests
/// can use a fake, as the Python tests did). All methods are BLOCKING.
pub trait Downloader: Send + Sync {
    fn catalogue(&self) -> Vec<Value>;
    fn status(&self, target: &str) -> Value;
    fn start(&self, target: &str) -> Value;
    fn cancel(&self, target: &str) -> Value;
    fn delete(&self, target: &str) -> Value;
    fn model_dir(&self, model_id: &str) -> Option<PathBuf>;
    /// Path of the weights file inside `model_dir` (what the engine loads).
    fn model_file(&self, model_id: &str) -> Option<PathBuf>;
    fn cuda_dir(&self) -> Option<PathBuf>;
    fn gpu_runtime_bytes(&self) -> u64;
}

pub struct Downloads {
    root: PathBuf,
    models: Vec<ModelSpec>,
    gpu: Vec<WheelSpec>,
    gpu_supported: bool,
    make_client: MakeClient,
    inner: Arc<Mutex<Inner>>,
}

impl Downloads {
    /// The real downloader under `<data_dir>/dictation`.
    pub fn new(data_dir: &Path) -> Arc<Downloads> {
        Self::with_parts(
            data_dir,
            default_models(),
            default_gpu_runtime(),
            cfg!(windows),
            Arc::new(|| match ReqwestHttp::new() {
                Ok(c) => Box::new(c) as Box<dyn Http>,
                Err(e) => Box::new(Broken(e.to_string())),
            }),
        )
    }

    /// Everything injectable, for tests.
    pub fn with_parts(data_dir: &Path, models: Vec<ModelSpec>, gpu: Vec<WheelSpec>, gpu_supported: bool, make_client: MakeClient) -> Arc<Downloads> {
        Arc::new(Downloads { root: data_dir.join("dictation"), models, gpu, gpu_supported, make_client, inner: Arc::new(Mutex::new(Inner::default())) })
    }

    fn tmp_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }
    fn model_folder(&self, id: &str) -> PathBuf {
        self.root.join("models").join(id)
    }
    fn cuda_folder(&self) -> PathBuf {
        self.root.join("cuda")
    }
    fn model(&self, id: &str) -> Option<&ModelSpec> {
        self.models.iter().find(|m| m.id == id)
    }
    fn gpu_total(&self) -> u64 {
        self.gpu.iter().map(|w| w.size).sum()
    }

    /// `Err` for a target that is not `gpu-runtime` or `model:<known id>`.
    pub fn check_target(&self, target: &str) -> Result<(), String> {
        if target == TARGET_GPU {
            return Ok(());
        }
        if let Some(id) = target.strip_prefix(MODEL_PREFIX) {
            if self.model(id).is_some() {
                return Ok(());
            }
        }
        Err(format!("unknown dictation target: {target:?}"))
    }

    fn total_bytes(&self, target: &str) -> u64 {
        if target == TARGET_GPU {
            return self.gpu_total();
        }
        self.model(target.trim_start_matches(MODEL_PREFIX)).map(|m| m.files.iter().map(|f| f.size).sum()).unwrap_or(0)
    }

    fn part_bytes(&self, target: &str) -> u64 {
        part_bytes_of(&self.tmp_dir(), &part_prefix(target))
    }

    fn running_job(&self, target: &str) -> Option<Arc<Job>> {
        self.inner.lock().unwrap().jobs.get(target).filter(|j| j.alive()).cloned()
    }
}

fn part_prefix(target: &str) -> String {
    // One flat tmp/ folder, so the target is folded into each .part name.
    format!("{}__", target.replace(':', "_"))
}

fn part_bytes_of(tmp: &Path, prefix: &str) -> u64 {
    let Ok(rd) = std::fs::read_dir(tmp) else { return 0 };
    rd.flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with(prefix) && n.ends_with(".part")
        })
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

impl Downloader for Downloads {
    fn catalogue(&self) -> Vec<Value> {
        self.models
            .iter()
            .map(|m| json!({"id": m.id, "label": m.label, "size_bytes": m.files.iter().map(|f| f.size).sum::<u64>(), "note": m.note, "engine": m.engine}))
            .collect()
    }

    fn status(&self, target: &str) -> Value {
        assert!(self.check_target(target).is_ok(), "unknown dictation target: {target:?}");
        let total = self.total_bytes(target);
        if target == TARGET_GPU && !self.gpu_supported {
            return status_dict("unsupported", 0, total, None);
        }
        let err;
        {
            let g = self.inner.lock().unwrap();
            if let Some(job) = g.jobs.get(target).filter(|j| j.alive()) {
                return job.snapshot();
            }
            err = g.errors.get(target).cloned();
        }
        let ready = if target == TARGET_GPU { self.cuda_dir().is_some() } else { self.model_dir(target.trim_start_matches(MODEL_PREFIX)).is_some() };
        if ready {
            return status_dict("ready", total, total, None);
        }
        if let Some(e) = err {
            return status_dict("error", self.part_bytes(target), total, Some(&e));
        }
        status_dict("absent", self.part_bytes(target), total, None)
    }

    fn start(&self, target: &str) -> Value {
        assert!(self.check_target(target).is_ok(), "unknown dictation target: {target:?}");
        if target == TARGET_GPU && !self.gpu_supported {
            return self.status(target);
        }
        if let Some(job) = self.running_job(target) {
            return job.snapshot();
        }
        if self.status(target)["state"] == "ready" {
            return self.status(target);
        }
        let mut g = self.inner.lock().unwrap();
        // Re-check under the lock so two quick starts cannot make two jobs.
        if let Some(job) = g.jobs.get(target).filter(|j| j.alive()) {
            return job.snapshot();
        }
        g.errors.remove(target);
        let job = Arc::new(Job {
            state: Mutex::new("downloading"),
            done: AtomicU64::new(0),
            total: self.total_bytes(target),
            cancel: AtomicBool::new(false),
            finished: AtomicBool::new(false),
        });
        g.jobs.insert(target.to_string(), job.clone());
        let ctx = RunCtx { root: self.root.clone(), models: self.models.clone(), gpu: self.gpu.clone(), make_client: self.make_client.clone() };
        let t = target.to_string();
        let j2 = job.clone();
        let inner = self.inner.clone();
        std::thread::Builder::new()
            .name(format!("dictation-dl-{target}"))
            .spawn(move || {
                // A panic must not leave the job reading "downloading" forever.
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_job(&ctx, &t, &j2)))
                    .unwrap_or_else(|_| Err(DlError::Download("Download failed: internal error".into())));
                match outcome {
                    Ok(()) => tracing::info!(target: "studio.dictation", "dictation download complete: {t}"),
                    Err(DlError::Cancelled) => tracing::info!(target: "studio.dictation", "dictation download cancelled: {t}"),
                    Err(DlError::Download(m)) => {
                        tracing::warn!(target: "studio.dictation", "dictation download failed: {t}: {m}");
                        inner.lock().unwrap().errors.insert(t.clone(), m);
                    }
                    Err(DlError::Io(e)) => {
                        tracing::error!(target: "studio.dictation", "dictation download failed: {t}: {e}");
                        inner.lock().unwrap().errors.insert(t.clone(), format!("Download failed: {e}"));
                    }
                }
                // The error is recorded BEFORE the job reads as finished.
                j2.finished.store(true, Ordering::SeqCst);
            })
            .expect("spawn download thread");
        job.snapshot()
    }

    fn cancel(&self, target: &str) -> Value {
        assert!(self.check_target(target).is_ok(), "unknown dictation target: {target:?}");
        let job = self.inner.lock().unwrap().jobs.get(target).cloned();
        if let Some(job) = job {
            job.cancel.store(true, Ordering::SeqCst);
            // The thread notices at the next chunk; a short wait makes the
            // returned status reflect that in the common case.
            wait_finished(&job, Duration::from_secs(2));
        }
        self.status(target)
    }

    fn delete(&self, target: &str) -> Value {
        assert!(self.check_target(target).is_ok(), "unknown dictation target: {target:?}");
        let job = self.inner.lock().unwrap().jobs.get(target).cloned();
        if let Some(job) = job {
            job.cancel.store(true, Ordering::SeqCst);
            wait_finished(&job, Duration::from_secs(10));
        }
        let folder = if target == TARGET_GPU { self.cuda_folder() } else { self.model_folder(target.trim_start_matches(MODEL_PREFIX)) };
        let mut err: Option<String> = None;
        // .complete goes first so a half-deleted folder never reads as ready.
        let removed = remove_file_if_exists(&folder.join(COMPLETE)).and_then(|_| if folder.exists() { std::fs::remove_dir_all(&folder) } else { Ok(()) });
        if let Err(e) = removed {
            tracing::warn!(target: "studio.dictation", "could not delete {}: {e}", folder.display());
            err = Some(format!("Could not delete {}: {e}", folder.display()));
        }
        let prefix = part_prefix(target);
        if let Ok(rd) = std::fs::read_dir(self.tmp_dir()) {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().starts_with(&prefix) {
                    if let Err(er) = std::fs::remove_file(e.path()) {
                        tracing::warn!(target: "studio.dictation", "could not delete {}: {er}", e.path().display());
                    }
                }
            }
        }
        {
            let mut g = self.inner.lock().unwrap();
            g.jobs.remove(target);
            match err {
                Some(e) => {
                    g.errors.insert(target.to_string(), e);
                }
                None => {
                    g.errors.remove(target);
                }
            }
        }
        self.status(target)
    }

    fn model_dir(&self, model_id: &str) -> Option<PathBuf> {
        let spec = self.model(model_id)?;
        let d = self.model_folder(model_id);
        if !d.join(COMPLETE).is_file() {
            return None;
        }
        // A folder copied from another build can carry `.complete` without this
        // engine's file; require every pinned file at its pinned size.
        spec.files.iter().all(|f| std::fs::metadata(d.join(&f.name)).map(|m| m.len() == f.size).unwrap_or(false)).then_some(d)
    }

    fn model_file(&self, model_id: &str) -> Option<PathBuf> {
        let spec = self.model(model_id)?;
        let d = self.model_dir(model_id)?;
        Some(d.join(&spec.files.first()?.name))
    }

    fn cuda_dir(&self) -> Option<PathBuf> {
        let d = self.cuda_folder();
        // The marker names the wheel set that wrote it. A folder left by an older
        // build carries `.complete` for libraries this engine never loads and lacks
        // ones it needs, so "ready" would be a lie: ask for the right set instead.
        let marker = std::fs::read_to_string(d.join(COMPLETE)).ok()?;
        (marker.trim() == gpu_marker(&self.gpu)).then_some(d)
    }

    fn gpu_runtime_bytes(&self) -> u64 {
        self.gpu_total()
    }
}

fn wait_finished(job: &Job, max: Duration) {
    let deadline = std::time::Instant::now() + max;
    while job.alive() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn remove_file_if_exists(p: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

// ------------------------------------------------------------------ worker

struct RunCtx {
    root: PathBuf,
    models: Vec<ModelSpec>,
    gpu: Vec<WheelSpec>,
    make_client: MakeClient,
}

fn check_cancel(job: &Job) -> Result<(), DlError> {
    if job.cancel.load(Ordering::SeqCst) {
        Err(DlError::Cancelled)
    } else {
        Ok(())
    }
}

fn free_space(path: &Path) -> Option<u64> {
    let disks = sysinfo::Disks::new_with_refreshed_list();
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    disks.list().iter().filter(|d| canon.starts_with(d.mount_point())).max_by_key(|d| d.mount_point().as_os_str().len()).map(|d| d.available_space())
}

fn run_job(ctx: &RunCtx, target: &str, job: &Job) -> Result<(), DlError> {
    std::fs::create_dir_all(&ctx.root)?;
    let tmp = ctx.root.join("tmp");
    let needed = (job.total.saturating_sub(part_bytes_of(&tmp, &part_prefix(target))) as f64 * SPACE_MARGIN) as u64;
    if let Some(free) = free_space(&ctx.root) {
        if free < needed {
            return Err(dl(format!("Not enough free disk space: {:.1} GB needed, {:.1} GB free.", needed as f64 / 1e9, free as f64 / 1e9)));
        }
    }
    std::fs::create_dir_all(&tmp)?;
    let mut client = (ctx.make_client)();
    if target == TARGET_GPU {
        run_gpu(ctx, client.as_mut(), job, &tmp)
    } else {
        run_model(ctx, client.as_mut(), job, target, &tmp)
    }
}

/// Send a GET and follow redirects by hand, refusing any hop that is not https.
fn open_stream(client: &mut dyn Http, url: &str, range_from: u64) -> Result<Box<dyn Body>, DlError> {
    let mut url = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        if !url.to_ascii_lowercase().starts_with("https://") {
            return Err(dl(format!("Refused a download address that is not https: {url}")));
        }
        let resp = client.get(&url, range_from)?;
        if matches!(resp.status(), 301 | 302 | 303 | 307 | 308) {
            let Some(location) = resp.header("location") else {
                return Err(dl("The download server sent a redirect without an address."));
            };
            drop(resp);
            let base = reqwest::Url::parse(&url).map_err(|e| dl(format!("Bad download address: {e}")))?;
            url = base.join(&location).map_err(|e| dl(format!("Bad redirect address: {e}")))?.to_string();
            continue;
        }
        return Ok(resp);
    }
    Err(dl("The download server redirected too many times."))
}

fn hash_file(path: &Path, hasher: &mut Sha256, job: &Job) -> Result<(), DlError> {
    let mut f = std::fs::File::open(path)?;
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        check_cancel(job)?;
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        hasher.update(&buf[..n]);
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Download one pinned file into `part`, then verify it. Errs on any mismatch.
fn fetch(client: &mut dyn Http, url: &str, spec: &FileSpec, part: &Path, job: &Job, base_done: u64) -> Result<(), DlError> {
    let size = spec.size;
    let mut have = std::fs::metadata(part).map(|m| m.len()).unwrap_or(0);
    if have > size {
        std::fs::remove_file(part)?;
        have = 0;
    }
    let mut hasher = Sha256::new();
    if have < size {
        let mut resp = open_stream(client, url, have)?;
        let append;
        if have > 0 && resp.status() == 206 {
            // Resume: the hash has to cover the bytes already on disk too.
            hash_file(part, &mut hasher, job)?;
            append = true;
        } else if resp.status() == 200 {
            have = 0;
            append = false;
        } else {
            return Err(dl(format!("The download server answered {} for {}.", resp.status(), spec.name)));
        }
        job.done.store(base_done + have, Ordering::SeqCst);
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).write(true);
        if append {
            opts.append(true);
        } else {
            opts.truncate(true);
        }
        let mut out = opts.open(part)?;
        while let Some(chunk) = resp.next_chunk()? {
            check_cancel(job)?;
            out.write_all(&chunk)?;
            hasher.update(&chunk);
            have += chunk.len() as u64;
            job.done.store(base_done + have, Ordering::SeqCst);
            if have > size {
                break;
            }
        }
        out.flush()?;
    } else {
        job.set_state("verifying");
        hash_file(part, &mut hasher, job)?;
    }
    job.set_state("verifying");
    let actual = std::fs::metadata(part).map(|m| m.len()).unwrap_or(0);
    if actual != size {
        let _ = std::fs::remove_file(part);
        return Err(dl(format!("{} is the wrong size ({actual} bytes, expected {size}). The file was deleted; try again.", spec.name)));
    }
    if hex(&hasher.finalize()) != spec.sha256 {
        let _ = std::fs::remove_file(part);
        return Err(dl(format!("{} did not match its pinned checksum. The file was deleted; try again.", spec.name)));
    }
    job.set_state("downloading");
    Ok(())
}

fn run_model(ctx: &RunCtx, client: &mut dyn Http, job: &Job, target: &str, tmp: &Path) -> Result<(), DlError> {
    let id = target.trim_start_matches(MODEL_PREFIX);
    let m = ctx.models.iter().find(|m| m.id == id).ok_or_else(|| dl("unknown model"))?;
    let final_dir = ctx.root.join("models").join(id);
    let mut verified: Vec<(PathBuf, String)> = Vec::new();
    let mut base = 0u64;
    for spec in &m.files {
        let part = tmp.join(format!("{}{}.part", part_prefix(target), spec.name));
        let url = format!("https://huggingface.co/{}/resolve/{}/{}", m.repo, m.revision, spec.name);
        fetch(client, &url, spec, &part, job, base)?;
        verified.push((part, spec.name.clone()));
        base += spec.size;
        job.done.store(base, Ordering::SeqCst);
    }
    // Every file is verified before any of them enters models/<id>/, so a
    // failure part-way never leaves a half model in the final folder.
    std::fs::create_dir_all(&final_dir)?;
    remove_file_if_exists(&final_dir.join(COMPLETE))?;
    for (part, name) in verified {
        let dest = final_dir.join(name);
        if std::fs::rename(&part, &dest).is_err() {
            std::fs::copy(&part, &dest)?;
            std::fs::remove_file(&part)?;
        }
    }
    std::fs::write(final_dir.join(COMPLETE), "ok\n")?;
    Ok(())
}

/// The basename a wheel member may be written under, or None to refuse it.
pub fn safe_basename(member: &str) -> Option<String> {
    let norm = member.replace('\\', "/");
    let base = norm.rsplit('/').next().unwrap_or("");
    if base.is_empty() || base == "." || base == ".." || base.contains("..") || base.contains(':') {
        return None;
    }
    if !base.to_ascii_lowercase().ends_with(".dll") {
        return None;
    }
    Some(base.to_string())
}

fn extract_dlls(wheel: &Path, target_dir: &Path, job: &Job) -> Result<usize, DlError> {
    let f = std::fs::File::open(wheel)?;
    let mut zf = zip::ZipArchive::new(f).map_err(|e| dl(format!("The downloaded runtime is not a valid archive: {e}")))?;
    let mut count = 0;
    for i in 0..zf.len() {
        let mut entry = zf.by_index(i).map_err(|e| dl(format!("Could not read the runtime archive: {e}")))?;
        let raw = entry.name().to_string();
        if entry.is_dir() || !raw.to_ascii_lowercase().ends_with(".dll") {
            continue;
        }
        let Some(name) = safe_basename(&raw) else {
            tracing::warn!(target: "studio.dictation", "refused wheel member {raw:?}");
            continue;
        };
        check_cancel(job)?;
        // Never join the member path to the target: only the vetted basename.
        let mut out = std::fs::File::create(target_dir.join(name))?;
        std::io::copy(&mut entry, &mut out)?;
        count += 1;
    }
    Ok(count)
}

fn run_gpu(ctx: &RunCtx, client: &mut dyn Http, job: &Job, tmp: &Path) -> Result<(), DlError> {
    let final_dir = ctx.root.join("cuda");
    std::fs::create_dir_all(&final_dir)?;
    remove_file_if_exists(&final_dir.join(COMPLETE))?;
    let mut base = 0u64;
    for spec in &ctx.gpu {
        let part = tmp.join(format!("{}{}.whl.part", part_prefix(TARGET_GPU), spec.name));
        let fspec = FileSpec { name: spec.name.clone(), size: spec.size, sha256: spec.sha256.clone() };
        fetch(client, &spec.url, &fspec, &part, job, base)?;
        // Verified over the whole file above; only now is anything extracted.
        job.set_state("verifying");
        let n = extract_dlls(&part, &final_dir, job)?;
        let _ = std::fs::remove_file(&part);
        tracing::info!(target: "studio.dictation", "dictation GPU runtime: {n} DLLs from {}", spec.name);
        base += spec.size;
        job.done.store(base, Ordering::SeqCst);
        job.set_state("downloading");
    }
    std::fs::write(final_dir.join(COMPLETE), format!("{}\n", gpu_marker(&ctx.gpu)))?;
    Ok(())
}

/// Which wheel set a downloaded GPU runtime folder holds. Changing a pin changes
/// this, which is what makes an older folder count as absent rather than ready.
pub fn gpu_marker(specs: &[WheelSpec]) -> String {
    let mut parts: Vec<String> = specs.iter().map(|w| format!("{}:{}", w.name, &w.sha256[..16.min(w.sha256.len())])).collect();
    parts.sort();
    format!("gpu-runtime {}", parts.join(" "))
}
