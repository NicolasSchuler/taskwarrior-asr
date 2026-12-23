//! The `?` overlay: every key of the current screen with what it does, in groups, drawn in place
//! of the view until a key closes it. One component for every interactive view (Review, Today,
//! Triage), so the keys read the same way everywhere.
//!
//! The view that shows it decides which keys apply right now, opens it on `?`, hands it each key
//! until [`HelpOverlay::key`] closes it, and keeps its own meaning for Ctrl-C. The overlay fits
//! its rows to the window: it goes to two columns, then drops the blank lines, and scrolls with
//! ↑/↓ only when that is still too much.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};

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
/// The narrowest window whose help is set in two columns when one is too tall.
const TWO_COLUMNS_FROM: usize = 70;
/// The widest one of two columns gets, so that they stay near each other in a wide window.
const COLUMN_WIDTH: usize = 48;
/// Spaces between two columns.
const COLUMN_GAP: usize = 2;

/// The last row of the overlay, longest first.
const CLOSE_HINTS: [&str; 2] = ["Press any key to close this help", "Any key closes"];
/// The last row while there is more than fits.
const SCROLL_HINTS: [&str; 2] = [
    "↑/↓ scroll · any other key closes this help",
    "↑/↓ scroll · others close",
];

/// The open overlay: how far it is scrolled.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HelpOverlay {
    /// The rows scrolled past.
    first: usize,
    /// The furthest it scrolls in the window it was last drawn for; 0 when everything fits.
    last: usize,
}

impl HelpOverlay {
    /// The overlay for a screen called `title` in a window of `cols` by `rows`: the title, the
    /// groups with their keys, and a last row saying how to close it. Every row fits `cols`
    /// columns (at least 30 are expected), and all of them the rows a frame may use, one less
    /// than the window has.
    pub fn render(
        &mut self,
        title: &str,
        groups: &[HelpGroup<'_>],
        (cols, rows): (usize, usize),
        color: bool,
    ) -> Vec<String> {
        let room = cols.saturating_sub(2).max(1);
        let title = format!("{title} · keys");
        let heading = style::white_bold(color, &fit_width(&title, room));
        // What is left for the keys beside the title and the last row.
        let height = rows.saturating_sub(3).max(1);
        let layouts = [(false, true), (true, true), (true, false), (false, false)];
        let mut shortest: Option<Vec<String>> = None;
        for (two_columns, airy) in layouts {
            if two_columns && cols < TWO_COLUMNS_FROM {
                continue;
            }
            let mut body = if two_columns {
                in_two_columns(groups, cols, airy, color)
            } else {
                stacked(&group_rows(groups, cols, color), airy)
            };
            if airy {
                body.insert(0, String::new());
                body.push(String::new());
            }
            if body.len() <= height {
                (self.first, self.last) = (0, 0);
                body.insert(0, format!("  {heading}"));
                let close = style::muted(color, first_fitting(&CLOSE_HINTS, cols));
                body.push(format!("  {close}"));
                return body;
            }
            if shortest.as_ref().is_none_or(|best| body.len() < best.len()) {
                shortest = Some(body);
            }
        }
        let body = shortest.unwrap_or_default();
        self.last = body.len().saturating_sub(height);
        self.first = self.first.min(self.last);
        let shown = &body[self.first..(self.first + height).min(body.len())];
        let position = format!(
            "  {}-{} of {}",
            self.first + 1,
            self.first + shown.len(),
            body.len()
        );
        let mut lines = vec![format!("  {heading}")];
        if display_width(&title) + display_width(&position) <= room {
            lines[0].push_str(&style::muted(color, &position));
        }
        lines.extend_from_slice(shown);
        lines.push(format!(
            "  {}",
            style::muted(color, first_fitting(&SCROLL_HINTS, cols))
        ));
        lines
    }

    /// What `key` does to the overlay as last drawn: ↑/↓ (or `k`/`j`) scroll it when there is
    /// more than fits, and any other key press closes it. Returns whether it stays open.
    pub fn key(&mut self, key: &KeyEvent) -> bool {
        if key.kind == KeyEventKind::Release {
            return true;
        }
        if self.last > 0 {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.first = self.first.saturating_sub(1);
                    return true;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.first = (self.first + 1).min(self.last);
                    return true;
                }
                _ => {}
            }
        }
        key.kind != KeyEventKind::Press
    }
}

/// Each group's rows at `width`: its heading, then its keys in one column with their descriptions
/// beside them (wrapping beneath themselves). The key column is at most a third of the width, and
/// a longer key moves its description to the next row.
fn group_rows(groups: &[HelpGroup<'_>], width: usize, color: bool) -> Vec<Vec<String>> {
    let room = width.saturating_sub(2).max(1);
    let widest = groups
        .iter()
        .flat_map(|group| group.keys.iter())
        .map(|(keys, _)| display_width(keys))
        .max()
        .unwrap_or(0);
    let column = widest.min((width.saturating_sub(KEY_INDENT) / 3).max(6));
    let indent = KEY_INDENT + column + KEY_GAP;
    let mut out = Vec::new();
    for group in groups.iter().filter(|group| !group.keys.is_empty()) {
        let mut rows = vec![format!(
            "  {}",
            style::cyan(color, &fit_width(group.title, room))
        )];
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
                    rows.push(key);
                    " ".repeat(indent)
                }
            };
            let runs = [Run::words(action, style::muted).gap(0)];
            rows.extend(flow(&lead, &runs, indent, width, color));
        }
        out.push(rows);
    }
    out
}

/// The groups beneath each other, with a blank line between them when `airy`.
fn stacked(groups: &[Vec<String>], airy: bool) -> Vec<String> {
    if airy {
        groups.join(&String::new())
    } else {
        groups.concat()
    }
}

/// The groups in two columns of the same width, whole, each column in the given order and the
/// first group on the left, shared out so that the taller column is as short as it can be.
fn in_two_columns(groups: &[HelpGroup<'_>], width: usize, airy: bool, color: bool) -> Vec<String> {
    let column = ((width - COLUMN_GAP) / 2).min(COLUMN_WIDTH);
    let blocks = group_rows(groups, column, color);
    // One bit per group after the first: whether it goes to the right.
    let choices = 1usize << blocks.len().saturating_sub(1);
    let columns = (0..choices).map(|choice| {
        let on_the_right = |at: usize| at > 0 && choice >> (at - 1) & 1 == 1;
        let side = |right: bool| -> Vec<Vec<String>> {
            blocks
                .iter()
                .enumerate()
                .filter(|(at, _)| on_the_right(*at) == right)
                .map(|(_, rows)| rows.clone())
                .collect()
        };
        (stacked(&side(false), airy), stacked(&side(true), airy))
    });
    let Some((left, right)) = columns.min_by_key(|(left, right)| left.len().max(right.len()))
    else {
        return Vec::new();
    };
    (0..left.len().max(right.len()))
        .map(|at| {
            let first = left.get(at).map_or("", String::as_str);
            match right.get(at).filter(|row| !row.is_empty()) {
                None => first.to_string(),
                Some(second) => {
                    let pad = column + COLUMN_GAP - display_width(first);
                    format!("{first}{}{second}", " ".repeat(pad))
                }
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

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

    /// The overlay in a window tall enough for one column.
    fn tall(title: &str, groups: &[HelpGroup<'_>], width: usize, color: bool) -> Vec<String> {
        HelpOverlay::default().render(title, groups, (width, 60), color)
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn every_row_fits_and_descriptions_wrap_beneath_themselves() {
        for width in [30, 50, 80, 120] {
            let lines = tall("Review", &review_like(), width, false);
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
        let wide = tall("Review", &review_like(), 120, false);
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
        let lines = tall("Today", &groups, 30, false);
        for line in &lines {
            assert!(display_width(line) <= 30, "{line:?}");
        }
        assert!(lines.iter().any(|l| l.trim() == "Do it"), "{lines:#?}");
    }

    #[test]
    fn colour_keeps_keys_in_the_default_foreground_and_never_bolds_an_accent() {
        let lines = tall("Review", &review_like(), 80, true);
        let joined = lines.join("\n");
        assert!(joined.contains("\x1b[1;39mEnter"), "{joined}");
        assert!(!joined.contains("\x1b[1;36m") && !joined.contains("\x1b[1;33m"));
    }

    /// Whatever the window, no row is cut off: two columns come before losing the blank lines,
    /// and only what is still too tall scrolls.
    #[test]
    fn every_key_is_reachable_in_every_window() {
        let groups = review_like();
        for color in [false, true] {
            for width in [30, 40, 60, 69, 70, 80, 100, 200] {
                for rows in 5..30 {
                    let mut help = HelpOverlay::default();
                    let mut seen = String::new();
                    for _ in 0..40 {
                        let lines = help.render("Review", &groups, (width, rows), color);
                        assert!(lines.len() < rows, "{width}x{rows}: {lines:#?}");
                        for line in &lines {
                            assert!(display_width(line) <= width, "{width}x{rows}: {line:?}");
                        }
                        assert!(lines.last().unwrap().contains("close"), "{lines:#?}");
                        seen.push_str(&lines.join("\n"));
                        if help.last == 0 {
                            break;
                        }
                        assert!(lines.last().unwrap().contains("↑/↓"), "{lines:#?}");
                        assert!(help.key(&press(KeyCode::Down)));
                    }
                    for key in ["Enter", "Esc or q", "Tab", "Space or x"] {
                        assert!(seen.contains(key), "{key} at {width}x{rows}: {seen}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_short_window_gets_two_columns_before_it_loses_the_blank_lines() {
        let groups = [
            HelpGroup::new("Move", vec![("j", "Down"), ("k", "Up")]),
            HelpGroup::new(
                "Change",
                vec![("d", "Done"), ("s", "Start"), ("p", "Priority")],
            ),
            HelpGroup::new("Leave", vec![("q", "Quit")]),
        ];
        let at = |rows| HelpOverlay::default().render("Today", &groups, (80, rows), false);
        // The groups stay whole; the short ones share a column.
        assert_eq!(
            at(12),
            [
                "  Today · keys",
                "",
                "  Move                                     Change",
                "    j  Down                                  d  Done",
                "    k  Up                                    s  Start",
                "                                             p  Priority",
                "  Leave",
                "    q  Quit",
                "",
                "  Press any key to close this help",
            ]
        );
        assert_eq!(at(8).len(), 7);
        assert!(at(8).iter().all(|row| !row.is_empty()), "{:#?}", at(8));
        assert!(at(40).iter().all(|row| !row.contains("Move   ")));
    }

    #[test]
    fn arrows_scroll_only_while_there_is_more_and_other_presses_close() {
        let groups = review_like();
        let mut help = HelpOverlay::default();
        help.render("Review", &groups, (80, 30), false);
        assert!(!help.key(&press(KeyCode::Down)), "nothing to scroll");

        let first = help.render("Review", &groups, (40, 7), false);
        assert!(first[0].contains("1-4 of"), "{first:#?}");
        assert!(help.key(&press(KeyCode::Char('j'))));
        let next = help.render("Review", &groups, (40, 7), false);
        assert_eq!(first[2], next[1]);
        assert!(help.key(&press(KeyCode::Up)));
        assert_eq!(help.render("Review", &groups, (40, 7), false), first);
        // The release of a key, or a held `?`, neither scrolls nor closes.
        for kind in [KeyEventKind::Release, KeyEventKind::Repeat] {
            let held = KeyEvent {
                kind,
                ..press(KeyCode::Char('?'))
            };
            assert!(help.key(&held));
        }
        assert!(!help.key(&press(KeyCode::Char('q'))));
    }
}
