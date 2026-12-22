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
/// While the bar is too wide, the least important hints are first shortened and then dropped
/// (ending the bar with `…`); essential hints always stay. Returns plain text.
pub fn fit_key_hints(hints: &[KeyHint], width: usize) -> String {
    let mut shortened = vec![false; hints.len()];
    let mut shown = vec![true; hints.len()];
    let layout = |shortened: &[bool], shown: &[bool]| {
        let mut parts: Vec<&str> = hints
            .iter()
            .enumerate()
            .filter(|(i, _)| shown[*i])
            .map(|(i, h)| match (&h.short, shortened[i]) {
                (Some(short), true) => short.as_str(),
                _ => h.text.as_str(),
            })
            .collect();
        if shown.iter().any(|s| !s) {
            parts.push(MORE_KEYS);
        }
        format!("{HINT_INDENT}{}", parts.join(HINT_SEPARATOR))
    };

    // Least important first; among equals, the later hint gives way first.
    let mut order: Vec<usize> = (0..hints.len()).collect();
    order.sort_by_key(|&i| (std::cmp::Reverse(hints[i].priority), std::cmp::Reverse(i)));

    let mut line = layout(&shortened, &shown);
    for &i in &order {
        if display_width(&line) <= width {
            return line;
        }
        if hints[i].short.is_some() {
            shortened[i] = true;
            line = layout(&shortened, &shown);
        }
    }
    for &i in &order {
        if display_width(&line) <= width || hints[i].priority == ESSENTIAL {
            break;
        }
        shown[i] = false;
        line = layout(&shortened, &shown);
    }
    line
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
/// (longest first) that fits `width` columns, indented like the hints and painted as a warning.
pub fn fit_notice(variants: &[&str], width: usize, color: bool) -> String {
    format!(
        "{HINT_INDENT}{}",
        style::amber(color, first_fitting(variants, width))
    )
}

/// The question that replaces the recording's key hints after the first cancel key.
pub(super) const RECORDING_DISCARD_NOTICE: [&str; 4] = [
    "⚠ Discard this recording? [y] yes · [Esc] keep recording · [Enter] send it",
    "⚠ Discard this recording? [y] yes · [Esc] keep recording",
    "⚠ Discard recording? [y] yes · [Esc] no",
    "⚠ Discard? [y] yes · [Esc] no",
];

/// The question that replaces Review's key hints after the first cancel key.
pub(super) const REVIEW_DISCARD_NOTICE: [&str; 3] = [
    "⚠ Discard this capture? [y] yes · [Esc] keep reviewing",
    "⚠ Discard this capture? [y] yes · [Esc] no",
    "⚠ Discard? [y] yes · [Esc] no",
];

/// The question shown below the transcribing or structuring progress after the first Esc, while
/// a long recording is processed.
pub(super) const PROCESSING_DISCARD_NOTICE: [&str; 4] = [
    "⚠ Discard the recording? [y] yes · [Esc] keep it (processing continues)",
    "⚠ Discard the recording? [y] yes · [Esc] keep it",
    "⚠ Discard recording? [y] yes · [Esc] no",
    "⚠ Discard? [y] yes · [Esc] no",
];
