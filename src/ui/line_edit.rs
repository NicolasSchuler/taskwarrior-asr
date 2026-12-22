//! A one-line text editor for fields inside an interactive view (a due date on a Review card, a
//! note or title typed in Today and Triage): the text, a cursor, the usual editing keys, and a
//! rendering that keeps the cursor in view. It reads no input and writes nothing; the view hands
//! it each key event and draws the row it returns. The text never holds a control character, so
//! what it renders needs no further sanitizing.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::ui::style;

/// How many characters typing may reach unless the view sets its own limit; more typing is
/// ignored. A longer starting text is kept whole, so editing never cuts it.
const MAX_CHARS: usize = 1000;

/// Modifiers that make a key a shortcut rather than a typed character.
const SHORTCUT: KeyModifiers = KeyModifiers::CONTROL
    .union(KeyModifiers::ALT)
    .union(KeyModifiers::SUPER)
    .union(KeyModifiers::META)
    .union(KeyModifiers::HYPER);

/// What a key did to a [`LineEdit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineEditKey {
    /// The text changed.
    Edited,
    /// Only the cursor moved.
    Moved,
    /// Enter: take the text.
    Submit,
    /// Esc: leave the text as it was before editing.
    Cancel,
    /// Tab or ↓: take the text and go to the next field.
    Next,
    /// Shift+Tab or ↑: take the text and go to the previous field.
    Previous,
    /// Nothing happened (a release, a key the editor does not use, or a full field).
    Ignored,
}

/// The text being edited and the cursor in it, as a byte offset on a grapheme boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineEdit {
    text: String,
    cursor: usize,
    /// The most characters the text takes.
    limit: usize,
}

impl LineEdit {
    /// An editor holding `text` (line breaks become spaces), with the cursor at its end.
    pub fn new(text: &str) -> Self {
        Self::with_limit(text, MAX_CHARS)
    }

    /// The same, where typing stops at `limit` characters.
    pub fn with_limit(text: &str, limit: usize) -> Self {
        let text: String = text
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
            .collect();
        Self {
            cursor: text.len(),
            text,
            limit,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Apply one key event. Typing, Backspace, Delete, ←/→, Home/End, Ctrl+A/E (start/end),
    /// Ctrl+U (clear before the cursor), Ctrl+K (clear after it) and Ctrl+W or Alt+Backspace
    /// (the word before it) edit; Enter, Esc, Tab, Shift+Tab, ↑ and ↓ end the edit. Presses and
    /// auto-repeats act, releases do not.
    pub fn handle(&mut self, key: &KeyEvent) -> LineEditKey {
        if key.kind == KeyEventKind::Release {
            return LineEditKey::Ignored;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Enter => LineEditKey::Submit,
            KeyCode::Esc => LineEditKey::Cancel,
            KeyCode::Tab | KeyCode::Down => LineEditKey::Next,
            KeyCode::BackTab | KeyCode::Up => LineEditKey::Previous,
            KeyCode::Left => self.move_to(self.previous_boundary()),
            KeyCode::Right => self.move_to(self.next_boundary()),
            KeyCode::Home => self.move_to(0),
            KeyCode::End => self.move_to(self.text.len()),
            KeyCode::Char('a') if ctrl => self.move_to(0),
            KeyCode::Char('e') if ctrl => self.move_to(self.text.len()),
            KeyCode::Char('u') if ctrl => self.cut(0..self.cursor),
            KeyCode::Char('k') if ctrl => self.cut(self.cursor..self.text.len()),
            KeyCode::Char('w') if ctrl => self.cut(self.word_start()..self.cursor),
            KeyCode::Backspace if alt => self.cut(self.word_start()..self.cursor),
            KeyCode::Backspace => self.cut(self.previous_boundary()..self.cursor),
            KeyCode::Delete => self.cut(self.cursor..self.next_boundary()),
            KeyCode::Char(c)
                if !key.modifiers.intersects(SHORTCUT)
                    && !c.is_control()
                    && !crate::text::is_bidi_control(c)
                    && !matches!(c, '\u{2028}' | '\u{2029}') =>
            {
                self.insert(c)
            }
            _ => LineEditKey::Ignored,
        }
    }

    fn move_to(&mut self, at: usize) -> LineEditKey {
        if at == self.cursor {
            return LineEditKey::Ignored;
        }
        self.cursor = at;
        LineEditKey::Moved
    }

    fn cut(&mut self, range: std::ops::Range<usize>) -> LineEditKey {
        if range.is_empty() {
            return LineEditKey::Ignored;
        }
        self.cursor = range.start;
        self.text.replace_range(range, "");
        // Deleting a character between two clusters can merge them (e.g. `🇺|x🇸` -> `🇺🇸` or
        // `e|x\u{301}` -> `e\u{301}`), leaving `cursor` inside the merged grapheme; snap forward
        // to the end of that merged cluster so `cursor` stays on a valid grapheme boundary.
        self.cursor = self.snap_to_boundary(self.cursor);
        LineEditKey::Edited
    }

    fn snap_to_boundary(&self, at: usize) -> usize {
        if at == 0 || at >= self.text.len() {
            return at.min(self.text.len());
        }
        for (start, cluster) in self.text.grapheme_indices(true) {
            let end = start + cluster.len();
            if start == at {
                return at;
            }
            if at < end {
                return end;
            }
        }
        self.text.len()
    }

    fn insert(&mut self, c: char) -> LineEditKey {
        if self.text.chars().count() >= self.limit {
            return LineEditKey::Ignored;
        }
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        // A combining mark joins the cluster before it; keep the cursor after the whole cluster.
        self.cursor = self.next_boundary_from(self.previous_boundary());
        LineEditKey::Edited
    }

    fn previous_boundary(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(at, _)| at)
    }

    fn next_boundary(&self) -> usize {
        self.next_boundary_from(self.cursor)
    }

    fn next_boundary_from(&self, at: usize) -> usize {
        self.text[at..]
            .graphemes(true)
            .next()
            .map_or(self.text.len(), |cluster| at + cluster.len())
    }

    /// Where the word before the cursor starts, skipping spaces before the cursor first.
    fn word_start(&self) -> usize {
        let before = self.text[..self.cursor].trim_end();
        before
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(0, |(at, c)| at + c.len_utf8())
    }

    /// The text fitted to `width` columns with the cursor shown: in reverse video on the
    /// character under it (a space at the end) when `color`, else as `▏` before it. A text
    /// longer than the room scrolls to keep the cursor in view, with `…` where it is cut.
    pub fn render(&self, width: usize, color: bool) -> String {
        let width = width.max(4);
        let clusters: Vec<&str> = self.text.graphemes(true).collect();
        let at = self.text[..self.cursor].graphemes(true).count();
        let cell = |cluster: &str| UnicodeWidthStr::width(cluster).max(1);
        // The cursor needs one cell of its own at the end of the text, and without colour (where
        // it is a `▏` of its own) everywhere.
        let mut start = 0;
        let mut end = clusters.len();
        let used = |start: usize, end: usize| -> usize {
            clusters[start..end].iter().map(|c| cell(c)).sum::<usize>()
                + usize::from(at == end || !color)
                + usize::from(start > 0)
                + usize::from(end < clusters.len())
        };
        while used(start, end) > width && end > at + 1 {
            end -= 1;
        }
        while used(start, end) > width && start < at {
            start += 1;
        }
        let mut out = String::new();
        if start > 0 {
            out.push_str(&style::dim(color, "…"));
        }
        for (index, cluster) in clusters.iter().enumerate().take(end).skip(start) {
            if index == at {
                out.push_str(&cursor_on(cluster, color, false));
            } else {
                out.push_str(cluster);
            }
        }
        if at == end {
            out.push_str(&cursor_on(" ", color, true));
        }
        if end < clusters.len() {
            out.push_str(&style::dim(color, "…"));
        }
        out
    }
}

fn cursor_on(cluster: &str, color: bool, at_end: bool) -> String {
    if color {
        style::paint(true, "7", cluster)
    } else if at_end {
        "▏".to_string()
    } else {
        format!("▏{cluster}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::views::display_width;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn typed(edit: &mut LineEdit, text: &str) {
        for c in text.chars() {
            assert_eq!(edit.handle(&key(KeyCode::Char(c))), LineEditKey::Edited);
        }
    }

    #[test]
    fn typing_and_deleting_follow_the_cursor() {
        let mut edit = LineEdit::new("Send plots");
        assert_eq!(edit.handle(&key(KeyCode::Home)), LineEditKey::Moved);
        for _ in 0..4 {
            edit.handle(&key(KeyCode::Right));
        }
        typed(&mut edit, " the");
        assert_eq!(edit.text(), "Send the plots");
        assert_eq!(edit.handle(&key(KeyCode::Backspace)), LineEditKey::Edited);
        assert_eq!(edit.text(), "Send th plots");
        assert_eq!(edit.handle(&key(KeyCode::Delete)), LineEditKey::Edited);
        assert_eq!(edit.text(), "Send thplots");
        assert_eq!(edit.handle(&ctrl('w')), LineEditKey::Edited);
        assert_eq!(edit.text(), "Send plots");
        assert_eq!(edit.handle(&ctrl('k')), LineEditKey::Edited);
        assert_eq!(edit.text(), "Send ");
        assert_eq!(edit.handle(&ctrl('u')), LineEditKey::Edited);
        assert_eq!(edit.text(), "");
        assert_eq!(edit.handle(&key(KeyCode::Backspace)), LineEditKey::Ignored);
    }

    #[test]
    fn ending_keys_and_releases() {
        let mut edit = LineEdit::new("x");
        assert_eq!(edit.handle(&key(KeyCode::Enter)), LineEditKey::Submit);
        assert_eq!(edit.handle(&key(KeyCode::Esc)), LineEditKey::Cancel);
        assert_eq!(edit.handle(&key(KeyCode::Tab)), LineEditKey::Next);
        assert_eq!(edit.handle(&key(KeyCode::Down)), LineEditKey::Next);
        assert_eq!(edit.handle(&key(KeyCode::BackTab)), LineEditKey::Previous);
        assert_eq!(edit.handle(&key(KeyCode::Up)), LineEditKey::Previous);
        let mut release = key(KeyCode::Char('y'));
        release.kind = KeyEventKind::Release;
        assert_eq!(edit.handle(&release), LineEditKey::Ignored);
        assert_eq!(edit.handle(&ctrl('c')), LineEditKey::Ignored);
        assert_eq!(edit.text(), "x");
    }

    #[test]
    fn wide_and_combined_characters_stay_whole() {
        let mut edit = LineEdit::new("née 日本");
        edit.handle(&key(KeyCode::Backspace));
        assert_eq!(edit.text(), "née 日");
        edit.handle(&key(KeyCode::Home));
        edit.handle(&key(KeyCode::Right));
        edit.handle(&key(KeyCode::Right));
        assert_eq!(edit.handle(&key(KeyCode::Delete)), LineEditKey::Edited);
        assert_eq!(edit.text(), "né 日");
        // A combining accent typed after a letter joins it; the cursor stays after the pair.
        let mut accent = LineEdit::new("e");
        typed(&mut accent, "\u{301}x");
        assert_eq!(accent.text(), "e\u{301}x");
        // Deleting a character that merges two clusters keeps `cursor` on a grapheme boundary.
        let mut flag = LineEdit::new("🇺x🇸");
        flag.handle(&key(KeyCode::Left));
        flag.handle(&key(KeyCode::Backspace));
        assert_eq!(flag.text(), "🇺🇸");
        typed(&mut flag, "!");
        assert_eq!(flag.text(), "🇺🇸!");
        // Bidi overrides and line separators never enter LineEdit.
        let bidi = LineEdit::new("a\u{202e}b\u{2028}c");
        assert_eq!(bidi.text(), "ab c");
    }

    #[test]
    fn control_characters_never_enter_the_text_and_typing_stops_at_the_limit() {
        let edit = LineEdit::new("a\nb\tc\u{1b}[31m");
        assert!(
            !edit.text().chars().any(char::is_control),
            "{:?}",
            edit.text()
        );
        // A longer text is kept whole (saving it unchanged must not cut it); typing stops.
        let mut full = LineEdit::new(&"x".repeat(MAX_CHARS + 5));
        assert_eq!(full.text().len(), MAX_CHARS + 5);
        assert_eq!(full.handle(&key(KeyCode::Char('y'))), LineEditKey::Ignored);
        assert_eq!(full.handle(&key(KeyCode::Backspace)), LineEditKey::Edited);
        let mut short = LineEdit::with_limit("ab", 3);
        typed(&mut short, "c");
        assert_eq!(short.handle(&key(KeyCode::Char('d'))), LineEditKey::Ignored);
        assert_eq!(short.text(), "abc");
        // A key held with a modifier is a shortcut, not a typed character.
        let mut empty = LineEdit::new("");
        for modifiers in [KeyModifiers::ALT, KeyModifiers::SUPER, KeyModifiers::META] {
            let shortcut = KeyEvent::new(KeyCode::Char('x'), modifiers);
            assert_eq!(empty.handle(&shortcut), LineEditKey::Ignored);
        }
        let shifted = KeyEvent::new(KeyCode::Char('X'), KeyModifiers::SHIFT);
        assert_eq!(empty.handle(&shifted), LineEditKey::Edited);
    }

    #[test]
    fn rendering_keeps_the_cursor_in_view_within_the_width() {
        let edit = LineEdit::new("tomorrow");
        assert_eq!(edit.render(20, false), "tomorrow▏");
        assert_eq!(edit.render(20, true), "tomorrow\x1b[7m \x1b[0m");
        let mut long = LineEdit::new(&"word ".repeat(20));
        for width in [6, 10, 30] {
            let shown = long.render(width, false);
            assert!(display_width(&shown) <= width, "{width}: {shown:?}");
            assert!(shown.starts_with('…') && shown.ends_with('▏'), "{shown:?}");
        }
        long.handle(&key(KeyCode::Home));
        let shown = long.render(10, false);
        assert!(shown.starts_with("▏w") && shown.ends_with('…'), "{shown:?}");
        assert!(display_width(&shown) <= 10, "{shown:?}");
    }
}
