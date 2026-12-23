//! Terminal presentation shared by every command: deciding colour and interactivity per stream
//! ([`display_modes`]), raw mode and cursor handling ([`TerminalGuard`]), sanitizing untrusted
//! text for display, and the colour palette ([`style`]).
//!
//! The split between the streams is the contract the rest of the crate relies on: interactive
//! frames, prompts and warnings go to stderr and read keys from stdin, while a command's result
//! (lists, receipts, answers, `--json`) goes to stdout, so piping stdout captures only the
//! result. Each stream is coloured only when it is itself a terminal. Text that came from speech,
//! the LLM or Taskwarrior must pass through [`sanitize_display_text`] before it is drawn.

pub(crate) mod input;
mod layout;
pub(crate) mod line_edit;
pub mod overlay;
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
use crate::tty;

static SUPPORTS_KBD_ENHANCEMENT: OnceLock<bool> = OnceLock::new();

/// Capabilities and user display preferences for the inline terminal UI.
#[derive(Debug, Clone, Copy)]
pub struct UiContext {
    /// Colour for the interactive UI and messages on stderr.
    pub color: bool,
    /// Colour for output on stdout (lists, tables, receipts, answers).
    pub stdout_color: bool,
    /// Spinners and the live waveform are drawn: full inline UI and `ui.animations` enabled.
    pub animations: bool,
    /// Full inline TUI mode (`can_prompt && !plain && !json`).
    pub is_tty: bool,
    /// True whenever stdin and stderr are attached to a TTY, even under `--plain`.
    pub can_prompt: bool,
    /// `today` and `triage` run their interactive view: full inline UI, and stdout (where their
    /// list goes otherwise) is a terminal too.
    pub interactive_lists: bool,
    pub is_kitty: bool,
    /// Set by `--json`: human-oriented progress output is suppressed.
    pub quiet: bool,
    /// Terminal columns when the context was detected (80 when unknown, at least 20); use
    /// [`UiContext::current_width`] for the width after a resize.
    pub width: usize,
}

/// Which standard streams are attached to a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamTerminals {
    pub stdin: bool,
    pub stdout: bool,
    pub stderr: bool,
}

/// How output is displayed, decided by [`display_modes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayModes {
    pub stderr_color: bool,
    pub stdout_color: bool,
    pub can_prompt: bool,
    pub is_tty: bool,
    pub interactive_lists: bool,
}

/// Decide colour and interactivity from the streams' terminal-ness, `NO_COLOR`, `--plain` and
/// `--json`. Each stream is coloured only when it is itself a terminal, so piping stdout never
/// embeds escape codes in the piped text. The interactive UI lives on stderr and reads keys from
/// stdin, so capture flows stay interactive with stdout redirected; `today` and `triage`, whose
/// output is the list itself, only run their interactive view when stdout is a terminal too.
pub fn display_modes(
    terminals: StreamTerminals,
    no_color: bool,
    plain: bool,
    json: bool,
) -> DisplayModes {
    let styled = !plain && !json && !no_color;
    let can_prompt = terminals.stdin && terminals.stderr;
    let is_tty = can_prompt && !plain && !json;
    DisplayModes {
        stderr_color: styled && terminals.stderr,
        stdout_color: styled && terminals.stdout,
        can_prompt,
        is_tty,
        interactive_lists: is_tty && terminals.stdout,
    }
}

/// The fewest columns the views lay themselves out for; a narrower terminal wraps their rows.
pub(crate) const MIN_COLUMNS: usize = 20;

/// Terminal columns and rows as the views use them, with the same lower bounds everywhere.
pub fn usable_size(cols: u16, rows: u16) -> (usize, usize) {
    (
        usize::from(cols).max(MIN_COLUMNS),
        usize::from(rows).max(10),
    )
}

impl UiContext {
    pub fn detect(plain: bool, json: bool, config_animations: bool) -> Self {
        let modes = display_modes(
            StreamTerminals {
                stdin: io::stdin().is_terminal(),
                stdout: io::stdout().is_terminal(),
                stderr: io::stderr().is_terminal(),
            },
            std::env::var_os("NO_COLOR").is_some(),
            plain,
            json,
        );
        let width = crate::tty::size()
            .map_or(80, |(w, _)| usize::from(w))
            .max(MIN_COLUMNS);
        Self {
            color: modes.stderr_color,
            stdout_color: modes.stdout_color,
            animations: modes.is_tty && config_animations,
            is_tty: modes.is_tty,
            can_prompt: modes.can_prompt,
            interactive_lists: modes.interactive_lists,
            is_kitty: kitty::is_kitty(),
            quiet: json,
            width,
        }
    }

    pub fn current_width(&self) -> usize {
        self.current_size().0
    }

    /// The terminal's current columns and rows (see [`usable_size`]).
    pub fn current_size(&self) -> (usize, usize) {
        match crate::tty::size() {
            Some((cols, rows)) => usable_size(cols, rows),
            None => (self.width.max(MIN_COLUMNS), 24),
        }
    }

    #[cfg(test)]
    pub(crate) fn plain_for_tests(width: usize) -> Self {
        Self {
            color: false,
            stdout_color: false,
            animations: false,
            is_tty: false,
            can_prompt: false,
            interactive_lists: false,
            is_kitty: false,
            quiet: false,
            width,
        }
    }

    #[cfg(test)]
    pub(crate) fn styled_for_tests(width: usize) -> Self {
        Self {
            color: true,
            stdout_color: true,
            animations: true,
            is_tty: true,
            can_prompt: true,
            interactive_lists: true,
            is_kitty: true,
            quiet: false,
            width,
        }
    }
}

pub use crate::text::count_noun;

/// Sanitize untrusted display text (speech transcripts, LLM output, Taskwarrior descriptions)
/// by stripping ANSI CSI/OSC sequences, C0/C1 control characters and the Unicode controls that
/// reorder text (`text::is_bidi_control`), so external text can never inject escape codes, fake
/// frames, extra line breaks or a reversed row into inline terminal rendering. Line and paragraph
/// separators (U+2028, U+2029) become spaces like line breaks; joiners and variation selectors stay,
/// since emoji need them.
pub fn sanitize_display_text(raw: &str) -> String {
    let stripped = crate::text::strip_ansi(raw);
    let mut out = String::with_capacity(stripped.len());
    for c in stripped.chars() {
        match c {
            '\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}' => out.push(' '),
            c if c.is_control() || crate::text::is_bidi_control(c) => {}
            c => out.push(c),
        }
    }
    out
}

/// `message` (already sanitized) for stderr, after a label `used` columns wide: on a terminal
/// broken between words ([`views::wrap_prose`]), elsewhere unchanged, so a log keeps one line per
/// message.
pub fn wrap_for_stderr(message: &str, used: usize) -> String {
    views::wrap_prose(message, stderr_columns(), used)
}

/// The width messages on stderr wrap at: the terminal's, or none when stderr is not one.
fn stderr_columns() -> usize {
    if !io::stderr().is_terminal() {
        return usize::MAX;
    }
    tty::size().map_or(80, |(cols, rows)| usable_size(cols, rows).0)
}

/// A warning for stderr: its mark, then `message` as [`wrap_for_stderr`] breaks it.
pub(crate) fn warning_row(message: &str, color: bool) -> String {
    format!(
        "{} {}",
        style::amber(color, "⚠"),
        wrap_for_stderr(&sanitize_display_text(message), 2)
    )
}

/// `raw` for a preview that must hide nothing, such as text the user approves for a model: every
/// control or invisible character appears as a visible code (`\u{1b}`), where
/// [`sanitize_display_text`] would drop it, terminal sequences with their contents included.
/// Returns whether there were any. `raw` is one line; pass lines one by one.
pub(crate) fn reveal_hidden_characters(raw: &str) -> (String, bool) {
    let mut out = String::with_capacity(raw.len());
    let mut hidden = false;
    for c in raw.chars() {
        if c.is_control() || crate::text::is_invisible(c) {
            hidden = true;
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    (out, hidden)
}

/// Query Kitty keyboard enhancement support at most once per process, and only inside Kitty,
/// outside tmux, with stdout a terminal. crossterm (0.29) writes the `CSI ? u` query to
/// `/dev/tty`, or to stdout when that cannot be opened, and waits up to two seconds for a reply
/// that tmux or a non-Kitty terminal may never send.
fn cached_keyboard_enhancement_support(ui: UiContext) -> bool {
    if !ui.is_kitty || kitty::is_tmux() || !io::stdout().is_terminal() {
        return false;
    }
    *SUPPORTS_KBD_ENHANCEMENT
        .get_or_init(|| matches!(terminal::supports_keyboard_enhancement(), Ok(true)))
}

/// RAII terminal guard that enables raw mode, hides the cursor, and optionally enables
/// the Kitty keyboard enhancement protocol and the alternate screen — guaranteeing restoration
/// on drop.
pub struct TerminalGuard {
    raw_enabled: bool,
    cursor_hidden: bool,
    keyboard_enhanced: bool,
    alternate_screen: bool,
}

impl TerminalGuard {
    pub fn enter(ui: UiContext) -> io::Result<Self> {
        Self::enter_with(ui, false)
    }

    /// [`TerminalGuard::enter`] on the terminal's alternate screen, for a view that fills the
    /// window (Today, Triage): it never scrolls into the scrollback, so a resize cannot leave
    /// parts of an old frame there, and leaving restores the screen as it was.
    pub fn enter_full_screen(ui: UiContext) -> io::Result<Self> {
        Self::enter_with(ui, true)
    }

    fn enter_with(ui: UiContext, full_screen: bool) -> io::Result<Self> {
        if !ui.is_tty {
            return Ok(Self {
                raw_enabled: false,
                cursor_hidden: false,
                keyboard_enhanced: false,
                alternate_screen: false,
            });
        }

        terminal::enable_raw_mode()?;
        let mut err = io::stderr();
        let alternate_screen = full_screen && execute!(err, terminal::EnterAlternateScreen).is_ok();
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
            alternate_screen,
        })
    }

    /// Explicitly restore terminal state before invoking an external program like `$EDITOR`.
    /// Nothing is sent once the terminal has hung up (see `tty`): there is no
    /// terminal left to restore, and crossterm would fall back to another one (`/dev/tty`).
    pub fn restore(&mut self) {
        if tty::terminal_hung_up() {
            self.keyboard_enhanced = false;
            self.cursor_hidden = false;
            self.raw_enabled = false;
            self.alternate_screen = false;
            return;
        }
        let mut err = io::stderr();
        if self.keyboard_enhanced {
            let _ = execute!(err, PopKeyboardEnhancementFlags);
            self.keyboard_enhanced = false;
        }
        if self.alternate_screen {
            let _ = execute!(err, terminal::LeaveAlternateScreen);
            self.alternate_screen = false;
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

impl TerminalGuard {
    /// Run `print` with raw mode lifted, for permanent output (a summary card, a warning) written
    /// while the guard is held: in raw mode a line feed does not return to the first column, so
    /// every line would start where the previous one ended. Flush what `print` writes before it
    /// returns. Raw mode is taken back afterwards; the cursor and keyboard flags stay as they are.
    pub fn without_raw_mode<T>(&mut self, print: impl FnOnce() -> T) -> T {
        if !self.raw_enabled || tty::terminal_hung_up() {
            return print();
        }
        let _ = terminal::disable_raw_mode();
        let result = print();
        if terminal::enable_raw_mode().is_err() {
            self.raw_enabled = false;
        }
        result
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// ANSI formatting helpers. Each returns `text` unchanged when `color` is false
/// (`NO_COLOR`, `--plain`, `--json`, or the stream is not a terminal).
///
/// Main text keeps the terminal's default foreground (bold, plain or faint) and accents use the
/// 16 ANSI colours, so the terminal's own theme picks the actual colours. No helper uses a fixed
/// RGB value. Accents are never bold: terminals that draw bold text in the bright colours (iTerm2
/// and Terminal.app do by default) would turn bold yellow, green or cyan into pale shades that
/// are hard to read on a light background. For the same reason a warning or question colours only
/// its mark (`⚠`, `?`, `error:`) and keeps its sentence in the default foreground.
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

    /// Least important decorative text (separators, finished steps, arrows): faint default foreground.
    pub fn dim(color: bool, text: &str) -> String {
        paint(color, "2", text)
    }

    /// Secondary text (tags, details, statistics): the plain default foreground, between
    /// [`white_bold`] and [`dim`].
    pub fn muted(color: bool, text: &str) -> String {
        paint(color, "39", text)
    }

    pub fn red(color: bool, text: &str) -> String {
        paint(color, "31", text)
    }

    pub fn cyan(color: bool, text: &str) -> String {
        paint(color, "36", text)
    }

    pub fn green(color: bool, text: &str) -> String {
        paint(color, "32", text)
    }

    /// ANSI yellow, for short accents and the mark of a warning.
    pub fn amber(color: bool, text: &str) -> String {
        paint(color, "33", text)
    }

    pub fn purple(color: bool, text: &str) -> String {
        paint(color, "35", text)
    }

    /// Primary text: bold in the terminal's default foreground (the name predates that).
    pub fn white_bold(color: bool, text: &str) -> String {
        paint(color, "1;39", text)
    }

    /// The selected row of a list: reverse video, so the terminal's own foreground and
    /// background swap and it stands out in every theme.
    pub fn selected(color: bool, text: &str) -> String {
        paint(color, "7", text)
    }

    /// A selected row that is also primary text (an active task): bold and reverse video.
    pub fn selected_bold(color: bool, text: &str) -> String {
        paint(color, "1;7", text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_and_interactivity_are_decided_per_stream() {
        let t = |stdin: bool, stdout: bool, stderr: bool| StreamTerminals {
            stdin,
            stdout,
            stderr,
        };
        let m = |stderr_color, stdout_color, can_prompt, is_tty, interactive_lists| DisplayModes {
            stderr_color,
            stdout_color,
            can_prompt,
            is_tty,
            interactive_lists,
        };
        // (stdin, stdout, stderr), NO_COLOR, --plain, --json → expected
        let cases = [
            // Everything a terminal: colour everywhere, fully interactive.
            (
                t(true, true, true),
                false,
                false,
                false,
                m(true, true, true, true, true),
            ),
            // `taskvoice findings | grep …`: stdout piped, so no colour there and no list view;
            // a capture flow still runs its UI on stderr.
            (
                t(true, false, true),
                false,
                false,
                false,
                m(true, false, true, true, false),
            ),
            // `taskvoice today 2>log`: stderr redirected, no inline UI at all.
            (
                t(true, true, false),
                false,
                false,
                false,
                m(false, true, false, false, false),
            ),
            // stdin not a terminal (input piped in): no prompts, no inline UI.
            (
                t(false, true, true),
                false,
                false,
                false,
                m(true, true, false, false, false),
            ),
            // Nothing a terminal (cron, CI).
            (
                t(false, false, false),
                false,
                false,
                false,
                m(false, false, false, false, false),
            ),
            // NO_COLOR keeps interactivity but drops colour on both streams.
            (
                t(true, true, true),
                true,
                false,
                false,
                m(false, false, true, true, true),
            ),
            // --plain: no colour, no inline UI, but plain prompts stay possible.
            (
                t(true, true, true),
                false,
                true,
                false,
                m(false, false, true, false, false),
            ),
            // --json: no colour, no inline UI.
            (
                t(true, true, true),
                false,
                false,
                true,
                m(false, false, true, false, false),
            ),
            (
                t(true, false, true),
                false,
                false,
                true,
                m(false, false, true, false, false),
            ),
        ];
        for (terminals, no_color, plain, json, expected) in cases {
            assert_eq!(
                display_modes(terminals, no_color, plain, json),
                expected,
                "{terminals:?} NO_COLOR={no_color} plain={plain} json={json}"
            );
        }
    }

    #[test]
    fn sanitize_display_text_strips_ansi_and_controls() {
        let dirty = "hello\x1b[31m world\x1b]0;title\x07\r\n\x08next\tline";
        assert_eq!(sanitize_display_text(dirty), "hello world  next line");
    }

    #[test]
    fn sanitize_display_text_drops_controls_that_reorder_a_row() {
        // An override would show "Pay invoice #12 gnirts" reversed on screen.
        let reordering = "Pay \u{202e}gnirts\u{202c} \u{2066}x\u{2069}\u{200f}\u{61c}\u{2028}y";
        assert_eq!(sanitize_display_text(reordering), "Pay gnirts x y");
        // Emoji sequences keep their joiners and variation selectors.
        let family = "👩\u{200d}👩\u{200d}👧 ❤\u{fe0f}";
        assert_eq!(sanitize_display_text(family), family);
    }
}
