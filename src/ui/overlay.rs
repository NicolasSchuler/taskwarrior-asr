//! How a Kitty `--overlay` window closes when the command is done (`ui.overlay_exit`): at once,
//! after a short flash, or on a key press. The waits never block a process that received a
//! termination signal or whose terminal hung up.

use std::io::{self, IsTerminal, Write};
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyEventKind};
use crossterm::terminal;

use crate::config::OverlayExit;
use crate::shutdown::termination_requested;
use crate::tty;
use crate::ui::input::read_prompt_line;

/// How long, in milliseconds, an overlay in `notify` exit mode stays open after the command
/// finished, unless a key is pressed first.
const OVERLAY_NOTIFY_FLASH_MS: u64 = 450;

/// Apply the Kitty overlay exit policy when `--overlay` is active: `notify` stays open for
/// `OVERLAY_NOTIFY_FLASH_MS` unless a key is pressed, `pause` waits for a key, `instant` returns
/// immediately. After SIGTERM / SIGHUP it returns at once instead of waiting for a key nobody may
/// be able to press.
pub fn handle_overlay_exit(overlay: bool, mode: OverlayExit, plain: bool) {
    if !overlay || termination_requested() {
        return;
    }
    match mode {
        OverlayExit::Instant => {}
        OverlayExit::Notify => {
            wait_interruptible_flash(Duration::from_millis(OVERLAY_NOTIFY_FLASH_MS));
        }
        OverlayExit::Pause => {
            wait_for_overlay_keypress(plain, "Press any key to close");
        }
    }
}

/// Keep a Kitty overlay open on error so the user can read the error message before closing
/// (not after SIGTERM / SIGHUP: the process should exit at once).
pub fn handle_overlay_error(overlay: bool, plain: bool) {
    hold_overlay_open(overlay, plain, "Error above — press any key to close");
}

/// Keep a Kitty overlay open with `prompt` until a key is pressed, so a message above it can be
/// read (not after SIGTERM / SIGHUP: the process should exit at once).
pub fn hold_overlay_open(overlay: bool, plain: bool, prompt: &str) {
    if !overlay || termination_requested() {
        return;
    }
    wait_for_overlay_keypress(plain, prompt);
}

fn wait_interruptible_flash(duration: Duration) {
    wait_for_key(Some(Instant::now() + duration));
}

fn wait_for_overlay_keypress(plain: bool, prompt: &str) {
    if !io::stdin().is_terminal() {
        return;
    }
    let mut err = io::stderr();
    if !plain && err.is_terminal() && std::env::var_os("NO_COLOR").is_none() {
        let _ = write!(err, "\x1b[2m{prompt}…\x1b[0m");
    } else {
        let _ = write!(err, "{prompt}...");
    }
    let _ = err.flush();
    wait_for_key(None);
    let _ = writeln!(err);
}

struct RawModeGuard(bool);

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.0 {
            let _ = terminal::disable_raw_mode();
        }
    }
}

/// Bound every terminal read by a poll so the signal watcher can interrupt an overlay even
/// when no input arrives. If raw mode is unavailable, wait for a line in canonical mode.
fn wait_for_key(deadline: Option<Instant>) {
    let tty = io::stdin().is_terminal();
    let raw = RawModeGuard(tty && terminal::enable_raw_mode().is_ok());
    if !raw.0 && deadline.is_none() {
        if tty {
            let _ = read_prompt_line();
        }
        return;
    }
    while !termination_requested() {
        let mut timeout = Duration::from_millis(50);
        if let Some(deadline) = deadline {
            timeout = timeout.min(deadline.saturating_duration_since(Instant::now()));
            if timeout.is_zero() {
                break;
            }
        }
        if !raw.0 {
            std::thread::sleep(timeout);
            continue;
        }
        match tty::poll_event(timeout) {
            Ok(true) => match tty::read_event() {
                Ok(Event::Key(k))
                    if matches!(k.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                {
                    break;
                }
                Ok(_) => continue,
                Err(_) => break,
            },
            Ok(false) => continue,
            Err(_) => break,
        }
    }
}
