//! Ports of `web/tests/test_dictation.py` and `test_dictation_download.py`.
//!
//! Nothing here loads a speech engine and nothing touches the network: the
//! engine is a fake `Backend`, the downloader is a fake `Downloader` (route
//! tests) or the real `Downloads` over an in-memory `Http` (download tests).

use super::download::*;
use super::engine::{Backend, Model, Segment};
use super::*;
use axum::body::Body;
use axum::http::Request as HttpRequest;
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use tower::ServiceExt;

// ====================================================================== downloads

const CONFIG: &[u8] = br#"{"a": 1}"#;

fn weights() -> Vec<u8> {
    (0..8).flat_map(|_| 0u8..=255).collect() // 2048 bytes
}

fn sha(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

fn fake_model(weights_sha: Option<String>, weights_size: Option<u64>) -> ModelSpec {
    let w = weights();
    ModelSpec {
        id: "fake".into(),
        label: "Fake".into(),
        note: "fake".into(),
        repo: "org/fake".into(),
        revision: "abc123".into(),
        files: vec![
            FileSpec { name: "config.json".into(), size: CONFIG.len() as u64, sha256: sha(CONFIG) },
            FileSpec { name: "model.bin".into(), size: weights_size.unwrap_or(w.len() as u64), sha256: weights_sha.unwrap_or_else(|| sha(&w)) },
        ],
        engine: ENGINE_WHISPER,
    }
}

struct Req {
    url: String,
    range: Option<u64>,
}

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Box<dyn Iterator<Item = Vec<u8>> + Send>,
}

impl Resp {
    fn ok(data: Vec<u8>) -> Resp {
        Resp::chunked(200, data)
    }
    fn chunked(status: u16, data: Vec<u8>) -> Resp {
        let chunks: Vec<Vec<u8>> = data.chunks(64).map(|c| c.to_vec()).collect();
        Resp { status, headers: vec![], body: Box::new(chunks.into_iter()) }
    }
    fn redirect(status: u16, location: &str) -> Resp {
        Resp { status, headers: vec![("location".into(), location.into())], body: Box::new(std::iter::empty()) }
    }
}

type Handler = Arc<dyn Fn(&Req) -> Resp + Send + Sync>;

struct MockBody(Resp);
impl download::Body for MockBody {
    fn status(&self) -> u16 {
        self.0.status
    }
    fn header(&self, name: &str) -> Option<String> {
        self.0.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone())
    }
    fn next_chunk(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        Ok(self.0.body.next())
    }
}

struct MockHttp {
    handler: Handler,
    requests: Arc<Mutex<Vec<String>>>,
}
impl Http for MockHttp {
    fn get(&mut self, url: &str, range_from: u64) -> std::io::Result<Box<dyn download::Body>> {
        self.requests.lock().unwrap().push(url.to_string());
        let r = (self.handler)(&Req { url: url.to_string(), range: (range_from > 0).then_some(range_from) });
        Ok(Box::new(MockBody(r)))
    }
}

struct DlRig {
    dir: tempfile::TempDir,
    dl: Arc<Downloads>,
    requests: Arc<Mutex<Vec<String>>>,
}

fn dl_rig(models: Vec<ModelSpec>, gpu: Vec<WheelSpec>, gpu_supported: bool, handler: Handler) -> DlRig {
    let dir = tempfile::tempdir().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let r2 = requests.clone();
    let make: MakeClient = Arc::new(move || Box::new(MockHttp { handler: handler.clone(), requests: r2.clone() }) as Box<dyn Http>);
    let dl = Downloads::with_parts(dir.path(), models, gpu, gpu_supported, make);
    DlRig { dir, dl, requests }
}

fn serve_model() -> Handler {
    Arc::new(|r: &Req| {
        let name = r.url.rsplit('/').next().unwrap();
        Resp::ok(if name == "model.bin" { weights() } else { CONFIG.to_vec() })
    })
}

fn wait(dl: &Downloads, target: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let st = dl.status(target);
        if st["state"] != "downloading" && st["state"] != "verifying" {
            return st;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("download did not finish");
}

fn tmp_of(r: &DlRig) -> PathBuf {
    r.dir.path().join("dictation").join("tmp")
}

#[test]
fn happy_path_writes_complete_last() {
    let r = dl_rig(vec![fake_model(None, None)], vec![], true, serve_model());
    assert!(r.dl.model_dir("fake").is_none());
    r.dl.start("model:fake");
    let st = wait(&r.dl, "model:fake");
    assert_eq!(st["state"], "ready", "{st}");
    let d = r.dl.model_dir("fake").unwrap();
    assert_eq!(d, r.dir.path().join("dictation").join("models").join("fake"));
    assert_eq!(std::fs::read(d.join("model.bin")).unwrap(), weights());
    assert_eq!(std::fs::read(d.join("config.json")).unwrap(), CONFIG);
    let complete = std::fs::metadata(d.join(COMPLETE)).unwrap().modified().unwrap();
    for n in ["model.bin", "config.json"] {
        assert!(std::fs::metadata(d.join(n)).unwrap().modified().unwrap() <= complete);
    }
    let parts = std::fs::read_dir(tmp_of(&r)).map(|rd| rd.flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".part")).count()).unwrap_or(0);
    assert_eq!(parts, 0);
    // The pinned revision is in every URL, never a branch.
    for u in r.requests.lock().unwrap().iter() {
        assert!(u.starts_with("https://huggingface.co/org/fake/resolve/abc123/"), "{u}");
    }
}

#[test]
fn wrong_sha256_leaves_final_folder_empty() {
    let r = dl_rig(vec![fake_model(Some("0".repeat(64)), None)], vec![], true, serve_model());
    r.dl.start("model:fake");
    let st = wait(&r.dl, "model:fake");
    assert_eq!(st["state"], "error");
    assert!(st["error"].as_str().unwrap().contains("checksum"));
    let fin = r.dir.path().join("dictation").join("models").join("fake");
    assert!(!fin.exists() || std::fs::read_dir(&fin).unwrap().next().is_none());
    assert!(r.dl.model_dir("fake").is_none());
    assert!(!tmp_of(&r).join("model_fake__model.bin.part").exists());
}

#[test]
fn wrong_size_leaves_final_folder_empty() {
    let r = dl_rig(vec![fake_model(None, Some(weights().len() as u64 - 10))], vec![], true, serve_model());
    r.dl.start("model:fake");
    let st = wait(&r.dl, "model:fake");
    assert_eq!(st["state"], "error");
    assert!(st["error"].as_str().unwrap().contains("wrong size"));
    let fin = r.dir.path().join("dictation").join("models").join("fake");
    assert!(!fin.exists() || std::fs::read_dir(&fin).unwrap().next().is_none());
}

#[test]
fn resume_with_206() {
    let seen_range = Arc::new(Mutex::new(None::<u64>));
    let s2 = seen_range.clone();
    let handler: Handler = Arc::new(move |r: &Req| {
        let name = r.url.rsplit('/').next().unwrap();
        if name == "model.bin" {
            *s2.lock().unwrap() = r.range;
            Resp::chunked(206, weights()[1000..].to_vec())
        } else {
            Resp::ok(CONFIG.to_vec())
        }
    });
    let r = dl_rig(vec![fake_model(None, None)], vec![], true, handler);
    std::fs::create_dir_all(tmp_of(&r)).unwrap();
    std::fs::write(tmp_of(&r).join("model_fake__model.bin.part"), &weights()[..1000]).unwrap();
    r.dl.start("model:fake");
    assert_eq!(wait(&r.dl, "model:fake")["state"], "ready");
    assert_eq!(*seen_range.lock().unwrap(), Some(1000));
    assert_eq!(std::fs::read(r.dl.model_dir("fake").unwrap().join("model.bin")).unwrap(), weights());
}

#[test]
fn resume_answered_200_restarts() {
    let r = dl_rig(vec![fake_model(None, None)], vec![], true, serve_model());
    std::fs::create_dir_all(tmp_of(&r)).unwrap();
    std::fs::write(tmp_of(&r).join("model_fake__model.bin.part"), vec![b'x'; 500]).unwrap(); // garbage prefix
    r.dl.start("model:fake");
    assert_eq!(wait(&r.dl, "model:fake")["state"], "ready");
    assert_eq!(std::fs::read(r.dl.model_dir("fake").unwrap().join("model.bin")).unwrap(), weights());
}

#[test]
fn cancel_keeps_part() {
    let (first_tx, first_rx) = std::sync::mpsc::channel::<()>();
    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    let first_tx = Mutex::new(first_tx);
    let gate_rx = Arc::new(Mutex::new(gate_rx));
    let handler: Handler = Arc::new(move |r: &Req| {
        let name = r.url.rsplit('/').next().unwrap();
        if name != "model.bin" {
            return Resp::ok(CONFIG.to_vec());
        }
        let first = first_tx.lock().unwrap().clone();
        let gate = gate_rx.clone();
        let w = weights();
        let mut step = 0;
        Resp {
            status: 200,
            headers: vec![],
            body: Box::new(std::iter::from_fn(move || {
                step += 1;
                match step {
                    1 => Some(w[..128].to_vec()),
                    2 => {
                        let _ = first.send(());
                        let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(5));
                        Some(w[128..].to_vec())
                    }
                    _ => None,
                }
            })),
        }
    });
    let r = dl_rig(vec![fake_model(None, None)], vec![], true, handler);
    r.dl.start("model:fake");
    first_rx.recv_timeout(Duration::from_secs(5)).expect("first chunk");
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        let _ = gate_tx.send(());
    });
    r.dl.cancel("model:fake");
    t.join().unwrap();
    let st = wait(&r.dl, "model:fake");
    assert_eq!(st["state"], "absent");
    let part = tmp_of(&r).join("model_fake__model.bin.part");
    assert_eq!(std::fs::read(&part).unwrap(), weights()[..128].to_vec());
    assert!(r.dl.model_dir("fake").is_none());
}

#[test]
fn start_while_running_is_noop() {
    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    let gate_rx = Arc::new(Mutex::new(gate_rx));
    let inner = serve_model();
    let handler: Handler = Arc::new(move |r: &Req| {
        let _ = gate_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
        inner(r)
    });
    let r = dl_rig(vec![fake_model(None, None)], vec![], true, handler);
    r.dl.start("model:fake");
    let st = r.dl.start("model:fake");
    assert_eq!(st["state"], "downloading");
    drop(gate_tx); // every pending and future recv returns immediately
    assert_eq!(wait(&r.dl, "model:fake")["state"], "ready");
    assert_eq!(r.requests.lock().unwrap().len(), 2); // one request per file, not two jobs
}

#[test]
fn http_redirect_refused() {
    let r = dl_rig(vec![fake_model(None, None)], vec![], true, Arc::new(|_| Resp::redirect(302, "http://evil.example/x")));
    r.dl.start("model:fake");
    let st = wait(&r.dl, "model:fake");
    assert_eq!(st["state"], "error");
    assert!(st["error"].as_str().unwrap().contains("https"));
    assert!(r.requests.lock().unwrap().iter().all(|u| u.starts_with("https://")));
}

#[test]
fn https_redirect_followed() {
    let inner = serve_model();
    let handler: Handler = Arc::new(move |r: &Req| {
        if r.url.starts_with("https://huggingface.co/") {
            let path = r.url.trim_start_matches("https://huggingface.co");
            return Resp::redirect(307, &format!("https://cdn.example{path}"));
        }
        inner(r)
    });
    let r = dl_rig(vec![fake_model(None, None)], vec![], true, handler);
    r.dl.start("model:fake");
    assert_eq!(wait(&r.dl, "model:fake")["state"], "ready");
}

#[test]
fn delete_removes_folder_and_parts() {
    let r = dl_rig(vec![fake_model(None, None)], vec![], true, serve_model());
    r.dl.start("model:fake");
    assert_eq!(wait(&r.dl, "model:fake")["state"], "ready");
    std::fs::create_dir_all(tmp_of(&r)).unwrap();
    std::fs::write(tmp_of(&r).join("model_fake__stale.part"), b"x").unwrap();
    let st = r.dl.delete("model:fake");
    assert_eq!(st["state"], "absent");
    assert!(!r.dir.path().join("dictation").join("models").join("fake").exists());
    let left = std::fs::read_dir(tmp_of(&r)).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("model_fake__")).count();
    assert_eq!(left, 0);
}

#[test]
fn unknown_target_is_refused() {
    let r = dl_rig(vec![fake_model(None, None)], vec![], true, serve_model());
    assert!(r.dl.check_target("model:nope").is_err());
    assert!(r.dl.check_target("bogus").is_err());
    assert!(r.dl.check_target("model:fake").is_ok());
    assert!(r.dl.check_target(TARGET_GPU).is_ok());
}

fn wheel(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default();
        for (name, data) in members {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(data).unwrap();
        }
        zw.finish().unwrap();
    }
    buf.into_inner()
}

fn gpu_spec(w: &[u8], sha256: Option<String>) -> Vec<WheelSpec> {
    vec![WheelSpec { name: "fakewheel".into(), url: "https://files.example/fake.whl".into(), size: w.len() as u64, sha256: sha256.unwrap_or_else(|| sha(w)) }]
}

#[test]
fn wheel_extracts_dll_basenames_only() {
    let w = wheel(&[
        ("nvidia/cublas/bin/good.dll", b"good"),
        ("../evil.dll", b"evil"),
        ("sub/dir/x.dll", b"x"),
        ("nvidia/cublas/readme.txt", b"no"),
        ("nvidia/cublas/lib/thing.lib", b"no"),
    ]);
    let w2 = w.clone();
    let r = dl_rig(vec![], gpu_spec(&w, None), true, Arc::new(move |_| Resp::ok(w2.clone())));
    r.dl.start(TARGET_GPU);
    let st = wait(&r.dl, TARGET_GPU);
    assert_eq!(st["state"], "ready", "{st}");
    let cuda = r.dl.cuda_dir().unwrap();
    assert_eq!(cuda, r.dir.path().join("dictation").join("cuda"));
    let mut names: Vec<String> = std::fs::read_dir(&cuda).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    assert_eq!(names, [".complete", "evil.dll", "good.dll", "x.dll"]);
    assert!(!r.dir.path().join("dictation").join("evil.dll").exists());
    assert!(!r.dir.path().join("evil.dll").exists());
    assert_eq!(std::fs::read_dir(tmp_of(&r)).unwrap().count(), 0); // wheel deleted
}

#[test]
fn wheel_bad_hash_extracts_nothing() {
    let w = wheel(&[("a.dll", b"a")]);
    let w2 = w.clone();
    let r = dl_rig(vec![], gpu_spec(&w, Some("0".repeat(64))), true, Arc::new(move |_| Resp::ok(w2.clone())));
    r.dl.start(TARGET_GPU);
    assert_eq!(wait(&r.dl, TARGET_GPU)["state"], "error");
    let cuda = r.dir.path().join("dictation").join("cuda");
    assert!(!cuda.exists() || std::fs::read_dir(&cuda).unwrap().next().is_none());
    assert!(r.dl.cuda_dir().is_none());
}

#[test]
fn safe_basename_refuses() {
    for m in ["..", "C:evil.dll", "a..b.dll", "dir/", "x.txt"] {
        assert_eq!(safe_basename(m), None, "{m}");
    }
    assert_eq!(safe_basename("a/b\\c.DLL").as_deref(), Some("c.DLL"));
}

#[test]
fn gpu_unsupported_off_windows() {
    let r = dl_rig(vec![], default_gpu_runtime(), false, serve_model());
    assert_eq!(r.dl.status(TARGET_GPU)["state"], "unsupported");
    assert_eq!(r.dl.start(TARGET_GPU)["state"], "unsupported");
    assert!(r.requests.lock().unwrap().is_empty());
}

#[test]
fn a_complete_marker_without_the_pinned_file_is_not_ready() {
    // A folder copied from another build can carry `.complete` alone.
    let r = dl_rig(vec![fake_model(None, None)], vec![], true, serve_model());
    let d = r.dir.path().join("dictation").join("models").join("fake");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join(COMPLETE), "ok\n").unwrap();
    assert!(r.dl.model_dir("fake").is_none());
    assert_eq!(r.dl.status("model:fake")["state"], "absent");
    std::fs::write(d.join("config.json"), CONFIG).unwrap();
    std::fs::write(d.join("model.bin"), vec![0u8; 5]).unwrap(); // wrong size
    assert!(r.dl.model_dir("fake").is_none());
}

#[test]
fn pinned_catalogue() {
    let models = default_models();
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["large-v3-turbo", "large-v3", "small", "base", "cohere-transcribe-2", "cohere-transcribe-2-nano"]);
    let pins = [
        ("large-v3-turbo", "ggml-large-v3-turbo.bin", 1_624_555_275u64, "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69"),
        ("large-v3", "ggml-large-v3.bin", 3_095_033_483, "64d182b440b98d5203c4f9bd541544d84c605196c4f7b845dfa11fb23594d1e2"),
        ("small", "ggml-small.bin", 487_601_967, "1be3a9b2063867b937e64e2ec7483364a79917e157fa98c5d94b5c1fffea987b"),
        ("base", "ggml-base.bin", 147_951_465, "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe"),
    ];
    for (m, (id, file, size, sha)) in models.iter().zip(pins) {
        assert_eq!(m.id, id);
        // A commit, never a branch.
        assert_eq!(m.revision, "5359861c739e955e79d9a303bcbc70fb988958b1");
        assert_eq!(m.revision.len(), 40);
        assert!(m.revision.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(m.repo, "ggerganov/whisper.cpp");
        assert_eq!(m.engine, ENGINE_WHISPER);
        assert_eq!(m.files.len(), 1);
        assert_eq!((m.files[0].name.as_str(), m.files[0].size, m.files[0].sha256.as_str()), (file, size, sha));
        assert_eq!(m.files[0].sha256.len(), 64);
    }
    let cohere = [
        ("cohere-transcribe-2", "Cohere Transcribe 2", "handy-computer/cohere-transcribe-2.0-gguf", "c5ee570b152bafdede71a08da15a10526d889209", "cohere-transcribe-2.0-Q8_0.gguf", 2_352_361_856u64, "5541edf296d1c2eac72aa299d653ad750dc1161c8986e1a3df560c3f1507d9ca"),
        ("cohere-transcribe-2-nano", "Cohere Transcribe 2 Nano", "handy-computer/cohere-transcribe-2.0-nano-gguf", "e964315c3683c5c767418452ccce0819f455ac11", "cohere-transcribe-2.0-nano-Q8_0.gguf", 527_797_280, "2afb16bce03e75f2c25aefc3dbc0eaba8734a98a6ddb3bba50147d6b6fcbcd89"),
    ];
    for (m, (id, label, repo, rev, file, size, sha)) in models[4..].iter().zip(cohere) {
        assert_eq!((m.id.as_str(), m.label.as_str(), m.repo.as_str(), m.revision.as_str()), (id, label, repo, rev));
        assert_eq!(m.engine, ENGINE_TRANSCRIBE);
        assert_eq!(m.files.len(), 1);
        assert_eq!((m.files[0].name.as_str(), m.files[0].size, m.files[0].sha256.as_str()), (file, size, sha));
    }
    let gpu = default_gpu_runtime();
    // cuBLAS matching the toolkit whisper.cpp is compiled against. NOT cuDNN (the
    // Python engine's) and NOT cudart: the sidecar imports that at process start, so
    // it is bundled beside the exe; a download cannot arrive before `main`.
    assert_eq!(gpu.iter().map(|w| w.name.as_str()).collect::<Vec<_>>(), vec!["cublas"]);
    assert_eq!(gpu.iter().map(|w| w.size).sum::<u64>(), 567_543_364);
    assert!(gpu.iter().all(|w| w.url.contains("cu12-12.8")), "pinned to the 12.8 toolkit");
    assert!(gpu.iter().all(|w| w.url.starts_with("https://") && w.sha256.len() == 64));
    let real = Downloads::new(Path::new("."));
    let cat = real.catalogue();
    assert_eq!(cat[0]["label"], "Large v3 Turbo");
    assert_eq!(cat.len(), 6);
    assert_eq!(cat.iter().map(|m| m["engine"].as_str().unwrap()).collect::<Vec<_>>(), ["whisper", "whisper", "whisper", "whisper", "transcribe", "transcribe"]);
}

// ====================================================================== engine + routes

struct FakeDl {
    ready: Mutex<HashSet<String>>,
    cuda: Mutex<Option<PathBuf>>,
    calls: Mutex<Vec<(String, String)>>,
}

impl FakeDl {
    fn act(&self, name: &str, target: &str) -> Value {
        self.calls.lock().unwrap().push((name.into(), target.into()));
        self.status(target)
    }
}

impl Downloader for FakeDl {
    fn catalogue(&self) -> Vec<Value> {
        [
            ("large-v3-turbo", "Large v3 Turbo", 10, "n1", "whisper"),
            ("large-v3", "Large v3", 20, "n2", "whisper"),
            ("small", "Small", 5, "n3", "whisper"),
            ("base", "Base", 3, "n4", "whisper"),
            ("cohere-transcribe-2", "Cohere Transcribe 2", 30, "n5", "transcribe"),
            ("cohere-transcribe-2-nano", "Cohere Transcribe 2 Nano", 6, "n6", "transcribe"),
        ]
        .iter()
        .map(|(i, l, s, n, e)| json!({"id": i, "label": l, "size_bytes": s, "note": n, "engine": e}))
        .collect()
    }
    fn status(&self, target: &str) -> Value {
        let state = if target == TARGET_GPU {
            if self.cuda.lock().unwrap().is_some() { "ready" } else { "absent" }
        } else if self.ready.lock().unwrap().contains(target.split_once(':').unwrap().1) {
            "ready"
        } else {
            "absent"
        };
        status_dict(state, 0, 0, None)
    }
    fn start(&self, t: &str) -> Value {
        self.act("start", t)
    }
    fn cancel(&self, t: &str) -> Value {
        self.act("cancel", t)
    }
    fn delete(&self, t: &str) -> Value {
        self.act("delete", t)
    }
    fn model_dir(&self, id: &str) -> Option<PathBuf> {
        self.ready.lock().unwrap().contains(id).then(|| PathBuf::from("/fake").join(id))
    }
    fn model_file(&self, id: &str) -> Option<PathBuf> {
        self.model_dir(id).map(|d| d.join("model.bin"))
    }
    fn cuda_dir(&self) -> Option<PathBuf> {
        self.cuda.lock().unwrap().clone()
    }
    fn gpu_runtime_bytes(&self) -> u64 {
        962_336_601
    }
}

/// (sample count, language, vocabulary) of one transcribe call.
type Seen = (usize, Option<String>, Option<String>);

#[derive(Default)]
struct FakeState {
    built: Mutex<Vec<(String, String, String)>>,
    cuda_count: AtomicUsize,
    gpu_fail: AtomicBool,
    iter_fail_gpu: AtomicBool,
    iter_fail_all: AtomicBool,
    unavailable: AtomicBool,
    no_gpu_build: AtomicBool,
    preflight: Mutex<Option<String>>,
    preflighted: Mutex<Vec<String>>,
    /// (sample count, language, vocabulary) per transcribe call.
    seen: Mutex<Vec<Seen>>,
    dropped: AtomicUsize,
}

struct FakeBackend(Arc<FakeState>);

struct FakeModel {
    device: String,
    st: Arc<FakeState>,
}

impl Drop for FakeModel {
    fn drop(&mut self) {
        self.st.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

impl Model for FakeModel {
    fn transcribe(&mut self, samples: &[f32], language: Option<&str>, vocabulary: Option<&str>) -> Result<Vec<Segment>, String> {
        self.st.seen.lock().unwrap().push((samples.len(), language.map(String::from), vocabulary.map(String::from)));
        if self.st.iter_fail_all.load(Ordering::SeqCst) || (self.device == "cuda" && self.st.iter_fail_gpu.load(Ordering::SeqCst)) {
            return Err("Library cublas64_12.dll is not found or cannot be loaded".into());
        }
        let seg = |t: &str, n: f32, l: f32| Segment { text: t.into(), no_speech_prob: n, avg_logprob: l };
        Ok(vec![seg(" hello ", 0.0, -0.2), seg("noise", 0.9, -2.0), seg("world\n now", 0.1, -0.1)])
    }
}

impl Backend for FakeBackend {
    fn available(&self) -> bool {
        !self.0.unavailable.load(Ordering::SeqCst)
    }
    fn build_model(&self, weights: &Path, device: &str, compute: &str) -> Result<Box<dyn Model>, String> {
        self.0.built.lock().unwrap().push((weights.to_string_lossy().into_owned(), device.into(), compute.into()));
        if device == "cuda" && self.0.gpu_fail.load(Ordering::SeqCst) {
            return Err("Library cublas64_12.dll is not found or cannot be loaded".into());
        }
        Ok(Box::new(FakeModel { device: device.into(), st: self.0.clone() }))
    }
    fn cuda_count(&self) -> usize {
        self.0.cuda_count.load(Ordering::SeqCst)
    }
    fn gpu_compiled(&self) -> bool {
        !self.0.no_gpu_build.load(Ordering::SeqCst)
    }
    fn preflight_cuda(&self, folder: &Path) -> Option<String> {
        self.0.preflighted.lock().unwrap().push(folder.to_string_lossy().into_owned());
        self.0.preflight.lock().unwrap().clone()
    }
    fn add_cuda_dlls(&self, _folder: &Path) {}
}

struct Rig {
    app: Router,
    api: Arc<DictationApi>,
    dl: Arc<FakeDl>,
    st: Arc<FakeState>,
    /// The transcribe.cpp engine's fake.
    tst: Arc<FakeState>,
    cfg: Arc<Mutex<Value>>,
}

fn rig() -> Rig {
    rig_with_idle(Duration::from_secs(600))
}

fn rig_with_idle(idle: Duration) -> Rig {
    let dl = Arc::new(FakeDl { ready: Mutex::new(HashSet::from(["large-v3-turbo".to_string()])), cuda: Mutex::new(None), calls: Mutex::new(vec![]) });
    let st = Arc::new(FakeState::default());
    st.cuda_count.store(1, Ordering::SeqCst);
    let cfg = Arc::new(Mutex::new(json!({"enabled": true, "model": "large-v3-turbo", "device": "cpu", "language": "en", "vocabulary": ""})));
    let c2 = cfg.clone();
    let settings: SettingsFn = Arc::new(move || json!({"dictation": c2.lock().unwrap().clone()}));
    let tst = Arc::new(FakeState::default());
    let api = Arc::new(DictationApi::with_engines(dl.clone(), Arc::new(FakeBackend(st.clone())), Arc::new(FakeBackend(tst.clone())), settings, idle));
    Rig { app: router(api.clone()), api, dl, st, tst, cfg }
}

impl Rig {
    fn set(&self, k: &str, v: Value) {
        self.cfg.lock().unwrap()[k] = v;
    }
    async fn call(&self, method: &str, uri: &str, body: Vec<u8>) -> (u16, Value) {
        let req = HttpRequest::builder().method(method).uri(uri).header("host", "127.0.0.1:8420").header("content-type", "application/octet-stream").body(Body::from(body)).unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let (parts, body) = resp.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        (parts.status.as_u16(), serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }
    async fn post(&self, body: Vec<u8>) -> (u16, Value) {
        self.call("POST", "/api/dictation/transcribe", body).await
    }
    async fn post_rate(&self, body: Vec<u8>, rate: &str) -> (u16, Value) {
        self.call("POST", &format!("/api/dictation/transcribe?rate={rate}"), body).await
    }
    async fn status(&self) -> Value {
        self.call("GET", "/api/dictation/status", vec![]).await.1
    }
    fn built_devices(&self) -> Vec<String> {
        self.st.built.lock().unwrap().iter().map(|b| b.1.clone()).collect()
    }
    fn cuda(&self, p: Option<&str>) {
        *self.dl.cuda.lock().unwrap() = p.map(PathBuf::from);
    }
}

fn pcm(seconds: f64, rate: u32, amp: f64) -> Vec<u8> {
    let n = (seconds * rate as f64) as usize;
    (0..n).flat_map(|i| ((amp * 32767.0 * (i as f64 / 7.0).sin()) as i16).to_le_bytes()).collect()
}
fn pcm1() -> Vec<u8> {
    pcm(1.0, 16000, 0.5)
}

#[tokio::test]
async fn status_shape_and_always_200() {
    let r = rig();
    let (s, j) = r.call("GET", "/api/dictation/status", vec![]).await;
    assert_eq!(s, 200);
    for k in ["enabled", "engine", "settings", "models", "gpu", "loaded", "last", "ready"] {
        assert!(j.get(k).is_some(), "{k}");
    }
    let ids: Vec<&str> = j["models"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["large-v3-turbo", "large-v3", "small", "base", "cohere-transcribe-2", "cohere-transcribe-2-nano"]);
    assert_eq!(j["models"][0]["selected"], true);
    assert_eq!(j["models"][0]["engine"], "whisper");
    assert_eq!(j["models"][4]["engine"], "transcribe");
    assert!(j["models"].as_array().unwrap().iter().all(|m| m["available"] == true));
    assert_eq!(j["models"][0]["state"], "ready");
    assert_eq!(j["gpu"]["runtime"]["size_bytes"], 962_336_601);
    assert!(j["loaded"].is_null() && j["last"].is_null());
    assert_eq!(j["gpu"]["detected"], true);
}

#[tokio::test]
async fn ready_false_until_selected_model_ready() {
    let r = rig();
    assert_eq!(r.status().await["ready"], true);
    r.dl.ready.lock().unwrap().clear();
    assert_eq!(r.status().await["ready"], false);
}

#[tokio::test]
async fn transcribe_happy_path() {
    let r = rig();
    let (s, j) = r.post(pcm1()).await;
    assert_eq!(s, 200);
    assert_eq!(j["ok"], true);
    assert_eq!(j["text"], "hello world now");
    assert_eq!((j["device"].as_str(), j["model"].as_str()), (Some("cpu"), Some("large-v3-turbo")));
    let want = PathBuf::from("/fake").join("large-v3-turbo").join("model.bin").to_string_lossy().into_owned();
    assert_eq!(*r.st.built.lock().unwrap(), vec![(want, "cpu".to_string(), "int8".to_string())]);
    let seen = r.st.seen.lock().unwrap()[0].clone();
    assert_eq!(seen.1.as_deref(), Some("en"));
    assert_eq!(seen.2, None);
    // the model is reused, and status reports it
    r.post(pcm1()).await;
    assert_eq!(r.st.built.lock().unwrap().len(), 1);
    let st = r.status().await;
    assert_eq!(st["loaded"]["device"], "cpu");
    assert_eq!(st["last"]["model"], "large-v3-turbo");
}

#[tokio::test]
async fn language_blank_means_detect_and_vocabulary_passed() {
    let r = rig();
    r.set("language", json!(""));
    r.set("vocabulary", json!("Plexar, ConPTY"));
    r.post(pcm1()).await;
    let seen = r.st.seen.lock().unwrap()[0].clone();
    assert_eq!(seen.1, None);
    assert_eq!(seen.2.as_deref(), Some("Plexar, ConPTY"));
}

#[tokio::test]
async fn silence_and_too_short_never_build_the_model() {
    let r = rig();
    let (_, j) = r.post(pcm(1.0, 16000, 0.0)).await;
    assert_eq!((j["empty"].as_str(), j["text"].as_str()), (Some("silence"), Some("")));
    // A peak just under the 0.01 threshold is still silence; just over is speech.
    let quiet: Vec<u8> = (0..16000).flat_map(|i| ((0.009 * 32768.0 * (i as f64 / 7.0).sin()) as i16).to_le_bytes()).collect();
    assert_eq!(r.post(quiet).await.1["empty"], "silence");
    let (_, j) = r.post(pcm(0.1, 16000, 0.5)).await;
    assert_eq!(j["empty"], "too_short");
    assert!(r.st.built.lock().unwrap().is_empty());
    assert_eq!(j["gpu_runtime_missing"], false);
    // Exactly the empty-result shape: ok, text, empty, audio_seconds + defaults.
    assert_eq!(j["ok"], true);
    assert_eq!(j["seconds"], 0.0);
    assert!(j["device"].is_null());
}

#[tokio::test]
async fn http_409_when_disabled_and_when_model_missing() {
    let r = rig();
    r.set("enabled", json!(false));
    let (s, j) = r.post(pcm1()).await;
    assert_eq!((s, j["reason"].as_str()), (409, Some("disabled")));
    r.set("enabled", json!(true));
    r.dl.ready.lock().unwrap().clear();
    let (s, j) = r.post(pcm1()).await;
    assert_eq!((s, j["reason"].as_str(), j["ok"].clone()), (409, Some("model_missing"), json!(false)));
    assert!(!j["error"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn http_503_when_engine_missing() {
    let r = rig();
    r.st.unavailable.store(true, Ordering::SeqCst);
    let (s, j) = r.post(pcm1()).await;
    assert_eq!((s, j["reason"].as_str()), (503, Some("engine_unavailable")));
    let st = r.status().await;
    assert_eq!(st["engine"]["available"], false);
    assert!(st["engine"]["error"].is_string());
    assert_eq!(st["ready"], false);
}

#[tokio::test]
async fn bad_rate_is_400() {
    let r = rig();
    for rate in ["7999", "48001", "abc", "0"] {
        let (s, j) = r.post_rate(pcm(0.5, 16000, 0.5), rate).await;
        assert_eq!(s, 400, "{rate}");
        assert_eq!(j["error"], "rate must be 8000 to 48000");
    }
}

#[tokio::test]
async fn odd_and_empty_bodies_are_400() {
    let r = rig();
    assert_eq!(r.post(vec![0, 1, 2]).await.0, 400);
    let (s, j) = r.post(vec![]).await;
    assert_eq!(s, 400);
    assert_eq!(j["error"], "body must be non-empty 16-bit PCM");
}

#[tokio::test]
async fn body_over_limit_is_413() {
    let r = rig();
    let big = vec![0u8; MAX_BODY_BYTES + 2];
    let (s, j) = r.post(big).await;
    assert_eq!(s, 413);
    assert_eq!(j["error"], "audio exceeds the 20 minute limit");
    assert!(r.st.built.lock().unwrap().is_empty());
}

#[tokio::test]
async fn resample_hands_engine_16k_samples() {
    let r = rig();
    let (s, j) = r.post_rate(pcm(1.0, 48000, 0.5), "48000").await;
    assert_eq!(s, 200);
    assert_eq!(r.st.seen.lock().unwrap()[0].0, 16000);
    assert_eq!(j["audio_seconds"], 1.0);
}

#[tokio::test]
async fn auto_falls_back_to_cpu_and_reports_gpu_error() {
    let r = rig();
    r.set("device", json!("auto"));
    r.cuda(Some("/fake/cuda"));
    r.st.gpu_fail.store(true, Ordering::SeqCst);
    let (s, j) = r.post(pcm1()).await;
    assert_eq!((s, j["device"].as_str()), (200, Some("cpu")));
    assert_eq!(r.built_devices(), ["cuda", "cuda", "cuda", "cpu"]);
    assert!(r.status().await["gpu"]["error"].as_str().unwrap().contains("cublas"));
    // the GPU is not retried on the next request
    r.post(pcm1()).await;
    assert_eq!(r.built_devices().iter().filter(|d| *d == "cuda").count(), 3);
}

#[tokio::test]
async fn auto_retries_gpu_after_runtime_state_changes() {
    let r = rig();
    r.set("device", json!("auto"));
    r.cuda(Some("/fake/cuda"));
    r.st.gpu_fail.store(true, Ordering::SeqCst);
    r.post(pcm1()).await;
    r.st.gpu_fail.store(false, Ordering::SeqCst);
    r.cuda(Some("/fake/cuda2"));
    let (_, j) = r.post(pcm1()).await;
    assert_eq!(j["device"], "gpu");
    assert!(r.status().await["gpu"]["error"].is_null());
}

#[tokio::test]
async fn gpu_device_does_not_fall_back() {
    let r = rig();
    r.set("device", json!("gpu"));
    r.cuda(Some("/fake/cuda"));
    r.st.gpu_fail.store(true, Ordering::SeqCst);
    let (s, j) = r.post(pcm1()).await;
    assert_eq!((s, j["reason"].as_str()), (500, Some("gpu_failed")));
    assert!(j["error"].as_str().unwrap().contains("cublas"));
    assert!(r.built_devices().iter().all(|d| d == "cuda"));
}

#[tokio::test]
async fn a_named_card_is_the_card_the_model_is_built_on() {
    let r = rig();
    r.set("device", json!("gpu:1"));
    r.cuda(Some("/fake/cuda"));
    r.st.cuda_count.store(2, Ordering::SeqCst);
    let (s, j) = r.post(pcm1()).await;
    assert_eq!(s, 200, "{j}");
    assert_eq!(r.built_devices(), vec!["cuda:1".to_string()], "the second card, not whichever is index 0");
}

/// Switching cards must RELOAD: a cache keyed on the bare word "gpu" kept serving
/// the card already loaded, so the choice looked applied and was not.
#[tokio::test]
async fn switching_cards_loads_the_other_card() {
    let r = rig();
    r.cuda(Some("/fake/cuda"));
    r.st.cuda_count.store(2, Ordering::SeqCst);
    r.set("device", json!("gpu:0"));
    let (s, _j) = r.post(pcm1()).await;
    assert_eq!(s, 200);
    r.set("device", json!("gpu:1"));
    let (s, _j) = r.post(pcm1()).await;
    assert_eq!(s, 200);
    assert_eq!(r.built_devices(), vec!["cuda:0".to_string(), "cuda:1".to_string()]);
}

/// A GPU runtime folder written by an older build (different wheels) must read as
/// ABSENT, not ready: it holds libraries this engine never loads.
#[test]
fn a_runtime_folder_from_another_wheel_set_is_not_ready() {
    use super::download::{default_gpu_runtime, gpu_marker, Downloads, COMPLETE};
    let t = tempfile::tempdir().unwrap();
    // Downloads::new joins "dictation" itself, so the folder is <root>/dictation/cuda.
    let cuda = t.path().join("dictation").join("cuda");
    std::fs::create_dir_all(&cuda).unwrap();
    let dl = Downloads::new(t.path());
    std::fs::write(cuda.join(COMPLETE), "ok
").unwrap();
    assert!(dl.cuda_dir().is_none(), "the old marker must not count as ready");
    std::fs::write(cuda.join(COMPLETE), format!("{}
", gpu_marker(&default_gpu_runtime()))).unwrap();
    assert!(dl.cuda_dir().is_some(), "this build's own marker is ready");
}

#[tokio::test]
async fn status_lists_each_card_by_name() {
    let r = rig();
    r.st.cuda_count.store(2, Ordering::SeqCst);
    let j = r.status().await;
    assert_eq!(j["gpu"]["devices"][0]["index"], 0);
    assert_eq!(j["gpu"]["devices"][1]["index"], 1);
    assert_eq!(j["gpu"]["devices"].as_array().map(Vec::len), Some(2));
}

#[tokio::test]
async fn status_reports_whether_the_build_has_gpu_support() {
    let r = rig();
    let j = r.status().await;
    assert_eq!(j["gpu"]["supported"], true);
    r.st.no_gpu_build.store(true, Ordering::SeqCst);
    let j = r.status().await;
    assert_eq!(j["gpu"]["supported"], false);
}

#[tokio::test]
async fn gpu_setting_on_a_build_without_gpu_runs_on_cpu() {
    let r = rig();
    r.set("device", json!("gpu"));
    r.cuda(Some("/fake/cuda"));
    r.st.no_gpu_build.store(true, Ordering::SeqCst);
    let (s, j) = r.post(pcm1()).await;
    assert_eq!(s, 200, "{j}");
    assert_eq!(j["device"], "cpu");
    assert!(r.built_devices().iter().all(|d| d == "cpu"));
}

#[tokio::test]
async fn gpu_device_without_gpu_is_gpu_failed() {
    let r = rig();
    r.set("device", json!("gpu"));
    r.cuda(Some("/fake/cuda"));
    r.st.cuda_count.store(0, Ordering::SeqCst);
    let (s, j) = r.post(pcm1()).await;
    assert_eq!((s, j["reason"].as_str()), (500, Some("gpu_failed")));
}

#[tokio::test]
async fn cuda_never_attempted_without_runtime_folder() {
    let r = rig();
    for device in ["auto", "gpu"] {
        r.set("device", json!(device));
        let (s, j) = r.post(pcm1()).await;
        if device == "auto" {
            assert_eq!(j["device"], "cpu");
            assert!(r.status().await["gpu"]["error"].is_null());
        } else {
            assert_eq!((s, j["reason"].as_str()), (500, Some("gpu_failed")));
            assert!(j["error"].as_str().unwrap().contains("not downloaded"));
        }
    }
    assert!(r.built_devices().iter().all(|d| d != "cuda"));
    assert!(r.st.preflighted.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_preflight_blocks_cuda_auto_and_gpu() {
    let r = rig();
    r.cuda(Some("/fake/cuda"));
    *r.st.preflight.lock().unwrap() = Some("cudnn64_9.dll could not be loaded: boom".into());
    r.set("device", json!("auto"));
    let (_, j) = r.post(pcm1()).await;
    assert_eq!(j["device"], "cpu");
    assert!(r.status().await["gpu"]["error"].as_str().unwrap().contains("cudnn64_9.dll"));
    r.post(pcm1()).await; // no retry for the same signature
    assert_eq!(r.st.preflighted.lock().unwrap().len(), 1);
    r.set("device", json!("gpu"));
    let (s, j) = r.post(pcm1()).await;
    assert_eq!(s, 500);
    assert!(j["error"].as_str().unwrap().contains("cudnn64_9.dll"));
    assert!(r.built_devices().iter().all(|d| d != "cuda"));
}

#[tokio::test]
async fn preflight_passes_then_cuda_is_used_and_preflighted_once() {
    let r = rig();
    r.cuda(Some("/fake/cuda"));
    r.set("device", json!("gpu"));
    assert_eq!(r.post(pcm1()).await.1["device"], "gpu");
    r.set("model", json!("small"));
    r.dl.ready.lock().unwrap().insert("small".into());
    r.post(pcm1()).await;
    assert_eq!(r.st.preflighted.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn iteration_failure_on_gpu_auto_retries_on_cpu() {
    let r = rig();
    r.cuda(Some("/fake/cuda"));
    r.set("device", json!("auto"));
    r.st.iter_fail_gpu.store(true, Ordering::SeqCst);
    let (s, j) = r.post(pcm1()).await;
    assert_eq!((s, j["device"].as_str(), j["text"].as_str()), (200, Some("cpu"), Some("hello world now")));
    assert!(r.status().await["gpu"]["error"].as_str().unwrap().contains("cublas"));
    r.post(pcm1()).await;
    assert_eq!(r.built_devices().iter().filter(|d| *d == "cuda").count(), 1);
}

#[tokio::test]
async fn iteration_failure_on_gpu_device_is_gpu_failed() {
    let r = rig();
    r.cuda(Some("/fake/cuda"));
    r.set("device", json!("gpu"));
    r.st.iter_fail_all.store(true, Ordering::SeqCst);
    let (s, j) = r.post(pcm1()).await;
    assert_eq!((s, j["reason"].as_str()), (500, Some("gpu_failed")));
    assert!(j["error"].as_str().unwrap().contains("cublas"));
    assert!(r.built_devices().iter().all(|d| d == "cuda"));
}

#[tokio::test]
async fn cpu_failure_is_plain_failed() {
    let r = rig();
    r.set("device", json!("cpu"));
    r.st.iter_fail_all.store(true, Ordering::SeqCst);
    let (s, j) = r.post(pcm1()).await;
    assert_eq!((s, j["reason"].as_str()), (500, Some("failed")));
}

#[tokio::test]
async fn changing_model_reloads() {
    let r = rig();
    r.dl.ready.lock().unwrap().insert("small".into());
    r.post(pcm1()).await;
    r.set("model", json!("small"));
    r.post(pcm1()).await;
    let paths: Vec<String> = r.st.built.lock().unwrap().iter().map(|b| b.0.clone()).collect();
    assert_eq!(paths.len(), 2);
    assert!(paths[0].contains("large-v3-turbo") && paths[1].contains("small"));
}

// ---------------------------------------------------------------- transcribe.cpp

fn use_cohere(r: &Rig) {
    r.dl.ready.lock().unwrap().insert("cohere-transcribe-2-nano".into());
    r.set("model", json!("cohere-transcribe-2-nano"));
}

#[tokio::test]
async fn a_transcribe_model_runs_on_transcribe_and_never_touches_cuda() {
    let r = rig();
    use_cohere(&r);
    r.cuda(Some("/fake/cuda"));
    for (setting, device) in [("auto", "auto"), ("gpu", "auto"), ("gpu:1", "auto"), ("cpu", "cpu")] {
        r.set("device", json!(setting));
        let (s, j) = r.post(pcm1()).await;
        assert_eq!((s, j["device"].as_str(), j["text"].as_str()), (200, Some(device), Some("hello world now")), "{setting}: {j}");
        assert_eq!(j["gpu_runtime_missing"], false);
    }
    let built: Vec<String> = r.tst.built.lock().unwrap().iter().map(|b| b.1.clone()).collect();
    assert_eq!(built, ["auto", "cpu"], "auto/gpu/gpu:1 share one load");
    assert!(r.tst.built.lock().unwrap()[0].0.contains("cohere-transcribe-2-nano"));
    assert!(r.st.built.lock().unwrap().is_empty(), "whisper is never built");
    assert!(r.st.preflighted.lock().unwrap().is_empty() && r.tst.preflighted.lock().unwrap().is_empty());
    assert_eq!(r.status().await["loaded"]["model"], "cohere-transcribe-2-nano");
}

#[tokio::test]
async fn a_whisper_model_still_runs_on_whisper() {
    let r = rig();
    let (s, _) = r.post(pcm1()).await;
    assert_eq!(s, 200);
    assert_eq!(r.built_devices(), ["cpu"]);
    assert!(r.tst.built.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_missing_transcribe_engine_marks_only_its_rows() {
    let r = rig();
    r.tst.unavailable.store(true, Ordering::SeqCst);
    let j = r.status().await;
    let rows = j["models"].as_array().unwrap();
    for m in rows {
        let cohere = m["engine"] == "transcribe";
        assert_eq!(m["available"], !cohere, "{m}");
        assert_eq!(m["error"].is_string(), cohere, "{m}");
    }
    assert_eq!(rows.iter().filter(|m| m["available"] == false).count(), 2);
    assert_eq!(j["engine"]["available"], true, "the top-level engine is whisper");
    assert_eq!(j["ready"], true);
    use_cohere(&r);
    assert_eq!(r.status().await["ready"], false);
    let (s, j) = r.post(pcm1()).await;
    assert_eq!((s, j["reason"].as_str(), j["ok"].clone()), (503, Some("engine_unavailable"), json!(false)));
    assert!(j["error"].is_string());
    assert!(r.tst.built.lock().unwrap().is_empty());
}

#[tokio::test]
async fn switching_engines_unloads_the_other_model() {
    let r = rig();
    r.post(pcm1()).await;
    assert_eq!(r.st.dropped.load(Ordering::SeqCst), 0);
    use_cohere(&r);
    r.post(pcm1()).await;
    assert_eq!(r.st.dropped.load(Ordering::SeqCst), 1, "the whisper model is freed");
    assert_eq!(r.status().await["loaded"]["model"], "cohere-transcribe-2-nano");
    r.set("model", json!("large-v3-turbo"));
    r.post(pcm1()).await;
    assert_eq!(r.tst.dropped.load(Ordering::SeqCst), 1, "the transcribe model is freed");
    assert_eq!(r.status().await["loaded"]["model"], "large-v3-turbo");
}

#[tokio::test]
async fn unknown_model_id_is_404() {
    let r = rig();
    for (m, u) in [("POST", "/api/dictation/models/nope/download"), ("POST", "/api/dictation/models/nope/cancel"), ("DELETE", "/api/dictation/models/nope")] {
        let (s, j) = r.call(m, u, vec![]).await;
        assert_eq!((s, j), (404, json!({"error": "unknown model"})));
    }
    assert!(r.dl.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn download_routes_call_the_downloader() {
    let r = rig();
    for (m, u) in [
        ("POST", "/api/dictation/models/small/download"),
        ("POST", "/api/dictation/models/small/cancel"),
        ("DELETE", "/api/dictation/models/small"),
        ("POST", "/api/dictation/gpu-runtime/download"),
        ("POST", "/api/dictation/gpu-runtime/cancel"),
        ("DELETE", "/api/dictation/gpu-runtime"),
    ] {
        assert_eq!(r.call(m, u, vec![]).await.0, 200, "{u}");
    }
    let calls: Vec<(String, String)> = r.dl.calls.lock().unwrap().clone();
    let want = [("start", "model:small"), ("cancel", "model:small"), ("delete", "model:small"), ("start", "gpu-runtime"), ("cancel", "gpu-runtime"), ("delete", "gpu-runtime")];
    assert_eq!(calls, want.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>());
}

#[tokio::test]
async fn deleting_the_loaded_model_unloads_it() {
    let r = rig();
    r.post(pcm1()).await;
    assert!(!r.status().await["loaded"].is_null());
    r.call("DELETE", "/api/dictation/models/large-v3-turbo", vec![]).await;
    r.api.drain(); // the unload task
    assert!(r.status().await["loaded"].is_null());
}

#[tokio::test]
async fn deleting_the_gpu_runtime_unloads_only_a_gpu_model() {
    let r = rig();
    r.post(pcm1()).await; // cpu model
    r.call("DELETE", "/api/dictation/gpu-runtime", vec![]).await;
    r.api.drain();
    assert!(!r.status().await["loaded"].is_null(), "a CPU model must survive a GPU-runtime delete");
}

#[tokio::test]
async fn an_idle_model_unloads_by_itself() {
    let r = rig_with_idle(Duration::from_millis(150));
    r.post(pcm1()).await;
    assert!(!r.status().await["loaded"].is_null());
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !r.status().await["loaded"].is_null() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(r.status().await["loaded"].is_null());
}

#[tokio::test]
async fn cpu_run_with_a_card_and_no_runtime_says_so() {
    let r = rig();
    r.status().await; // detection
    let (s, j) = r.post(pcm1()).await;
    assert_eq!((s, j["device"].as_str(), j["gpu_runtime_missing"].clone()), (200, Some("cpu"), json!(true)));
}

#[tokio::test]
async fn cpu_run_without_a_card_is_not_flagged() {
    let r = rig();
    r.st.cuda_count.store(0, Ordering::SeqCst);
    r.status().await;
    let (_, j) = r.post(pcm1()).await;
    assert_eq!(j["gpu_runtime_missing"], false);
}

#[tokio::test]
async fn foreign_origin_is_refused() {
    let r = rig();
    let req = HttpRequest::builder().method("GET").uri("/api/dictation/status").header("host", "127.0.0.1:8420").header("origin", "http://evil.example").body(Body::empty()).unwrap();
    assert_eq!(r.app.clone().oneshot(req).await.unwrap().status(), 403);
}

#[test]
fn resample_matches_numpy_interp_on_a_ramp() {
    // 48 kHz -> 16 kHz of a linear ramp stays a linear ramp from first to last sample.
    let ramp: Vec<f32> = (0..48000).map(|i| i as f32 / 48000.0).collect();
    let out = super::resample(&ramp, 48000);
    assert_eq!(out.len(), 16000);
    assert_eq!(out[0], ramp[0]);
    assert!((out[15999] - ramp[47999]).abs() < 1e-6);
    assert!((out[8000] - ramp[(8000.0_f64 * 47999.0 / 15999.0) as usize]).abs() < 1e-3);
    assert_eq!(super::resample(&[], 48000), Vec::<f32>::new());
}

// ====================================================================== source guards

fn source(name: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join("dictation").join(name)).unwrap()
}

/// `test_no_transcript_text_in_log_calls`: no tracing call interpolates the
/// transcript or any segment text.
#[test]
fn no_transcript_text_in_log_calls() {
    for name in ["mod.rs", "engine.rs", "download.rs", "transcribe.rs"] {
        let src = source(name);
        let mut in_call = String::new();
        let mut depth = 0i32;
        for line in src.lines() {
            let t = line.trim_start();
            if t.starts_with("//") {
                continue;
            }
            if in_call.is_empty() && !t.contains("tracing::") {
                continue;
            }
            in_call.push_str(t);
            depth += t.matches('(').count() as i32 - t.matches(')').count() as i32;
            if depth <= 0 {
                let idents: HashSet<&str> = in_call.split(|c: char| !(c.is_alphanumeric() || c == '_')).collect();
                for banned in ["transcript", "text", "parts", "pcm", "samples"] {
                    assert!(!idents.contains(banned), "{name}: log call mentions {banned}: {in_call}");
                }
                in_call.clear();
                depth = 0;
            }
        }
    }
}

/// Audio is held in memory only: neither the route module nor the engine seam
/// touches the filesystem.
#[test]
fn audio_is_never_written_to_disk() {
    for name in ["mod.rs", "engine.rs", "transcribe.rs"] {
        let src: String = source(name).lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
        // `source()` of this very test file is not scanned; only the two non-test modules.
        for banned in ["File::create", "fs::write", "OpenOptions", "tempfile", "NamedTempFile"] {
            assert!(!src.contains(banned), "{name} uses {banned}");
        }
        // Reading the engine's own DLL folder is allowed (read_dir); writing is not.
    }
}

// ====================================================================== real engine (opt-in)

/// Runs the REAL whisper.cpp engine over a clip. Opt-in: needs the `whisper`
/// feature, a GGML model and a 16 kHz 16-bit mono WAV (44-byte header):
/// `PLEXAR_WHISPER_MODEL=... PLEXAR_WHISPER_WAV=... PLEXAR_WHISPER_EXPECT="terminal"
///  cargo test --features whisper real_engine -- --ignored --nocapture`
#[cfg(feature = "whisper")]
#[test]
#[ignore]
fn real_engine_transcribes_a_clip() {
    use super::engine::whisper::WhisperBackend;
    let model = std::env::var("PLEXAR_WHISPER_MODEL").expect("PLEXAR_WHISPER_MODEL");
    let wav = std::fs::read(std::env::var("PLEXAR_WHISPER_WAV").expect("PLEXAR_WHISPER_WAV")).unwrap();
    let be = WhisperBackend;
    let started = Instant::now();
    let mut m = be.build_model(Path::new(&model), "cpu", be.cpu_compute_type()).expect("load");
    let load = started.elapsed();
    let samples: Vec<f32> = wav[44..].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).collect();
    let t = Instant::now();
    let segs = m.transcribe(&samples, Some("en"), None).expect("transcribe");
    let took = t.elapsed();
    let text = segs.iter().map(|s| s.text.clone()).collect::<Vec<_>>().join(" ");
    println!("audio {:.2}s, load {:.2}s, transcribe {:.2}s", samples.len() as f64 / 16000.0, load.as_secs_f64(), took.as_secs_f64());
    if let Ok(expect) = std::env::var("PLEXAR_WHISPER_EXPECT") {
        assert!(text.to_lowercase().contains(&expect.to_lowercase()), "{text:?} lacks {expect:?}");
    }
}

/// End to end over the network and the real engine: the real `Downloads` fetches
/// the pinned `base` model (148 MB) from Hugging Face and verifies size + sha256,
/// then the real router transcribes a clip with whisper.cpp on the CPU.
/// `PLEXAR_WHISPER_WAV=... cargo test --features whisper real_download -- --ignored --nocapture`
#[cfg(feature = "whisper")]
#[tokio::test]
#[ignore]
async fn real_download_and_transcribe_base() {
    let wav = std::fs::read(std::env::var("PLEXAR_WHISPER_WAV").expect("PLEXAR_WHISPER_WAV")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dl = Downloads::new(dir.path());
    let t = Instant::now();
    dl.start("model:base");
    loop {
        let st = dl.status("model:base");
        match st["state"].as_str().unwrap() {
            "ready" => break,
            "error" => panic!("download failed: {st}"),
            _ => tokio::time::sleep(Duration::from_millis(250)).await,
        }
    }
    println!("downloaded + verified base in {:.1}s", t.elapsed().as_secs_f64());
    assert!(dl.model_dir("base").unwrap().join(COMPLETE).is_file());
    let cfg = Arc::new(Mutex::new(json!({"enabled": true, "model": "base", "device": "cpu", "language": "en", "vocabulary": ""})));
    let c2 = cfg.clone();
    let settings: SettingsFn = Arc::new(move || json!({"dictation": c2.lock().unwrap().clone()}));
    let api = Arc::new(DictationApi::new(dl, super::engine::default_backend(), settings, Duration::from_secs(600)));
    let app = router(api);
    let req = HttpRequest::builder()
        .method("POST")
        .uri("/api/dictation/transcribe?rate=16000")
        .header("host", "127.0.0.1:8420")
        .body(Body::from(wav[44..].to_vec()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let j: Value = serde_json::from_slice(&bytes).unwrap();
    println!("{}", j.to_string().replace(j["text"].as_str().unwrap_or(""), "<text>"));
    assert_eq!(j["ok"], true);
    assert_eq!(j["device"], "cpu");
    assert!(j["text"].as_str().unwrap().to_lowercase().contains("terminal"));
}
