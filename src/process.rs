//! Process and signal primitives, kept in one place: probing and stopping the hotkey worker by
//! PID, detaching a child from the terminal's session, and ending a command together with the
//! processes it started.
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

/// Whether `name` is one of taskvoice's own variables (`TASKVOICE_*`). Keys can be set that way
/// (`TASKVOICE_LLM_API_KEY`), and the hotkey worker's carry a capture's instructions, so none of
/// them goes to a program taskvoice runs ([`without_taskvoice_variables`]).
pub(crate) fn is_taskvoice_variable(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b"TASKVOICE_")
}

/// Leave every `TASKVOICE_*` variable of taskvoice's environment out of the one `cmd` inherits:
/// for every program taskvoice runs that is not taskvoice itself (Taskwarrior and so its hooks,
/// `asr.command`, the editor, the clipboard and notification programs, Git, a coding agent's own
/// command). `behavior.on_event` gets the event's variables instead. Variables set on `cmd` afterwards are passed as usual.
pub(crate) fn without_taskvoice_variables(
    cmd: &mut std::process::Command,
) -> &mut std::process::Command {
    for (name, _) in std::env::vars_os() {
        if is_taskvoice_variable(&name) {
            cmd.env_remove(name);
        }
    }
    cmd
}

/// Ends a child's whole process group with `SIGKILL` when dropped, unless [`disarm`] was called:
/// a command that times out, is cancelled or misbehaves is ended together with the processes it
/// started. The child must have been spawned as the leader of its own group
/// (`process_group(0)`), and the guard must be dropped before the leader is reaped, so the group
/// ID cannot belong to anything else yet.
///
/// [`disarm`]: ProcessGroupGuard::disarm
#[derive(Debug)]
pub(crate) struct ProcessGroupGuard {
    pgid: Option<libc::pid_t>,
}

impl ProcessGroupGuard {
    /// Guard the group led by `leader`; `None` (a child without a PID, already reaped) or an
    /// implausible PID guards nothing.
    pub(crate) fn new(leader: Option<u32>) -> Self {
        let pgid = leader
            .filter(|pid| is_valid_signal_pid(*pid))
            .map(|pid| pid as libc::pid_t);
        Self { pgid }
    }

    /// Leave the group alone: the command finished normally.
    pub(crate) fn disarm(&mut self) {
        self.pgid = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            // SAFETY: killpg only sends a signal; a group that no longer exists answers ESRCH,
            // which is ignored.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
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
