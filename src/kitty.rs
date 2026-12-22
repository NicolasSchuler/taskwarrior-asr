//! Kitty terminal support: detecting Kitty and tmux, and desktop notifications through Kitty's
//! OSC 99 escape sequence. How a `--overlay` window closes lives in [`crate::ui::overlay`].
//!
//! Notification text comes from speech and task descriptions, so everything placed in an OSC 99
//! sequence goes through [`sanitize_osc99_payload`] / [`sanitize_osc99_id`] first. Inside tmux
//! no OSC 99 is sent, so [`crate::notify`] falls back to the OS notifier.

use std::io::{self, IsTerminal, Write};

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

/// Sanitize OSC 99 payload text by stripping ANSI escape sequences, control characters, and
/// Unicode bidi overrides so untrusted speech or task text can never inject terminal sequences
/// or reorder notification text.
pub fn sanitize_osc99_payload(raw: &str) -> String {
    let stripped = crate::text::strip_ansi(raw);
    stripped
        .chars()
        .filter_map(|c| {
            if crate::text::is_bidi_control(c) {
                None
            } else if matches!(c, '\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}') {
                Some(' ')
            } else if c.is_control() {
                None
            } else {
                Some(c)
            }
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
            "taskvoice · saved\x1b[31m!\u{202e}",
            "#42 Run ablation\n+finding Logged\u{9b}2J result",
        );
        assert_eq!(
            seq,
            "\x1b]99;i=tv-42:p=title:d=0;taskvoice · saved!\x1b\\\x1b]99;i=tv-42:p=body;#42 Run ablation +finding Logged result\x1b\\"
        );
    }

    #[test]
    fn formats_osc99_title_only_when_body_empty() {
        let seq = format_osc99_notification("rec", "Recording...", "");
        assert_eq!(seq, "\x1b]99;i=rec:p=title:d=1;Recording...\x1b\\");
    }
}
