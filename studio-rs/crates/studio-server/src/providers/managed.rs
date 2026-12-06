//! Managed vLLM (opt-in, double-bind guarded, best-effort) and the `lms` model
//! control (port of `web/server.py` 5578-5705 and 6763-6800).
//!
//! Every child process goes through [`super::Runner`], whose default is
//! `process::hidden_tokio_command` (CREATE_NO_WINDOW). Tests inject a fake runner,
//! so no test ever spawns docker.

use std::sync::Arc;

use regex::Regex;
use std::sync::OnceLock;

use super::{lock, Providers};

const CONTAINER: &str = "cockpit-vllm";

/// A vLLM `--model` value becomes a discrete docker arg AND (on Windows) is
/// joined into a `bash -lc "<string>"` command, so it is the sharp edge: only
/// model-path/tag characters, no spaces, no shell metacharacters.
pub fn model_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^[A-Za-z0-9._:/\-]{1,256}\z").unwrap())
}

/// `^[A-Za-z0-9][A-Za-z0-9._:/@\-]{0,255}$` for load/unload.
pub fn local_model_id_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._:/@\-]{0,255}\z").unwrap())
}

impl Providers {
    /// The docker argv for `run` or `rm`. On Windows the Docker CLI lives in WSL, so
    /// the command is wrapped `["wsl","-e","bash","-lc","<one shell string>"]`; the
    /// bind-mount source is the MOUNT path (WSL style), never the scan path.
    pub fn docker_argv(&self, action: &str) -> Vec<String> {
        let docker: Vec<String> = if action == "rm" {
            ["docker", "rm", "-f", CONTAINER].iter().map(|s| s.to_string()).collect()
        } else {
            let e = &self.env;
            let v = lock(&self.vllm);
            let uuid = &e.vllm_gpu_uuid;
            // Joined with spaces on Windows these are byte-identical to the Python
            // string pieces; on POSIX they are the separate argv elements docker
            // needs (Python passed "--gpus all" as ONE element there).
            let gpus: Vec<String> = match (uuid.is_empty(), self.windows) {
                (true, true) => vec!["--gpus all".into()],
                (true, false) => vec!["--gpus".into(), "all".into()],
                (false, true) => vec![format!("--gpus \"device={uuid}\"")],
                (false, false) => vec!["--gpus".into(), format!("device={uuid}")],
            };
            let mount: Vec<String> = if v.models_dir_mount.is_empty() { vec![] } else { vec!["-v".into(), format!("{}:/models", v.models_dir_mount)] };
            let gpu_pin: Vec<String> = if uuid.is_empty() {
                vec![]
            } else {
                vec!["-e".into(), "CUDA_DEVICE_ORDER=PCI_BUS_ID".into(), "-e".into(), format!("CUDA_VISIBLE_DEVICES={uuid}")]
            };
            let parts: Vec<String> = [
                "docker".to_string(),
                "run".into(),
                "-d".into(),
                "--rm".into(),
                "--name".into(),
                CONTAINER.into(),
                "--ipc=host".into(),
                "-p".into(),
                format!("{}:8001", e.vllm_port),
            ]
            .into_iter()
            .chain(gpus)
            .chain(gpu_pin)
            .chain(mount)
            .chain([
                e.vllm_image.clone(),
                "--model".into(),
                v.runtime_model.clone(),
                "--served-model-name".into(),
                e.vllm_served_name.clone(),
                "--quantization".into(),
                "awq_marlin".into(),
                "--dtype".into(),
                "half".into(),
                "--enable-auto-tool-choice".into(),
                "--tool-call-parser".into(),
                e.vllm_tool_parser.clone(),
                "--max-model-len".into(),
                e.vllm_max_model_len.clone(),
                "--gpu-memory-utilization".into(),
                e.vllm_gpu_util.clone(),
                "--max-num-seqs".into(),
                e.vllm_max_num_seqs.clone(),
                "--port".into(),
                "8001".into(),
            ])
            .collect();
            parts.into_iter().filter(|p| !p.is_empty()).collect()
        };
        if self.windows {
            return vec!["wsl".into(), "-e".into(), "bash".into(), "-lc".into(), docker.join(" ")];
        }
        docker
    }

    /// Launch the managed vLLM container unless disabled or something already
    /// answers. Returns true when OUR container is (being) launched.
    ///
    /// The double-bind probe overrides BOTH config sources: if something already
    /// answers `/v1/models` on the vLLM port, we are a pure observer and never
    /// start, stop or restart a container we did not launch. Never blocks startup.
    pub async fn start_managed_vllm(self: &Arc<Self>) -> bool {
        if !self.managed_intent(false) {
            return false;
        }
        if lock(&self.vllm).proc_started {
            return true;
        }
        let url = self.env.vllm_url();
        let answered = super::http::get_json(&self.clients.direct, &format!("{url}/v1/models"), &super::http::accept_json(), super::http::LOCAL_TIMEOUT).await.is_ok();
        if answered {
            tracing::info!(target: "studio.providers", "External vLLM already at {url} \u{2014} not spawning managed one");
            // Ownership went to the external process: drop "model-control" so the UI
            // never offers a restart we are not entitled to perform.
            lock(&self.vllm).external = true;
            self.refresh_vllm_model_control();
            return false;
        }
        lock(&self.vllm).external = false;
        self.refresh_vllm_model_control();

        let argv = self.docker_argv("run");
        match (self.runner)(argv).await {
            Ok(_) => {
                lock(&self.vllm).proc_started = true;
                let model = lock(&self.vllm).runtime_model.clone();
                tracing::info!(
                    target: "studio.providers",
                    "Managed vLLM starting: container={CONTAINER} image={} model={model} port={}",
                    self.env.vllm_image, self.env.vllm_port
                );
                true
            }
            Err(e) => {
                tracing::error!(target: "studio.providers", "Managed vLLM startup failed: {e}");
                false
            }
        }
    }

    /// `docker rm -f` of OUR container, only if we started one.
    pub async fn stop_managed_vllm(self: &Arc<Self>) {
        if !lock(&self.vllm).proc_started {
            return;
        }
        if let Err(e) = (self.runner)(self.docker_argv("rm")).await {
            tracing::error!(target: "studio.providers", "Managed vLLM shutdown failed: {e}");
        }
        lock(&self.vllm).proc_started = false;
    }

    /// Startup hook: managed vLLM (opt-in), best-effort, never fails the caller.
    pub async fn startup(self: &Arc<Self>) {
        self.start_managed_vllm().await;
    }

    /// Shutdown hook.
    pub async fn shutdown(self: &Arc<Self>) {
        self.stop_managed_vllm().await;
    }

    /// `lms load <id> --gpu max` fire-and-forget; the UI polls `/models` for
    /// `state == "loaded"`. Failures are logged, not surfaced synchronously.
    pub(crate) fn spawn_lms_load(self: &Arc<Self>, model_id: String) {
        let this = self.clone();
        tokio::spawn(async move {
            let Some(cli) = this.lms_cli.clone() else { return };
            match (this.runner)(vec![cli, "load".into(), model_id.clone(), "--gpu".into(), "max".into()]).await {
                Ok(o) if o.code != 0 => {
                    tracing::error!(target: "studio.providers", "lms load {model_id} failed rc={}: {}", o.code, o.stderr)
                }
                Ok(_) => {}
                Err(e) => tracing::error!(target: "studio.providers", "lms load {model_id} crashed: {e}"),
            }
        });
    }
}
