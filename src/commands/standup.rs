//! `taskvoice standup`: what was done since the last working day, what is on for today, and
//! what is blocked, as Markdown or `--json`. It asks no model. It reads the completions and the
//! open tasks with the same queries as `digest` and `today`, plus one read for blocking tasks
//! outside the scope when there are any.

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};

use chrono::{DateTime, Datelike, Days, Local, NaiveDate, TimeZone, Utc, Weekday};
use serde_json::json;

use super::split_waiting;
use crate::application::workspace::emit_context_warning;
use crate::application::{CaptureOutput, CaptureRequest};
use crate::cli::StandupArgs;
use crate::context::resolve_context;
use crate::domain::{TW_UTC_FORMAT, TwTask};
use crate::taskwarrior::TaskwarriorClient;
use crate::ui::views::{
    BlockedTask, StandupReport, StandupWindow, WindowReason, printed_document,
    render_standup_markdown,
};

/// How far back the default report looks for the last day with work.
const LOOKBACK_DAYS: u64 = 30;

/// The working day before `today`: Friday for a Saturday, Sunday or Monday.
fn previous_working_day(today: NaiveDate) -> NaiveDate {
    let back = match today.weekday() {
        Weekday::Mon => 3,
        Weekday::Sun => 2,
        _ => 1,
    };
    today - Days::new(back)
}

/// Where the default report starts: the previous working day, or after a gap (nothing done
/// that day) the last day before it on which something was completed or a finding logged.
fn default_window(today: NaiveDate, last_active: Option<NaiveDate>) -> StandupWindow {
    let previous = previous_working_day(today);
    match last_active {
        Some(day) if day < previous => StandupWindow {
            from: day,
            reason: WindowReason::LastActiveDay,
        },
        _ => StandupWindow {
            from: previous,
            reason: WindowReason::LastWorkingDay,
        },
    }
}

/// The local day `task` was completed (or logged, for a finding).
fn completed_day(task: &TwTask) -> Option<NaiveDate> {
    let iso = task.end_iso().or_else(|| task.entry_iso())?;
    NaiveDate::parse_from_str(iso.get(..10)?, "%Y-%m-%d").ok()
}

/// The earliest existing instant of `day` in local time, as a UTC instant. Steps past a midnight
/// spring-forward DST gap (`00:00 -> 01:00`, as in America/Santiago or Africa/Cairo) instead of
/// failing.
fn local_midnight(day: NaiveDate) -> anyhow::Result<DateTime<Utc>> {
    start_of_day_in(day, &Local)
}

fn start_of_day_in<Tz: TimeZone>(day: NaiveDate, tz: &Tz) -> anyhow::Result<DateTime<Utc>> {
    for minutes in 0..(4 * 60) {
        if let Some(t) = day.and_hms_opt(minutes / 60, minutes % 60, 0)
            && let Some(local) = tz.from_local_datetime(&t).earliest()
        {
            return Ok(local.with_timezone(&Utc));
        }
    }
    anyhow::bail!("the start of {day} does not exist in local time")
}

/// The ready tasks waiting on another open task, with those tasks: `open` holds the scope's
/// open tasks, `outside` the open tasks outside it that some of them depend on.
fn blocked_tasks(
    ready: &[TwTask],
    open: &[TwTask],
    outside: &HashMap<String, TwTask>,
) -> Vec<BlockedTask> {
    let by_uuid: HashMap<String, &TwTask> = open
        .iter()
        .map(|t| (t.uuid.to_ascii_lowercase(), t))
        .chain(outside.iter().map(|(uuid, t)| (uuid.clone(), t)))
        .collect();
    ready
        .iter()
        .filter_map(|task| {
            let waiting_on: Vec<TwTask> = task
                .depends
                .iter()
                .filter_map(|uuid| by_uuid.get(&uuid.to_ascii_lowercase()))
                .filter(|t| matches!(t.status.as_str(), "pending" | "waiting"))
                .map(|t| (*t).clone())
                .collect();
            (!waiting_on.is_empty()).then(|| BlockedTask {
                task: task.clone(),
                waiting_on,
            })
        })
        .collect()
}

pub fn run_standup_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &StandupArgs,
) -> anyhow::Result<()> {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        ..
    } = request;
    let CaptureOutput { mode, ui, .. } = output;
    let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, false);
    let scope_project = ctx.query_scope(args.all)?.project();
    emit_context_warning(&ctx, mode, ui);
    let scope_label = scope_project.unwrap_or("all projects");
    let tw = TaskwarriorClient::default();
    let now = Local::now();
    let today = now.date_naive();

    let asked = match args.since {
        Some(since) => Some(
            since
                .day(today)
                .ok_or_else(|| anyhow::anyhow!("--since lies outside the supported dates"))?,
        ),
        None => None,
    };
    let read_from = asked.unwrap_or(today - Days::new(LOOKBACK_DAYS));
    let recent = tw.export_completed_since(scope_project, None, local_midnight(read_from)?)?;
    let window = match asked {
        Some(from) => StandupWindow {
            from,
            reason: WindowReason::Asked,
        },
        None => {
            let last_active = recent
                .iter()
                .filter_map(completed_day)
                .filter(|day| *day < today)
                .max();
            default_window(today, last_active)
        }
    };
    let cutoff = local_midnight(window.from)?
        .format(TW_UTC_FORMAT)
        .to_string();
    let (findings, done): (Vec<TwTask>, Vec<TwTask>) = recent
        .into_iter()
        .filter(|t| t.completed_at() >= cutoff.as_str())
        .partition(|t| t.tags.iter().any(|tag| tag == &ctx.finding_tag));

    let open = tw.export_open_tasks(scope_project)?;
    let now_utc = now.with_timezone(&Utc);
    let (ready, _) = split_waiting(open.clone(), now_utc);
    let mut ranked = ready.clone();
    ranked.sort_by(|a, b| {
        b.urgency
            .unwrap_or_default()
            .total_cmp(&a.urgency.unwrap_or_default())
    });
    let active: Vec<TwTask> = ranked.iter().filter(|t| t.is_active()).cloned().collect();
    let mut overdue: Vec<TwTask> = ranked
        .iter()
        .filter(|t| !t.is_active() && t.is_overdue_at(now_utc))
        .cloned()
        .collect();
    overdue.sort_by(|a, b| a.due.cmp(&b.due));
    let mut due_today: Vec<TwTask> = ranked
        .iter()
        .filter(|t| !t.is_active() && !t.is_overdue_at(now_utc))
        .filter(|t| {
            t.due_iso()
                .is_some_and(|due| due.get(..10) == Some(&today.format("%Y-%m-%d").to_string()))
        })
        .cloned()
        .collect();
    due_today.sort_by(|a, b| a.due.cmp(&b.due));

    // Blocking tasks can live in another project: read those once.
    let known: HashSet<String> = open.iter().map(|t| t.uuid.to_ascii_lowercase()).collect();
    let mut elsewhere: Vec<String> = ready
        .iter()
        .flat_map(|t| t.depends.iter())
        .map(|uuid| uuid.to_ascii_lowercase())
        .filter(|uuid| !known.contains(uuid))
        .collect();
    elsewhere.sort();
    elsewhere.dedup();
    let outside: HashMap<String, TwTask> = tw
        .fetch_by_uuids(&elsewhere)?
        .into_iter()
        .map(|(uuid, row)| (uuid, row.task))
        .collect();
    let blocked = blocked_tasks(&ranked, &open, &outside);

    let report = StandupReport {
        scope: scope_label,
        window,
        finding_tag: &ctx.finding_tag,
        done: &done,
        findings: &findings,
        active: &active,
        overdue: &overdue,
        due_today: &due_today,
        blocked: &blocked,
        now,
    };
    if mode.json {
        let blocked_json: Vec<_> = blocked
            .iter()
            .map(|b| {
                json!({
                    "task": b.task,
                    "waiting_on": b.waiting_on,
                })
            })
            .collect();
        writeln!(
            io::stdout().lock(),
            "{}",
            crate::text::to_json_pretty(&json!({
                "scope": scope_label,
                "since": window.from.format("%Y-%m-%d").to_string(),
                "since_reason": window.reason.as_str(),
                "done": done,
                "findings": findings,
                "active": active,
                "overdue": overdue,
                "due_today": due_today,
                "blocked": blocked_json,
            }))?
        )?;
    } else {
        let document = printed_document(&render_standup_markdown(&report), ui);
        write!(io::stdout().lock(), "{document}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(text: &str) -> NaiveDate {
        NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn the_report_starts_at_the_last_working_day_or_after_a_gap_at_the_last_day_with_work() {
        // 2026-12-21 is a Monday.
        let cases = [
            (
                "2026-12-22",
                None,
                "2026-12-21",
                WindowReason::LastWorkingDay,
            ),
            (
                "2026-12-21",
                None,
                "2026-12-18",
                WindowReason::LastWorkingDay,
            ),
            (
                "2026-12-20",
                None,
                "2026-12-18",
                WindowReason::LastWorkingDay,
            ),
            (
                "2026-12-19",
                None,
                "2026-12-18",
                WindowReason::LastWorkingDay,
            ),
            // Work on Saturday is inside Monday's report anyway.
            (
                "2026-12-21",
                Some("2026-12-19"),
                "2026-12-18",
                WindowReason::LastWorkingDay,
            ),
            // Nothing done on Friday or since: back to the last day with work.
            (
                "2026-12-21",
                Some("2026-12-10"),
                "2026-12-10",
                WindowReason::LastActiveDay,
            ),
            (
                "2026-12-23",
                Some("2026-12-21"),
                "2026-12-21",
                WindowReason::LastActiveDay,
            ),
            (
                "2026-12-23",
                Some("2026-12-22"),
                "2026-12-22",
                WindowReason::LastWorkingDay,
            ),
        ];
        for (today, last_active, from, reason) in cases {
            let window = default_window(day(today), last_active.map(day));
            assert_eq!((window.from, window.reason), (day(from), reason), "{today}");
        }
    }

    #[test]
    fn blocked_tasks_wait_on_open_tasks_in_or_outside_the_scope() {
        let task = |uuid: &str, status: &str, depends: &[&str]| -> TwTask {
            serde_json::from_value(json!({
                "uuid": uuid, "description": uuid, "status": status, "depends": depends,
            }))
            .unwrap()
        };
        let open = vec![
            task("a", "pending", &["b"]),
            task("b", "pending", &[]),
            task("c", "pending", &["gone", "x"]),
            task("d", "pending", &["done"]),
        ];
        let outside = HashMap::from([
            ("x".to_string(), task("x", "waiting", &[])),
            ("done".to_string(), task("done", "completed", &[])),
        ]);
        let blocked = blocked_tasks(&open, &open, &outside);
        let names: Vec<(&str, Vec<&str>)> = blocked
            .iter()
            .map(|b| {
                (
                    b.task.uuid.as_str(),
                    b.waiting_on.iter().map(|t| t.uuid.as_str()).collect(),
                )
            })
            .collect();
        assert_eq!(names, [("a", vec!["b"]), ("c", vec!["x"])]);
    }
}
