//! The `taskvoice standup` report as Markdown: what was done since the report's first day, the
//! findings logged meanwhile, what is on for today and what is blocked.

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime};

use crate::domain::TwTask;
use crate::text::count_noun;
use crate::ui::sanitize_display_text;

/// Why the report starts on the day it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowReason {
    /// The working day before today (Friday on a Monday).
    LastWorkingDay,
    /// After a gap: the last day before that on which something was done.
    LastActiveDay,
    /// The day `--since` named.
    Asked,
}

impl WindowReason {
    /// The name `--json` reports (`since_reason`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LastWorkingDay => "last_working_day",
            Self::LastActiveDay => "last_active_day",
            Self::Asked => "asked",
        }
    }
}

/// The first day the report covers, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StandupWindow {
    pub from: NaiveDate,
    pub reason: WindowReason,
}

/// A ready task that waits on other open tasks.
#[derive(Debug, Clone)]
pub struct BlockedTask {
    pub task: TwTask,
    pub waiting_on: Vec<TwTask>,
}

/// Everything a stand-up report shows: the scope label, its window, the finding tag, the tasks
/// completed and the findings logged since the window's first day (newest first), today's
/// active, overdue and due tasks, the blocked tasks, and the time it is drawn at.
#[derive(Debug, Clone, Copy)]
pub struct StandupReport<'a> {
    pub scope: &'a str,
    pub window: StandupWindow,
    pub finding_tag: &'a str,
    pub done: &'a [TwTask],
    pub findings: &'a [TwTask],
    pub active: &'a [TwTask],
    pub overdue: &'a [TwTask],
    pub due_today: &'a [TwTask],
    pub blocked: &'a [BlockedTask],
    pub now: DateTime<Local>,
}

/// `#7 Title`, or the title alone for a task without a number, such as a completed one.
fn named(task: &TwTask) -> String {
    let title = sanitize_display_text(&task.description);
    match task.number() {
        Some(id) => format!("#{id} {title}"),
        None => title,
    }
}

fn local(iso: Option<String>) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(&iso?, "%Y-%m-%dT%H:%M:%S").ok()
}

fn weekday_date(day: NaiveDate) -> String {
    day.format("%a %b %-d").to_string()
}

pub fn render_standup_markdown(report: &StandupReport<'_>) -> String {
    let StandupReport {
        scope,
        window,
        finding_tag,
        done,
        findings,
        active,
        overdue,
        due_today,
        blocked,
        now,
    } = *report;
    let tag = sanitize_display_text(finding_tag);
    let mut out = vec![
        format!(
            "# Stand-up — {} (since {})",
            sanitize_display_text(scope),
            weekday_date(window.from)
        ),
        String::new(),
    ];
    let why = match window.reason {
        WindowReason::LastWorkingDay => "Since the last working day",
        WindowReason::LastActiveDay => "Since the last day with work, after a gap",
        WindowReason::Asked => "Since the day asked for",
    };
    out.push(format!(
        "_{why} · {} done · {} · {} active · {} overdue · {} due today · {} blocked_",
        done.len(),
        count_noun(findings.len(), "finding", "findings"),
        active.len(),
        overdue.len(),
        due_today.len(),
        blocked.len()
    ));

    let day_of = |task: &TwTask| {
        local(task.end_iso().or_else(|| task.entry_iso()))
            .map(|at| format!("`{}` ", weekday_date(at.date())))
            .unwrap_or_default()
    };
    out.extend(["".into(), "## Done".into(), String::new()]);
    if done.is_empty() {
        out.push("_Nothing completed._".into());
    }
    for task in done {
        out.push(format!("- {}{}", day_of(task), named(task)));
    }

    out.extend([
        String::new(),
        format!("## Findings (+{tag})"),
        String::new(),
    ]);
    if findings.is_empty() {
        out.push("_No findings logged._".into());
    }
    for finding in findings {
        let git = finding
            .annotations
            .iter()
            .find(|a| a.description.starts_with("git:"))
            .map(|a| format!(" (`{}`)", sanitize_display_text(&a.description)))
            .unwrap_or_default();
        out.push(format!(
            "- {}{}{git}",
            day_of(finding),
            sanitize_display_text(&finding.description)
        ));
    }

    out.extend(["".into(), "## Today".into(), String::new()]);
    if active.is_empty() && overdue.is_empty() && due_today.is_empty() {
        out.push("_Nothing active or due._".into());
    }
    for task in active {
        out.push(format!("- ▶ {} · active", named(task)));
    }
    for task in overdue {
        let since = local(task.due_iso())
            .map(|due| format!(" since {}", weekday_date(due.date())))
            .unwrap_or_default();
        out.push(format!("- {} · overdue{since}", named(task)));
    }
    for task in due_today {
        let at = local(task.due_iso())
            .filter(|due| due.date() == now.date_naive())
            .map(|due| format!(" {}", due.format("%H:%M")))
            .unwrap_or_default();
        out.push(format!("- {} · due today{at}", named(task)));
    }

    out.extend(["".into(), "## Blocked".into(), String::new()]);
    if blocked.is_empty() {
        out.push("_Nothing blocked._".into());
    }
    for entry in blocked {
        let on: Vec<String> = entry.waiting_on.iter().map(named).collect();
        out.push(format!(
            "- {} · waiting on {}",
            named(&entry.task),
            on.join(", ")
        ));
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_stand_up_says_so_in_every_section_and_text_is_cleaned() {
        let from = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let report = |done: &[TwTask]| {
            render_standup_markdown(&StandupReport {
                scope: "paper\x1b[31m",
                window: StandupWindow {
                    from,
                    reason: WindowReason::LastWorkingDay,
                },
                finding_tag: "finding",
                done,
                findings: &[],
                active: &[],
                overdue: &[],
                due_today: &[],
                blocked: &[],
                now: Local::now(),
            })
        };
        assert_eq!(
            report(&[]),
            "# Stand-up — paper (since Fri Dec 18)\n\n\
             _Since the last working day · 0 done · 0 findings · 0 active · 0 overdue · 0 due \
             today · 0 blocked_\n\n\
             ## Done\n\n_Nothing completed._\n\n\
             ## Findings (+finding)\n\n_No findings logged._\n\n\
             ## Today\n\n_Nothing active or due._\n\n\
             ## Blocked\n\n_Nothing blocked._"
        );
        let task: TwTask = serde_json::from_value(serde_json::json!({
            "id": 0, "uuid": "u", "description": "Ship \x1b]8;;x\x07it", "status": "completed",
            "end": "20261218T120000Z",
        }))
        .unwrap();
        let text = report(&[task]);
        assert!(text.contains("- `Fri Dec 18` Ship it\n"), "{text}");
        assert!(!text.contains('\x1b'));
    }
}
