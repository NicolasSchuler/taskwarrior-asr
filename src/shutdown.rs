//! Whether this process has been asked to stop, process-wide: the termination signals a watched
//! command received, a terminal that hung up ([`crate::tty`]), and whether the command already
//! delivered its result.
//!
//! Every layer reads it (the undo journal and the retry queue stop waiting for their locks, the
//! screens and prompts end through their normal exit path), so it sits in the foundation layer
//! and depends only on [`crate::tty`]. The composition root installs the watcher
//! ([`install_termination_watcher`]) and turns a stop into the command's result.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use crate::tty;

/// The termination signal received while a watched command ran: 0 for none, else one of the
/// codes below. See [`install_termination_watcher`].
static TERMINATION_SIGNAL: AtomicU8 = AtomicU8::new(0);
const RECEIVED_SIGTERM: u8 = 1;
const RECEIVED_SIGHUP: u8 = 2;
const RECEIVED_SIGINT: u8 = 3;

/// Set once a command has already completed its primary effect and delivered its result, so a
/// late signal (such as closing a Kitty overlay window while reading the receipt) does not turn
/// success into an error.
static WORK_COMPLETED: AtomicBool = AtomicBool::new(false);

/// Forget a completed command's result, at the start of a new one.
pub(crate) fn begin_run() {
    WORK_COMPLETED.store(false, Ordering::Relaxed);
}

pub(crate) fn mark_work_completed() {
    WORK_COMPLETED.store(true, Ordering::Relaxed);
}

pub(crate) fn work_completed() -> bool {
    WORK_COMPLETED.load(Ordering::Relaxed)
}

#[cfg(test)]
thread_local! {
    /// Lets a test act as if a termination signal arrived, without signalling the process.
    pub(crate) static TEST_TERMINATION_REQUESTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Catch SIGTERM, SIGHUP and SIGINT instead of dying: the flows poll [`termination_requested`]
/// and end through their normal exit path (terminal restored, in-flight writes finished and
/// recorded, unstarted captures preserved). The receiver fires on the first of them, for servers
/// that wait instead of polling. A terminal that closes without sending SIGHUP counts as one
/// ([`crate::tty`] watches for it).
pub(crate) fn install_termination_watcher() -> tokio::sync::watch::Receiver<bool> {
    let (tx, rx) = tokio::sync::watch::channel(false);
    TERMINATION_SIGNAL.store(0, Ordering::Relaxed);
    tty::watch_for_hangup();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        for (kind, code) in [
            (SignalKind::terminate(), RECEIVED_SIGTERM),
            (SignalKind::hangup(), RECEIVED_SIGHUP),
            (SignalKind::interrupt(), RECEIVED_SIGINT),
        ] {
            if let Ok(mut sig) = signal(kind) {
                let tx = tx.clone();
                tokio::spawn(async move {
                    sig.recv().await;
                    let _ = TERMINATION_SIGNAL.compare_exchange(
                        0,
                        code,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    );
                    let _ = tx.send(true);
                });
            }
        }
    }
    rx
}

/// The termination signal (`SIGTERM`, `SIGHUP`, or `SIGINT`) this process received, if any.
pub(crate) fn termination_signal() -> Option<&'static str> {
    let signal = match TERMINATION_SIGNAL.load(Ordering::Relaxed) {
        RECEIVED_SIGTERM => Some("SIGTERM"),
        RECEIVED_SIGHUP => Some("SIGHUP"),
        RECEIVED_SIGINT => Some("SIGINT"),
        _ => None,
    };
    match signal {
        // A signal often comes with a closed terminal (SIGHUP always does). Notice that before
        // the exit path writes to it.
        Some(_) => {
            tty::notice_hangup();
            signal
        }
        // A closed terminal ends the command like the SIGHUP that usually comes with it, also
        // when it was not the controlling terminal (see `tty`).
        None if tty::terminal_hung_up() => Some("SIGHUP"),
        None => None,
    }
}

/// True once SIGTERM, SIGHUP or SIGINT arrived, or the terminal hung up: the running flow should
/// stop and preserve its capture.
pub(crate) fn termination_requested() -> bool {
    #[cfg(test)]
    if TEST_TERMINATION_REQUESTED.with(std::cell::Cell::get) {
        return true;
    }
    termination_signal().is_some()
}

/// The error a flow ends with when a termination signal stopped it.
pub(crate) fn stopped_by_signal_error() -> anyhow::Error {
    anyhow::anyhow!(
        "stopped by {}",
        termination_signal().unwrap_or("a termination signal")
    )
}
