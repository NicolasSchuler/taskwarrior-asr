//! Poll canonical terminal input on the thread that owns the prompt. A detached
//! reader could outlive a recording and consume the next confirmation instead.
use std::io;

use crate::termination_requested;

#[cfg(unix)]
pub(crate) fn poll_prompt_line() -> io::Result<bool> {
    let mut fd = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: fd is one initialized pollfd, writable for the entire call.
    let ready = unsafe { libc::poll(&mut fd, 1, 50) };
    if ready < 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    // A hangup also wakes us so read_line can report EOF.
    Ok(ready > 0)
}

#[cfg(not(unix))]
pub(crate) fn poll_prompt_line() -> io::Result<bool> {
    crossterm::event::poll(std::time::Duration::from_millis(50))
}

/// EOF and termination both decline a prompt, even when Enter arrived with the signal.
/// Reads directly from `STDIN_FILENO` on Unix without userspace lookahead so consecutive
/// prompts never strand bytes in `io::stdin()`'s buffer and partial lines without `\n` never
/// block signal handling.
#[cfg(unix)]
pub(crate) fn read_prompt_line() -> io::Result<String> {
    let mut bytes = Vec::new();
    while !termination_requested() {
        if !poll_prompt_line()? {
            continue;
        }
        let mut byte = [0u8; 1];
        // SAFETY: reading one byte into an initialized stack buffer from STDIN_FILENO.
        let n = unsafe { libc::read(libc::STDIN_FILENO, byte.as_mut_ptr().cast(), 1) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            break;
        }
        bytes.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
    }
    if termination_requested() {
        return Ok(String::new());
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(not(unix))]
pub(crate) fn read_prompt_line() -> io::Result<String> {
    let mut line = String::new();
    while !termination_requested() {
        if poll_prompt_line()? {
            io::stdin().read_line(&mut line)?;
            if termination_requested() {
                line.clear();
            }
            break;
        }
    }
    Ok(line)
}
