pub mod renderer;
pub mod views;
pub mod waveform;

use std::io::{self, IsTerminal, Write};
use std::sync::OnceLock;

use crossterm::event::{
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::{cursor, execute, terminal};

use crate::kitty;

static SUPPORTS_KBD_ENHANCEMENT: OnceLock<bool> = OnceLock::new();

/// Capabilities and user display preferences for the inline terminal UI.
#[derive(Debug, Clone, Copy)]
pub struct UiContext {
    pub color: bool,
    pub animations: bool,
    /// Full inline TUI mode (`can_prompt && !plain && !json`).
    pub is_tty: bool,
    /// True whenever stdin and stderr are attached to a TTY, even under `--plain`.
    pub can_prompt: bool,
    pub is_kitty: bool,
    pub quiet: bool,
    pub width: usize,
}

impl UiContext {
    pub fn detect(plain: bool, json: bool, config_animations: bool) -> Self {
        let no_color = std::env::var_os("NO_COLOR").is_some();
        let stderr_tty = io::stderr().is_terminal();
        let stdin_tty = io::stdin().is_terminal();
        let can_prompt = stderr_tty && stdin_tty;
        let is_tty = can_prompt && !plain && !json;
        let color = !plain && !json && !no_color && (stderr_tty || io::stdout().is_terminal());
        let animations = is_tty && config_animations;
        let width = terminal::size()
            .map(|(w, _)| usize::from(w))
            .unwrap_or(80)
            .max(40);
        Self {
            color,
            animations,
            is_tty,
            can_prompt,
            is_kitty: kitty::is_kitty(),
            quiet: json,
            width,
        }
    }

    pub fn current_width(&self) -> usize {
        terminal::size()
            .map(|(w, _)| usize::from(w))
            .unwrap_or(self.width)
            .max(40)
    }

    pub fn current_height(&self) -> usize {
        terminal::size()
            .map(|(_, h)| usize::from(h))
            .unwrap_or(24)
            .max(10)
    }

    pub fn plain_for_tests(width: usize) -> Self {
        Self {
            color: false,
            animations: false,
            is_tty: false,
            can_prompt: false,
            is_kitty: false,
            quiet: false,
            width,
        }
    }

    pub fn styled_for_tests(width: usize) -> Self {
        Self {
            color: true,
            animations: true,
            is_tty: true,
            can_prompt: true,
            is_kitty: true,
            quiet: false,
            width,
        }
    }
}

/// Sanitize untrusted display text (speech transcripts, LLM output, Taskwarrior descriptions)
/// by stripping ANSI CSI/OSC sequences and C0/C1 control characters so external text can never
/// inject escape codes, fake frames, or extra line breaks into inline terminal rendering.
pub fn sanitize_display_text(raw: &str) -> String {
    let stripped = renderer::strip_ansi(raw);
    let mut out = String::with_capacity(stripped.len());
    for c in stripped.chars() {
        match c {
            '\n' | '\r' | '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Query Kitty keyboard enhancement support at most once per process, and ONLY when stdout
/// is an interactive TTY (outside tmux) — preventing crossterm from leaking CSI `? u` bytes
/// into piped stdout or stalling for 2+ seconds waiting for a non-existent reply.
fn cached_keyboard_enhancement_support(ui: UiContext) -> bool {
    if !ui.is_kitty || kitty::is_tmux() || !io::stdout().is_terminal() {
        return false;
    }
    *SUPPORTS_KBD_ENHANCEMENT
        .get_or_init(|| matches!(terminal::supports_keyboard_enhancement(), Ok(true)))
}

/// RAII terminal guard that enables raw mode, hides the cursor, and optionally enables
/// the Kitty keyboard enhancement protocol — guaranteeing restoration on drop.
pub struct TerminalGuard {
    raw_enabled: bool,
    cursor_hidden: bool,
    keyboard_enhanced: bool,
}

impl TerminalGuard {
    pub fn enter(ui: UiContext) -> io::Result<Self> {
        if !ui.is_tty {
            return Ok(Self {
                raw_enabled: false,
                cursor_hidden: false,
                keyboard_enhanced: false,
            });
        }

        terminal::enable_raw_mode()?;
        let mut err = io::stderr();
        let cursor_hidden = execute!(err, cursor::Hide).is_ok();

        let keyboard_enhanced = if cached_keyboard_enhancement_support(ui) {
            execute!(
                err,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )
            .is_ok()
        } else {
            false
        };

        Ok(Self {
            raw_enabled: true,
            cursor_hidden,
            keyboard_enhanced,
        })
    }

    /// Explicitly restore terminal state before invoking an external program like `$EDITOR`.
    pub fn restore(&mut self) {
        let mut err = io::stderr();
        if self.keyboard_enhanced {
            let _ = execute!(err, PopKeyboardEnhancementFlags);
            self.keyboard_enhanced = false;
        }
        if self.cursor_hidden {
            let _ = execute!(err, cursor::Show);
            self.cursor_hidden = false;
        }
        if self.raw_enabled {
            let _ = terminal::disable_raw_mode();
            self.raw_enabled = false;
        }
        let _ = err.flush();
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Lightweight Truecolor ANSI formatting helpers that automatically become no-ops
/// when `color == false` (`NO_COLOR` / `--plain` / non-TTY).
pub mod style {
    pub const RESET: &str = "\x1b[0m";

    pub fn paint(color: bool, code: &str, text: &str) -> String {
        if color {
            format!("\x1b[{code}m{text}{RESET}")
        } else {
            text.to_string()
        }
    }

    pub fn bold(color: bool, text: &str) -> String {
        paint(color, "1", text)
    }

    pub fn dim(color: bool, text: &str) -> String {
        paint(color, "38;2;122;132;158", text)
    }

    pub fn muted(color: bool, text: &str) -> String {
        paint(color, "38;2;148;158;184", text)
    }

    pub fn red(color: bool, text: &str) -> String {
        paint(color, "1;38;2;247;118;142", text)
    }

    pub fn cyan(color: bool, text: &str) -> String {
        paint(color, "38;2;125;207;255", text)
    }

    pub fn cyan_bold(color: bool, text: &str) -> String {
        paint(color, "1;38;2;125;207;255", text)
    }

    pub fn green(color: bool, text: &str) -> String {
        paint(color, "1;38;2;158;206;106", text)
    }

    pub fn amber(color: bool, text: &str) -> String {
        paint(color, "1;38;2;224;175;104", text)
    }

    pub fn purple(color: bool, text: &str) -> String {
        paint(color, "38;2;187;154;247", text)
    }

    pub fn white_bold(color: bool, text: &str) -> String {
        paint(color, "1;38;2;224;230;246", text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_display_text_strips_ansi_and_controls() {
        let dirty = "hello\x1b[31m world\x1b]0;title\x07\r\n\x08next\tline";
        assert_eq!(sanitize_display_text(dirty), "hello world  next line");
    }
}
