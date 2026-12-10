//! In-place drawing of the transient interactive frames (recording, transcribing, review,
//! today/triage) on stderr, below the cursor and without an alternate screen.
//!
//! Every line is passed through [`sanitize_frame_line`] before it is drawn, so text inside a frame
//! cannot move the cursor or emit line breaks that would break the row accounting the renderer
//! uses to erase its previous frame. Frames are clipped to the terminal height so transient lines
//! never scroll into history. A caller must [`InlineRenderer::clear`] the frame before printing
//! permanent output.

use std::io::{self, Write};

use crossterm::cursor::{MoveToColumn, MoveUp};
use crossterm::queue;
use crossterm::terminal::{
    BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate, size as terminal_size,
};
use unicode_width::UnicodeWidthChar;

use crate::ui::UiContext;

/// Inline renderer for frames of any height. Each redraw rewinds over the previous frame, clears
/// to the end of the screen and writes the new frame, wrapped in synchronized output (DEC private
/// mode 2026) so terminals that support it never show a half-drawn frame. Without a full inline
/// UI it prints only the first line of each distinct frame, without escape codes; with `--json`
/// it prints nothing.
pub struct InlineRenderer {
    ui: UiContext,
    last_rows: usize,
    /// The frame on screen and the terminal size it was drawn at: an unchanged frame at an
    /// unchanged size is not written again, and after a resize the rows the old frame occupies
    /// at the new width are cleared.
    last_frame: Vec<String>,
    last_size: Option<(u16, u16)>,
    last_plain_line: Option<String>,
}

impl InlineRenderer {
    pub fn new(ui: UiContext) -> Self {
        Self {
            ui,
            last_rows: 0,
            last_frame: Vec::new(),
            last_size: None,
            last_plain_line: None,
        }
    }

    /// Redraw a multi-line frame in place. In non-TTY / `--plain` mode, emits only
    /// distinct compact status updates without escape codes.
    pub fn render(&mut self, lines: &[String]) -> io::Result<()> {
        if self.ui.quiet {
            return Ok(());
        }
        if !self.ui.is_tty {
            if let Some(first) = lines.first() {
                let clean = sanitize_frame_line(&strip_ansi(first));
                if self.last_plain_line.as_deref() != Some(clean.as_str()) {
                    let mut err = io::stderr().lock();
                    writeln!(err, "{clean}")?;
                    err.flush()?;
                    self.last_plain_line = Some(clean);
                }
            }
            return Ok(());
        }

        let size = terminal_size().unwrap_or((self.ui.width as u16, 24));
        self.draw(&mut io::stderr().lock(), lines, size)
    }

    /// Draw `lines` to `out` for a terminal of `size` (columns, rows), replacing the previous frame.
    fn draw<W: Write>(
        &mut self,
        out: &mut W,
        lines: &[String],
        size: (u16, u16),
    ) -> io::Result<()> {
        let (term_cols, term_rows) = size;
        let cols = usize::from(term_cols).max(20);
        let max_rows = usize::from(term_rows).saturating_sub(1).max(3);

        let sanitized: Vec<String> = lines.iter().map(|l| sanitize_frame_line(l)).collect();
        let clipped = clip_frame_to_height(&sanitized, cols, max_rows);

        let resized = self.last_size.is_some_and(|last| last != size);
        if !resized && !self.last_frame.is_empty() && clipped == self.last_frame {
            return Ok(());
        }
        let rewind = self.rows_on_screen(size);

        queue!(out, BeginSynchronizedUpdate)?;
        queue!(out, MoveToColumn(0))?;
        let up = rewind.min(max_rows) as u16;
        if up > 0 {
            queue!(out, MoveUp(up))?;
        }
        queue!(out, Clear(ClearType::FromCursorDown))?;

        let mut rendered_rows = 0usize;
        for line in &clipped {
            write!(out, "{line}\r\n")?;
            rendered_rows += visual_rows(line, cols);
        }

        queue!(out, EndSynchronizedUpdate)?;
        out.flush()?;
        self.last_rows = rendered_rows;
        self.last_frame = clipped;
        self.last_size = Some(size);
        Ok(())
    }

    /// Completely erase the transient interactive chrome from the cursor position downward.
    pub fn clear(&mut self) -> io::Result<()> {
        if !self.ui.is_tty {
            self.last_rows = 0;
            self.last_frame.clear();
            self.last_size = None;
            return Ok(());
        }
        let size = terminal_size().unwrap_or((self.ui.width as u16, 24));
        self.erase(&mut io::stderr().lock(), size)
    }

    fn erase<W: Write>(&mut self, out: &mut W, size: (u16, u16)) -> io::Result<()> {
        let rows = self.rows_on_screen(size);
        self.last_rows = 0;
        self.last_frame.clear();
        self.last_size = None;
        if rows == 0 {
            return Ok(());
        }
        let max_rewind = usize::from(size.1).saturating_sub(1);
        queue!(out, BeginSynchronizedUpdate)?;
        queue!(out, MoveToColumn(0))?;
        let up = rows.min(max_rewind) as u16;
        if up > 0 {
            queue!(out, MoveUp(up))?;
        }
        queue!(out, Clear(ClearType::FromCursorDown))?;
        queue!(out, EndSynchronizedUpdate)?;
        out.flush()
    }

    /// The rows the frame on screen occupies in a terminal of `size`. A terminal re-wraps the
    /// lines already on screen when its width changes, so after a resize that is the rows the
    /// frame's lines take at the new width.
    fn rows_on_screen(&self, size: (u16, u16)) -> usize {
        if self.last_size.is_some_and(|last| last != size) {
            let cols = usize::from(size.0).max(20);
            self.last_frame.iter().map(|l| visual_rows(l, cols)).sum()
        } else {
            self.last_rows
        }
    }
}

/// Sanitize a single styled frame line: preserve valid SGR (`\x1b[...m`) color codes while
/// stripping OSC sequences, non-SGR CSI cursor controls, and raw control chars (`\r`, `\n`, BEL)
/// so no single line can ever break `visual_rows` accounting or hijack the terminal.
pub fn sanitize_frame_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    let mut seq = String::new();
                    let mut final_ch = None;
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            final_ch = Some(ch);
                            break;
                        }
                        seq.push(ch);
                    }
                    // Keep only SGR (`m`) sequences with numeric/semicolon parameters.
                    if final_ch == Some('m') && seq.chars().all(|p| p.is_ascii_digit() || p == ';')
                    {
                        out.push('\x1b');
                        out.push('[');
                        out.push_str(&seq);
                        out.push('m');
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && matches!(chars.peek(), Some('\\')) {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if matches!(c, '\r' | '\n' | '\t') {
            out.push(' ');
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

/// Clip frames that exceed the terminal height so `InlineRenderer` never pushes transient
/// lines into scrollback history. Preserves the bottom control bar whenever possible.
pub fn clip_frame_to_height(lines: &[String], cols: usize, max_rows: usize) -> Vec<String> {
    let total_rows: usize = lines.iter().map(|l| visual_rows(l, cols)).sum();
    if total_rows <= max_rows || lines.len() <= 2 {
        return lines.to_vec();
    }

    let last_line = lines.last().cloned().unwrap_or_default();
    let footer_rows = visual_rows(&last_line, cols) + 1; // +1 for clipping notice
    let body_budget = max_rows.saturating_sub(footer_rows);

    let mut out = Vec::new();
    let mut used = 0usize;
    let mut shown = 0usize;
    for line in &lines[..lines.len() - 1] {
        let rows = visual_rows(line, cols);
        if used + rows > body_budget {
            break;
        }
        out.push(line.clone());
        used += rows;
        shown += 1;
    }
    let omitted = (lines.len() - 1).saturating_sub(shown);
    if omitted > 0 {
        out.push(format!(
            "  … ({omitted} more lines clipped to fit terminal)"
        ));
    }
    out.push(last_line);
    out
}

/// Strip ANSI CSI and OSC escape sequences so display width calculations are exact.
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && matches!(chars.peek(), Some('\\')) {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Calculate how many visual terminal rows `line` occupies when wrapped to `cols` columns,
/// accurately simulating early wrap when a 2-cell wide character lands on the last column.
pub fn visual_rows(line: &str, cols: usize) -> usize {
    let cols = cols.max(1);
    let plain = strip_ansi(line);
    let mut rows = 1usize;
    let mut col = 0usize;

    for ch in plain.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w == 0 {
            continue;
        }
        if col + w > cols {
            rows += 1;
            col = w.min(cols);
        } else {
            col += w;
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_and_visual_rows_handle_truecolor_wide_chars_and_wrapping() {
        let styled = "\x1b[1;38;2;247;118;142m● REC\x1b[0m ▸ Transcribe";
        assert_eq!(strip_ansi(styled), "● REC ▸ Transcribe");
        assert_eq!(visual_rows(styled, 80), 1);
        assert_eq!(visual_rows(styled, 10), 2);
        assert_eq!(visual_rows("", 80), 1);

        // A wide CJK glyph at column `cols - 1` wraps early onto the second row.
        // Width = 3 ASCII + 2 CJK = 5 cells total, but in 4 cols:
        // "abc" occupies cols 0..3, then '漢' (width 2) cannot fit at col 3 -> wraps to row 2.
        assert_eq!(visual_rows("abc漢", 4), 2);
        // "ab漢" fits exactly in 4 cols (2 + 2 = 4) -> 1 row.
        assert_eq!(visual_rows("ab漢", 4), 1);
    }

    fn tty_renderer() -> InlineRenderer {
        InlineRenderer::new(UiContext::styled_for_tests(80))
    }

    #[test]
    fn an_unchanged_frame_at_an_unchanged_size_is_written_once() {
        let mut renderer = tty_renderer();
        let frame = vec!["◆ taskvoice today".to_string(), "  [q] quit".to_string()];
        let mut out = Vec::new();
        renderer.draw(&mut out, &frame, (80, 24)).unwrap();
        let first = out.len();
        assert!(first > 0);
        for _ in 0..20 {
            renderer.draw(&mut out, &frame, (80, 24)).unwrap();
        }
        assert_eq!(out.len(), first, "identical frames must not be rewritten");

        // A changed frame is drawn, rewinding over the two rows of the previous one.
        let changed = vec!["◆ taskvoice today".to_string(), "  [d] done".to_string()];
        let mut out = Vec::new();
        renderer.draw(&mut out, &changed, (80, 24)).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("\x1b[2A") && text.contains("[d] done"),
            "{text:?}"
        );

        // Clearing erases both rows, and afterwards the same frame is drawn again from scratch.
        let mut out = Vec::new();
        renderer.erase(&mut out, (80, 24)).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("\x1b[2A") && text.contains("\x1b[J"),
            "{text:?}"
        );
        let mut out = Vec::new();
        renderer.draw(&mut out, &changed, (80, 24)).unwrap();
        assert!(String::from_utf8(out).unwrap().contains("[d] done"));
    }

    #[test]
    fn a_resize_redraws_and_clears_the_rows_the_old_frame_takes_at_the_new_width() {
        let mut renderer = tty_renderer();
        let frame = vec!["a".repeat(30), "b".to_string()];
        let mut out = Vec::new();
        renderer.draw(&mut out, &frame, (80, 24)).unwrap();
        assert_eq!(renderer.last_rows, 2);

        // Narrowed to 20 columns: the 30-column line now wraps onto two rows, so the old frame
        // takes three rows and all three are cleared before the same frame is drawn again.
        let mut out = Vec::new();
        renderer.draw(&mut out, &frame, (20, 24)).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("\x1b[3A"), "{text:?}");
        assert!(text.contains("\x1b[J"), "{text:?}");
        assert!(text.contains(&"a".repeat(30)));
        assert_eq!(renderer.last_rows, 3);

        // Widened again: the old frame re-wraps to two rows.
        let mut out = Vec::new();
        renderer.draw(&mut out, &frame, (100, 30)).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("\x1b[2A"), "{text:?}");
        assert_eq!(renderer.last_rows, 2);
    }

    #[test]
    fn sanitize_frame_line_preserves_sgr_and_strips_controls_and_cursor_moves() {
        let line = "\x1b[1;32m✓ ok\x1b[0m\x1b[2J\x1b]99;p=title;hi\x1b\\\r\nnext";
        assert_eq!(sanitize_frame_line(line), "\x1b[1;32m✓ ok\x1b[0m  next");
    }

    #[test]
    fn clip_frame_to_height_keeps_within_budget_and_preserves_footer() {
        let lines: Vec<String> = (0..10).map(|i| format!("row {i}")).collect();
        let clipped = clip_frame_to_height(&lines, 80, 5);
        let rows: usize = clipped.iter().map(|l| visual_rows(l, 80)).sum();
        assert!(rows <= 5);
        assert_eq!(clipped.last().unwrap(), "row 9");
        assert!(clipped.iter().any(|l| l.contains("clipped")));
    }
}
