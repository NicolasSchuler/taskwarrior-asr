//! The list `taskvoice inbox` prints: one entry per capture waiting for Review.

use chrono::{DateTime, Local};

use super::{Run, fit_width, flow};
use crate::ui::{count_noun, sanitize_display_text, style};

/// One inbox entry as the list shows it. Every text field is sanitized here.
#[derive(Debug, Clone, Copy)]
pub struct InboxRow<'a> {
    /// The entry's file name, which `taskvoice inbox NAME` accepts.
    pub name: &'a str,
    /// When the words were spoken, if known.
    pub captured_at: Option<DateTime<Local>>,
    pub project: Option<&'a str>,
    /// `hotkey`, `import`, ...
    pub source: &'a str,
    /// The file an import took the words from.
    pub source_file: Option<&'a str>,
    /// How many changes the model proposed; `None` when the words are not structured yet.
    pub proposals: Option<usize>,
    /// The start of the words.
    pub preview: Option<&'a str>,
    /// Why the entry cannot be opened (written by a newer taskvoice, damaged), if so.
    pub problem: Option<&'a str>,
}

/// The inbox list for a terminal `width` columns wide: a header, each entry (what and when, which
/// wraps between its parts, then the words cut to one row) and how to open one. `now` decides
/// whether a time shows its date.
pub fn render_inbox_list(
    rows: &[InboxRow<'_>],
    now: DateTime<Local>,
    width: usize,
    color: bool,
) -> Vec<String> {
    if rows.is_empty() {
        return vec!["The inbox is empty.".to_string()];
    }
    let mut lines = vec![format!(
        "{} {} wait{} for review",
        style::cyan(color, "◆ Inbox:"),
        count_noun(rows.len(), "capture", "captures"),
        if rows.len() == 1 { "s" } else { "" }
    )];
    for row in rows {
        let lead = format!("  {}  ", sanitize_display_text(row.name));
        let details = row_details(row, now);
        let runs: Vec<_> = details
            .iter()
            .map(|part| Run::pill(part, style::muted).gap(1))
            .collect();
        lines.extend(flow(&lead, &runs, 6, width, color));
        let words = match (row.problem, row.preview) {
            (Some(problem), _) => style::amber(
                color,
                &fit_width(
                    &format!("⚠ {}", sanitize_display_text(problem)),
                    width.saturating_sub(6).max(12),
                ),
            ),
            (None, Some(preview)) => fit_width(
                &sanitize_display_text(preview),
                width.saturating_sub(6).max(12),
            ),
            (None, None) => continue,
        };
        lines.push(format!("      {words}"));
    }
    lines.push(style::muted(
        color,
        &fit_width(
            "  `taskvoice inbox` opens the oldest, `taskvoice inbox NAME` a given one",
            width,
        ),
    ));
    lines
}

/// The parts of `10:15 · proj:paper · hotkey · 2 proposals`, each with the dot after it.
fn row_details(row: &InboxRow<'_>, now: DateTime<Local>) -> Vec<String> {
    let mut parts = Vec::new();
    if let Some(at) = row.captured_at {
        parts.push(if at.date_naive() == now.date_naive() {
            at.format("%H:%M").to_string()
        } else {
            at.format("%Y-%m-%d %H:%M").to_string()
        });
    }
    parts.push(match row.project {
        Some(project) => format!("proj:{}", sanitize_display_text(project)),
        None => "no project".to_string(),
    });
    parts.push(match row.source_file {
        Some(file) => format!(
            "{} {}",
            sanitize_display_text(row.source),
            sanitize_display_text(file)
        ),
        None => sanitize_display_text(row.source),
    });
    parts.push(match row.proposals {
        Some(count) => count_noun(count, "proposal", "proposals"),
        None => "not structured yet".to_string(),
    });
    let last = parts.len() - 1;
    for part in &mut parts[..last] {
        part.push_str(" ·");
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::views::display_width;
    use chrono::TimeZone;

    fn row<'a>(name: &'a str, captured_at: DateTime<Local>) -> InboxRow<'a> {
        InboxRow {
            name,
            captured_at: Some(captured_at),
            project: Some("paper"),
            source: "hotkey",
            source_file: None,
            proposals: Some(2),
            preview: Some("mark the ablation done and email the reviewers"),
            problem: None,
        }
    }

    #[test]
    fn the_list_shows_when_where_from_what_and_the_words_within_the_width() {
        let now = Local.with_ymd_and_hms(2026, 12, 22, 16, 0, 0).unwrap();
        let today = Local.with_ymd_and_hms(2026, 12, 22, 10, 15, 0).unwrap();
        let earlier = Local.with_ymd_and_hms(2026, 12, 20, 18, 2, 0).unwrap();
        let imported = InboxRow {
            project: None,
            source: "import",
            source_file: Some("memo\u{1b}[31m.m4a"),
            proposals: None,
            ..row("20261220-180200-000-bbbbbb.inbox.json", earlier)
        };
        let newer = InboxRow {
            problem: Some("written by a newer taskvoice"),
            ..row("20261222-120000-000-cccccc.inbox.json", today)
        };
        let lines = render_inbox_list(
            &[
                row("20261222-101500-000-aaaaaa.inbox.json", today),
                imported,
                newer,
            ],
            now,
            120,
            false,
        );
        let text = lines.join("\n");
        assert_eq!(lines[0], "◆ Inbox: 3 captures wait for review");
        assert!(
            text.contains(
                "  20261222-101500-000-aaaaaa.inbox.json  10:15 · proj:paper · hotkey · 2 proposals\n      mark the ablation done and email the reviewers"
            ),
            "{text}"
        );
        assert!(
            text.contains("2026-12-20 18:02 · no project · import memo.m4a · not structured yet"),
            "{text}"
        );
        assert!(!text.contains('\u{1b}'), "{text}");
        assert!(
            text.contains("      ⚠ written by a newer taskvoice"),
            "{text}"
        );
        // What a row says is wrapped, not cut: the last part tells what is left to do.
        let phone = InboxRow {
            source: "import",
            source_file: Some("voice-memo-1.wav"),
            proposals: None,
            ..row("20261222-222550-489-f9bc31", today)
        };
        assert_eq!(
            render_inbox_list(&[phone], now, 78, false)[1..3],
            [
                "  20261222-222550-489-f9bc31  10:15 · proj:paper · import voice-memo-1.wav ·",
                "      not structured yet",
            ]
        );
        for width in [40, 60, 100] {
            for line in render_inbox_list(&[row("x.inbox.json", today)], now, width, false) {
                assert!(display_width(&line) <= width, "{width}: {line}");
            }
        }
        assert_eq!(
            render_inbox_list(&[], now, 80, false),
            ["The inbox is empty."]
        );
        let one = render_inbox_list(&[row("x.inbox.json", today)], now, 80, false);
        assert_eq!(one[0], "◆ Inbox: 1 capture waits for review");
    }
}
