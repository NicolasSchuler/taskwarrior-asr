//! Text helpers shared by the views: display width, word wrapping, truncation, durations,
//! the spinner glyph, the window of rows around a selection, and search highlighting.

use std::time::Duration;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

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

pub(super) fn plain(_color: bool, text: &str) -> String {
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
