//! Ports of `web/tests/test_window_watchdog.py`.

use super::*;
use std::sync::Mutex;
#[cfg_attr(not(windows), allow(unused_imports))] // used only by the Windows real-process test
use std::time::Duration;

#[test]
fn not_due_until_hung_for_threshold() {
    let mut t = HangTracker::new(30.0, 3, 3600.0);
    assert!(t.observe(0.0, &[10]).is_empty());
    assert!(t.observe(29.0, &[10]).is_empty());
    assert_eq!(t.observe(30.0, &[10]), vec![10]);
}

#[test]
fn recovery_resets_the_clock() {
    let mut t = HangTracker::new(30.0, 3, 3600.0);
    t.observe(0.0, &[10]);
    t.observe(20.0, &[]); // pumped messages again
    assert!(t.observe(40.0, &[10]).is_empty());
    assert_eq!(t.observe(70.0, &[10]), vec![10]);
}

#[test]
fn restart_rate_limit() {
    let mut t = HangTracker::new(0.0, 2, 100.0);
    for now in [0.0, 1.0] {
        let pid = now as u32 + 1;
        assert_eq!(t.observe(now, &[pid]), vec![pid]);
        t.restarted(pid, now);
    }
    assert!(t.observe(2.0, &[9]).is_empty()); // limit reached
    assert_eq!(t.observe(101.0, &[9]), vec![9]); // first restart aged out
}

#[test]
fn enabled_flags() {
    assert!(!enabled_for(Some("0"), true, true));
    assert!(!enabled_for(None, true, false)); // dev / test servers never run it
    assert!(enabled_for(None, true, true)); // installed build
    assert!(enabled_for(Some("1"), true, false)); // forced
    assert!(!enabled_for(Some("1"), false, true)); // not Windows
    assert!(!enabled_for(Some("0"), true, false));
}

#[test]
fn window_exe_is_the_3_0_main_exe_never_a_sidecar() {
    // 3.0.0: the Rust app installs as plexar-studio.exe (the name the Python app used).
    assert_eq!(WINDOW_EXE, "plexar-studio.exe");
    assert!(!crate::instance_guard::SIDECAR_NAMES.contains(&WINDOW_EXE));
    assert!(!WINDOW_EXE.contains("server"));
}

fn main() -> PathBuf {
    PathBuf::from(format!("C:/x/{WINDOW_EXE}"))
}

/// Records what happened, in order.
struct Fake {
    name: Mutex<Option<String>>,
    order: Mutex<Vec<String>>,
    /// What the name is when kill re-checks it (a pid recycled after the first check).
    name_at_kill: Mutex<Option<String>>,
}

impl Fake {
    fn new(name: &str) -> Fake {
        Fake { name: Mutex::new(Some(name.into())), order: Mutex::new(vec![]), name_at_kill: Mutex::new(None) }
    }
    fn log(&self, s: impl Into<String>) {
        self.order.lock().unwrap().push(s.into());
    }
}

impl WindowOps for Fake {
    fn window_pids(&self) -> HashMap<u32, bool> {
        HashMap::new()
    }
    fn process_name(&self, _pid: u32) -> Option<String> {
        self.name.lock().unwrap().clone()
    }
    fn process_exe(&self, _pid: u32) -> Option<PathBuf> {
        self.name.lock().unwrap().as_ref().map(|n| PathBuf::from(format!("C:/x/{n}")))
    }
    fn write_dump(&self, _pid: u32, _d: &Path) -> Option<PathBuf> {
        self.log("dump");
        None
    }
    fn kill_if_exe(&self, _pid: u32, expected: &Path) -> bool {
        let actual = self.name_at_kill.lock().unwrap().clone().or_else(|| self.name.lock().unwrap().clone());
        if actual.map(|a| same_exe(&PathBuf::from(format!("C:/x/{a}")), expected)).unwrap_or(false) {
            self.log("kill");
            true
        } else {
            self.log("kill-refused");
            false
        }
    }
    fn launch(&self, exe: &Path) -> std::io::Result<()> {
        self.log(format!("launch {}", exe.display()));
        Ok(())
    }
}

#[test]
fn replace_refuses_anything_but_the_window() {
    for other in ["plexar-studio-rust-server.exe", "plexar-studio-rust.exe", "plexar-studio-server.exe", "notepad.exe"] {
        let f = Fake::new(other);
        assert!(!replace(&f, 1, Path::new("dumps"), &main()));
        assert!(f.order.lock().unwrap().is_empty(), "{other}: dumped or killed a non-window: {:?}", f.order.lock().unwrap());
    }
}

#[test]
fn replace_dumps_before_kill_then_relaunches() {
    let f = Fake::new(WINDOW_EXE);
    assert!(replace(&f, 1, Path::new("dumps"), &main()));
    assert_eq!(*f.order.lock().unwrap(), vec!["dump".to_string(), "kill".to_string(), format!("launch C:/x/{WINDOW_EXE}")]);
}

#[test]
fn a_pid_recycled_between_check_and_kill_is_not_killed_or_relaunched() {
    let f = Fake::new(WINDOW_EXE);
    *f.name_at_kill.lock().unwrap() = Some("plexar-studio-rust-server.exe".into());
    assert!(!replace(&f, 1, Path::new("dumps"), &main()));
    assert_eq!(*f.order.lock().unwrap(), vec!["dump".to_string(), "kill-refused".to_string()]);
}

#[test]
fn a_same_named_window_from_another_install_is_left_alone() {
    // e.g. a 2.x dev build or a second install path: same basename, different exe.
    let f = Fake::new(WINDOW_EXE);
    for elsewhere in [r"C:\Code\Personal\plexar-studio\target\debug\plexar-studio.exe", "D:/Other/Plexar-Studio/plexar-studio.exe"] {
        assert!(!replace(&f, 1, Path::new("dumps"), Path::new(elsewhere)));
    }
    assert!(f.order.lock().unwrap().is_empty(), "touched a foreign install: {:?}", f.order.lock().unwrap());
    // ...while this install's path matches regardless of case and separator.
    assert!(same_exe(Path::new(r"C:\X\PLEXAR-STUDIO.EXE"), &main()));
}

#[test]
fn a_vanished_process_is_left_alone() {
    let f = Fake::new(WINDOW_EXE);
    *f.name.lock().unwrap() = None;
    assert!(!replace(&f, 1, Path::new("dumps"), &main()));
    assert!(f.order.lock().unwrap().is_empty());
}

#[test]
fn dumps_keep_only_the_newest_three() {
    let t = tempfile::tempdir().unwrap();
    for i in 1..=5 {
        std::fs::write(t.path().join(format!("window-hang-2026010{i}-000000-{i}.dmp")), b"x").unwrap();
    }
    std::fs::write(t.path().join("unrelated.dmp"), b"x").unwrap();
    prune_dumps(t.path());
    let mut left: Vec<String> = std::fs::read_dir(t.path()).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    left.sort();
    assert_eq!(
        left,
        vec!["unrelated.dmp", "window-hang-20260103-000000-3.dmp", "window-hang-20260104-000000-4.dmp", "window-hang-20260105-000000-5.dmp"]
    );
}

#[cfg(windows)]
#[test]
fn window_probe_runs_on_this_machine() {
    let r = SystemOps.window_pids();
    // Only plexar-studio.exe windows are reported; none is fine.
    assert!(r.keys().all(|p| *p > 0));
}

#[cfg(windows)]
#[test]
fn dump_of_a_real_process_and_real_name_lookup() {
    let t = tempfile::tempdir().unwrap();
    let mut child = crate::process::hidden_command("ping").args(["-n", "30", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
    let pid = child.id();
    let ops = SystemOps;
    assert!(ops.process_name(pid).unwrap().eq_ignore_ascii_case("ping.exe"));
    // A process that has only just been created can refuse a dump (partial
    // copy) until its loader finishes; the Python test slept the same way.
    let mut path = None;
    for _ in 0..10 {
        std::thread::sleep(Duration::from_millis(300));
        path = ops.write_dump(pid, t.path());
        if path.is_some() {
            break;
        }
    }
    let path = path.expect("dump written");
    assert!(std::fs::metadata(&path).unwrap().len() > 0);
    // The real kill guard: refuses a process that is not the expected name...
    let real = ops.process_exe(pid).unwrap();
    assert!(!ops.kill_if_exe(pid, &real.with_file_name(WINDOW_EXE)));
    assert!(child.try_wait().unwrap().is_none(), "the guard must not have ended it");
    // ...nor a same-named exe in another directory...
    assert!(!ops.kill_if_exe(pid, Path::new(r"C:\Elsewhere\ping.exe")));
    assert!(child.try_wait().unwrap().is_none(), "the guard must not have ended it");
    // ...and ends it when the full path matches (a stand-in for the window exe).
    assert!(ops.kill_if_exe(pid, &real));
    let _ = child.wait();
}
