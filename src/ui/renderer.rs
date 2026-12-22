//! In-place drawing of the transient interactive frames on stderr: recording, transcribing and
//! Review below the cursor, Today and Triage on the alternate screen
//! ([`InlineRenderer::full_screen`]).
//!
//! Every line is passed through [`sanitize_frame_line`] before it is drawn, so text inside a frame
//! cannot move the cursor or emit line breaks that would break the row accounting the renderer
//! uses to erase its previous frame. Frames are clipped to the terminal height so transient lines
//! never scroll into history. A frame that differs from the one on screen only in some rows
//! rewrites just those rows. A caller must [`InlineRenderer::clear`] the frame before printing
//! permanent output.

use std::io::{self, Write};

use crossterm::cursor::{MoveDown, MoveTo, MoveToColumn, MoveUp};
use crossterm::queue;
use crossterm::terminal::{
    BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate, size as terminal_size,
};

use crate::ui::UiContext;

use super::layout::{Layout, layout};
pub use super::layout::{SelectionFrame, sanitize_frame_line, visual_rows};
use crate::text::strip_ansi;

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
    can_act: bool,
    selection_visible: bool,
    /// Frames start in the top row of the screen (the alternate screen a
    /// [`crate::ui::TerminalGuard::enter_full_screen`] entered) instead of below the cursor.
    full_screen: bool,
}

impl InlineRenderer {
    pub fn new(ui: UiContext) -> Self {
        Self {
            ui,
            last_rows: 0,
            last_frame: Vec::new(),
            last_size: None,
            last_plain_line: None,
            can_act: false,
            selection_visible: false,
            full_screen: false,
        }
    }

    /// A renderer whose frames fill the screen from its top row, for a view shown on the
    /// alternate screen. After a resize it clears the whole screen and draws the frame again.
    pub fn full_screen(ui: UiContext) -> Self {
        Self {
            full_screen: true,
            ..Self::new(ui)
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

    /// Render a selection and its controls in the same measured viewport.
    pub fn render_selection(&mut self, frame: &SelectionFrame) -> io::Result<()> {
        self.can_act = false;
        self.selection_visible = false;
        if !self.ui.is_tty || self.ui.quiet {
            return self.render(&frame.lines);
        }
        let size = terminal_size().unwrap_or((self.ui.width as u16, 24));
        self.draw_layout(&mut io::stderr().lock(), frame.layout(size), size)
    }

    /// Check this again after reading input. A resize may have invalidated the displayed
    /// selection before its resize event reached the application.
    pub fn can_act(&self) -> bool {
        self.can_act
            && self.last_size == Some(terminal_size().unwrap_or((self.ui.width as u16, 24)))
    }

    /// Whether the selected card is currently visible on screen (even if the batch cannot
    /// commit yet due to an invalid item that must be skipped or edited).
    pub fn selection_visible(&self) -> bool {
        self.selection_visible
            && self.last_size == Some(terminal_size().unwrap_or((self.ui.width as u16, 24)))
    }

    /// Draw `lines` to `out` for a terminal of `size` (columns, rows), replacing the previous frame.
    fn draw<W: Write>(
        &mut self,
        out: &mut W,
        lines: &[String],
        size: (u16, u16),
    ) -> io::Result<()> {
        let cols = usize::from(size.0).max(1);
        let max_rows = usize::from(size.1).saturating_sub(1);
        self.draw_layout(out, layout(lines, None, cols, max_rows), size)
    }

    fn draw_layout<W: Write>(
        &mut self,
        out: &mut W,
        layout: Layout,
        size: (u16, u16),
    ) -> io::Result<()> {
        let Layout {
            lines: clipped,
            rows,
            can_act,
            selection_visible,
        } = layout;
        let max_rows = usize::from(size.1).saturating_sub(1);
        self.can_act = false;
        self.selection_visible = false;

        let resized = self.last_size.is_some_and(|last| last != size);
        if !resized && !self.last_frame.is_empty() && clipped == self.last_frame {
            self.can_act = can_act;
            self.selection_visible = selection_visible;
            return Ok(());
        }

        queue!(out, BeginSynchronizedUpdate)?;
        if !resized && !self.last_frame.is_empty() {
            self.redraw_changed_rows(out, &clipped, size)?;
        } else if self.full_screen {
            queue!(out, MoveTo(0, 0), Clear(ClearType::All))?;
            for line in &clipped {
                write!(out, "{line}\r\n")?;
            }
        } else {
            let rewind = self.rows_on_screen(size);
            queue!(out, MoveToColumn(0))?;
            let up = rewind.min(max_rows) as u16;
            if up > 0 {
                queue!(out, MoveUp(up))?;
            }
            queue!(out, Clear(ClearType::FromCursorDown))?;
            for line in &clipped {
                write!(out, "{line}\r\n")?;
            }
        }
        queue!(out, EndSynchronizedUpdate)?;
        out.flush()?;
        self.can_act = can_act;
        self.selection_visible = selection_visible;
        self.last_rows = rows;
        self.last_frame = clipped;
        self.last_size = Some(size);
        Ok(())
    }

    /// Replace the frame on screen with `new` at the same terminal `size`, writing only what
    /// changed: a line whose rows stay where they were is rewritten only when its text differs.
    /// From the first line that moves (a line wrapping onto more or fewer rows, or lines added or
    /// removed), everything below is cleared and written again. Leaves the cursor in the first
    /// column of the row below the frame, as a full redraw does.
    fn redraw_changed_rows<W: Write>(
        &self,
        out: &mut W,
        new: &[String],
        size: (u16, u16),
    ) -> io::Result<()> {
        let cols = usize::from(size.0).max(1);
        let old = &self.last_frame;
        // The cursor's row relative to the frame's first row: below the frame after a draw.
        let mut cursor = self.last_rows;
        let goto = |out: &mut W, cursor: &mut usize, row: usize| -> io::Result<()> {
            if self.full_screen {
                queue!(out, MoveTo(0, u16::try_from(row).unwrap_or(u16::MAX)))?;
            } else {
                match row.cmp(cursor) {
                    std::cmp::Ordering::Less => {
                        queue!(
                            out,
                            MoveUp(u16::try_from(*cursor - row).unwrap_or(u16::MAX))
                        )?;
                    }
                    std::cmp::Ordering::Greater => {
                        queue!(
                            out,
                            MoveDown(u16::try_from(row - *cursor).unwrap_or(u16::MAX))
                        )?;
                    }
                    std::cmp::Ordering::Equal => {}
                }
                queue!(out, MoveToColumn(0))?;
            }
            *cursor = row;
            Ok(())
        };
        let mut row = 0;
        let mut index = 0;
        while index < new.len() {
            let height = visual_rows(&new[index], cols);
            match old.get(index) {
                Some(before) if visual_rows(before, cols) == height => {
                    if *before != new[index] {
                        for offset in 0..height {
                            goto(out, &mut cursor, row + offset)?;
                            queue!(out, Clear(ClearType::CurrentLine))?;
                        }
                        goto(out, &mut cursor, row)?;
                        write!(out, "{}", new[index])?;
                        cursor = row + height - 1;
                    }
                }
                _ => break,
            }
            row += height;
            index += 1;
        }
        if index < new.len() || old.len() > new.len() {
            goto(out, &mut cursor, row)?;
            queue!(out, Clear(ClearType::FromCursorDown))?;
            for line in &new[index..] {
                write!(out, "{line}\r\n")?;
            }
        } else {
            goto(out, &mut cursor, row)?;
        }
        Ok(())
    }

    /// Completely erase the transient interactive chrome from the cursor position downward.
    pub fn clear(&mut self) -> io::Result<()> {
        self.can_act = false;
        self.selection_visible = false;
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
        if self.full_screen {
            queue!(
                out,
                MoveTo(0, 0),
                Clear(ClearType::All),
                EndSynchronizedUpdate
            )?;
            return out.flush();
        }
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
            let cols = usize::from(size.0).max(1);
            self.last_frame.iter().map(|l| visual_rows(l, cols)).sum()
        } else {
            self.last_rows
        }
    }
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

        // A changed frame rewrites only the row that changed: up one row from below the frame,
        // clear it, write it, and back below the frame.
        let changed = vec!["◆ taskvoice today".to_string(), "  [d] done".to_string()];
        let mut out = Vec::new();
        renderer.draw(&mut out, &changed, (80, 24)).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("\x1b[1A") && text.contains("\x1b[2K") && text.contains("[d] done"),
            "{text:?}"
        );
        assert!(!text.contains("taskvoice today"), "{text:?}");
        assert!(text.contains("\x1b[1B"), "{text:?}");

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

    /// A terminal that applies everything a renderer wrote: printable text, `\r\n`, and the
    /// cursor moves and erasures the renderer uses. Enough to check what ends up on screen.
    struct Screen {
        rows: Vec<Vec<char>>,
        row: usize,
        col: usize,
        cols: usize,
    }

    impl Screen {
        fn new(cols: usize, rows: usize) -> Self {
            Self {
                rows: vec![vec![' '; cols]; rows],
                row: 0,
                col: 0,
                cols,
            }
        }

        fn apply(&mut self, bytes: &[u8]) {
            let text = crate::text::strip_ansi(&String::from_utf8_lossy(bytes).replace(
                // Keep the moves strip_ansi would drop by spelling them out first.
                "\x1b[", "\u{1}",
            ));
            let mut chars = text.chars().peekable();
            while let Some(c) = chars.next() {
                match c {
                    '\u{1}' => {
                        let mut arg = String::new();
                        let mut fin = ' ';
                        for ch in chars.by_ref() {
                            if ch.is_ascii_alphabetic() {
                                fin = ch;
                                break;
                            }
                            arg.push(ch);
                        }
                        let n = |default: usize| arg.parse::<usize>().unwrap_or(default);
                        match fin {
                            'A' => self.row = self.row.saturating_sub(n(1)),
                            'B' => self.row = (self.row + n(1)).min(self.rows.len() - 1),
                            'G' => self.col = n(1) - 1,
                            'H' => {
                                let mut parts = arg.split(';').map(|p| p.parse().unwrap_or(1));
                                self.row = parts.next().unwrap_or(1) - 1;
                                self.col = parts.next().unwrap_or(1) - 1;
                            }
                            'J' => {
                                let all = arg == "2";
                                for (r, row) in self.rows.iter_mut().enumerate() {
                                    if all || r > self.row {
                                        row.fill(' ');
                                    } else if r == self.row {
                                        row[self.col..].fill(' ');
                                    }
                                }
                            }
                            'K' => self.rows[self.row].fill(' '),
                            _ => {}
                        }
                    }
                    '\r' => self.col = 0,
                    '\n' => {
                        if self.row + 1 == self.rows.len() {
                            self.rows.remove(0);
                            self.rows.push(vec![' '; self.cols]);
                        } else {
                            self.row += 1;
                        }
                    }
                    c if c.is_control() => {}
                    c => {
                        if self.col == self.cols {
                            self.col = 0;
                            self.row += 1;
                        }
                        self.rows[self.row][self.col] = c;
                        self.col += 1;
                    }
                }
            }
        }

        fn text(&self) -> Vec<String> {
            self.rows
                .iter()
                .map(|row| row.iter().collect::<String>().trim_end().to_string())
                .collect()
        }
    }

    fn list_frame(selected: usize) -> Vec<String> {
        let mut lines = vec![
            "◆ taskvoice today [paper] · 40 ready".to_string(),
            String::new(),
        ];
        lines.extend((0..40).map(|i| {
            let pointer = if i == selected { '>' } else { ' ' };
            format!("{pointer}   #{i:<3} Task number {i} with a few words  P:H  #paper")
        }));
        lines.push(String::new());
        lines.push("  [↑/↓] select · [d] done · [q] quit".to_string());
        lines
    }

    /// PERF-14: moving the selection rewrites the two rows that changed, not the whole frame,
    /// and the screen ends up exactly as after a full redraw.
    #[test]
    fn moving_the_selection_writes_only_the_rows_that_changed() {
        for full_screen in [false, true] {
            let ui = UiContext::styled_for_tests(80);
            let mut renderer = if full_screen {
                InlineRenderer::full_screen(ui)
            } else {
                InlineRenderer::new(ui)
            };
            let mut screen = Screen::new(80, 50);
            let mut out = Vec::new();
            renderer.draw(&mut out, &list_frame(0), (80, 50)).unwrap();
            let full = out.len();
            screen.apply(&out);
            let mut out = Vec::new();
            renderer.draw(&mut out, &list_frame(1), (80, 50)).unwrap();
            screen.apply(&out);
            assert!(
                out.len() * 8 < full,
                "full screen {full_screen}: {} of {full} bytes",
                out.len()
            );
            let mut expected = Screen::new(80, 50);
            let mut fresh = if full_screen {
                InlineRenderer::full_screen(ui)
            } else {
                InlineRenderer::new(ui)
            };
            let mut out = Vec::new();
            fresh.draw(&mut out, &list_frame(1), (80, 50)).unwrap();
            expected.apply(&out);
            assert_eq!(screen.text(), expected.text(), "full screen {full_screen}");
            assert_eq!((screen.row, screen.col), (expected.row, expected.col));
        }
    }

    /// A line that wraps onto another row, or a shorter frame, redraws from that line down, and
    /// nothing of the longer frame stays on screen.
    #[test]
    fn a_line_that_changes_its_height_redraws_everything_below_it() {
        let ui = UiContext::styled_for_tests(40);
        let mut renderer = InlineRenderer::new(ui);
        let mut screen = Screen::new(40, 20);
        let first = vec![
            "head".to_string(),
            "short".into(),
            "tail".into(),
            "end".into(),
        ];
        let mut out = Vec::new();
        renderer.draw(&mut out, &first, (40, 20)).unwrap();
        screen.apply(&out);
        let second = vec!["head".to_string(), "x".repeat(50), "tail".into()];
        let mut out = Vec::new();
        renderer.draw(&mut out, &second, (40, 20)).unwrap();
        screen.apply(&out);
        let mut lines = screen.text();
        lines.retain(|l| !l.is_empty());
        assert_eq!(
            lines,
            ["head", &"x".repeat(40), &"x".repeat(10), "tail"],
            "{:?}",
            screen.text()
        );
        assert_eq!(screen.row, 4);
    }

    /// UX-29: on the alternate screen a resize clears the whole screen and draws the frame from
    /// the top, so nothing of the frame drawn at the old size stays, narrower or wider.
    #[test]
    fn a_full_screen_resize_clears_the_screen_and_draws_from_the_top() {
        let ui = UiContext::styled_for_tests(80);
        let mut renderer = InlineRenderer::full_screen(ui);
        let frame = list_frame(3);
        let mut out = Vec::new();
        renderer.draw(&mut out, &frame, (80, 50)).unwrap();
        for size in [(40, 20), (120, 30), (30, 10)] {
            let mut out = Vec::new();
            renderer.draw(&mut out, &frame, size).unwrap();
            let text = String::from_utf8(out).unwrap();
            assert!(text.contains("\x1b[1;1H\x1b[2J"), "{size:?}: {text:?}");
        }
    }

    #[test]
    fn sanitize_frame_line_preserves_sgr_and_strips_controls_and_cursor_moves() {
        let line = "\x1b[1;32m✓ ok\x1b[0m\x1b[2J\x1b]99;p=title;hi\x1b\\\r\nnext";
        assert_eq!(sanitize_frame_line(line), "\x1b[1;32m✓ ok\x1b[0m  next");
    }

    use crate::ui::layout::clip_frame_to_height;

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
