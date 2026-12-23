//! The key-hint bar every interactive view ends with, and the discard questions that replace it
//! after a first cancel key.

use super::text::display_width;
use crate::ui::style;

/// One entry of a view's key-hint bar, written `[key] what it does`.
#[derive(Debug, Clone)]
pub struct KeyHint {
    text: String,
    /// Shorter text used when the bar does not fit.
    short: Option<String>,
    /// [`ESSENTIAL`] for the hints a bar always keeps (the primary action and leaving); hints
    /// with larger numbers are shortened and then dropped first.
    priority: u8,
    /// The `?` hint, which leads to every key the bar leaves out ([`KeyHint::more`]).
    more: bool,
}

/// Priority of a hint that is never dropped.
pub const ESSENTIAL: u8 = 0;

/// The most actions a bar offers at once, besides `?`: more are hard to take in at a glance, so
/// the least important ones are only in the `?` overlay.
pub const MAX_ACTIONS: usize = 6;

impl KeyHint {
    pub fn new(text: impl Into<String>, priority: u8) -> Self {
        Self {
            text: text.into(),
            short: None,
            priority,
            more: false,
        }
    }

    /// `[?] more`, for a view whose `?` overlay lists every key. It does not count as an action.
    pub fn more(priority: u8) -> Self {
        Self {
            more: true,
            ..Self::new("[?] more", priority).or_short("[?]")
        }
    }

    pub fn or_short(mut self, short: impl Into<String>) -> Self {
        self.short = Some(short.into());
        self
    }
}

pub(super) const HINT_INDENT: &str = "  ";
pub(super) const HINT_SEPARATOR: &str = " · ";
/// Ends a key-hint bar that had to leave hints out and shows no `?`.
pub(super) const MORE_KEYS: &str = "…";

/// Lay out `hints` (in display order) on one row of at most `width` columns, indented by two.
/// It starts with the [`MAX_ACTIONS`] most important ones. While the bar is too wide it gives
/// up, in this order: the long form of each non-essential hint, least important first; each
/// non-essential hint, least important first (ending the bar with `…` unless it shows `?`); the
/// long forms of all essential hints at once; and finally the `…`. Essential hints always stay,
/// so a bar can still be wider than a very narrow `width`. Returns plain text.
pub fn fit_key_hints(hints: &[KeyHint], width: usize) -> String {
    let mut shortened = vec![false; hints.len()];
    let mut shown = most_important(hints);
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
        let shows_more = hints
            .iter()
            .zip(shown)
            .any(|(hint, shown)| hint.more && *shown);
        if marker && !shows_more && shown.iter().any(|s| !s) {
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

/// Which of `hints` a bar offers at all: the [`MAX_ACTIONS`] most important actions (among
/// equals the earlier one) and `?`.
fn most_important(hints: &[KeyHint]) -> Vec<bool> {
    let mut actions: Vec<usize> = (0..hints.len()).filter(|&i| !hints[i].more).collect();
    actions.sort_by_key(|&i| (hints[i].priority, i));
    let mut shown: Vec<bool> = hints.iter().map(|hint| hint.more).collect();
    for &i in actions.iter().take(MAX_ACTIONS) {
        shown[i] = true;
    }
    shown
}

/// `hints` as one bar where they all fit `width` in full, else one below the other: for a
/// question whose answers must all stay visible and explained.
pub fn render_key_choices(hints: &[KeyHint], width: usize, color: bool) -> Vec<String> {
    let whole: Vec<&str> = hints.iter().map(|hint| hint.text.as_str()).collect();
    let bar = format!("{HINT_INDENT}{}", whole.join(HINT_SEPARATOR));
    if display_width(&bar) <= width {
        return vec![render_key_hints(hints, width, color)];
    }
    hints
        .iter()
        .map(|hint| render_key_hints(std::slice::from_ref(hint), width, color))
        .collect()
}

/// [`fit_key_hints`] drawn for the terminal: each hint's key (its first word) in bold and what it
/// does in the default foreground, so both stay readable on any background.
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
                format!(
                    "{} {}",
                    style::white_bold(color, key),
                    style::muted(color, what)
                )
            }
            None if part.starts_with('[') && part.ends_with(']') => style::white_bold(color, part),
            None => style::muted(color, part),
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

/// A notice that replaces a key-hint bar (such as a discard question after a first cancel key,
/// or a silence countdown): the first of `variants` (longest first) that fits `width` columns,
/// indented like the hints. A leading `⚠ ` is painted amber and the rest bold.
pub fn fit_notice(variants: &[&str], width: usize, color: bool) -> String {
    let notice = first_fitting(variants, width);
    match notice.strip_prefix("⚠ ") {
        Some(question) => format!(
            "{HINT_INDENT}{} {}",
            style::amber(color, "⚠"),
            style::white_bold(color, question)
        ),
        None => format!("{HINT_INDENT}{}", style::white_bold(color, notice)),
    }
}

/// The last variant of every discard question, which fits 30 columns.
pub const SHORTEST_DISCARD_NOTICE: &str = "⚠ Discard? [y] yes, [Esc] no";

/// The last variant of the questions about leaving something that stays.
const SHORTEST_LEAVE_NOTICE: &str = "⚠ Leave? [y] yes, [Esc] no";

/// The question that replaces the recording's key hints after the first cancel key.
pub(super) const RECORDING_DISCARD_NOTICE: [&str; 5] = [
    "⚠ Discard this recording? [y] yes · [Esc] keep recording · [Enter] save it",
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
    /// The meeting's note is saved already; only its proposed tasks are not.
    KeepsNote,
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
                "⚠ Leave in inbox? [y] yes · [Esc] no",
                SHORTEST_LEAVE_NOTICE,
            ],
            Self::KeepsNote => &[
                "⚠ Save no tasks? The meeting note stays. [y] yes · [Esc] keep reviewing",
                "⚠ Save no tasks? The note stays. [y] yes · [Esc] no",
                "⚠ Save no tasks? [y] yes · [Esc] no",
                SHORTEST_LEAVE_NOTICE,
            ],
        }
    }

    /// What Esc does, for the key bar: `discard` only where something is lost.
    pub(crate) fn verb(self) -> &'static str {
        match self {
            Self::Discards => "discard",
            Self::KeepsInInbox | Self::KeepsNote => "leave",
        }
    }
}

/// The question that takes the place of the answers when the model could not sort the words and
/// Esc would discard them.
pub(super) const WORDS_DISCARD_NOTICE: [&str; 4] = [
    "⚠ Discard your words? [y] yes · [Esc] keep them",
    "⚠ Discard your words? [y] yes · [Esc] no",
    "⚠ Discard? [y] yes · [Esc] no",
    SHORTEST_DISCARD_NOTICE,
];

/// The question shown below the transcribing or structuring progress after the first Esc, while
/// a long recording is processed.
pub(super) const PROCESSING_DISCARD_NOTICE: [&str; 5] = [
    "⚠ Discard the recording? [y] yes · [Esc] keep it (processing continues)",
    "⚠ Discard the recording? [y] yes · [Esc] keep it",
    "⚠ Discard recording? [y] yes · [Esc] no",
    "⚠ Discard? [y] yes · [Esc] no",
    SHORTEST_DISCARD_NOTICE,
];
