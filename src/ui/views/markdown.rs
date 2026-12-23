//! Markdown on a terminal: the answers of `taskvoice ask`, and the documents that `standup`,
//! `digest`, `context` and `meeting show` write as plain Markdown into a pipe or a file. Marks
//! become a layout, text breaks between words, and only the layout uses colour.

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::RenderEnv;
use super::stepper::Paint;
use super::text::plain;
use crate::ui::{UiContext, sanitize_display_text, style};

/// What a line belongs to, which decides how loud its details are.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Text {
    /// Written by a model for a question: task numbers and code stand out, since they are what
    /// the reader looks up.
    Answer,
    /// One of taskvoice's own documents, where nearly every row has a number and a date.
    Document,
}

/// Tracks multi-line block state (currently fenced code blocks) across calls to
/// [`render_answer_line_in`] so streamed answers and whole documents render identically.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MarkdownBlockState {
    fence: Option<(char, usize)>,
}

/// One line of a `taskvoice ask` answer as terminal rows, sanitized, so an answer can be shown
/// line by line as it arrives. Without colour the Markdown stays as written and only breaks
/// between words.
#[cfg(test)]
pub(crate) fn render_answer_line(line: &str, env: RenderEnv) -> Vec<String> {
    render_answer_line_in(line, &mut MarkdownBlockState::default(), env)
}

/// One line of a `taskvoice ask` answer as terminal rows, sanitized, keeping fenced code block
/// state across lines so streamed answers and whole answers render identically. Without colour
/// the Markdown stays as written and only breaks between words.
pub(crate) fn render_answer_line_in(
    line: &str,
    state: &mut MarkdownBlockState,
    env: RenderEnv,
) -> Vec<String> {
    render_line_in(line, Text::Answer, state, env)
}

/// A Markdown document of taskvoice as its command prints it, with the last line break: laid out
/// on an interactive terminal, as written in a pipe, a file or with `--plain`.
pub(crate) fn printed_document(markdown: &str, ui: UiContext) -> String {
    let mut text = if ui.interactive_lists {
        render_document(markdown, RenderEnv::stdout(ui))
    } else {
        markdown.to_string()
    };
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

/// A Markdown document for a terminal: with colour, its first heading becomes the title row that
/// every view starts with (`◆ Stand-up …`) and other headings stand right above their text;
/// without colour (`NO_COLOR`), the Markdown marks and spacing stay as written, only wrapped.
fn render_document(markdown: &str, env: RenderEnv) -> String {
    let RenderEnv { width, color, .. } = env;
    let mut out: Vec<String> = Vec::new();
    let mut state = MarkdownBlockState::default();
    let mut under_heading = false;
    for line in markdown.trim().lines() {
        if state.fence.is_some() {
            under_heading = false;
            out.extend(render_line_in(line, Text::Document, &mut state, env));
            continue;
        }
        if line.trim().is_empty() {
            if !under_heading {
                out.push(String::new());
            }
            continue;
        }
        under_heading = color && !out.is_empty() && heading(line.trim_start()).is_some();
        match line.strip_prefix("# ") {
            Some(title) if color && out.is_empty() => {
                let lead = Lead::new(format!("{} ", style::cyan(color, "◆")), 2);
                let title = [Span::new(&sanitize_display_text(title), style::white_bold)];
                out.extend(laid_out(&lead, &title, width, color));
            }
            _ => out.extend(render_line_in(line, Text::Document, &mut state, env)),
        }
    }
    out.join("\n")
}

/// What stands before a line's text: on its first row, and on the rows it wraps to.
struct Lead {
    first: String,
    next: String,
    columns: usize,
}

impl Lead {
    fn new(first: String, columns: usize) -> Self {
        Self {
            first,
            next: " ".repeat(columns),
            columns,
        }
    }
}

/// A piece of a line in one style. A `whole` one (code) stays on one row when it fits there.
struct Span {
    text: String,
    paint: Paint,
    whole: bool,
}

impl Span {
    fn new(text: &str, paint: Paint) -> Self {
        Self {
            text: text.to_string(),
            paint,
            whole: false,
        }
    }
}

/// Recognise an opening fenced code block delimiter (three or more `` ` `` or `~`).
/// Backtick info strings may not contain another backtick (CommonMark).
fn opening_fence(trimmed: &str) -> Option<(char, usize)> {
    let ch = trimmed.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let len = trimmed.bytes().take_while(|&b| b == ch as u8).count();
    if len < 3 {
        return None;
    }
    let info = &trimmed[len..];
    if ch == '`' && info.contains('`') {
        return None;
    }
    Some((ch, len))
}

/// Recognise a closing fence matching `(ch, min_len)`.
fn is_closing_fence(trimmed: &str, (ch, min_len): (char, usize)) -> bool {
    let len = trimmed.bytes().take_while(|&b| b == ch as u8).count();
    len >= min_len && trimmed[len..].trim().is_empty()
}

fn render_line_in(
    line: &str,
    kind: Text,
    state: &mut MarkdownBlockState,
    env: RenderEnv,
) -> Vec<String> {
    let RenderEnv { width, color, .. } = env;
    let clean = sanitize_display_text(line);
    let line = clean.trim_end();
    let text = line.trim_start();
    let indent_bytes = line.len() - text.len();
    let depth = line[..indent_bytes].width();

    if let Some(open) = state.fence {
        if is_closing_fence(text, open) {
            state.fence = None;
            return vec![style::dim(color, line)];
        }
        // Inside a fenced code block: preserve code verbatim without Markdown parsing or
        // backslash stripping.
        return vec![line.to_string()];
    }
    if let Some(open) = opening_fence(text) {
        state.fence = Some(open);
        return vec![style::dim(color, line)];
    }

    let (mark, rest) = split_mark(text);
    if !color {
        // As written: the marks carry the meaning that style cannot.
        let columns = depth + mark.width();
        let spans = [Span::new(rest, plain)];
        let lead = Lead::new(line[..indent_bytes + mark.len()].to_string(), columns);
        return laid_out(&lead, &spans, width, color);
    }
    if let Some((level, title)) = heading(text) {
        // Under a document's section heading, a plain line above its list is enough.
        let paint: Paint = match kind {
            Text::Document if level > 2 => plain,
            _ => style::white_bold,
        };
        let painted = |span: Span| Span { paint, ..span };
        let spans: Vec<Span> = inline(title, kind).into_iter().map(painted).collect();
        return laid_out(&Lead::new(String::new(), 0), &spans, width, color);
    }
    let pad = " ".repeat(depth);
    let lead = match mark {
        "" => Lead::new(pad, depth),
        "> " => {
            let bar = format!("{pad}{} ", style::muted(color, "│"));
            Lead {
                first: bar.clone(),
                next: bar,
                columns: depth + 2,
            }
        }
        "- [x] " | "- [X] " => {
            Lead::new(format!("  {pad}{} ", style::green(color, "✓")), depth + 4)
        }
        _ if mark.starts_with(|c: char| c.is_ascii_digit()) => {
            Lead::new(format!("  {pad}{mark}"), depth + 2 + mark.width())
        }
        _ => Lead::new(format!("  {pad}{} ", style::muted(color, "•")), depth + 4),
    };
    let spans = match whole_line_emphasis(rest) {
        Some(note) => vec![Span::new(note, plain)],
        None => inline(rest, kind),
    };
    laid_out(&lead, &spans, width, color)
}

/// A heading's level and its text without the `#` marks.
fn heading(text: &str) -> Option<(usize, &str)> {
    let title = text.trim_start_matches('#');
    let level = text.len() - title.len();
    let title = title.strip_prefix(' ')?.trim_start();
    (1..=6).contains(&level).then_some((level, title))
}

/// The list or quote mark `text` starts with, and what follows it.
fn split_mark(text: &str) -> (&str, &str) {
    const MARKS: [&str; 7] = ["- [ ] ", "- [x] ", "- [X] ", "- ", "* ", "+ ", "> "];
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let numbered = (1..=3).contains(&digits)
        && [". ", ") "]
            .iter()
            .any(|end| text[digits..].starts_with(end));
    let mark = match MARKS.iter().find(|mark| text.starts_with(**mark)) {
        Some(mark) => mark.len(),
        None if numbered => digits + 2,
        None => 0,
    };
    // Models often line up a list with more spaces after the mark.
    let after = &text[mark..];
    let aligned = if mark == 0 {
        0
    } else {
        after.len() - after.trim_start().len()
    };
    (&text[..mark], &after[aligned..])
}

/// The text of a line that is one `_note_`, as taskvoice's documents write their side remarks.
/// Underscores inside a line stay: they are part of names.
fn whole_line_emphasis(text: &str) -> Option<&str> {
    let note = text.strip_prefix('_')?.strip_suffix('_')?;
    let edge = |c: char| c == '_' || c.is_whitespace();
    (note.contains(' ') && !note.starts_with(edge) && !note.ends_with(edge)).then_some(note)
}

/// Markdown formatting characters that LLMs routinely backslash-escape in answers (`\#2`,
/// `\*.docx`, `\_foo\_`), excluding path/regex punctuation like `.`, `\`, `|`, `(`, `)`.
fn is_escaped_markdown_mark(ch: char) -> bool {
    matches!(ch, '#' | '*' | '_' | '`' | '[' | ']' | '~')
}

/// Remove Markdown backslash escapes inside an inline bold span of an answer.
fn clean_answer_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut prev = None;
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && !matches!(prev, Some(':' | '\\'))
            && let Some(&next) = chars.peek()
            && is_escaped_markdown_mark(next)
        {
            out.push(chars.next().unwrap());
            prev = Some(next);
            continue;
        }
        out.push(ch);
        prev = Some(ch);
    }
    out
}

/// Split `line` into matched inline code (`` `...` `` or multi-backtick spans), bold (`**...**`),
/// emphasis (`*...*`, in italics), task numbers (`#42`) and the text between them. An unmatched
/// mark stays as written.
fn inline(line: &str, kind: Text) -> Vec<Span> {
    let stands_out: Paint = match kind {
        Text::Answer => style::white_bold,
        Text::Document => plain,
    };
    let mut spans: Vec<Span> = Vec::new();
    let mut words = String::new();
    let mut rest = line;
    while let Some(ch) = rest.chars().next() {
        let before = line[..line.len() - rest.len()].chars().next_back();
        // An answer may escape a Markdown mark (`\#2`, `\*.docx`): the mark is meant, not the
        // backslash. Leave Windows paths (`C:\_build`, `\\server\share`) and regex punctuation
        // (`\.`, `\|`) untouched.
        if kind == Text::Answer
            && !matches!(before, Some(':' | '\\'))
            && let Some(mark) = rest.strip_prefix('\\')
            && mark.starts_with(is_escaped_markdown_mark)
        {
            let kept = if mark.starts_with('#') { 0 } else { 1 };
            words.push_str(&mark[..kept]);
            rest = &mark[kept..];
            continue;
        }
        if ch == '`' {
            match code_span(rest) {
                Some((code, after)) => {
                    spans.push(Span::new(&std::mem::take(&mut words), plain));
                    spans.push(Span {
                        whole: true,
                        ..Span::new(code, stands_out)
                    });
                    rest = after;
                }
                None => {
                    // Consume the entire unmatched run of backticks verbatim.
                    let ticks = rest.bytes().take_while(|&b| b == b'`').count();
                    words.push_str(&rest[..ticks]);
                    rest = &rest[ticks..];
                }
            }
            continue;
        }
        let found = if let Some((bold, after)) =
            enclosed(rest, "**").filter(|(bold, _)| !bold.is_empty())
        {
            let cleaned = if kind == Text::Answer {
                clean_answer_escapes(bold)
            } else {
                bold.to_string()
            };
            Some((Span::new(&cleaned, style::white_bold), after))
        } else if let Some((emphasis, after)) = single_emphasis(rest, before) {
            Some((Span::new(emphasis, italic), after))
        } else {
            task_number(rest, before).map(|(number, after)| (Span::new(number, stands_out), after))
        };
        match found {
            Some((span, after)) => {
                spans.push(Span::new(&std::mem::take(&mut words), plain));
                spans.push(span);
                rest = after;
            }
            None => {
                // A mark without its partner: past it as a whole, so `**` is not read as `*`.
                let mark = if rest.starts_with("**") {
                    2
                } else {
                    ch.len_utf8()
                };
                words.push_str(&rest[..mark]);
                rest = &rest[mark..];
            }
        }
    }
    spans.push(Span::new(&words, plain));
    spans.retain(|span| !span.text.is_empty());
    spans
}

/// Match a CommonMark inline code span starting at `rest` with `n` backticks up to the next exact
/// run of `n` backticks.
fn code_span(rest: &str) -> Option<(&str, &str)> {
    let ticks = rest.bytes().take_while(|&b| b == b'`').count();
    if ticks == 0 {
        return None;
    }
    let body = &rest[ticks..];
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if run == ticks {
                let mut inner = &body[..i];
                if inner.len() >= 2
                    && inner.starts_with(' ')
                    && inner.ends_with(' ')
                    && inner.bytes().any(|b| b != b' ')
                {
                    inner = &inner[1..inner.len() - 1];
                }
                return Some((inner, &body[i + run..]));
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

fn italic(color: bool, text: &str) -> String {
    style::paint(color, "3", text)
}

/// The text between two `mark`s when `rest` starts with one, and what follows.
fn enclosed<'a>(rest: &'a str, mark: &str) -> Option<(&'a str, &'a str)> {
    rest.strip_prefix(mark)?.split_once(mark)
}

/// `#42` and what follows it, when `rest` starts with one not attached to a URL or identifier.
fn task_number(rest: &str, before: Option<char>) -> Option<(&str, &str)> {
    if before.is_some_and(|c| c.is_alphanumeric() || matches!(c, '/' | '.' | '-' | '_')) {
        return None;
    }
    let digits = rest
        .strip_prefix('#')?
        .bytes()
        .take_while(u8::is_ascii_digit)
        .count();
    (digits > 0).then(|| rest.split_at(1 + digits))
}

/// The emphasized text and what follows it when `rest` starts with `*text*` that Markdown reads
/// as emphasis: the opening star follows no letter or digit (`before`) and comes right before
/// text, the closing one comes right after text and before no letter, digit or star, and no
/// code span lies between. So `2 * 3 * 4`, `*.rs`, `a*b*c` and `**` stay as written.
fn single_emphasis(rest: &str, before: Option<char>) -> Option<(&str, &str)> {
    let inner = rest.strip_prefix('*')?;
    let first = inner.chars().next()?;
    if first.is_whitespace() || first == '*' || before.is_some_and(char::is_alphanumeric) {
        return None;
    }
    for (at, ch) in inner.char_indices().skip(1) {
        match ch {
            '`' => return None,
            '*' => {
                let text = &inner[..at];
                let after = &inner[at + 1..];
                let closes = !text.ends_with(char::is_whitespace)
                    && !after.starts_with(|c: char| c.is_alphanumeric() || c == '*');
                if closes {
                    return Some((text, after));
                }
            }
            _ => {}
        }
    }
    None
}

/// `spans` after `lead`, broken between words into rows of at most `width` columns that continue
/// under their own text.
fn laid_out(lead: &Lead, spans: &[Span], width: usize, color: bool) -> Vec<String> {
    let text: String = spans.iter().map(|span| span.text.as_str()).collect();
    if text.is_empty() {
        return vec![lead.first.trim_end().to_string()];
    }
    let mut at = 0;
    let placed: Vec<(Range<usize>, &Span)> = spans
        .iter()
        .map(|span| {
            let start = at;
            at += span.text.len();
            (start..at, span)
        })
        .collect();
    let whole: Vec<Range<usize>> = placed
        .iter()
        .filter(|(_, span)| span.whole)
        .map(|(range, _)| range.clone())
        .collect();
    let rows = text_rows(&text, &whole, width.saturating_sub(lead.columns).max(1));
    if rows.is_empty() {
        return vec![lead.first.trim_end().to_string()];
    }
    rows.into_iter()
        .enumerate()
        .map(|(n, row)| {
            let mut out = if n == 0 { &lead.first } else { &lead.next }.clone();
            for (range, span) in &placed {
                let part = row.start.max(range.start)..row.end.min(range.end);
                if !part.is_empty() {
                    out.push_str(&(span.paint)(color, &text[part]));
                }
            }
            out
        })
        .collect()
}

/// Where `text` breaks into rows of at most `room` columns. Every space stays except those at a
/// break.
fn text_rows(text: &str, whole: &[Range<usize>], room: usize) -> Vec<Range<usize>> {
    if text.width() <= room {
        return std::iter::once(0..text.len()).collect();
    }
    let mut rows: Vec<Range<usize>> = Vec::new();
    for word in words(text, whole, room) {
        match rows.last_mut() {
            Some(row) if text[row.start..word.end].width() <= room => row.end = word.end,
            _ => rows.push(word),
        }
    }
    rows
}

/// The pieces of `text` that stay on one row: its words, and the `whole` ranges that fit in
/// `room`. A word wider than that breaks between any two characters when it is written without
/// spaces, as Chinese or Japanese is; a path or address stays in one piece, so it can still be
/// copied, and the terminal breaks it.
fn words(text: &str, whole: &[Range<usize>], room: usize) -> Vec<Range<usize>> {
    let inside = |at: usize| {
        whole
            .iter()
            .any(|range| range.start <= at && at < range.end && text[range.clone()].width() <= room)
    };
    let mut words: Vec<Range<usize>> = Vec::new();
    let mut start = None;
    let ends = text.char_indices().chain([(text.len(), ' ')]);
    for (at, ch) in ends {
        let space = ch == ' ' && !inside(at);
        match start {
            None if !space => start = Some(at),
            Some(from) if space => {
                let word = &text[from..at];
                start = None;
                // A separating dot ends a row, so no row starts with one, when it fits.
                if word == "·"
                    && let Some(last) = words.last_mut()
                    && text[last.start..at].width() <= room
                {
                    last.end = at;
                    continue;
                }
                if word.width() <= room || word.is_ascii() || word.contains('/') {
                    words.push(from..at);
                } else {
                    let cluster = |(n, cluster): (usize, &str)| from + n..from + n + cluster.len();
                    words.extend(word.grapheme_indices(true).map(cluster));
                }
            }
            _ => {}
        }
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::strip_ansi;

    fn env(width: usize, color: bool) -> RenderEnv {
        RenderEnv {
            color,
            ..RenderEnv::plain(width)
        }
    }

    /// The rows of an answer's line without their colours.
    fn rows(line: &str, width: usize) -> Vec<String> {
        let rows = render_answer_line(line, env(width, true));
        rows.iter().map(|row| strip_ansi(row)).collect()
    }

    /// Models escape marks and line lists up with extra spaces: neither shows in an answer.
    #[test]
    fn escaped_marks_and_aligned_lists_read_like_plain_ones() {
        assert_eq!(
            rows(r"*   A PDF for the draft [\#2], not \*.docx", 80),
            ["  • A PDF for the draft [#2], not *.docx"]
        );
        assert_eq!(rows(r"1.  First \ second", 80), [r"  1. First \ second"]);
    }

    /// `*word*` is shown in italics without its stars; arithmetic, globs, words joined
    /// by stars and underscores stay as written.
    #[test]
    fn single_emphasis_is_rendered_and_lookalikes_are_left_alone() {
        let italic = |text: &str| format!("\u{1b}[3m{text}\u{1b}[0m");
        assert_eq!(
            render_answer_line("Logged in the *paper* repo.", env(200, true)),
            [format!("Logged in the {} repo.", italic("paper"))]
        );
        assert_eq!(
            render_answer_line("- *Kept v1*, not **v2**", env(200, true)),
            [format!(
                "  \u{1b}[39m•\u{1b}[0m {}, not \u{1b}[1;39mv2\u{1b}[0m",
                italic("Kept v1")
            )]
        );
        for literal in [
            "2 * 3 * 4 = 24",
            "Match *.rs and *.toml",
            "a*b*c",
            "snake_case_name and _private_ stay",
            "__init__",
            "Unclosed *star",
            "1.5 seconds, 2026. And -5",
        ] {
            let shown = render_answer_line(literal, env(200, true)).join("\n");
            assert!(!shown.contains("\u{1b}[3m"), "{literal}: {shown:?}");
            assert_eq!(strip_ansi(&shown), literal);
        }
        // Stars inside a code span are code.
        assert_eq!(rows("`*code*` * spaced*", 200), ["*code* * spaced*"]);
        // Without colour the Markdown is printed as written.
        assert_eq!(
            render_answer_line("the *paper* repo", env(200, false)),
            ["the *paper* repo"]
        );
    }

    #[test]
    fn lists_quotes_and_numbers_wrap_under_their_own_text() {
        let cases: [(&str, &[&str]); 7] = [
            (
                "- Send the draft today",
                &["  • Send the", "    draft today"],
            ),
            (
                "  - Ask Ana for the list",
                &["    • Ask Ana", "      for the", "      list"],
            ),
            ("- [ ] Send the draft", &["  • Send the", "    draft"]),
            ("- [x] Send the draft", &["  ✓ Send the", "    draft"]),
            ("12. Read the reviews", &["  12. Read the", "      reviews"]),
            ("> Keep the seed fixed", &["│ Keep the seed", "│ fixed"]),
            ("### Next steps for Ana now", &["Next steps for", "Ana now"]),
        ];
        for (line, expected) in cases {
            assert_eq!(rows(line, 16), expected, "{line}");
        }
        assert_eq!(
            rows("- Send the draft · overdue", 20),
            ["  • Send the draft ·", "    overdue"]
        );
        assert_eq!(
            rows("- Send my draft · overdue", 18),
            ["  • Send my", "    draft ·", "    overdue"]
        );
        // Without colour the marks stay, and the text still wraps beneath itself.
        assert_eq!(
            render_answer_line("- [ ] Send the **final** draft", env(20, false)),
            ["- [ ] Send the", "      **final**", "      draft"]
        );
    }

    /// Commands and paths can be copied from the terminal, and text without spaces still fits.
    #[test]
    fn code_and_paths_stay_whole_and_unspaced_text_fits() {
        assert_eq!(
            rows("Then run `taskvoice inbox 2` to see it", 24),
            ["Then run", "taskvoice inbox 2 to see", "it"]
        );
        assert_eq!(
            rows("See https://example.org/a/very/long/address now", 20),
            ["See", "https://example.org/a/very/long/address", "now"]
        );
        let shown = rows("TODO: 東京の会議のスライドを準備する", 14);
        assert_eq!(
            shown.join("").replace(' ', ""),
            "TODO:東京の会議のスライドを準備する"
        );
        assert!(shown.iter().all(|row| row.width() <= 14), "{shown:?}");
        assert!(shown[0].width() > 10, "the first row is filled: {shown:?}");
    }

    /// No row is wider than the window, and nothing but the marks is lost, however narrow it is.
    #[test]
    fn every_row_fits_and_keeps_the_words() {
        let line = "- **Bold words** then `a b`, #42 and *some more*, 2 * 3 and 東京の会議";
        let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join("");
        for width in 20..90 {
            let shown = rows(line, width);
            assert!(shown.iter().all(|row| row.width() <= width), "{shown:?}");
            assert_eq!(
                words(&shown.join(" ")),
                words("•Bold words then a b, #42 and some more, 2 * 3 and 東京の会議")
            );
        }
    }

    const DOCUMENT: &str = "# Stand-up — paper (since Fri Dec 18)\n\n_Since Friday · 1 done_\n\n\
        ## Done\n\n### Paper\n\n- `Fri Dec 18` #7 Send draft\n\n## Active\n\n_Nothing started._";

    #[test]
    fn a_document_gets_a_title_row_and_headings_right_above_their_text() {
        let shown = render_document(DOCUMENT, env(60, true));
        assert_eq!(
            strip_ansi(&shown).lines().collect::<Vec<_>>(),
            [
                "◆ Stand-up — paper (since Fri Dec 18)",
                "",
                "Since Friday · 1 done",
                "",
                "Done",
                "Paper",
                "  • Fri Dec 18 #7 Send draft",
                "",
                "Active",
                "Nothing started.",
            ]
        );
        // Numbers and dates, which nearly every row has, do not stand out.
        assert!(shown.contains(" Fri Dec 18 #7 Send draft"), "{shown:?}");
        assert!(
            shown.contains("\u{1b}[1;39mDone\u{1b}[0m\nPaper\n"),
            "{shown:?}"
        );
    }

    #[test]
    fn a_document_stays_markdown_outside_an_interactive_terminal() {
        let piped = UiContext::plain_for_tests(40);
        assert_eq!(printed_document(DOCUMENT, piped), format!("{DOCUMENT}\n"));
        assert_eq!(printed_document("# A\n", piped), "# A\n");
        let shown = printed_document(DOCUMENT, UiContext::styled_for_tests(40));
        assert!(shown.starts_with("\u{1b}[36m◆"), "{shown:?}");
        assert!(shown.ends_with("Nothing started.\n"), "{shown:?}");
    }

    #[test]
    fn control_sequences_in_a_document_never_reach_the_terminal() {
        let shown = render_document("# A\u{1b}[2J\n\n- b\u{1b}]0;evil\u{7}c", env(60, true));
        assert_eq!(strip_ansi(&shown), "◆ A\n\n  • bc");
        assert!(!shown.contains("evil") && !shown.contains("[2J"));
    }

    #[test]
    fn fenced_code_multi_backticks_escapes_urls_and_no_color_render_cleanly() {
        // Fenced code blocks preserve code, backslashes, and blank lines verbatim.
        let fenced = "```rust\nlet path = r\"C:\\_build\\*.rs\";\n\nlet x = 2 * 3;\n```";
        let mut state = MarkdownBlockState::default();
        let out: Vec<String> = fenced
            .lines()
            .flat_map(|line| render_answer_line_in(line, &mut state, env(80, true)))
            .map(|row| strip_ansi(&row))
            .collect();
        assert_eq!(
            out,
            [
                "```rust",
                "let path = r\"C:\\_build\\*.rs\";",
                "",
                "let x = 2 * 3;",
                "```",
            ]
        );
        assert_eq!(state, MarkdownBlockState::default());

        // CommonMark multi-backtick spans preserve inner backticks.
        assert_eq!(rows("run ``a ` b`` now", 80), ["run a ` b now"]);

        // Markdown punctuation escapes are cleaned while regex/Windows paths stay intact.
        assert_eq!(
            rows(r"keep C:\_build and \d+ and \. but \*ok\*", 80),
            [r"keep C:\_build and \d+ and \. but *ok*"]
        );

        // `#123` inside a URL fragment is not styled as a task number.
        let url_colored =
            render_answer_line("See https://example.org/docs#123 now", env(80, true)).join("\n");
        assert!(!url_colored.contains("\u{1b}[32m#123"), "{url_colored:?}");

        // NO_COLOR documents keep Markdown headings and blank lines intact.
        let plain_doc = render_document(DOCUMENT, env(60, false));
        assert!(plain_doc.starts_with("# Stand-up — paper"), "{plain_doc}");
        assert!(plain_doc.contains("## Done\n\n### Paper"), "{plain_doc}");

        // Wide separator lines and all-space code spans stay within width and never drop rows.
        for width in [12, 16, 20] {
            for row in rows("abcdefghijk · tail", width) {
                assert!(row.width() <= width, "{width}: {row:?}");
            }
        }
        assert!(!rows("`   `", 20).is_empty());
    }
}
