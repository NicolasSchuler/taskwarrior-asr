//! Keyboard input from the terminal, its window size, and what happens when the terminal goes
//! away.
//!
//! Every interactive screen reads keys through [`poll_event`] and [`read_event`] instead of
//! `crossterm::event::{poll, read}`. crossterm (0.29) reads the terminal in a loop that ends only
//! on a parsed event or `WouldBlock`. Once the terminal hangs up (its window closed, an SSH
//! connection lost) every read returns end-of-file or `EIO`, so a crossterm call in progress never
//! returns: the process keeps one core busy and never gets back to check for a termination
//! signal. On macOS the same happens when the shell that owns the terminal exits: the system
//! revokes the terminal without reporting a hang-up, so a terminal that stops being one counts
//! as closed too.
//!
//! A hang-up is handled once, by whichever notices it first: [`poll_event`] before it calls
//! crossterm, the prompt reader ([`crate::ui::input`]), a termination signal ([`notice_hangup`]),
//! or the watch thread started by [`watch_for_hangup`]. A screen spends most of its time waiting
//! inside crossterm, so usually the watch thread notices first and frees that call within
//! 100 ms. Handling it means:
//! - [`terminal_hung_up`] turns true, and the command ends as if SIGHUP had arrived (which it
//!   usually does too, when the terminal was the controlling one): every screen takes its
//!   termination path, which keeps the capture for `taskvoice inbox`.
//! - Standard output and error, where they are the same terminal, go to `/dev/null`: writing to a
//!   closed terminal fails with `EIO`, which would make `eprintln!` panic on the way out.
//! - Then standard input becomes an empty pipe that never delivers data, so reads report
//!   "nothing yet" (`WouldBlock`) instead of end-of-file and a crossterm call returns.

use std::io;
use std::time::Duration;

use crossterm::event::{self, Event};

/// Wait up to `timeout` for a terminal event, like `crossterm::event::poll`. Once the terminal
/// has hung up this returns `Ok(false)` after waiting at most `timeout`, so the caller's loop
/// sees the termination signal ([`crate::shutdown::termination_requested`]) without spinning.
pub(crate) fn poll_event(timeout: Duration) -> io::Result<bool> {
    if notice_hangup() {
        std::thread::sleep(timeout.min(imp::WATCH_INTERVAL));
        return Ok(false);
    }
    event::poll(timeout)
}

/// Read the event [`poll_event`] reported, like `crossterm::event::read`. Fails with
/// [`io::ErrorKind::BrokenPipe`] once the terminal has hung up.
pub(crate) fn read_event() -> io::Result<Event> {
    if terminal_hung_up() {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "the terminal was closed",
        ));
    }
    event::read()
}

/// Whether the terminal on standard input has hung up during this run.
pub(crate) fn terminal_hung_up() -> bool {
    imp::HUNG_UP.load(std::sync::atomic::Ordering::SeqCst)
}

/// Whether the terminal on standard input has hung up, checking it now (without waiting) and
/// handling a new hang-up as described in the module documentation. Call it before writing to
/// a terminal that may have closed, e.g. once a termination signal arrived.
pub(crate) fn notice_hangup() -> bool {
    imp::check_hangup()
}

/// Start the thread that notices a hang-up while a crossterm call waits for input. Only when
/// standard input is a terminal; at most once per process.
pub(crate) fn watch_for_hangup() {
    imp::watch_for_hangup();
}

/// The terminal's columns and rows. Like `crossterm::terminal::size`, it asks the controlling
/// terminal first, but then the terminals on standard error, output and input, and then the
/// `COLUMNS` and `LINES` variables, instead of running `tput cols` and `tput lines` (two
/// processes on every command started without a terminal: by a hotkey daemon, an agent's
/// shell, the MCP server or cron). `None` when nothing knows the size.
pub(crate) fn size() -> Option<(u16, u16)> {
    imp::window_size().or_else(|| {
        let var = |name| std::env::var(name).ok()?.trim().parse::<u16>().ok();
        Some((var("COLUMNS")?, var("LINES")?)).filter(|&(cols, rows)| cols > 0 && rows > 0)
    })
}

/// Whether `err` comes from writing to a standard output nobody reads any more, as at the end of
/// `taskvoice completions zsh | head -1`: a broken pipe in its chain, and standard output reporting
/// a hang-up now. Both are checked, so a pipe to a child process (`task import`) that broke is
/// never mistaken for it.
pub(crate) fn is_closed_stdout(err: &anyhow::Error) -> bool {
    let broken_pipe = err.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|io| io.kind() == io::ErrorKind::BrokenPipe)
    });
    broken_pipe && imp::stdout_reader_gone()
}

/// For the prompt reader: `revents` from polling standard input with `POLLIN` reported a
/// hang-up of the terminal (not just the end of piped input). Handles it as described in the
/// module documentation and returns true.
#[cfg(unix)]
pub(crate) fn note_poll_result(revents: libc::c_short) -> bool {
    imp::note_poll_result(revents)
}

#[cfg(unix)]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, Once, OnceLock, PoisonError};
    use std::time::Duration;

    /// Standard output is a pipe or socket whose reader has closed it: polling it for writing
    /// reports a hang-up (macOS) or an error (Linux).
    pub(super) fn stdout_reader_gone() -> bool {
        let mut fd = libc::pollfd {
            fd: libc::STDOUT_FILENO,
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: poll reads and writes one live pollfd and returns at once (timeout 0).
        let ready = unsafe { libc::poll(&mut fd, 1, 0) };
        ready > 0 && fd.revents & (libc::POLLHUP | libc::POLLERR) != 0
    }

    pub(super) static HUNG_UP: AtomicBool = AtomicBool::new(false);
    /// Serializes noticing a hang-up with handling it (see [`check_hangup`]).
    static DETACHING: Mutex<()> = Mutex::new(());
    static WATCH: Once = Once::new();
    /// The device of the terminal on standard input when first asked, before any hang-up (a
    /// hung-up terminal may no longer answer `isatty`). `None` when stdin is not a terminal.
    static STDIN_TERMINAL: OnceLock<Option<libc::dev_t>> = OnceLock::new();

    /// How often the watch thread looks for a hang-up, and the longest [`super::poll_event`]
    /// waits once the terminal is gone.
    pub(super) const WATCH_INTERVAL: Duration = Duration::from_millis(100);

    fn stdin_terminal() -> Option<libc::dev_t> {
        *STDIN_TERMINAL.get_or_init(|| terminal_device(libc::STDIN_FILENO))
    }

    /// The device number of `fd` when it is a terminal.
    fn terminal_device(fd: libc::c_int) -> Option<libc::dev_t> {
        // SAFETY: isatty only inspects the descriptor.
        if unsafe { libc::isatty(fd) } != 1 {
            return None;
        }
        character_device(fd)
    }

    fn character_device(fd: libc::c_int) -> Option<libc::dev_t> {
        // SAFETY: an all-zero `stat` is a valid out-parameter; fstat writes it for a valid fd.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `st` is writable for the call.
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return None;
        }
        (st.st_mode & libc::S_IFMT == libc::S_IFCHR).then_some(st.st_rdev)
    }

    /// The window size the controlling terminal or a terminal on fd 2, 1 or 0 reports.
    pub(super) fn window_size() -> Option<(u16, u16)> {
        let ask = |fd: libc::c_int| {
            // SAFETY: an all-zero `winsize` is a valid out-parameter.
            let mut size: libc::winsize = unsafe { std::mem::zeroed() };
            // SAFETY: TIOCGWINSZ only writes `size`, which is valid for the call.
            let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) };
            (rc == 0 && size.ws_col > 0 && size.ws_row > 0).then_some((size.ws_col, size.ws_row))
        };
        let controlling = std::fs::File::open("/dev/tty")
            .ok()
            .and_then(|tty| ask(std::os::fd::AsRawFd::as_raw_fd(&tty)));
        controlling.or_else(|| {
            [libc::STDERR_FILENO, libc::STDOUT_FILENO, libc::STDIN_FILENO]
                .into_iter()
                .find_map(ask)
        })
    }

    pub(super) fn watch_for_hangup() {
        WATCH.call_once(|| {
            if stdin_terminal().is_none() {
                return;
            }
            let spawned = std::thread::Builder::new()
                .name("taskvoice-hangup".into())
                .spawn(|| {
                    while !check_hangup() {
                        std::thread::sleep(WATCH_INTERVAL);
                    }
                });
            // Without the thread a closed terminal is still noticed between crossterm calls.
            drop(spawned);
        });
    }

    /// Whether the terminal has hung up, looking at standard input without waiting.
    pub(super) fn check_hangup() -> bool {
        if HUNG_UP.load(Ordering::SeqCst) {
            return true;
        }
        if stdin_terminal().is_none() {
            return false;
        }
        // Held while looking, so nobody polls the replacement pipe of a detach in progress and
        // takes it for a live terminal before the outputs are safe.
        let _detaching = DETACHING.lock().unwrap_or_else(PoisonError::into_inner);
        if HUNG_UP.load(Ordering::SeqCst) {
            return true;
        }
        let mut fd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized pollfd, writable for the call; zero timeout.
        let ready = unsafe { libc::poll(&mut fd, 1, 0) };
        if ready > 0 && (reports_hangup(fd.revents) || was_revoked()) {
            detach_from_terminal();
            return true;
        }
        false
    }

    pub(super) fn note_poll_result(revents: libc::c_short) -> bool {
        if HUNG_UP.load(Ordering::SeqCst) {
            return true;
        }
        if stdin_terminal().is_none() || !(reports_hangup(revents) || was_revoked()) {
            return false;
        }
        let _detaching = DETACHING.lock().unwrap_or_else(PoisonError::into_inner);
        if !HUNG_UP.load(Ordering::SeqCst) {
            detach_from_terminal();
        }
        true
    }

    /// macOS reports a hang-up only to a poll that asked for input (`POLLIN | POLLHUP`); Linux
    /// adds `POLLERR`. A pipe whose writer closed also reports `POLLHUP`, so callers check that
    /// standard input is a terminal.
    fn reports_hangup(revents: libc::c_short) -> bool {
        revents & (libc::POLLHUP | libc::POLLERR) != 0
    }

    /// Whether standard input, a terminal at the start, no longer is one. macOS revokes a
    /// terminal once the shell that owns it exits, as when its window closes: polling then
    /// reports input without a hang-up, and every read returns end-of-file.
    fn was_revoked() -> bool {
        // SAFETY: isatty only inspects the descriptor.
        unsafe { libc::isatty(libc::STDIN_FILENO) != 1 }
    }

    /// See the module documentation. Called once, with [`DETACHING`] held. The outputs are
    /// swapped first and [`HUNG_UP`] is published last: swapping standard input is what frees a
    /// waiting crossterm call, and its caller may write right away.
    fn detach_from_terminal() {
        let terminal = stdin_terminal();
        // SAFETY: open() of a constant, NUL-terminated path.
        let null = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
        if null >= 0 {
            for fd in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
                if terminal.is_some() && character_device(fd) == terminal {
                    // SAFETY: dup2 of a descriptor this function owns onto a standard one.
                    unsafe { libc::dup2(null, fd) };
                }
            }
            // SAFETY: `null` is owned here and no longer needed.
            unsafe { libc::close(null) };
        }
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` has room for the two descriptors pipe() writes.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } == 0 {
            let [read_end, write_end] = fds;
            // SAFETY: plain fcntl/dup2/close calls on descriptors this function owns, and dup2
            // onto standard input, which nothing else here closes. The write end stays open (and
            // unwritten) for the life of the process, so the read end reports "no data yet"
            // rather than end-of-file.
            unsafe {
                for fd in [read_end, write_end] {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                }
                let flags = libc::fcntl(read_end, libc::F_GETFL);
                if flags >= 0 {
                    libc::fcntl(read_end, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
                libc::dup2(read_end, libc::STDIN_FILENO);
                if read_end != libc::STDIN_FILENO {
                    libc::close(read_end);
                }
            }
        }
        HUNG_UP.store(true, Ordering::SeqCst);
    }
}
