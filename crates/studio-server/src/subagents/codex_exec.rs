//! `codex exec` runs LED BY a pane, listed with that pane's subagents.
//!
//! An orchestrator in a pane (Claude Code, a script, anything) that shells out to
//! `codex exec` starts a headless Codex: it has no terminal, so it is never a pane
//! and carries no `parent_id`. Its lineage is still exact: every process started
//! inside a pane inherits that pane's `PLEXAR_SESSION_ID` (`launch.rs`). Every
//! [`TICK`] the process table is read once; a `codex exec` process carrying a live
//! pane's id is listed under that pane, and stays listed after it exits.
//!
//! The environment is the lineage because the process tree is not one: measured
//! 2026-12-17 on Windows, the shell between Claude Code and `codex exec` had
//! already exited, so the run's parent chain ended two processes up. Ancestry is
//! kept as the fallback for a launcher that scrubs the environment.
//!
//! Process -> rollout is the one inference: the `exec` rollout in the process's
//! directory whose `session_meta` was stamped nearest the process's start
//! (`codex exec resume <id>`: the rollout with that id). An `--ephemeral` run
//! writes none: it is listed from its process alone, with no text to show.
//! shortcut: two runs started in one directory in the same instant can swap
//! transcripts; upgrade if Codex ever records its pid in the rollout.
//!
//! OBSERVE ONLY: nothing is signalled, and no file handle is enumerated. The
//! table gives pid, parent and start time; of a codex process also argv, cwd and
//! that one environment variable (the rest of its environment is never kept).

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Once};
use std::time::{Duration, SystemTime};

use super::{epoch, iso, mtime, tail_records, MAX_PER_SESSION, SHOW_FINISHED_FOR_S};
use crate::codex::usage::{same_directory, session_metas};
use crate::pty_manager::PtyManager;

const TICK: Duration = Duration::from_secs(3);
/// A rollout is stamped moments after its process starts; the clocks are the same.
const BORN_BEFORE_S: f64 = 5.0;
const BORN_AFTER_S: f64 = 300.0;
/// Lines of a rollout read for its prompt and model (they sit in the first dozen).
const DESCRIBE_LINES: usize = 200;
const DESCRIPTION_CHARS: usize = 80;

/// One row of the process table. `cmd`, `cwd` and `pane` are filled for codex processes only.
#[derive(Clone, Debug, Default)]
pub(super) struct Proc {
    pub pid: u32,
    pub parent: Option<u32>,
    /// Epoch seconds.
    pub start: u64,
    pub name: String,
    pub cmd: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Its `PLEXAR_SESSION_ID`.
    pub pane: Option<String>,
    /// Its `CLAUDE_CODE_SESSION_ID`: the Claude conversation whose tool started it.
    pub claude: Option<String>,
}

type Key = (u32, u64); // pid + start time: a reused pid is a different run

struct Run {
    kind: &'static str,
    pane: String,
    key: Key,
    started: f64,
    /// Its rollout, once written and found. Never for an `--ephemeral` run or non-codex run.
    path: Option<PathBuf>,
    ephemeral: bool,
    resume: Option<String>,
    cwd: Option<String>,
    model: Option<String>,
    description: Option<String>,
    /// None while the process lives; then whether it finished its turn, and when it was seen gone.
    ended: Option<(bool, f64)>,
}

impl Run {
    /// The run-log entry for this run; `parent_title` is filled by the caller.
    fn log_entry(&self, now: f64) -> Value {
        let done = self.ended.is_none_or(|(d, _)| d);
        let log_kind = if self.kind == "codex" { "codex_exec" } else { self.kind };
        json!({
            "id": format!("{}:{}", self.kind, self.id()), "kind": log_kind, "parent_session_id": self.pane, "cwd": self.cwd,
            "description": self.description, "model": self.model, "started": iso(SystemTime::UNIX_EPOCH + Duration::from_secs_f64(self.started)),
            "ended": iso(SystemTime::UNIX_EPOCH + Duration::from_secs_f64(now)), "status": if done { "done" } else { "stopped" },
            "result_preview": self.path.as_deref().and_then(latest_text), "transcript_path": self.path.as_ref().map(|p| p.to_string_lossy().to_string()), "ts": now,
        })
    }

    /// Stable for the life of the row, and never a path: pid + start time.
    fn id(&self) -> String {
        format!("{}-{}", self.key.0, self.key.1)
    }
}

#[derive(Default)]
pub(super) struct Watch {
    runs: Vec<Run>,
    /// Run-log entries for runs that ended since the last drain (taken once per run, at the transition).
    done: Vec<Value>,
}

static WATCH: LazyLock<Mutex<Watch>> = LazyLock::new(Default::default);

fn watch() -> std::sync::MutexGuard<'static, Watch> {
    WATCH.lock().unwrap_or_else(|p| p.into_inner())
}

fn stem(name: &str) -> String {
    Path::new(name).file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default()
}

/// Classify a headless CLI sub-invocation led by a pane.
/// The npm `node codex.js` wrapper above `codex exec` is skipped: one run, one row.
fn exec_kind(p: &Proc) -> Option<&'static str> {
    match stem(&p.name).as_str() {
        "codex" if p.cmd.iter().skip(1).any(|a| a == "exec" || a == "e") => Some("codex"),
        "claude" if p.cmd.iter().skip(1).any(|a| a == "-p" || a == "--print") => Some("claude-code"),
        "agy" if p.cmd.iter().skip(1).any(|a| a == "-p" || a == "--print" || a == "--prompt") => Some("antigravity"),
        "plexar-harness" => Some("plexar-harness"),
        _ => None,
    }
}

/// The native `codex` binary running its `exec` subcommand (`e` is its alias).
#[cfg(test)]
fn is_exec(p: &Proc) -> bool {
    exec_kind(p) == Some("codex")
}

/// The pane that leads `p`: the live pane whose id it inherited, else the pane
/// it descends from. A "parent" born after its child is a reused pid, not an
/// ancestor, and ends the walk.
fn owner<'a>(procs: &HashMap<u32, Proc>, panes: &'a HashMap<u32, String>, p: &Proc) -> Option<&'a str> {
    if let Some(pane) = panes.values().find(|id| Some(id.as_str()) == p.pane.as_deref()) {
        return Some(pane);
    }
    let mut cur = p;
    for _ in 0..64 {
        let parent = procs.get(&cur.parent?)?;
        if parent.start > cur.start {
            return None;
        }
        if let Some(pane) = panes.get(&parent.pid) {
            return Some(pane);
        }
        cur = parent;
    }
    None
}

/// `-C x`, `--cd x` or `--cd=x`.
fn flag<'a>(cmd: &'a [String], short: &str, long: &str) -> Option<&'a str> {
    let eq = format!("{long}=");
    cmd.iter().enumerate().find_map(|(i, a)| {
        if a == short || a == long {
            cmd.get(i + 1).map(String::as_str)
        } else {
            a.strip_prefix(&eq)
        }
    })
}

/// Where the run works: `-C`, resolved against the process's own directory.
fn exec_cwd(p: &Proc) -> Option<String> {
    match (flag(&p.cmd, "-C", "--cd"), &p.cwd) {
        (Some(c), Some(base)) => Some(base.join(c).to_string_lossy().into_owned()),
        (Some(c), None) => Some(c.to_string()),
        (None, base) => base.as_ref().map(|b| b.to_string_lossy().into_owned()),
    }
}

/// The session id of `codex exec resume <id>`.
fn resume_id(cmd: &[String]) -> Option<&str> {
    let at = cmd.iter().position(|a| a == "resume")?;
    cmd[at + 1..].iter().map(String::as_str).find(|a| a.len() == 36 && a.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
}

fn meta_epoch(meta: &Value) -> Option<f64> {
    let ts = meta.get("timestamp")?.as_str()?;
    chrono::DateTime::parse_from_rfc3339(ts).ok().map(|d| d.timestamp_millis() as f64 / 1000.0)
}

fn meta_id(meta: &Value) -> Option<String> {
    ["id", "session_id"].iter().find_map(|k| meta.get(*k).and_then(Value::as_str)).filter(|s| !s.is_empty()).map(str::to_string)
}

/// The rollout this run writes, never one in `taken`.
fn pick(r: &Run, root: Option<&Path>, taken: &HashSet<PathBuf>) -> Option<PathBuf> {
    let start = r.started;
    if let Some(rid) = r.resume.as_deref() {
        return session_metas(root, start, Some(rid)).into_iter().find_map(|(path, meta)| (meta_id(&meta).as_deref() == Some(rid) && !taken.contains(&path)).then_some(path));
    }
    let cwd = r.cwd.as_deref()?;
    session_metas(root, start - BORN_BEFORE_S, None)
        .into_iter()
        .filter(|(path, meta)| {
            !taken.contains(path)
                && meta.get("source").and_then(Value::as_str) == Some("exec")
                && meta.get("thread_source").is_none_or(|v| v.as_str() == Some("user"))
                && meta.get("cwd").and_then(Value::as_str).is_some_and(|c| same_directory(c, cwd))
        })
        .filter_map(|(path, meta)| {
            let born = meta_epoch(&meta)? - start;
            (-BORN_BEFORE_S..=BORN_AFTER_S).contains(&born).then_some((born.abs(), path))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, path)| path)
}

/// What to call a run before (or without) its rollout: the prompt when it is on
/// the command line, else where it works.
fn label(p: &Proc, cwd: Option<&str>, kind: &str) -> Option<String> {
    let prompt = p.cmd.last().filter(|a| a.contains(char::is_whitespace)).map(|a| squeeze(a));
    prompt.or_else(|| {
        let prefix = if kind == "codex" { "codex exec" } else { kind };
        Some(format!("{prefix} in {}", Path::new(cwd?).file_name()?.to_string_lossy()))
    })
}

fn squeeze(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(DESCRIPTION_CHARS).collect()
}

/// The prompt (first user text that is not an injected `<context>` block) and
/// the model, from the head of the rollout.
fn describe(path: &Path) -> (Option<String>, Option<String>) {
    let (mut prompt, mut model) = (None, None);
    let Ok(f) = std::fs::File::open(path) else { return (None, None) };
    for line in BufReader::new(f).lines().take(DESCRIBE_LINES).map_while(Result::ok) {
        let Ok(rec) = serde_json::from_str::<Value>(&line) else { continue };
        let p = &rec["payload"];
        if model.is_none() && rec["type"] == "turn_context" {
            model = p["model"].as_str().map(str::to_string);
        }
        if prompt.is_none() && p["type"] == "message" && p["role"] == "user" {
            prompt = p["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["text"].as_str())
                .map(str::trim)
                .find(|t| !t.is_empty() && !t.starts_with('<'))
                .map(squeeze);
        }
        if prompt.is_some() && model.is_some() {
            break;
        }
    }
    (prompt, model)
}

/// True when the rollout ends on `task_complete`; the token counts around it never decide.
fn finished(path: &Path) -> bool {
    tail_records(path, |rec| match (rec["type"].as_str(), rec["payload"]["type"].as_str()) {
        (Some("event_msg"), Some("task_complete")) => Some(true),
        (Some("event_msg"), Some("token_count")) => None,
        (Some("event_msg" | "response_item"), _) => Some(false),
        _ => None,
    })
    .unwrap_or(false)
}

/// The run's final answer, else its latest assistant text.
fn latest_text(path: &Path) -> Option<String> {
    tail_records(path, |rec| {
        let p = &rec["payload"];
        let text = if p["type"] == "task_complete" {
            p["last_agent_message"].as_str().unwrap_or_default().to_string()
        } else if p["type"] == "message" && p["role"] == "assistant" {
            p["content"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("\n")
        } else {
            return None;
        };
        let text = text.trim().to_string();
        (!text.is_empty()).then_some(text)
    })
}

impl Watch {
    /// One pass over the process table. `panes`: pty child pid -> pane id, live panes only.
    pub(super) fn observe(&mut self, procs: &HashMap<u32, Proc>, panes: &HashMap<u32, String>, root: Option<&Path>, now: f64) {
        let live: HashSet<&str> = panes.values().map(String::as_str).collect();
        let running: HashSet<Key> = procs.values().filter(|p| !panes.contains_key(&p.pid) && exec_kind(p).is_some()).map(|p| (p.pid, p.start)).collect();
        for r in &mut self.runs {
            if r.ended.is_none() && !running.contains(&r.key) {
                // Without a rollout there is nothing to say it did not finish.
                r.ended = Some((r.path.as_deref().is_none_or(finished), now));
                self.done.push(r.log_entry(now));
            }
        }
        // A closed pane takes its rows with it; an ended run leaves when the sidebar stops showing it.
        self.runs.retain(|r| live.contains(r.pane.as_str()) && r.ended.is_none_or(|(_, at)| now - at <= SHOW_FINISHED_FOR_S));

        let known: HashSet<Key> = self.runs.iter().map(|r| r.key).collect();
        for p in procs.values().filter(|p| !panes.contains_key(&p.pid) && !known.contains(&(p.pid, p.start))) {
            let Some(kind) = exec_kind(p) else { continue };
            let Some(pane) = owner(procs, panes, p) else { continue };
            let cwd = exec_cwd(p);
            self.runs.push(Run {
                kind,
                pane: pane.to_string(),
                key: (p.pid, p.start),
                started: p.start as f64,
                path: None,
                ephemeral: p.cmd.iter().any(|a| a == "--ephemeral"),
                resume: if kind == "codex" { resume_id(&p.cmd).map(str::to_string) } else { None },
                model: flag(&p.cmd, "-m", "--model").map(str::to_string),
                description: label(p, cwd.as_deref(), kind),
                cwd,
                ended: None,
            });
        }
        self.runs.sort_by(|a, b| a.started.total_cmp(&b.started).then(a.key.cmp(&b.key))); // the earlier process claims first

        // A rollout appears moments after its process; one that never does is not searched for forever.
        let mut taken: HashSet<PathBuf> = self.runs.iter().filter_map(|r| r.path.clone()).collect();
        for r in &mut self.runs {
            let searching = r.kind == "codex" && r.path.is_none() && r.ended.is_none() && !r.ephemeral && (r.resume.is_some() || now - r.started <= BORN_AFTER_S);
            if !searching {
                continue;
            }
            let Some(path) = pick(r, root, &taken) else { continue };
            // The rollout knows the prompt and model better than the command line does.
            let (prompt, model) = describe(&path);
            r.description = prompt.or(r.description.take());
            r.model = model.or(r.model.take());
            taken.insert(path.clone());
            r.path = Some(path);
        }
    }

    /// `{pane id: [rows]}`, oldest first, in the shape of the Claude subagent rows.
    pub(super) fn rows(&self) -> HashMap<String, Vec<Value>> {
        let mut out: HashMap<String, Vec<(f64, Value)>> = HashMap::new();
        for r in &self.runs {
            let started = SystemTime::UNIX_EPOCH + Duration::from_secs_f64(r.started);
            let status = match r.ended {
                None => "running",
                Some((true, _)) => "done",
                Some((false, _)) => "stopped",
            };
            let updated = r.path.as_deref().and_then(mtime).or(r.ended.map(|(_, at)| SystemTime::UNIX_EPOCH + Duration::from_secs_f64(at))).unwrap_or(started);
            out.entry(r.pane.clone()).or_default().push((
                r.started,
                json!({
                    "id": r.id(),
                    "agent_type": r.kind,
                    "description": r.description.clone().unwrap_or_default(),
                    "model": r.model,
                    "status": status,
                    "started_at": iso(started),
                    "updated_at": iso(updated),
                }),
            ));
        }
        out.into_iter()
            .map(|(pane, mut rows)| {
                rows.sort_by(|a, b| a.0.total_cmp(&b.0));
                let skip = rows.len().saturating_sub(MAX_PER_SESSION);
                (pane, rows.into_iter().skip(skip).map(|(_, v)| v).collect())
            })
            .collect()
    }

    /// `{"id", "text"}` for a run of this pane. The id is matched against listed
    /// runs only, so it never becomes a path.
    pub(super) fn report(&self, pane: &str, id: &str) -> Option<Value> {
        let r = self.runs.iter().find(|r| r.pane == pane && r.id() == id)?;
        let text = match &r.path {
            Some(path) => latest_text(path),
            None if r.kind != "codex" => Some(format!("Headless {} run (pid {})", r.kind, r.key.0)),
            None if r.ephemeral => Some("Started with --ephemeral: Codex keeps no transcript of this run.".to_string()),
            None => None,
        };
        Some(json!({"id": id, "text": text}))
    }
}

fn env(p: &sysinfo::Process, key: &str) -> Option<String> {
    p.environ().iter().find_map(|kv| kv.to_string_lossy().strip_prefix(key).map(str::to_string))
}

/// The process table: every process's lineage; argv, cwd and pane id of candidate CLI runs.
fn scan(skip_pids: &HashSet<u32>) -> HashMap<u32, Proc> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    let targets: Vec<_> = sys
        .processes()
        .iter()
        .filter(|(pid, p)| {
            !skip_pids.contains(&pid.as_u32())
                && matches!(stem(&p.name().to_string_lossy()).as_str(), "codex" | "claude" | "agy" | "plexar-harness")
        })
        .map(|(pid, _)| *pid)
        .collect();
    if !targets.is_empty() {
        let detail = ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always).with_cwd(UpdateKind::Always).with_environ(UpdateKind::Always);
        sys.refresh_processes_specifics(ProcessesToUpdate::Some(&targets), false, detail);
    }
    sys.processes()
        .iter()
        .map(|(pid, p)| {
            let proc_ = Proc {
                pid: pid.as_u32(),
                parent: p.parent().map(|x| x.as_u32()),
                start: p.start_time(),
                name: p.name().to_string_lossy().into_owned(),
                cmd: p.cmd().iter().map(|a| a.to_string_lossy().into_owned()).collect(),
                cwd: p.cwd().map(Path::to_path_buf),
                pane: env(p, "PLEXAR_SESSION_ID="),
                claude: env(p, "CLAUDE_CODE_SESSION_ID="),
            };
            (proc_.pid, proc_)
        })
        .collect()
}

/// BLOCKING (process table, rollout heads): call from `spawn_blocking`.
fn tick(mgr: &PtyManager) {
    let panes: HashMap<u32, String> = mgr.all().into_iter().filter(|s| s.is_alive()).filter_map(|s| Some((s.pty.as_ref()?.pid()?, s.id.clone()))).collect();
    // No pane, nothing to attribute: skip the process table.
    let skip_pids: HashSet<u32> = panes.keys().copied().collect();
    let mut procs = if panes.is_empty() { HashMap::new() } else { scan(&skip_pids) };
    // The Claude conversation that started a run beats the inherited pane id: a
    // Claude Code daemon job keeps the id of whichever pane started the daemon,
    // while the pane now showing that job's conversation is the real leader.
    if procs.values().any(|p| p.claude.is_some()) {
        let convs: HashMap<String, String> = mgr.all().into_iter().filter(|s| s.is_alive()).filter_map(|s| Some((mgr.shown_conversation(&s)?, s.id.clone()))).collect();
        for p in procs.values_mut() {
            if let Some(pane) = p.claude.as_ref().and_then(|c| convs.get(c)) {
                p.pane = Some(pane.clone());
            }
        }
    }
    let done = {
        let mut w = watch();
        w.observe(&procs, &panes, None, epoch(SystemTime::now()));
        std::mem::take(&mut w.done)
    };
    for mut e in done {
        e["parent_title"] = json!(e["parent_session_id"].as_str().and_then(|id| mgr.get_terminal(id)).map(|s| s.meta.lock().unwrap_or_else(|p| p.into_inner()).name.clone()));
        crate::runlog::record(e);
    }
}

/// Start the watcher once, on the server's runtime. A no-op outside one.
pub(super) fn start(mgr: Arc<PtyManager>) {
    static ONCE: Once = Once::new();
    let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
    ONCE.call_once(|| {
        rt.spawn(async move {
            let mut every = tokio::time::interval(TICK);
            loop {
                every.tick().await;
                let m = mgr.clone();
                let _ = tokio::task::spawn_blocking(move || tick(&m)).await;
            }
        });
    });
}

pub(super) fn rows() -> HashMap<String, Vec<Value>> {
    watch().rows()
}

pub(super) fn report(pane: &str, id: &str) -> Option<Value> {
    watch().report(pane, id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const SID: &str = "01a285c9-7b1b-7d40-b871-4e35d29f0bf2";
    const T0: u64 = 1_797_540_900;
    const NOW: f64 = T0 as f64 + 3.0;

    fn proc_(pid: u32, parent: u32, start: u64, name: &str, cmd: &[&str], cwd: Option<&Path>) -> (u32, Proc) {
        (pid, Proc { pid, parent: Some(parent), start, name: name.into(), cmd: cmd.iter().map(|s| s.to_string()).collect(), cwd: cwd.map(Path::to_path_buf), pane: None, claude: None })
    }

    fn stamp(epoch: u64) -> String {
        chrono::DateTime::from_timestamp(epoch as i64, 0).unwrap().to_rfc3339()
    }

    /// A rollout as Codex 0.178 writes it; `done` appends the closing records.
    fn rollout(root: &Path, id: &str, source: &str, cwd: &Path, born: u64, done: bool) -> PathBuf {
        let path = root.join(format!("rollout-x-{id}.jsonl"));
        let mut recs = vec![
            json!({"type": "session_meta", "payload": {"id": id, "timestamp": stamp(born), "cwd": cwd, "source": source, "thread_source": "user"}}),
            json!({"type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "<environment_context>\n x"}]}}),
            json!({"type": "turn_context", "payload": {"model": "gpt-6.3-astra"}}),
            json!({"type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Read TASK.md\n and do it."}]}}),
            json!({"type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "working on it"}]}}),
        ];
        if done {
            recs.push(json!({"type": "event_msg", "payload": {"type": "task_complete", "last_agent_message": "All six done."}}));
            recs.push(json!({"type": "event_msg", "payload": {"type": "token_count"}}));
        }
        fs::write(&path, recs.iter().map(|r| r.to_string() + "\n").collect::<String>()).unwrap();
        path
    }

    /// As measured on Windows: codex.exe exec(50) <- node codex.js exec(40) <- sh(30) <- a parent
    /// that has exited. Only the inherited pane id ties the run to pane-a (pty child 10).
    fn tree(work: &Path) -> HashMap<u32, Proc> {
        let mut t = HashMap::from([
            proc_(10, 1, T0 - 1000, "claude.exe", &[], None),
            proc_(30, 29, T0, "sh.exe", &[], None),
            proc_(40, 30, T0, "node.exe", &["node", "codex.js", "exec", "stdin"], None),
            proc_(50, 40, T0, "codex.exe", &["codex.exe", "exec", "-m", "gpt-x", "-C", &work.to_string_lossy(), "-"], Some(Path::new("C:/elsewhere"))),
        ]);
        t.get_mut(&50).unwrap().pane = Some("pane-a".into());
        t
    }

    fn panes() -> HashMap<u32, String> {
        HashMap::from([(10, "pane-a".to_string())])
    }

    #[test]
    fn an_exec_run_is_listed_under_the_pane_that_leads_it_and_outlives_its_process() {
        let (root, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut procs = tree(work.path());
        let mut w = Watch::default();

        // Seen before its rollout exists: listed at once, named for where it works.
        w.observe(&procs, &panes(), Some(root.path()), NOW);
        let rows = w.rows();
        assert_eq!(rows.keys().collect::<Vec<_>>(), ["pane-a"], "one run, not one per wrapper process");
        let row = rows["pane-a"][0].clone();
        let id = format!("50-{T0}");
        assert_eq!(row.as_object().unwrap().keys().collect::<Vec<_>>(), ["id", "agent_type", "description", "model", "status", "started_at", "updated_at"]);
        assert_eq!((row["id"].as_str(), row["agent_type"].as_str(), row["status"].as_str(), row["model"].as_str()), (Some(id.as_str()), Some("codex"), Some("running"), Some("gpt-x")));
        assert_eq!(row["description"], format!("codex exec in {}", work.path().file_name().unwrap().to_string_lossy()));
        assert_eq!(w.report("pane-a", &id).unwrap()["text"], Value::Null);

        // The rollout appears: same row, now with the prompt and the latest text.
        rollout(root.path(), SID, "exec", work.path(), T0 + 1, false);
        w.observe(&procs, &panes(), Some(root.path()), NOW + 3.0);
        let row = w.rows()["pane-a"][0].clone();
        assert_eq!((row["id"].as_str(), row["description"].as_str(), row["model"].as_str()), (Some(id.as_str()), Some("Read TASK.md and do it."), Some("gpt-6.3-astra")));
        assert_eq!(w.report("pane-a", &id).unwrap()["text"], "working on it");
        assert!(w.report("pane-b", &id).is_none() && w.report("pane-a", "../x").is_none() && w.report("pane-a", SID).is_none());

        // The process exits having finished its turn: the row stays, done, with the final answer.
        rollout(root.path(), SID, "exec", work.path(), T0 + 1, true);
        procs.retain(|pid, _| *pid == 10);
        w.observe(&procs, &panes(), Some(root.path()), NOW + 600.0);
        assert_eq!(w.rows()["pane-a"][0]["status"], "done");
        assert_eq!(w.report("pane-a", &id).unwrap()["text"], "All six done.");

        // ...until the sidebar's window for finished agents has passed.
        w.observe(&procs, &panes(), Some(root.path()), NOW + 600.0 + SHOW_FINISHED_FOR_S);
        assert_eq!(w.rows()["pane-a"].len(), 1);
        w.observe(&procs, &panes(), Some(root.path()), NOW + 601.0 + SHOW_FINISHED_FOR_S);
        assert!(w.rows().is_empty());
    }

    #[test]
    fn a_killed_run_is_stopped_and_a_closed_pane_takes_its_rows() {
        let (root, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        rollout(root.path(), SID, "exec", work.path(), T0, false);
        let mut procs = tree(work.path());
        let mut w = Watch::default();
        w.observe(&procs, &panes(), Some(root.path()), NOW);
        procs.remove(&50);
        w.observe(&procs, &panes(), Some(root.path()), NOW + 9.0);
        assert_eq!(w.rows()["pane-a"][0]["status"], "stopped");
        w.observe(&procs, &HashMap::new(), Some(root.path()), NOW + 12.0);
        assert!(w.rows().is_empty());
    }

    #[test]
    fn an_ephemeral_run_is_listed_from_its_process_alone() {
        let (root, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        // Another run's rollout in the same directory at the same moment must not be borrowed.
        rollout(root.path(), SID, "exec", work.path(), T0, false);
        let mut procs = tree(work.path());
        procs.get_mut(&50).unwrap().cmd = ["codex.exe", "exec", "--ephemeral", "--json", "Fix the  flaky\ntest"].iter().map(|s| s.to_string()).collect();
        procs.get_mut(&50).unwrap().cwd = Some(work.path().to_path_buf());
        let mut w = Watch::default();
        w.observe(&procs, &panes(), Some(root.path()), NOW);
        let row = w.rows()["pane-a"][0].clone();
        assert_eq!((row["description"].as_str(), row["status"].as_str(), row["model"].as_str()), (Some("Fix the flaky test"), Some("running"), None));
        assert!(w.report("pane-a", row["id"].as_str().unwrap()).unwrap()["text"].as_str().unwrap().contains("--ephemeral"));
        procs.remove(&50);
        w.observe(&procs, &panes(), Some(root.path()), NOW + 60.0);
        assert_eq!(w.rows()["pane-a"][0]["status"], "done");
    }

    #[test]
    fn only_this_processs_own_rollout_binds() {
        let (root, work, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        // A pane's own interactive Codex, another directory's run, and yesterday's run here.
        rollout(root.path(), "11111111-1111-1111-1111-111111111111", "cli", work.path(), T0, false);
        rollout(root.path(), "22222222-2222-2222-2222-222222222222", "exec", other.path(), T0, false);
        rollout(root.path(), "33333333-3333-3333-3333-333333333333", "exec", work.path(), T0 - 86_400, false);
        let mut w = Watch::default();
        w.observe(&tree(work.path()), &panes(), Some(root.path()), NOW);
        assert_eq!(w.report("pane-a", &format!("50-{T0}")).unwrap()["text"], Value::Null);

        // Two runs in one directory: each process takes the rollout born nearest its own start.
        let first = rollout(root.path(), "44444444-4444-4444-4444-444444444444", "exec", work.path(), T0 + 1, false);
        let second = rollout(root.path(), "55555555-5555-5555-5555-555555555555", "exec", work.path(), T0 + 41, false);
        let mut procs = tree(work.path());
        procs.extend([proc_(60, 30, T0 + 40, "codex", &["codex", "e", "-"], Some(work.path()))]);
        procs.get_mut(&60).unwrap().pane = Some("pane-a".into());
        w.observe(&procs, &panes(), Some(root.path()), T0 as f64 + 45.0);
        assert_eq!(w.runs.iter().map(|r| r.path.clone().unwrap()).collect::<Vec<_>>(), [first, second]);
    }

    #[test]
    fn lineage_is_the_inherited_pane_id_then_ancestry_and_never_a_reused_pid() {
        let work = tempfile::tempdir().unwrap();
        let none = |procs: &HashMap<u32, Proc>, panes: &HashMap<u32, String>| {
            let mut w = Watch::default();
            w.observe(procs, panes, Some(work.path()), NOW);
            w.rows().keys().cloned().collect::<Vec<_>>()
        };
        // The id of a pane that is not live here (another Studio, a closed pane) leads nowhere.
        assert!(none(&tree(work.path()), &HashMap::from([(999, "pane-z".to_string())])).is_empty());

        // Environment scrubbed, tree intact: the pane it descends from.
        let mut procs = tree(work.path());
        procs.get_mut(&50).unwrap().pane = None;
        assert!(none(&procs, &panes()).is_empty(), "sh(30)'s parent is gone");
        procs.extend([proc_(29, 10, T0 - 5, "bash.exe", &[], None)]);
        assert_eq!(none(&procs, &panes()), ["pane-a"]);

        // bash(29) died and its pid now names a younger process that a pane does own.
        procs.extend([proc_(29, 77, T0 + 500, "other.exe", &[], None), proc_(77, 1, T0 - 5, "cmd.exe", &[], None)]);
        assert!(none(&procs, &HashMap::from([(77, "pane-y".to_string())])).is_empty());

        // A TUI codex and the app-server are not exec runs.
        assert!(!is_exec(&proc_(1, 1, 0, "codex.exe", &["codex.exe"], None).1));
        assert!(!is_exec(&proc_(1, 1, 0, "codex.exe", &["codex.exe", "app-server", "daemon"], None).1));
        assert!(!is_exec(&proc_(1, 1, 0, "codex-code-mode-host.exe", &["x", "exec"], None).1));
    }

    #[test]
    fn resume_binds_the_named_rollout_whatever_its_age() {
        let (root, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let day = root.path().join("2026").join("11").join("02");
        fs::create_dir_all(&day).unwrap();
        rollout(&day, SID, "exec", work.path(), T0 - 4_000_000, true);
        let mut procs = tree(work.path());
        procs.get_mut(&50).unwrap().cmd = ["codex.exe", "exec", "resume", SID, "go on"].iter().map(|s| s.to_string()).collect();
        let mut w = Watch::default();
        w.observe(&procs, &panes(), Some(root.path()), NOW + 4000.0);
        assert_eq!(w.report("pane-a", &format!("50-{T0}")).unwrap()["text"], "All six done.");
    }

    #[test]
    fn headless_claude_agy_and_plexar_harness_attribute_and_skip_root_panes() {
        let work = tempfile::tempdir().unwrap();
        let mut procs = HashMap::from([
            // Root pane processes (must be skipped even with -p or plexar-harness).
            proc_(10, 1, T0 - 1000, "claude.exe", &["claude.exe", "-p", "root pane"], Some(work.path())),
            proc_(11, 1, T0 - 1000, "agy.exe", &["agy.exe", "-p", "root agy"], Some(work.path())),
            proc_(12, 1, T0 - 1000, "plexar-harness.exe", &["plexar-harness.exe"], Some(work.path())),
            // Child headless runs.
            proc_(20, 10, T0, "claude.exe", &["claude.exe", "-p", "summarize diff"], Some(work.path())),
            proc_(21, 11, T0 + 1, "agy.exe", &["agy.exe", "--print", "check status"], Some(work.path())),
            proc_(22, 12, T0 + 2, "plexar-harness.exe", &["plexar-harness.exe", "run"], Some(work.path())),
        ]);
        for pid in [20, 21, 22] {
            procs.get_mut(&pid).unwrap().pane = Some("pane-a".into());
        }
        let panes = HashMap::from([
            (10, "pane-a".to_string()),
            (11, "pane-b".to_string()),
            (12, "pane-c".to_string()),
        ]);
        let mut w = Watch::default();
        w.observe(&procs, &panes, None, NOW);
        let rows = w.rows();
        assert_eq!(rows.keys().collect::<Vec<_>>(), ["pane-a"]);
        let a_rows = &rows["pane-a"];
        assert_eq!(a_rows.len(), 3);
        assert_eq!(a_rows[0]["agent_type"], "claude-code");
        assert_eq!(a_rows[0]["description"], "summarize diff");
        assert_eq!(a_rows[1]["agent_type"], "antigravity");
        assert_eq!(a_rows[1]["description"], "check status");
        assert_eq!(a_rows[2]["agent_type"], "plexar-harness");
        assert_eq!(
            a_rows[2]["description"],
            format!("plexar-harness in {}", work.path().file_name().unwrap().to_string_lossy())
        );
        assert_eq!(
            w.report("pane-a", a_rows[0]["id"].as_str().unwrap()).unwrap()["text"],
            "Headless claude-code run (pid 20)"
        );
        assert_eq!(
            w.report("pane-a", a_rows[1]["id"].as_str().unwrap()).unwrap()["text"],
            "Headless antigravity run (pid 21)"
        );
        assert_eq!(
            w.report("pane-a", a_rows[2]["id"].as_str().unwrap()).unwrap()["text"],
            "Headless plexar-harness run (pid 22)"
        );
        assert!(!is_exec(&procs[&20]) && !is_exec(&procs[&21]) && !is_exec(&procs[&22]));
    }

    /// Diagnostic, not a check: `cargo test -p studio-server --lib live_process_table -- --ignored --nocapture`
    /// prints every `codex exec` on this machine with the pane id it carries and its ancestry.
    #[test]
    #[ignore]
    fn live_process_table() {
        let procs = scan(&HashSet::new());
        for p in procs.values().filter(|p| exec_kind(p).is_some()) {
            println!("exec kind={:?} pid={} start={} pane={:?} cwd={:?} resume={:?}", exec_kind(p), p.pid, p.start, p.pane, exec_cwd(p), resume_id(&p.cmd));
            let mut cur = p;
            while let Some(parent) = cur.parent.and_then(|x| procs.get(&x)) {
                println!("  <- {} {} (start {})", parent.pid, parent.name, parent.start);
                cur = parent;
            }
        }
    }
}
