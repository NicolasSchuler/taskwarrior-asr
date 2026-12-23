//! Text helpers shared by the views: display width, word wrapping, truncation, durations,
//! the spinner glyph, the window of rows around a selection, and search highlighting.

use std::time::Duration;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::stepper::Paint;
use crate::text::search::SearchQuery;
use crate::text::strip_ansi;
use crate::ui::style;

pub const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Display width of `text` in terminal columns, ignoring colour codes.
pub fn display_width(text: &str) -> usize {
    UnicodeWidthStr::width(strip_ansi(text).as_str())
}

pub(crate) fn spinner_glyph(tick: usize, animations: bool) -> &'static str {
    if animations {
        SPINNER_FRAMES[tick % SPINNER_FRAMES.len()]
    } else {
        "·"
    }
}

pub(super) fn viewport_window(
    total: usize,
    selected: usize,
    max_visible: Option<usize>,
) -> (usize, usize) {
    let Some(cap) = max_visible.filter(|&c| c > 0 && c < total) else {
        return (0, total);
    };
    let half = cap / 2;
    let mut start = selected.saturating_sub(half);
    if start + cap > total {
        start = total.saturating_sub(cap);
    }
    (start, (start + cap).min(total))
}

/// The [`Paint`] for text drawn in the terminal's default style.
pub(crate) fn plain(_color: bool, text: &str) -> String {
    text.to_string()
}

/// `text` (already sanitized for display) styled with `base`, with every match of `query` also
/// bold and underlined. Each span is styled on its own, so the reset after a highlighted word
/// does not drop the line's style. Without colour the text is returned as it is.
pub(crate) fn highlight_matches(
    color: bool,
    text: &str,
    query: Option<&SearchQuery>,
    base: fn(bool, &str) -> String,
) -> String {
    let ranges = match query {
        Some(query) if color => query.highlight_ranges(text),
        _ => return base(color, text),
    };
    if ranges.is_empty() {
        return base(color, text);
    }
    let mut out = String::with_capacity(text.len() + ranges.len() * 16);
    let mut at = 0;
    for range in ranges {
        if range.start > at {
            out.push_str(&base(color, &text[at..range.start]));
        }
        out.push_str(&base(
            color,
            &style::paint(color, "1;4", &text[range.clone()]),
        ));
        at = range.end;
    }
    if at < text.len() {
        out.push_str(&base(color, &text[at..]));
    }
    out
}

/// Word-wrap `text` into lines of at most `width` columns. Runs of spaces between words become
/// line breaks or single spaces; a word wider than `width` is split, after its last `/` that
/// fits when it has one (so a path breaks between directories), else where the line ends.
pub fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut line_width = 0;
    for word in text.split_whitespace() {
        let mut word = word;
        loop {
            let word_width = UnicodeWidthStr::width(word);
            let gap = usize::from(!line.is_empty());
            if line_width + gap + word_width <= width {
                if gap == 1 {
                    line.push(' ');
                }
                line.push_str(word);
                line_width += gap + word_width;
                break;
            }
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
                line_width = 0;
                continue;
            }
            // A word wider than a whole line: split on whole grapheme clusters so ZWJ emoji and
            // combining marks are never torn apart or mismeasured.
            let mut taken = 0;
            let mut split_at = 0;
            for (idx, cluster) in word.grapheme_indices(true) {
                let w = UnicodeWidthStr::width(cluster);
                if taken + w > width && split_at > 0 {
                    break;
                }
                taken += w;
                split_at = idx + cluster.len();
            }
            if split_at < word.len()
                && let Some(slash) = word[..split_at].rfind('/').filter(|&at| at > 0)
            {
                split_at = slash + 1;
            }
            lines.push(word[..split_at].to_string());
            word = &word[split_at..];
            if word.is_empty() {
                break;
            }
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

/// `text` broken between words for a terminal `width` columns wide. The first line starts after
/// `used` columns (a label), the others are indented by two. Unlike [`wrap_words`], a command
/// in backquotes and a path or address longer than a line are never broken, so they can be
/// copied whole: the terminal wraps those. Only the spaces at a break go; every other one stays.
pub(crate) fn wrap_prose(text: &str, width: usize, used: usize) -> String {
    wrap_hanging(text, width, used, 2)
}

/// [`wrap_prose`] with the lines after the first indented by `indent`.
pub(super) fn wrap_hanging(text: &str, width: usize, used: usize, indent: usize) -> String {
    let mut pieces: Vec<String> = Vec::new();
    let mut in_quotes = false;
    for word in text.split(' ') {
        match pieces.last_mut() {
            Some(piece) if in_quotes => {
                piece.push(' ');
                piece.push_str(word);
            }
            _ => pieces.push(word.to_string()),
        }
        in_quotes ^= word.matches('`').count() % 2 == 1;
    }
    let mut out = String::with_capacity(text.len());
    let mut column = used;
    for (at, piece) in pieces.iter().enumerate() {
        let piece_width = display_width(piece);
        if at > 0 && column + 1 + piece_width > width {
            out.push('\n');
            out.push_str(&" ".repeat(indent));
            column = indent;
        } else if at > 0 {
            out.push(' ');
            column += 1;
        }
        out.push_str(piece);
        column += piece_width;
    }
    out
}

/// A piece of a row drawn in one style, for [`flow`].
#[derive(Clone, Copy)]
pub(crate) struct Run<'a> {
    pub text: &'a str,
    pub paint: Paint,
    /// Kept on one row (a pill), cut with `…` only when longer than a whole row; otherwise the
    /// text breaks between words.
    pub whole: bool,
    /// Spaces before the run when it follows another one on the same row.
    pub gap: usize,
}

impl<'a> Run<'a> {
    /// Text that may break between words, one space after what comes before it.
    pub fn words(text: &'a str, paint: Paint) -> Self {
        Self {
            text,
            paint,
            whole: false,
            gap: 1,
        }
    }

    /// A pill: kept whole, two spaces after what comes before it.
    pub fn pill(text: &'a str, paint: Paint) -> Self {
        Self {
            text,
            paint,
            whole: true,
            gap: 2,
        }
    }

    pub fn gap(self, gap: usize) -> Self {
        Self { gap, ..self }
    }
}

/// Lay `runs` out in rows of at most `width` columns under a hanging indent: the first row
/// starts with `lead` (already styled), later rows start `indent` columns in, so a long task
/// wraps beneath its own text instead of at column 0. When `lead` leaves no room for the first
/// word, the text starts on the next row.
pub(crate) fn flow(
    lead: &str,
    runs: &[Run<'_>],
    indent: usize,
    width: usize,
    color: bool,
) -> Vec<String> {
    let room = width.saturating_sub(indent).max(1);
    let mut tokens: Vec<(usize, String, usize)> = Vec::new();
    for (at, run) in runs.iter().enumerate() {
        if run.whole {
            if !run.text.is_empty() {
                tokens.push((at, fit_width(run.text, room), run.gap));
            }
            continue;
        }
        for (n, word) in run.text.split_whitespace().enumerate() {
            for (piece, chunk) in wrap_words(word, room).into_iter().enumerate() {
                let gap = match (piece, n) {
                    (1.., _) => 0,
                    (0, 0) => run.gap,
                    (0, _) => 1,
                };
                tokens.push((at, chunk, gap));
            }
        }
    }

    let mut rows = Vec::new();
    let mut row = lead.to_string();
    let mut used = display_width(lead);
    let mut fresh = true;
    let mut segment = String::new();
    let mut segment_run: Option<usize> = None;
    let close = |row: &mut String, segment: &mut String, segment_run: &mut Option<usize>| {
        if let Some(at) = segment_run.take() {
            row.push_str(&(runs[at].paint)(color, segment));
            segment.clear();
        }
    };
    for (at, text, gap) in tokens {
        let w = UnicodeWidthStr::width(text.as_str());
        let mut gap = if fresh { 0 } else { gap };
        if used + gap + w > width && !(fresh && used <= indent) {
            close(&mut row, &mut segment, &mut segment_run);
            rows.push(std::mem::replace(&mut row, " ".repeat(indent)));
            used = indent;
            gap = 0;
        }
        if segment_run == Some(at) {
            segment.push_str(&" ".repeat(gap));
        } else {
            close(&mut row, &mut segment, &mut segment_run);
            row.push_str(&" ".repeat(gap));
            segment_run = Some(at);
        }
        segment.push_str(&text);
        used += gap + w;
        fresh = false;
    }
    close(&mut row, &mut segment, &mut segment_run);
    rows.push(row);
    rows
}

/// `text` as a dimmed quote under a two-column indent, wrapped beneath its opening mark and
/// cut to `max_rows` rows (the last ending in `…` when anything was left out).
pub(crate) fn quote_rows(text: &str, max_rows: usize, width: usize, color: bool) -> Vec<String> {
    let quoted = format!("“{text}”");
    let room = width.saturating_sub(3).max(1);
    let mut rows = wrap_words(&quoted, room);
    if rows.len() > max_rows {
        rows.truncate(max_rows.max(1));
        if let Some(last) = rows.last_mut() {
            *last = fit_width(&format!("{last}…"), room);
        }
    }
    rows.iter()
        .enumerate()
        .map(|(n, row)| {
            let indent = if n == 0 { "  " } else { "   " };
            format!("{indent}{}", style::muted(color, row))
        })
        .collect()
}

pub fn format_mm_ss_t(d: Duration) -> String {
    let total_tenths = d.as_millis() / 100;
    let tenths = total_tenths % 10;
    let total_secs = total_tenths / 10;
    let secs = total_secs % 60;
    let mins = total_secs / 60;
    format!("{mins:02}:{secs:02}.{tenths}")
}

/// `text` cut to at most `width` columns on whole grapheme clusters, ending in `…` when
/// anything was cut. Colour codes are not expected in `text`.
pub(crate) fn fit_width(text: &str, width: usize) -> String {
    if UnicodeWidthStr::width(text) <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for cluster in text.graphemes(true) {
        let w = UnicodeWidthStr::width(cluster);
        if used + w + 1 > width {
            break;
        }
        used += w;
        out.push_str(cluster);
    }
    out.push('…');
    out
}

pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let prefix: String = s.chars().take(max_chars).collect();
        format!("{prefix}…")
    }
}
