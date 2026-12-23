//! Pure physical row accounting and clipping for the inline terminal. The selected
//! card and its controls are fitted together, including after a resize.

use crate::text::strip_ansi;
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Selection metadata belongs to the views, which know where a card starts and ends.
/// Only the renderer knows the physical size of the terminal it will actually draw to.
pub struct SelectionFrame {
    pub(super) lines: Vec<String>,
    pub(super) cards: Vec<Range<usize>>,
    /// The selected card's open form up to the field being typed in: each field's rows, the last
    /// with its hint or error. That one shows even when the card does not fit. Empty without a form.
    pub(super) fields: Vec<Range<usize>>,
    pub(super) first: usize,
    pub(super) selected: usize,
    pub(super) total: usize,
    /// What the position ("1 of 3") adds when some cards do not fit; empty for nothing.
    pub(super) unseen_note: String,
    /// The rows of the status line (a warning wraps onto several); empty without one.
    pub(super) status: Range<usize>,
    pub(super) enabled: bool,
}

#[derive(Default)]
pub(super) struct Layout {
    pub lines: Vec<String>,
    pub rows: usize,
    pub can_act: bool,
    pub selection_visible: bool,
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
        } else if crate::text::is_bidi_control(c) {
            continue;
        } else if matches!(c, '\r' | '\n' | '\t' | '\u{2028}' | '\u{2029}') {
            out.push(' ');
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

/// Clip an unselected progress frame to the physical terminal height.
#[cfg(test)]
pub(crate) fn clip_frame_to_height(lines: &[String], cols: usize, max_rows: usize) -> Vec<String> {
    layout(lines, None, cols.max(1), max_rows).lines
}

impl SelectionFrame {
    pub(super) fn layout(&self, size: (u16, u16)) -> Layout {
        layout(
            &self.lines,
            Some(self),
            usize::from(size.0).max(1),
            usize::from(size.1).saturating_sub(1),
        )
    }
}

/// Sanitize and measure once, after obtaining the actual terminal size. A selected item
/// outranks optional header lines, neighboring cards and expanded command previews.
pub(super) fn layout(
    raw: &[String],
    frame: Option<&SelectionFrame>,
    cols: usize,
    max_rows: usize,
) -> Layout {
    if max_rows == 0 || raw.is_empty() {
        return Layout::default();
    }
    if frame.is_some() && (cols < 24 || max_rows < 5) {
        return Layout {
            lines: vec![truncated("Enlarge terminal to act", cols, 1)],
            rows: 1,
            can_act: false,
            selection_visible: false,
        };
    }
    let lines: Vec<_> = raw.iter().map(|line| sanitize_frame_line(line)).collect();
    let heights: Vec<_> = lines.iter().map(|line| visual_rows(line, cols)).collect();
    let rows = heights.iter().sum();
    let selection = frame.and_then(|frame| {
        let slot = frame.selected.checked_sub(frame.first)?;
        frame.cards.get(slot).map(|_| (frame, slot))
    });
    let selection_visible = selection.is_some();
    let can_act = selection.is_some_and(|(frame, _)| frame.enabled);
    if rows <= max_rows {
        return Layout {
            lines,
            rows,
            can_act,
            selection_visible,
        };
    }

    let measured = MeasuredFrame {
        lines,
        heights,
        cols,
        max_rows,
    };
    match selection {
        Some((frame, slot)) => measured.selection(frame, slot),
        None => measured.progress(),
    }
}

struct MeasuredFrame {
    lines: Vec<String>,
    heights: Vec<usize>,
    cols: usize,
    max_rows: usize,
}

impl MeasuredFrame {
    fn height(&self, range: Range<usize>) -> usize {
        self.heights[range].iter().sum()
    }

    fn push(&self, out: &mut Layout, index: usize, limit: usize) {
        let line = &self.lines[index];
        let height = self.heights[index];
        if height > limit {
            let emitted = truncated(line, self.cols, limit);
            out.rows += visual_rows(&emitted, self.cols);
            out.lines.push(emitted);
        } else {
            out.lines.push(line.clone());
            out.rows += height;
        }
    }

    /// The lines of `range` in at most `limit` rows, ending in `…` when some are left out.
    fn push_cut(&self, out: &mut Layout, range: Range<usize>, limit: usize) {
        let end = out.rows + limit;
        for index in range.clone() {
            let left = end - out.rows;
            if left == 0 {
                return;
            }
            let height = self.heights[index];
            if index + 1 < range.end && height >= left {
                // The last row there is room for, with more text after it.
                let more = format!("{} …", strip_ansi(&self.lines[index]));
                let emitted = truncated(&more, self.cols, left);
                out.rows += visual_rows(&emitted, self.cols);
                out.lines.push(emitted);
                return;
            }
            self.push(out, index, left);
        }
    }

    /// The first line of the footer, which stays when a frame without a selection is too long: the
    /// last line, or every line after the last blank one (a question's answers) when they leave
    /// half of the window to what is asked.
    fn footer(&self) -> usize {
        let last = self.lines.len() - 1;
        let block = self.lines[..last]
            .iter()
            .rposition(|line| line.trim().is_empty())
            .map_or(last, |blank| blank + 1);
        if self.height(block..last + 1) * 2 <= self.max_rows {
            block
        } else {
            last
        }
    }

    fn progress(&self) -> Layout {
        let footer = self.footer();
        let footer_rows = self
            .height(footer..self.lines.len())
            .min(self.max_rows.saturating_sub(1).max(1));
        let mut out = Layout::default();
        for (index, &height) in self.heights[..footer].iter().enumerate() {
            if out.rows + height + 1 + footer_rows > self.max_rows {
                break;
            }
            self.push(&mut out, index, height);
        }
        if out.rows + footer_rows < self.max_rows {
            out.lines
                .push(truncated("  … clipped to fit terminal", self.cols, 1));
            out.rows += 1;
        }
        for index in footer..self.lines.len() {
            self.push(&mut out, index, footer_rows);
        }
        out
    }

    fn selection(&self, frame: &SelectionFrame, slot: usize) -> Layout {
        // Reserve a position indicator, key bar and one row for any warning or
        // confirmation. Give the selected card first use of the remaining rows.
        let budget = self.max_rows - 2 - usize::from(!frame.status.is_empty());
        let selected = frame.cards[slot].clone();
        let card_rows = self.height(selected.clone());
        let mut spare = budget.saturating_sub(card_rows);
        let mut out = Layout {
            can_act: frame.enabled,
            selection_visible: true,
            ..Layout::default()
        };
        let status_rows = self.height(frame.status.clone()).min(1 + spare);
        spare -= status_rows.saturating_sub(1);
        if self.heights[0] <= spare {
            self.push(&mut out, 0, spare);
            spare -= self.heights[0];
        }
        self.push_cut(&mut out, frame.status.clone(), status_rows);
        if frame.total > 0 {
            let mut position = format!("  {} of {}", frame.selected + 1, frame.total);
            if frame.total > 1 && !frame.unseen_note.is_empty() {
                position.push_str(&format!(" · {}", frame.unseen_note));
            }
            out.lines.push(truncated(&position, self.cols, 1));
            out.rows += 1;
        }

        let window = self.neighboring_cards(&frame.cards, slot, spare);
        // Keep the beginning of an exceptionally long task or preview, but for what a field
        // being typed in further down needs. The final row always belongs to the controls, even
        // when the selection alone fills the rest.
        let room = self.max_rows - 1 - out.rows;
        if frame.fields.is_empty() {
            self.push_cut(&mut out, window, room);
        } else {
            let left_out = self.above_field(&selected, &frame.fields, room);
            for index in window.filter(|index| !left_out.contains(index)) {
                let remaining = self.max_rows - 1 - out.rows;
                if remaining == 0 {
                    break;
                }
                self.push(&mut out, index, remaining);
            }
        }
        self.push(&mut out, self.lines.len() - 1, 1);
        out
    }

    /// The rows of `card` to leave out so that the last of `fields` shows within `room` rows,
    /// beneath the card's first row and with as many of the fields before it as fit. Empty when
    /// it shows anyway.
    fn above_field(
        &self,
        card: &Range<usize>,
        fields: &[Range<usize>],
        room: usize,
    ) -> Range<usize> {
        let first = card.start + 1;
        let Some(field) = fields.last() else {
            return first..first;
        };
        if self.height(card.start..field.end) <= room {
            return first..first;
        }
        let room = room.saturating_sub(self.heights[card.start]);
        let from = fields
            .iter()
            .map(|field| field.start)
            .find(|&from| self.height(from..field.end) <= room)
            .unwrap_or(field.start);
        first..from
    }

    /// Expand around the selection by whole cards, including their separators.
    fn neighboring_cards(
        &self,
        cards: &[Range<usize>],
        slot: usize,
        mut spare: usize,
    ) -> Range<usize> {
        let mut window = cards[slot].clone();
        let (mut left, mut right) = (slot, slot + 1);
        while spare > 0 {
            let previous = window.clone();
            if left > 0 {
                let start = cards[left - 1].start;
                let rows = self.height(start..window.start);
                if rows <= spare {
                    spare -= rows;
                    left -= 1;
                    window.start = start;
                }
            }
            if let Some(next) = cards.get(right) {
                let rows = self.height(window.end..next.end);
                if rows <= spare {
                    spare -= rows;
                    right += 1;
                    window.end = next.end;
                }
            }
            if previous == window {
                break;
            }
        }
        window
    }
}

/// Fit a prefix in the given physical rows, preserving whole wide characters. A clipped
/// line is emitted as plain text so a cut cannot leave a partial escape code or open style.
fn truncated(line: &str, cols: usize, max_rows: usize) -> String {
    let plain = strip_ansi(line);
    let mut row = 1;
    let mut col = 0;
    for (offset, cluster) in plain.grapheme_indices(true) {
        let width = cluster.width();
        if col > 0 && col + width > cols {
            row += 1;
            col = 0;
        }
        if row > max_rows
            || (row == max_rows && col + width >= cols && offset + cluster.len() < plain.len())
        {
            return format!("{}…", &plain[..offset]);
        }
        col += width;
    }
    plain
}

/// Calculate how many visual terminal rows `line` occupies when wrapped to `cols` columns,
/// accurately simulating early wrap when a 2-cell wide character lands on the last column.
pub fn visual_rows(line: &str, cols: usize) -> usize {
    let cols = cols.max(1);
    let plain = strip_ansi(line);
    let mut rows = 1usize;
    let mut col = 0usize;

    for cluster in plain.graphemes(true) {
        let w = cluster.width();
        if w == 0 {
            continue;
        }
        if col > 0 && col + w > cols {
            rows += 1;
            col = w.min(cols);
        } else {
            col = (col + w).min(cols);
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A question in a window too short for it keeps every answer, and drops what comes before.
    #[test]
    fn a_question_keeps_all_its_answers_in_a_short_window() {
        let mut lines: Vec<String> = (1..=9).map(|row| format!("why {row}")).collect();
        lines.push(String::new());
        lines.extend(["[r] try again", "[s] keep", "[Esc] discard"].map(String::from));
        let shown = layout(&lines, None, 30, 10).lines;
        assert_eq!(shown.len(), 10, "{shown:?}");
        assert_eq!(shown[7..], lines[10..]);
        assert!(shown[6].contains("clipped"), "{shown:?}");
        // Where the answers would leave too little of the question, the last one stays.
        let shown = layout(&lines, None, 30, 5).lines;
        assert!(shown.contains(&"why 1".to_string()), "{shown:?}");
        assert_eq!(shown.last().unwrap(), "[Esc] discard");
    }

    #[test]
    fn joined_emoji_variation_selectors_and_combining_marks_use_whole_display_cells() {
        assert_eq!(visual_rows("abc👩‍💻", 5), 1);
        assert_eq!(visual_rows("abc♥️", 4), 2);
        assert_eq!(visual_rows("abe\u{301}", 3), 1);
        assert_eq!(truncated("abc👩‍💻def", 6, 1), "abc👩‍💻…");
        assert_eq!(truncated("abc👩‍💻def", 5, 1), "abc…");
    }

    #[test]
    fn even_one_long_line_or_a_wrapped_footer_respects_the_terminal_budget() {
        for width in [24, 40, 80] {
            for rows in 1..=8 {
                let clipped = layout(&["漢".repeat(500), "footer ".repeat(80)], None, width, rows);
                let actual = clipped
                    .lines
                    .iter()
                    .map(|line| visual_rows(line, width))
                    .sum::<usize>();
                assert_eq!(actual, clipped.rows);
                assert!(actual <= rows);
            }
        }
    }

    #[test]
    fn narrow_wide_char_truncation_keeps_exact_row_count() {
        let clipped = layout(&["a漢漢x".into(), "footer".into()], None, 2, 3);
        let actual: usize = clipped.lines.iter().map(|line| visual_rows(line, 2)).sum();
        assert_eq!(actual, clipped.rows);
        assert!(actual <= 3);
    }
}
