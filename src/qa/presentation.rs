//! How a `taskvoice ask` answer appears in a terminal while it arrives.

use crate::ui::views::{render_answer_header, render_answer_line};

/// Turns a streamed answer into terminal lines as each line completes, styled like
/// [`crate::ui::views::render_markdown_answer`] styles a whole answer: a line is shown only once
/// it is complete, so Markdown and terminal sequences split between pieces are handled the same
/// way (sanitized, never passed through). Blank lines at the start and end are left out, as the
/// whole answer is trimmed.
pub(crate) struct AnswerLines {
    scope: String,
    color: bool,
    partial: String,
    blank_lines: usize,
    started: bool,
}

impl AnswerLines {
    pub(crate) fn new(scope: &str, color: bool) -> Self {
        Self {
            scope: scope.to_string(),
            color,
            partial: String::new(),
            blank_lines: 0,
            started: false,
        }
    }

    /// Whether a line was shown yet.
    pub(crate) fn started(&self) -> bool {
        self.started
    }

    /// The lines `piece` completes, ready to print (with the header before the first one).
    pub(crate) fn push(&mut self, piece: &str) -> Vec<String> {
        self.partial.push_str(piece);
        let mut out = Vec::new();
        while let Some(end) = self.partial.find('\n') {
            let line: String = self.partial.drain(..=end).collect();
            self.line(&line[..end], &mut out);
        }
        out
    }

    /// The last line, once the answer is complete or was stopped.
    pub(crate) fn finish(&mut self) -> Vec<String> {
        let line = std::mem::take(&mut self.partial);
        let mut out = Vec::new();
        self.line(&line, &mut out);
        out
    }

    fn line(&mut self, raw: &str, out: &mut Vec<String>) {
        if raw.trim().is_empty() {
            if self.started {
                self.blank_lines += 1;
            }
            return;
        }
        if !self.started {
            self.started = true;
            if self.color {
                out.push(render_answer_header(&self.scope));
                out.push(String::new());
            }
        }
        out.extend(std::iter::repeat_n(String::new(), self.blank_lines));
        self.blank_lines = 0;
        out.push(render_answer_line(raw, self.color));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::views::render_markdown_answer;

    fn streamed(pieces: &[&str], color: bool) -> String {
        let mut lines = AnswerLines::new("paper", color);
        let mut out: Vec<String> = pieces.iter().flat_map(|piece| lines.push(piece)).collect();
        out.extend(lines.finish());
        out.join("\n")
    }

    /// Shown line by line, the answer looks exactly as it does printed whole.
    #[test]
    fn streamed_lines_match_the_whole_answer_whatever_the_split() {
        let answer = "\n\n## Due\n- **Send** draft `#3`\n\nNothing else.\n\n";
        for color in [true, false] {
            let whole = render_markdown_answer(answer.trim(), "paper", color);
            for cut in 0..answer.len() {
                assert_eq!(
                    streamed(&[&answer[..cut], &answer[cut..]], color),
                    whole,
                    "cut at {cut}, color {color}"
                );
            }
        }
    }

    /// A terminal sequence split between two pieces is removed, not completed on screen.
    #[test]
    fn an_escape_sequence_split_between_pieces_never_reaches_the_terminal() {
        let shown = streamed(
            &["- one \u{1b}]0;evil", "\u{7} two \u{1b}[3", "1m red\n"],
            true,
        );
        assert!(!shown.contains("evil"), "{shown:?}");
        assert!(
            !shown.contains('\u{7}') && !shown.contains("[31m"),
            "{shown:?}"
        );
        assert!(shown.contains("one") && shown.contains("two"), "{shown:?}");
        let plain = streamed(&["\u{1b}[", "2J\u{1b}", "[H wiped?"], false);
        assert_eq!(plain, " wiped?");
    }

    #[test]
    fn nothing_is_shown_before_the_first_line_with_text() {
        let mut lines = AnswerLines::new("paper", true);
        assert!(lines.push("\n  \n").is_empty());
        assert!(!lines.started());
        assert!(lines.push("Hal").is_empty());
        assert_eq!(lines.push("lo\n").len(), 3);
        assert!(lines.started());
    }
}
