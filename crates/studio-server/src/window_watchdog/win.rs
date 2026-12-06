//! The real OS operations (Win32 over raw FFI, so no extra crates). On other
//! platforms every operation is a no-op: the watchdog never starts there.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[cfg_attr(not(windows), allow(unused_imports))] // used only by the Windows backend below
use super::{prune_dumps, WindowOps, WINDOW_EXE};
#[cfg(windows)]
use super::same_exe;

pub struct SystemOps;

#[cfg(windows)]
mod ffi {
    use std::ffi::c_void;
    pub type Handle = isize;
    pub type Bool = i32;
    pub const PROCESS_TERMINATE: u32 = 0x0001;
    pub const PROCESS_VM_READ: u32 = 0x0010;
    pub const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
    pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    pub const SYNCHRONIZE: u32 = 0x0010_0000;
    pub const WAIT_OBJECT_0: u32 = 0;

    pub type EnumWindowsProc = unsafe extern "system" fn(hwnd: isize, lparam: isize) -> Bool;

    #[link(name = "user32")]
    extern "system" {
        pub fn EnumWindows(f: EnumWindowsProc, lparam: isize) -> Bool;
        pub fn IsWindowVisible(hwnd: isize) -> Bool;
        pub fn IsHungAppWindow(hwnd: isize) -> Bool;
        pub fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        pub fn OpenProcess(access: u32, inherit: Bool, pid: u32) -> Handle;
        pub fn CloseHandle(h: Handle) -> Bool;
        pub fn TerminateProcess(h: Handle, code: u32) -> Bool;
        pub fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
        pub fn QueryFullProcessImageNameW(h: Handle, flags: u32, buf: *mut u16, len: *mut u32) -> Bool;
    }
    #[link(name = "dbghelp")]
    extern "system" {
        pub fn MiniDumpWriteDump(
            process: Handle,
            pid: u32,
            file: Handle,
            dump_type: u32,
            exception: *const c_void,
            user: *const c_void,
            callback: *const c_void,
        ) -> Bool;
    }
}

#[cfg(windows)]
fn image_path(h: ffi::Handle) -> Option<PathBuf> {
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    // SAFETY: buf/len describe a valid writable buffer.
    let ok = unsafe { ffi::QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) };
    if ok == 0 {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
}

#[cfg(windows)]
fn basename(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

#[cfg(windows)]
struct OwnedHandle(ffi::Handle);
#[cfg(windows)]
impl OwnedHandle {
    fn open(access: u32, pid: u32) -> Option<Self> {
        // SAFETY: plain Win32 call; 0 means failure.
        let h = unsafe { ffi::OpenProcess(access, 0, pid) };
        (h != 0).then_some(OwnedHandle(h))
    }
}
#[cfg(windows)]
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: we own the handle.
        unsafe { ffi::CloseHandle(self.0) };
    }
}

#[cfg(windows)]
impl WindowOps for SystemOps {
    fn window_pids(&self) -> HashMap<u32, bool> {
        struct Ctx {
            found: HashMap<u32, bool>,
            names: HashMap<u32, bool>,
        }
        unsafe extern "system" fn each(hwnd: isize, lparam: isize) -> ffi::Bool {
            // SAFETY: lparam is the &mut Ctx passed by window_pids, alive for the call.
            let ctx = &mut *(lparam as *mut Ctx);
            if ffi::IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let mut pid = 0u32;
            ffi::GetWindowThreadProcessId(hwnd, &mut pid);
            let is_ours = *ctx.names.entry(pid).or_insert_with(|| {
                OwnedHandle::open(ffi::PROCESS_QUERY_LIMITED_INFORMATION, pid)
                    .and_then(|h| image_path(h.0))
                    .map(|p| basename(&p).eq_ignore_ascii_case(WINDOW_EXE))
                    .unwrap_or(false)
            });
            if is_ours {
                let hung = ffi::IsHungAppWindow(hwnd) != 0;
                let e = ctx.found.entry(pid).or_insert(false);
                *e = *e || hung;
            }
            1
        }
        let mut ctx = Ctx { found: HashMap::new(), names: HashMap::new() };
        // SAFETY: `each` only dereferences the pointer we pass, for the duration of the call.
        unsafe { ffi::EnumWindows(each, &mut ctx as *mut Ctx as isize) };
        ctx.found
    }

    fn process_name(&self, pid: u32) -> Option<String> {
        let h = OwnedHandle::open(ffi::PROCESS_QUERY_LIMITED_INFORMATION, pid)?;
        image_path(h.0).map(|p| basename(&p))
    }

    fn process_exe(&self, pid: u32) -> Option<PathBuf> {
        let h = OwnedHandle::open(ffi::PROCESS_QUERY_LIMITED_INFORMATION, pid)?;
        image_path(h.0)
    }

    /// MiniDumpWithHandleData (0x2) of `pid`, the same "lite" dump as Python.
    fn write_dump(&self, pid: u32, dump_dir: &Path) -> Option<PathBuf> {
        use std::os::windows::io::AsRawHandle;
        if let Err(e) = std::fs::create_dir_all(dump_dir) {
            tracing::warn!(target: "studio.window_watchdog", "Cannot create dump dir: {e}");
            return None;
        }
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let path = dump_dir.join(format!("window-hang-{stamp}-{pid}.dmp"));
        let Some(proc) = OwnedHandle::open(ffi::PROCESS_QUERY_INFORMATION | ffi::PROCESS_VM_READ, pid) else {
            tracing::warn!(target: "studio.window_watchdog", "Cannot open hung window pid {pid} for a dump");
            return None;
        };
        let file = match std::fs::File::create(&path) {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(target: "studio.window_watchdog", "Cannot create dump file: {e}");
                return None;
            }
        };
        let ok = unsafe {
            ffi::MiniDumpWriteDump(
                proc.0,
                pid,
                file.as_raw_handle() as isize,
                0x2,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        let os_err = std::io::Error::last_os_error();
        drop(file);
        if ok == 0 {
            let _ = std::fs::remove_file(&path);
            tracing::warn!(target: "studio.window_watchdog", "MiniDumpWriteDump failed for pid {pid}: {os_err}");
            return None;
        }
        prune_dumps(dump_dir);
        Some(path)
    }

    fn kill_if_exe(&self, pid: u32, expected: &Path) -> bool {
        let Some(h) = OwnedHandle::open(ffi::PROCESS_TERMINATE | ffi::PROCESS_QUERY_LIMITED_INFORMATION | ffi::SYNCHRONIZE, pid) else {
            return false;
        };
        // Checked on the SAME handle we terminate: a recycled pid cannot be hit.
        match image_path(h.0) {
            Some(p) if same_exe(&p, expected) => {}
            _ => return false,
        }
        // SAFETY: handle is open with PROCESS_TERMINATE.
        if unsafe { ffi::TerminateProcess(h.0, 1) } == 0 {
            return false;
        }
        // SAFETY: SYNCHRONIZE access was requested.
        unsafe { ffi::WaitForSingleObject(h.0, 10_000) == ffi::WAIT_OBJECT_0 }
    }

    fn launch(&self, exe: &Path) -> std::io::Result<()> {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let spawn = |flags: u32| {
            let mut c = crate::process::hidden_command(exe);
            c.creation_flags(flags)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            c.spawn()
        };
        let base = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        spawn(base | CREATE_BREAKAWAY_FROM_JOB).or_else(|_| spawn(base)).map(|_| ())
    }
}

#[cfg(not(windows))]
impl WindowOps for SystemOps {
    fn window_pids(&self) -> HashMap<u32, bool> {
        HashMap::new()
    }
    fn process_name(&self, _pid: u32) -> Option<String> {
        None
    }
    fn process_exe(&self, _pid: u32) -> Option<PathBuf> {
        None
    }
    fn write_dump(&self, _pid: u32, _dump_dir: &Path) -> Option<PathBuf> {
        None
    }
    fn kill_if_exe(&self, _pid: u32, _expected: &Path) -> bool {
        false
    }
    fn launch(&self, _exe: &Path) -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "windows only"))
    }
}
