//! The key-hint bar every interactive view ends with, and the discard questions that replace it
//! after a first cancel key.

use super::text::display_width;
use crate::ui::style;

/// One entry of a view's key-hint bar.
#[derive(Debug, Clone)]
pub struct KeyHint {
    text: String,
    /// Shorter text used when the bar does not fit.
    short: Option<String>,
    /// [`ESSENTIAL`] for the hints a bar always keeps (the primary action and cancel); hints
    /// with larger numbers are shortened and then dropped first.
    priority: u8,
}

/// Priority of a hint that is never dropped.
pub const ESSENTIAL: u8 = 0;

impl KeyHint {
    pub fn new(text: impl Into<String>, priority: u8) -> Self {
        Self {
            text: text.into(),
            short: None,
            priority,
        }
    }

    pub fn or_short(mut self, short: impl Into<String>) -> Self {
        self.short = Some(short.into());
        self
    }
}

pub(super) const HINT_INDENT: &str = "  ";
pub(super) const HINT_SEPARATOR: &str = " · ";
/// Ends a key-hint bar that had to leave hints out.
pub(super) const MORE_KEYS: &str = "…";

/// Lay out `hints` (in display order) on one row of at most `width` columns, indented by two.
/// While the bar is too wide it gives up, in this order: the long form of each non-essential
/// hint, least important first; each non-essential hint, least important first (ending the bar
/// with `…`); the long forms of all essential hints at once; and finally the `…`. Essential
/// hints always stay, so a bar can still be wider than a very narrow `width`. Returns plain
/// text.
pub fn fit_key_hints(hints: &[KeyHint], width: usize) -> String {
    let mut shortened = vec![false; hints.len()];
    let mut shown = vec![true; hints.len()];
    let mut marker = true;
    let layout = |shortened: &[bool], shown: &[bool], marker: bool| {
        let mut parts: Vec<&str> = hints
            .iter()
            .enumerate()
            .filter(|(i, _)| shown[*i])
            .map(|(i, h)| match (&h.short, shortened[i]) {
                (Some(short), true) => short.as_str(),
                _ => h.text.as_str(),
            })
            .collect();
        if marker && shown.iter().any(|s| !s) {
            parts.push(MORE_KEYS);
        }
        format!("{HINT_INDENT}{}", parts.join(HINT_SEPARATOR))
    };
    let fits = |line: &str| display_width(line) <= width;

    // Least important first; among equals, the later hint gives way first.
    let mut order: Vec<usize> = (0..hints.len()).collect();
    order.sort_by_key(|&i| (std::cmp::Reverse(hints[i].priority), std::cmp::Reverse(i)));
    let (optional, essential): (Vec<usize>, Vec<usize>) = order
        .into_iter()
        .partition(|&i| hints[i].priority != ESSENTIAL);

    let mut line = layout(&shortened, &shown, marker);
    for &i in &optional {
        if fits(&line) {
            return line;
        }
        if hints[i].short.is_some() {
            shortened[i] = true;
            line = layout(&shortened, &shown, marker);
        }
    }
    for &i in &optional {
        if fits(&line) {
            return line;
        }
        shown[i] = false;
        line = layout(&shortened, &shown, marker);
    }
    if fits(&line) {
        return line;
    }
    // Essential hints switch to their short forms together, so the bar keeps one style.
    for &i in &essential {
        shortened[i] = hints[i].short.is_some();
    }
    line = layout(&shortened, &shown, marker);
    if !fits(&line) {
        marker = false;
        line = layout(&shortened, &shown, marker);
    }
    line
}

/// [`fit_key_hints`] drawn for the terminal: each hint's key (its first word) in the default
/// foreground, so it stays readable on a light background, and the rest faint.
pub fn render_key_hints(hints: &[KeyHint], width: usize, color: bool) -> String {
    let bar = fit_key_hints(hints, width);
    if !color {
        return bar;
    }
    let body = bar.strip_prefix(HINT_INDENT).unwrap_or(&bar);
    let parts: Vec<String> = body
        .split(HINT_SEPARATOR)
        .map(|part| match part.split_once(' ') {
            Some((key, what)) => {
                format!("{} {}", style::muted(color, key), style::dim(color, what))
            }
            None => style::dim(color, part),
        })
        .collect();
    format!(
        "{HINT_INDENT}{}",
        parts.join(&style::dim(color, HINT_SEPARATOR))
    )
}

/// The first of `variants` (longest first) that fits `width` columns after the two-column
/// indent, or the last one.
pub(super) fn first_fitting<'a>(variants: &[&'a str], width: usize) -> &'a str {
    variants
        .iter()
        .copied()
        .find(|v| display_width(v) + HINT_INDENT.len() <= width)
        .unwrap_or_else(|| variants.last().copied().unwrap_or_default())
}

/// A question that replaces a key-hint bar after a first cancel key: the first of `variants`
/// (longest first, each starting with `⚠ `) that fits `width` columns, indented like the hints,
/// with a yellow mark and the question in bold.
pub fn fit_notice(variants: &[&str], width: usize, color: bool) -> String {
    let notice = first_fitting(variants, width);
    match notice.split_once(' ') {
        Some((mark, question)) => format!(
            "{HINT_INDENT}{} {}",
            style::amber(color, mark),
            style::white_bold(color, question)
        ),
        None => format!("{HINT_INDENT}{}", style::white_bold(color, notice)),
    }
}

/// The last variant of every discard question, written like the short key hints so it fits 30
/// columns.
pub const SHORTEST_DISCARD_NOTICE: &str = "⚠ Discard? y yes · Esc no";

/// The question that replaces the recording's key hints after the first cancel key.
pub(super) const RECORDING_DISCARD_NOTICE: [&str; 5] = [
    "⚠ Discard this recording? [y] yes · [Esc] keep recording · [Enter] send it",
    "⚠ Discard this recording? [y] yes · [Esc] keep recording",
    "⚠ Discard recording? [y] yes · [Esc] no",
    "⚠ Discard? [y] yes · [Esc] no",
    SHORTEST_DISCARD_NOTICE,
];

/// What becomes of a capture when Review is left without a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LeavingReview {
    /// The words are gone (a new capture).
    #[default]
    Discards,
    /// It waits in `taskvoice inbox`, where it came from.
    KeepsInInbox,
    /// It waits for `taskvoice retry`, where it came from.
    KeepsSaved,
}

impl LeavingReview {
    /// The question that replaces Review's key hints after the first cancel key.
    pub(super) fn question(self) -> &'static [&'static str] {
        match self {
            Self::Discards => &[
                "⚠ Discard this capture? [y] yes · [Esc] keep reviewing",
                "⚠ Discard this capture? [y] yes · [Esc] no",
                "⚠ Discard? [y] yes · [Esc] no",
                SHORTEST_DISCARD_NOTICE,
            ],
            Self::KeepsInInbox => &[
                "⚠ Leave Review? It stays in the inbox. [y] yes · [Esc] keep reviewing",
                "⚠ Leave? It stays in the inbox. [y] yes · [Esc] no",
                "⚠ Leave it in inbox? y yes · Esc no",
                "⚠ Leave it? y yes · Esc no",
            ],
            Self::KeepsSaved => &[
                "⚠ Leave Review? The capture stays saved. [y] yes · [Esc] keep reviewing",
                "⚠ Leave? The capture stays saved. [y] yes · [Esc] no",
                "⚠ Leave it saved? y yes · Esc no",
                "⚠ Leave it? y yes · Esc no",
            ],
        }
    }
}

/// The question shown below the transcribing or structuring progress after the first Esc, while
/// a long recording is processed.
pub(super) const PROCESSING_DISCARD_NOTICE: [&str; 5] = [
    "⚠ Discard the recording? [y] yes · [Esc] keep it (processing continues)",
    "⚠ Discard the recording? [y] yes · [Esc] keep it",
    "⚠ Discard recording? [y] yes · [Esc] no",
    "⚠ Discard? [y] yes · [Esc] no",
    SHORTEST_DISCARD_NOTICE,
];
