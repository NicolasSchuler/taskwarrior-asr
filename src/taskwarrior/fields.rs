//! Project scope matching and the short display forms of task fields (due dates, ids).
use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, NaiveTime};

/// Return true iff `task_project` equals `scope` or is a dot-delimited subproject (`scope.*`).
/// Prevents sibling projects like `paper-private` from leaking into `paper` queries.
pub fn project_matches_scope(task_project: Option<&str>, scope: &str) -> bool {
    let Some(tp) = task_project else {
        return false;
    };
    if tp == scope {
        return true;
    }
    tp.strip_prefix(scope)
        .is_some_and(|rest| rest.starts_with('.'))
}

/// Format an ISO due date into a human-friendly pill such as `Fri Dec 11 · in 5d`.
pub fn format_due_pill(iso_due: &str, now: DateTime<Local>) -> String {
    let Some((date, time_suffix, delta)) = due_pill_parts(iso_due, now) else {
        return iso_due.to_string();
    };
    match delta {
        0 => format!("Today{time_suffix}"),
        1 => format!("Tomorrow{time_suffix}"),
        -1 => format!("Yesterday{time_suffix}"),
        d => format!("{date}{time_suffix} · {}", days_away(d)),
    }
}

/// Like [`format_due_pill`], but always names the day, e.g. `Mon Dec 07 · tomorrow`. Review uses
/// it so a capture retried days later shows which date "tomorrow" became.
pub(crate) fn format_dated_due_pill(iso_due: &str, now: DateTime<Local>) -> String {
    let Some((date, time_suffix, delta)) = due_pill_parts(iso_due, now) else {
        return iso_due.to_string();
    };
    let when = match delta {
        0 => "today".to_string(),
        1 => "tomorrow".to_string(),
        -1 => "yesterday".to_string(),
        d => days_away(d),
    };
    format!("{date}{time_suffix} · {when}")
}

fn days_away(days: i64) -> String {
    if days > 0 {
        format!("in {days}d")
    } else {
        format!("{}d ago", -days)
    }
}

/// The local date label (`Fri Dec 11`), the clock-time suffix (empty for the end of the day),
/// and how many days from `now` an ISO due date is.
fn due_pill_parts(iso_due: &str, now: DateTime<Local>) -> Option<(String, String, i64)> {
    let (date, time) = NaiveDateTime::parse_from_str(iso_due, "%Y-%m-%dT%H:%M:%S")
        .map(|dt| (dt.date(), Some(dt.time())))
        .or_else(|_| NaiveDate::parse_from_str(iso_due, "%Y-%m-%d").map(|d| (d, None)))
        .or_else(|_| {
            DateTime::parse_from_rfc3339(iso_due).map(|dt| {
                let l = dt.with_timezone(&Local);
                (l.date_naive(), Some(l.time()))
            })
        })
        .ok()?;
    let time_suffix = match time {
        Some(t) if t != NaiveTime::from_hms_opt(23, 59, 59).unwrap() => {
            format!(" {}", t.format("%H:%M"))
        }
        _ => String::new(),
    };
    let delta = (date - now.date_naive()).num_days();
    Some((date.format("%a %b %d").to_string(), time_suffix, delta))
}

/// First eight characters of a UUID or batch id for display, safe on any UTF-8 input
/// (history and exports are read from files, so ids are not guaranteed to be ASCII).
pub fn short_id(id: &str) -> &str {
    id.char_indices().nth(8).map_or(id, |(end, _)| &id[..end])
}
