//! The `?` overlay: every key of the current screen with what it does, in groups, drawn in place
//! of the view until the next key press. One component for every interactive view (Review, Today,
//! Triage), so the keys read the same way everywhere.
//!
//! The overlay only draws. The view that shows it decides which keys apply right now, opens it on
//! `?`, closes it on the next key press (which then does nothing else), and keeps its own meaning
//! for Ctrl-C.

use super::hints::first_fitting;
use super::text::{Run, display_width, fit_width, flow};
use crate::ui::style;

/// One group of keys under a heading, such as "Change the selected item".
#[derive(Debug, Clone)]
pub struct HelpGroup<'a> {
    pub title: &'a str,
    /// `(keys, what they do)`, in display order: `("↑/↓ or k/j", "Select an item")`.
    pub keys: Vec<(&'a str, &'a str)>,
}

impl<'a> HelpGroup<'a> {
    pub fn new(title: &'a str, keys: Vec<(&'a str, &'a str)>) -> Self {
        Self { title, keys }
    }
}

/// Where a group's rows start.
const KEY_INDENT: usize = 4;
/// Spaces between the key column and the description.
const KEY_GAP: usize = 2;

/// The help overlay for a screen called `title`: the title, each group with its keys in one
/// column and their descriptions beside it (wrapping beneath themselves), and a last row saying
/// how to close it. Every row fits `width` columns (at least 30 are expected): the key column is
/// at most a third of the width, and a longer key moves its description to the next row.
pub fn render_help(
    title: &str,
    groups: &[HelpGroup<'_>],
    width: usize,
    color: bool,
) -> Vec<String> {
    let room = width.saturating_sub(2).max(1);
    let mut lines = vec![format!(
        "  {}",
        style::white_bold(color, &fit_width(&format!("{title} · keys"), room))
    )];
    let widest = groups
        .iter()
        .flat_map(|group| group.keys.iter())
        .map(|(keys, _)| display_width(keys))
        .max()
        .unwrap_or(0);
    let column = widest.min((width.saturating_sub(KEY_INDENT) / 3).max(6));
    let indent = KEY_INDENT + column + KEY_GAP;
    for group in groups.iter().filter(|group| !group.keys.is_empty()) {
        lines.push(String::new());
        lines.push(format!(
            "  {}",
            style::cyan(color, &fit_width(group.title, room))
        ));
        for (keys, action) in &group.keys {
            let shown = fit_width(keys, width.saturating_sub(KEY_INDENT).max(1));
            let key = format!(
                "{}{}",
                " ".repeat(KEY_INDENT),
                style::white_bold(color, &shown)
            );
            let lead = match column.checked_sub(display_width(&shown)) {
                Some(pad) => format!("{key}{}", " ".repeat(pad + KEY_GAP)),
                // Too wide for the column: the key gets a row of its own.
                None => {
                    lines.push(key);
                    " ".repeat(indent)
                }
            };
            let runs = [Run::words(action, style::muted).gap(0)];
            lines.extend(flow(&lead, &runs, indent, width, color));
        }
    }
    lines.push(String::new());
    lines.push(format!(
        "  {}",
        style::dim(color, first_fitting(&CLOSE_HINTS, width))
    ));
    lines
}

/// The last row of the overlay, longest first.
const CLOSE_HINTS: [&str; 2] = ["Press any key to close this help", "Any key closes"];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::views::display_width;

    fn review_like() -> Vec<HelpGroup<'static>> {
        vec![
            HelpGroup::new(
                "Save or leave",
                vec![
                    ("Enter", "Commit the items that are not skipped"),
                    ("Esc or q", "Ask whether to discard the capture"),
                ],
            ),
            HelpGroup::new(
                "Change the selected item",
                vec![
                    (
                        "Tab",
                        "Edit its title, dates, priority, project and tags here",
                    ),
                    ("Space or x", "Skip it, or bring it back"),
                ],
            ),
            HelpGroup::new("Nothing here", Vec::new()),
        ]
    }

    #[test]
    fn every_row_fits_and_descriptions_wrap_beneath_themselves() {
        for width in [30, 50, 80, 120] {
            let lines = render_help("Review", &review_like(), width, false);
            for line in &lines {
                assert!(display_width(line) <= width, "{width}: {line:?}");
            }
            assert_eq!(lines[0], "  Review · keys");
            assert!(lines.contains(&"  Change the selected item".to_string()));
            assert!(
                !lines.iter().any(|l| l.contains("Nothing here")),
                "{lines:#?}"
            );
            let close = lines.last().unwrap();
            assert!(close.contains("close"), "{close}");
            // A wrapped description continues under the description column, never under a key.
            let tab = lines.iter().position(|l| l.contains("Tab")).unwrap();
            let start = lines[tab].find("Edit").unwrap();
            if !lines[tab].contains("tags") {
                let next = &lines[tab + 1];
                assert_eq!(next.len() - next.trim_start().len(), start, "{lines:#?}");
            }
        }
        let wide = render_help("Review", &review_like(), 120, false);
        assert!(
            wide.contains(&"    Enter       Commit the items that are not skipped".to_string()),
            "{wide:#?}"
        );
    }

    #[test]
    fn keys_wider_than_the_column_push_their_description_down() {
        let groups = [HelpGroup::new(
            "Keys",
            vec![("Ctrl+Shift+Alt+Enter", "Do it"), ("a", "Add")],
        )];
        let lines = render_help("Today", &groups, 30, false);
        for line in &lines {
            assert!(display_width(line) <= 30, "{line:?}");
        }
        assert!(lines.iter().any(|l| l.trim() == "Do it"), "{lines:#?}");
    }

    #[test]
    fn colour_keeps_keys_in_the_default_foreground_and_never_bolds_an_accent() {
        let lines = render_help("Review", &review_like(), 80, true);
        let joined = lines.join("\n");
        assert!(joined.contains("\x1b[1;39mEnter"), "{joined}");
        assert!(!joined.contains("\x1b[1;36m") && !joined.contains("\x1b[1;33m"));
    }
}
