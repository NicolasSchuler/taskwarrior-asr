//! Kitty terminal support: detecting Kitty and tmux, desktop notifications through Kitty's
//! OSC 99 escape sequence, and how a `--overlay` window closes when the command is done.
//!
//! Notification text comes from speech and task descriptions, so everything placed in an OSC 99
//! sequence goes through [`sanitize_osc99_payload`] / [`sanitize_osc99_id`] first. Inside tmux
//! no OSC 99 is sent, so [`crate::notify`] falls back to the OS notifier. The overlay waits never
//! block a process that received SIGTERM or SIGHUP.

use std::io::{self, IsTerminal, Write};
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyEventKind};
use crossterm::terminal;

use crate::config::OverlayExit;
use crate::tty;

/// How long, in milliseconds, an overlay in `notify` exit mode stays open after the command
/// finished, unless a key is pressed first.
const OVERLAY_NOTIFY_FLASH_MS: u64 = 450;

/// Detect whether the current process is running inside a Kitty terminal.
pub fn is_kitty() -> bool {
    is_kitty_with(|k| std::env::var(k).ok())
}

pub fn is_kitty_with(env_lookup: impl Fn(&str) -> Option<String>) -> bool {
    if env_lookup("KITTY_WINDOW_ID")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
    {
        return true;
    }
    env_lookup("TERM")
        .map(|t| t.eq_ignore_ascii_case("xterm-kitty") || t.contains("kitty"))
        .unwrap_or(false)
}

/// Detect whether the current process is running inside tmux (where raw Kitty OSC 99
/// and keyboard enhancement sequences are swallowed or mangled without passthrough).
pub fn is_tmux() -> bool {
    is_tmux_with(|k| std::env::var(k).ok())
}

pub fn is_tmux_with(env_lookup: impl Fn(&str) -> Option<String>) -> bool {
    env_lookup("TMUX")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
}

/// Sanitize OSC 99 payload text by stripping ESC, BEL, and control characters
/// so untrusted speech or task text can never inject terminal escape sequences.
pub fn sanitize_osc99_payload(raw: &str) -> String {
    raw.chars()
        .map(|c| match c {
            '\n' | '\r' | '\t' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Sanitize a notification identifier: keep ASCII alphanumerics, `-`, `_`, `.` and `+`, at most
/// 48 characters; `taskvoice` when nothing is left.
pub fn sanitize_osc99_id(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+'))
        .take(48)
        .collect();
    if cleaned.is_empty() {
        "taskvoice".to_string()
    } else {
        cleaned
    }
}

/// Format a Kitty OSC 99 desktop notification: a title chunk marked not done (`d=0`) followed
/// by the body chunk,
/// `\x1b]99;i=<id>:p=title:d=0;<title>\x1b\\` `\x1b]99;i=<id>:p=body;<body>\x1b\\`,
/// or, when the sanitized body is empty, a single title chunk marked done (`d=1`).
pub fn format_osc99_notification(id: &str, title: &str, body: &str) -> String {
    let safe_id = sanitize_osc99_id(id);
    let safe_title = sanitize_osc99_payload(title);
    let safe_body = sanitize_osc99_payload(body);

    if safe_body.is_empty() {
        format!("\x1b]99;i={safe_id}:p=title:d=1;{safe_title}\x1b\\")
    } else {
        format!(
            "\x1b]99;i={safe_id}:p=title:d=0;{safe_title}\x1b\\\x1b]99;i={safe_id}:p=body;{safe_body}\x1b\\"
        )
    }
}

/// Emit a Kitty OSC 99 notification directly to stderr when attached to a TTY.
/// Never writes to stdout so `--json` and piped command output stay clean.
/// Skips OSC 99 inside `tmux` so callers cleanly fall back to OS notifications.
pub fn send_osc99_notification(id: &str, title: &str, body: &str) -> bool {
    if !is_kitty() || is_tmux() {
        return false;
    }
    let seq = format_osc99_notification(id, title, body);
    if io::stderr().is_terminal() {
        let mut err = io::stderr().lock();
        if err.write_all(seq.as_bytes()).is_ok() && err.flush().is_ok() {
            return true;
        }
    }
    false
}

/// Apply the Kitty overlay exit policy when `--overlay` is active: `notify` stays open for
/// `OVERLAY_NOTIFY_FLASH_MS` unless a key is pressed, `pause` waits for a key, `instant` returns
/// immediately. After SIGTERM / SIGHUP it returns at once instead of waiting for a key nobody may
/// be able to press.
pub fn handle_overlay_exit(overlay: bool, mode: OverlayExit, plain: bool) {
    if !overlay || crate::shutdown::termination_requested() {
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
    if !overlay || crate::shutdown::termination_requested() {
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
            let _ = crate::read_prompt_line();
        }
        return;
    }
    while !crate::shutdown::termination_requested() {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_kitty_and_tmux_from_env() {
        assert!(is_kitty_with(
            |k| (k == "KITTY_WINDOW_ID").then(|| "7".into())
        ));
        assert!(is_kitty_with(
            |k| (k == "TERM").then(|| "xterm-kitty".into())
        ));
        assert!(!is_kitty_with(
            |k| (k == "TERM").then(|| "xterm-256color".into())
        ));
        assert!(!is_kitty_with(|_| None));

        assert!(is_tmux_with(
            |k| (k == "TMUX").then(|| "/tmp/tmux-1000/default,1,0".into())
        ));
        assert!(!is_tmux_with(|k| (k == "TMUX").then(|| "  ".into())));
        assert!(!is_tmux_with(|_| None));
    }

    #[test]
    fn formats_osc99_with_title_and_body_and_strips_escapes() {
        let seq = format_osc99_notification(
            "tv-42",
            "taskvoice · saved\x1b[31m!",
            "#42 Run ablation\n+finding Logged result",
        );
        assert_eq!(
            seq,
            "\x1b]99;i=tv-42:p=title:d=0;taskvoice · saved [31m!\x1b\\\x1b]99;i=tv-42:p=body;#42 Run ablation +finding Logged result\x1b\\"
        );
    }

    #[test]
    fn formats_osc99_title_only_when_body_empty() {
        let seq = format_osc99_notification("rec", "Recording...", "");
        assert_eq!(seq, "\x1b]99;i=rec:p=title:d=1;Recording...\x1b\\");
    }
}
