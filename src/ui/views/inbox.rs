//! The list `taskvoice inbox` prints: one numbered entry per capture that waits, queued for later
//! or saved after a failure; and the same entry on its own, when one is opened or discarded.

use chrono::{DateTime, Local};

use super::{Paint, RenderEnv, Run, fit_width, flow, plain, wrap_prose};
use crate::ui::{count_noun, sanitize_display_text, style};

/// One waiting capture as the list shows it. Every text field is sanitized here.
#[derive(Debug, Clone, Copy)]
pub struct InboxRow<'a> {
    /// When the words were spoken.
    pub captured_at: DateTime<Local>,
    pub project: Option<&'a str>,
    pub origin: InboxOrigin<'a>,
    /// How many changes were proposed; `None` when the words are not sorted into tasks yet.
    pub proposals: Option<usize>,
    pub text: InboxText<'a>,
}

/// Why a capture waits.
#[derive(Debug, Clone, Copy)]
pub enum InboxOrigin<'a> {
    /// Queued on purpose, by `hotkey`, `import`, ... and the file an import took the words from.
    Queued {
        source: &'a str,
        file: Option<&'a str>,
    },
    /// Saved after a failure: the step that failed, in words.
    Failed { step: &'a str },
}

/// What an entry shows on its own row.
#[derive(Debug, Clone, Copy)]
pub enum InboxText<'a> {
    /// The start of the words.
    Words(&'a str),
    /// What the capture is when there are no words to show, such as `a recording`.
    About(&'a str),
    /// Why it cannot be opened (written by a newer taskvoice, damaged).
    Problem(&'a str),
}

/// The next step when nothing waits, after the sentence that says so.
const EMPTY_INBOX: [&str; 2] = [
    "The inbox is empty.",
    "Captures you queue for later or that fail wait here. `taskvoice` records one, `taskvoice today` shows your tasks.",
];

/// The inbox list for a terminal `env.width` columns wide: a header, each entry (its number, when
/// and why it waits, which wraps between its parts, then the words cut to one row) and how to open
/// one. `env.now` decides whether a time shows its date.
pub fn render_inbox_list(rows: &[InboxRow<'_>], env: RenderEnv) -> Vec<String> {
    let RenderEnv { width, color, .. } = env;
    if rows.is_empty() {
        let [empty, next] = EMPTY_INBOX;
        let next = wrap_prose(next, width, 2);
        return vec![
            empty.to_string(),
            format!("  {}", style::muted(color, &next)),
        ];
    }
    let mut lines = vec![format!(
        "{} {} wait{}",
        style::cyan(color, "◆ Inbox:"),
        count_noun(rows.len(), "capture", "captures"),
        if rows.len() == 1 { "s" } else { "" }
    )];
    let digits = rows.len().to_string().len();
    let indent = digits + 4;
    for (at, row) in rows.iter().enumerate() {
        let number = format!("  {:>digits$}  ", at + 1);
        lines.extend(details(row, &number, indent, env));
        let below = " ".repeat(indent);
        let (text, paint) = text_of(row.text);
        if matches!(row.text, InboxText::Problem(_)) {
            // Not cut like the words: a person needs all of it.
            let runs = [Run::words(&text, paint)];
            lines.extend(flow(&below, &runs, indent, width, color));
        } else {
            let cut = fit_width(&text, width.saturating_sub(indent).max(12));
            lines.push(format!("{below}{}", paint(color, &cut)));
        }
    }
    let hint = if rows.len() == 1 {
        "`taskvoice inbox` opens it, `taskvoice inbox 1 --drop` discards it."
    } else {
        "`taskvoice inbox` opens the oldest, `taskvoice inbox 2` number 2. `taskvoice inbox 2 --drop` discards it."
    };
    let hint = wrap_prose(hint, width, 2);
    lines.push(format!("  {}", style::muted(color, &hint)));
    lines
}

/// One entry without its number, for a command that opens or discards it: its words after `lead`
/// (what happens to it, already styled; may be empty), then when and why it waits.
pub(crate) fn render_inbox_entry(row: &InboxRow<'_>, lead: &str, env: RenderEnv) -> Vec<String> {
    let (text, paint) = text_of(row.text);
    let text = match row.text {
        InboxText::Words(_) => format!("“{text}”"),
        InboxText::About(_) | InboxText::Problem(_) => text,
    };
    let runs = [Run::words(&text, paint)];
    let mut lines = flow(lead, &runs, 2, env.width, env.color);
    lines.extend(details(row, "  ", 2, env));
    lines
}

/// What an entry shows on its own row, sanitized, and how it is painted.
fn text_of(text: InboxText<'_>) -> (String, Paint) {
    match text {
        InboxText::Words(words) => (sanitize_display_text(words), plain),
        InboxText::About(what) => (sanitize_display_text(what), style::muted),
        InboxText::Problem(problem) => (
            format!("⚠ {}", sanitize_display_text(problem)),
            style::amber,
        ),
    }
}

/// The rows of `10:15 · proj:paper · hotkey · 2 proposals` after `lead`.
fn details(row: &InboxRow<'_>, lead: &str, indent: usize, env: RenderEnv) -> Vec<String> {
    let at = row.captured_at;
    let when = if at.date_naive() == env.now.date_naive() {
        at.format("%H:%M").to_string()
    } else {
        at.format("%Y-%m-%d %H:%M").to_string()
    };
    let project = match row.project {
        Some(project) => format!("proj:{}", sanitize_display_text(project)),
        None => "no project".to_string(),
    };
    let unreadable = matches!(row.text, InboxText::Problem(_));
    let origin = match row.origin {
        // What cannot be read does not say where it came from.
        InboxOrigin::Queued { .. } if unreadable => None,
        InboxOrigin::Queued { source, file } => Some([source, file.unwrap_or_default()].join(" ")),
        InboxOrigin::Failed { step } => Some(step.to_string()),
    };
    let left = match (row.proposals, row.origin) {
        (Some(count), _) => Some(count_noun(count, "proposal", "proposals")),
        (None, InboxOrigin::Queued { .. }) if !unreadable => {
            Some("not sorted into tasks yet".to_string())
        }
        // The step that failed, or the problem, says it.
        (None, _) => None,
    };
    let origin = origin.map(|origin| sanitize_display_text(origin.trim_end()));
    // A step in words may be longer than a narrow row, so it wraps between words; its last word
    // stays with the dot after it.
    let (origin, origin_end) = match origin.as_deref() {
        Some(origin) => origin.rsplit_once(' ').unwrap_or(("", origin)),
        None => ("", ""),
    };
    let dotted = |text: &str, more: bool| match more {
        true => format!("{text} ·"),
        false => text.to_string(),
    };
    let more_after_project = !origin_end.is_empty() || left.is_some();
    let when = dotted(&when, true);
    let project = dotted(&project, more_after_project);
    let origin_end = match origin_end {
        "" => String::new(),
        end => dotted(end, left.is_some()),
    };
    let runs = [
        Run::pill(&when, style::muted).gap(1),
        Run::pill(&project, style::muted).gap(1),
        Run::words(origin, style::muted),
        Run::pill(&origin_end, style::muted).gap(1),
        Run::pill(left.as_deref().unwrap_or_default(), style::muted).gap(1),
    ];
    flow(lead, &runs, indent, env.width, env.color)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::views::display_width;
    use chrono::TimeZone;

    fn row<'a>(captured_at: DateTime<Local>) -> InboxRow<'a> {
        InboxRow {
            captured_at,
            project: Some("paper"),
            origin: InboxOrigin::Queued {
                source: "hotkey",
                file: None,
            },
            proposals: Some(2),
            text: InboxText::Words("mark the ablation done and email the reviewers"),
        }
    }

    fn env(width: usize) -> RenderEnv {
        RenderEnv {
            now: Local.with_ymd_and_hms(2026, 12, 22, 16, 0, 0).unwrap(),
            width,
            color: false,
            animations: false,
        }
    }

    fn today() -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 12, 22, 10, 15, 0).unwrap()
    }

    #[test]
    fn the_list_numbers_both_kinds_with_when_why_and_the_words() {
        let earlier = Local.with_ymd_and_hms(2026, 12, 20, 18, 2, 0).unwrap();
        let imported = InboxRow {
            project: None,
            origin: InboxOrigin::Queued {
                source: "import",
                file: Some("memo\u{1b}[31m.m4a"),
            },
            proposals: None,
            text: InboxText::Words("book the train"),
            ..row(earlier)
        };
        let failed = InboxRow {
            origin: InboxOrigin::Failed {
                step: "speech-to-text failed",
            },
            proposals: None,
            text: InboxText::About("a recording"),
            ..row(today())
        };
        let newer = InboxRow {
            proposals: None,
            text: InboxText::Problem("written by a newer taskvoice"),
            ..row(today())
        };
        assert_eq!(
            render_inbox_list(&[imported, failed, row(today()), newer], env(120)),
            [
                "◆ Inbox: 4 captures wait",
                "  1  2026-12-20 18:02 · no project · import memo.m4a · not sorted into tasks yet",
                "     book the train",
                "  2  10:15 · proj:paper · speech-to-text failed",
                "     a recording",
                "  3  10:15 · proj:paper · hotkey · 2 proposals",
                "     mark the ablation done and email the reviewers",
                "  4  10:15 · proj:paper",
                "     ⚠ written by a newer taskvoice",
                "  `taskvoice inbox` opens the oldest, `taskvoice inbox 2` number 2. `taskvoice inbox 2 --drop` discards it.",
            ]
        );
    }

    /// The words are cut to a row; what a row says, and the commands, wrap.
    #[test]
    fn a_narrow_list_keeps_every_part_and_whole_commands() {
        let failed = InboxRow {
            origin: InboxOrigin::Failed {
                step: "the language model could not sort it into tasks",
            },
            proposals: None,
            ..row(today())
        };
        for width in [30, 40, 60, 100] {
            let lines = render_inbox_list(&[failed, row(today())], env(width));
            let text = lines.join("\n");
            for line in text.lines().filter(|line| !line.contains('`')) {
                assert!(display_width(line) <= width, "{width}: {line}");
            }
            let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(words.contains("could not sort it into tasks"), "{text}");
            assert!(text.contains("`taskvoice inbox 2 --drop`"), "{text}");
        }
        // Ten entries: the numbers line up.
        let many = render_inbox_list(&[row(today()); 10], env(80));
        assert!(many[1].starts_with("   1  10:15"), "{many:?}");
        assert!(many[19].starts_with("  10  10:15"), "{many:?}");
    }

    #[test]
    fn an_empty_inbox_names_the_next_step_and_one_entry_its_own_commands() {
        let empty = render_inbox_list(&[], env(80)).join("\n");
        assert!(empty.starts_with("The inbox is empty.\n"), "{empty}");
        assert!(empty.contains("`taskvoice today`"), "{empty}");
        let one = render_inbox_list(&[row(today())], env(80));
        assert_eq!(one[0], "◆ Inbox: 1 capture waits");
        assert_eq!(
            one[3],
            "  `taskvoice inbox` opens it, `taskvoice inbox 1 --drop` discards it."
        );
    }

    #[test]
    fn an_entry_on_its_own_quotes_its_words() {
        assert_eq!(
            render_inbox_entry(&row(today()), "↻ Opening ", env(80)),
            [
                "↻ Opening “mark the ablation done and email the reviewers”",
                "  10:15 · proj:paper · hotkey · 2 proposals",
            ]
        );
        // A dot never starts a row.
        for width in 20..50 {
            let lines = render_inbox_entry(&row(today()), "", env(width));
            assert!(!lines.join("\n").contains("  · "), "{lines:?}");
        }
        let recording = InboxRow {
            text: InboxText::About("a recording"),
            ..row(today())
        };
        assert_eq!(
            render_inbox_entry(&recording, "", env(80))[0],
            "a recording"
        );
    }
}
