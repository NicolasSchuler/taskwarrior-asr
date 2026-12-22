//! Process and signal primitives, kept in one place: probing and stopping the hotkey worker by
//! PID, and detaching a child from the terminal's session.
//!
//! taskvoice supports Unix-like systems only (macOS and Linux). Its file locks rely on
//! `flock` semantics shared with older versions, the hotkey worker is stopped with `SIGTERM`,
//! and terminal hang-ups are detected through `poll`. Other systems have no equivalent here, so
//! a build for one stops at compile time instead of running without these safeguards.

#[cfg(not(unix))]
compile_error!(
    "taskvoice supports Unix-like systems (macOS and Linux) only: its file locks, the hotkey \
     worker's stop signal and terminal hang-up detection have no implementation elsewhere"
);

use std::io;

/// Whether `pid` can name a process to signal: positive and within `pid_t`. Zero and values that
/// wrap to negative numbers would address process groups instead.
pub(crate) fn is_valid_signal_pid(pid: u32) -> bool {
    pid > 0 && pid <= i32::MAX as u32
}

/// Whether a process with this PID exists (including one owned by another user, which answers
/// `EPERM`).
pub(crate) fn process_is_alive(pid: u32) -> bool {
    if !is_valid_signal_pid(pid) {
        return false;
    }
    // SAFETY: kill(pid, 0) only probes process existence and delivers no signal.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Send `SIGTERM` to `pid`, the way `toggle` stops a recording worker.
pub(crate) fn send_stop_signal(pid: u32) -> io::Result<()> {
    if !is_valid_signal_pid(pid) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to signal invalid PID {pid}"),
        ));
    }
    // SAFETY: sending SIGTERM to a verified capture worker PID.
    let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Whether a signal failed because the process no longer exists (`ESRCH`).
pub(crate) fn is_no_such_process(err: &io::Error) -> bool {
    err.raw_os_error() == Some(libc::ESRCH)
}

/// Start `cmd` in a new session, detached from the launching shell's controlling terminal, so a
/// closing terminal (`SIGHUP`) cannot end it.
pub(crate) fn detach_from_terminal(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: setsid() is async-signal-safe, as code between fork and exec must be.
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plausible_pids_are_probed_or_signalled() {
        assert!(!is_valid_signal_pid(0));
        assert!(!is_valid_signal_pid(u32::MAX));
        assert!(!is_valid_signal_pid((i32::MAX as u32) + 1));
        assert!(is_valid_signal_pid(42));
        assert!(send_stop_signal(0).is_err());
        assert!(send_stop_signal(u32::MAX).is_err());
        assert!(!process_is_alive(0));
        assert!(process_is_alive(std::process::id()));
    }

    #[test]
    fn a_reaped_child_is_gone_and_signalling_it_says_so() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!process_is_alive(pid));
        let err = send_stop_signal(pid).unwrap_err();
        assert!(is_no_such_process(&err), "{err}");
    }
}
