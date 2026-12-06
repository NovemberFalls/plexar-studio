//! The ONE place a child process is constructed.
//!
//! Every child the sidecar starts goes through `hidden_command` /
//! `hidden_tokio_command`, which set `CREATE_NO_WINDOW` on Windows. A console
//! child started from a GUI-subsystem parent otherwise flashes a console window
//! (studio-R-494). `tests/no_raw_command.rs` greps the crate and fails if
//! `Command::new` appears anywhere but this file.

use std::ffi::OsStr;

/// `CREATE_NO_WINDOW` from `winbase.h`.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A `std::process::Command` that never opens a console window.
pub fn hidden_command<S: AsRef<OsStr>>(program: S) -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// A `tokio::process::Command` that never opens a console window.
pub fn hidden_tokio_command<S: AsRef<OsStr>>(program: S) -> tokio::process::Command {
    tokio::process::Command::from(hidden_command(program))
}

/// Spawn `program args...` hidden, with stdio not inherited.
pub fn spawn_hidden<S, I, A>(program: S, args: I) -> std::io::Result<std::process::Child>
where
    S: AsRef<OsStr>,
    I: IntoIterator<Item = A>,
    A: AsRef<OsStr>,
{
    hidden_command(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
}
