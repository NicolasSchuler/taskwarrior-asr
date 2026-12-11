//! Canonicalize task identifiers, project names, tags and dates.
use super::TaskwarriorError;
use chrono::{DateTime, Local, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use uuid::Uuid;

/// Unified default local wall-clock time applied to date-only `wait:` values across CLI, LLM,
/// `$EDITOR`, and MCP paths.
pub const DEFAULT_WAIT_TIME: &str = "09:00:00";

/// Sanitize a project name for safe Taskwarrior CLI use.
///
/// Keeps Unicode letters and digits (`Büro`, `研究`) plus `.` and `_`, collapses runs of `-`, `/`
/// and whitespace into one `-`, and drops everything else, so the result is always a single
/// `project:<value>` argument with no whitespace or Taskwarrior operator characters.
pub fn sanitize_project(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in raw.trim().chars() {
        if ch.is_alphanumeric() || ch == '.' || ch == '_' {
            out.push(ch);
            prev_sep = false;
        } else if (ch == '-' || ch == '/' || ch.is_whitespace()) && !prev_sep && !out.is_empty() {
            out.push('-');
            prev_sep = true;
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '.' || c == '_');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Sanitize a Taskwarrior tag (lowercase Unicode letters and digits, `-`, `_`, no leading
/// `+`/`#`), so the result is always a single `+tag` argument with no whitespace or operators.
pub fn sanitize_tag(raw: &str) -> Option<String> {
    let stripped = raw.trim().trim_start_matches(['+', '#']);
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in stripped.chars() {
        if ch.is_alphanumeric() {
            // Lowercasing can add combining marks (`İ` -> `i̇`); keep only letters and digits.
            out.extend(ch.to_lowercase().filter(|c| c.is_alphanumeric()));
            prev_sep = false;
        } else if (ch == '_' || ch == '-' || ch.is_whitespace()) && !prev_sep && !out.is_empty() {
            out.push(if ch == '-' { '-' } else { '_' });
            prev_sep = true;
        }
    }
    let trimmed = out.trim_matches(|c| c == '_' || c == '-');
    if trimmed.is_empty() {
        return None;
    }
    const RESERVED: &[&str] = &[
        "active",
        "annotated",
        "blocked",
        "blocking",
        "child",
        "completed",
        "deleted",
        "due",
        "instance",
        "iterative",
        "latest",
        "month",
        "nocal",
        "orphan",
        "overdue",
        "parent",
        "pending",
        "priority",
        "project",
        "quarter",
        "ready",
        "scheduled",
        "tagged",
        "template",
        "today",
        "tomorrow",
        "uda",
        "unblocked",
        "until",
        "waiting",
        "week",
        "year",
        "yesterday",
    ];
    if RESERVED.contains(&trimmed) {
        return None;
    }
    Some(trimmed.to_string())
}

/// Normalize a due/wait string to an explicit ISO-8601 timestamp.
/// - Date-only (`YYYY-MM-DD`) gets `default_due_time` (e.g. `23:59:59` local).
/// - Naive local datetimes are validated in the local timezone: nonexistent spring-forward DST
///   wall times are rejected, single instants stay `YYYY-MM-DDTHH:MM:SS`, and ambiguous autumn-fold
///   times are resolved deterministically to UTC (`YYYY-MM-DDTHH:MM:SSZ`).
/// - Explicit RFC 3339 offsets / `Z` are preserved in UTC (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn normalize_due(raw: &str, default_due_time: &str) -> Result<String, TaskwarriorError> {
    normalize_due_in_tz(raw, default_due_time, &Local)
}

pub fn normalize_due_in_tz<Tz: TimeZone>(
    raw: &str,
    default_due_time: &str,
    tz: &Tz,
) -> Result<String, TaskwarriorError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(TaskwarriorError::InvalidDue { raw: raw.into() });
    }

    if let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        let time = parse_default_time(default_due_time);
        let dt = date.and_time(time);
        return format_local_naive_dt(dt, raw, tz);
    }

    for fmt in [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(s, fmt) {
            return format_local_naive_dt(dt, raw, tz);
        }
    }

    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt
            .with_timezone(&Utc)
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string());
    }

    Err(TaskwarriorError::InvalidDue {
        raw: raw.to_string(),
    })
}

fn format_local_naive_dt<Tz: TimeZone>(
    dt: NaiveDateTime,
    raw: &str,
    tz: &Tz,
) -> Result<String, TaskwarriorError> {
    match tz.from_local_datetime(&dt) {
        LocalResult::Single(_) => Ok(dt.format("%Y-%m-%dT%H:%M:%S").to_string()),
        LocalResult::Ambiguous(earliest, _) => Ok(earliest
            .with_timezone(&Utc)
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()),
        LocalResult::None => Err(TaskwarriorError::InvalidDue {
            raw: format!("{raw} (nonexistent local DST transition time)"),
        }),
    }
}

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

/// `behavior.default_due_time` is validated when the config is loaded; the fallback only covers
/// callers that pass a time of their own.
fn parse_default_time(raw: &str) -> NaiveTime {
    crate::config::parse_time_of_day(raw)
        .unwrap_or_else(|| NaiveTime::from_hms_opt(23, 59, 59).unwrap())
}

/// Format an ISO due date into a human-friendly pill such as `Fri Dec 11 · in 5d`.
pub fn format_due_pill(iso_due: &str, now: DateTime<Local>) -> String {
    let parsed_date = NaiveDateTime::parse_from_str(iso_due, "%Y-%m-%dT%H:%M:%S")
        .map(|dt| (dt.date(), Some(dt.time())))
        .or_else(|_| NaiveDate::parse_from_str(iso_due, "%Y-%m-%d").map(|d| (d, None)))
        .or_else(|_| {
            DateTime::parse_from_rfc3339(iso_due).map(|dt| {
                let l = dt.with_timezone(&Local);
                (l.date_naive(), Some(l.time()))
            })
        });

    let Ok((date, time)) = parsed_date else {
        return iso_due.to_string();
    };

    let today = now.date_naive();
    let delta = (date - today).num_days();
    let date_label = date.format("%a %b %d").to_string();
    let time_suffix = match time {
        Some(t) if t != NaiveTime::from_hms_opt(23, 59, 59).unwrap() => {
            format!(" {}", t.format("%H:%M"))
        }
        _ => String::new(),
    };

    match delta {
        0 => format!("Today{time_suffix}"),
        1 => format!("Tomorrow{time_suffix}"),
        -1 => format!("Yesterday{time_suffix}"),
        d if d > 1 => format!("{date_label}{time_suffix} · in {d}d"),
        d => format!("{date_label}{time_suffix} · {}d ago", -d),
    }
}

/// Validate a numeric task ID or UUID and return the canonical string form
/// (positive decimal integer or canonical hyphenated lowercase UUID).
pub fn validate_task_identifier(raw: &str) -> Result<String, TaskwarriorError> {
    let trimmed = raw.trim().trim_start_matches('#');
    if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
        let id: u64 = trimmed
            .parse()
            .map_err(|_| TaskwarriorError::InvalidIdentifier {
                raw: raw.to_string(),
            })?;
        if id > 0 {
            return Ok(id.to_string());
        }
    }
    if let Ok(uuid) = Uuid::parse_str(trimmed) {
        return Ok(uuid.hyphenated().to_string());
    }
    Err(TaskwarriorError::InvalidIdentifier {
        raw: raw.to_string(),
    })
}

/// First eight characters of a UUID or batch id for display, safe on any UTF-8 input
/// (history and exports are read from files, so ids are not guaranteed to be ASCII).
pub fn short_id(id: &str) -> &str {
    id.char_indices().nth(8).map_or(id, |(end, _)| &id[..end])
}
