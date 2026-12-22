//! Canonicalize task identifiers, project names, tags, free text and dates.
use super::TaskwarriorError;
use chrono::{DateTime, Local, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use std::borrow::Cow;
use std::iter::Peekable;
use std::str::Chars;
use uuid::Uuid;

/// Make free text (a description or an annotation) safe to store in Taskwarrior, which writes
/// most control characters into `task export` unescaped and so makes the export invalid JSON.
///
/// - A run of whitespace that contains a line break, tab or other whitespace control character
///   becomes one space (none at the start or end).
/// - ANSI escape sequences are removed whole, in their 7-bit (`ESC [`, `ESC ]`, ...) and 8-bit
///   (C1) forms: CSI sequences such as colours and cursor keys, OSC/DCS/SOS/PM/APC strings up to
///   their terminator, SS2/SS3 and character-set selections. A lone `ESC` is dropped by itself.
/// - Any other control character (C0, DEL, C1) is dropped.
///
/// Printable text, including emoji and combining marks, is returned unchanged, and so is text
/// with no control characters at all (without allocating). NUL is dropped like any other control
/// character; planning rejects it before this runs.
pub fn clean_task_text(raw: &str) -> Cow<'_, str> {
    if !raw.chars().any(char::is_control) {
        return Cow::Borrowed(raw);
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    let mut pending_space = false;
    while let Some(c) = chars.next() {
        if c.is_control() {
            match c {
                '\u{1b}' => skip_escape_sequence(&mut chars),
                '\u{9b}' => skip_csi(&mut chars),
                '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => skip_string(&mut chars),
                c if c.is_whitespace() => {
                    out.truncate(out.trim_end().len());
                    pending_space = !out.is_empty();
                }
                _ => {}
            }
            continue;
        }
        if pending_space {
            if c.is_whitespace() {
                continue;
            }
            out.push(' ');
            pending_space = false;
        }
        out.push(c);
    }
    Cow::Owned(out)
}

/// After `ESC`: skip the rest of the sequence it starts, if it is one.
fn skip_escape_sequence(chars: &mut Peekable<Chars<'_>>) {
    match chars.peek() {
        Some('[') => {
            chars.next();
            skip_csi(chars);
        }
        Some(']' | 'P' | 'X' | '^' | '_') => {
            chars.next();
            skip_string(chars);
        }
        // SS2 / SS3 (application-mode cursor keys such as `ESC O A`) take one more character.
        Some('N' | 'O') => {
            chars.next();
            chars.next_if(|c| ('\u{20}'..='\u{7e}').contains(c));
        }
        // nF sequences such as a character-set selection (`ESC ( B`).
        Some('\u{21}'..='\u{2f}') => {
            while chars
                .next_if(|c| ('\u{20}'..='\u{2f}').contains(c))
                .is_some()
            {}
            chars.next_if(|c| ('\u{30}'..='\u{7e}').contains(c));
        }
        // Anything else (an Esc key press followed by typing): drop only the ESC.
        _ => {}
    }
}

/// After the CSI introducer: parameter and intermediate bytes, then one final byte. Stops early
/// at anything else, so a malformed sequence cannot swallow the text after it.
fn skip_csi(chars: &mut Peekable<Chars<'_>>) {
    while chars
        .next_if(|c| ('\u{20}'..='\u{3f}').contains(c))
        .is_some()
    {}
    chars.next_if(|c| ('\u{40}'..='\u{7e}').contains(c));
}

/// After an OSC, DCS, SOS, PM or APC introducer: everything up to BEL or the string terminator
/// (`ESC \` or U+009C), or to the end of the text when it is unterminated.
fn skip_string(chars: &mut Peekable<Chars<'_>>) {
    while let Some(c) = chars.next() {
        match c {
            '\u{07}' | '\u{9c}' => return,
            '\u{1b}' => {
                chars.next_if_eq(&'\\');
                return;
            }
            _ => {}
        }
    }
}

/// Unified default local wall-clock time applied to date-only `wait:` values across CLI, LLM,
/// `$EDITOR`, and MCP paths.
pub const DEFAULT_WAIT_TIME: &str = "09:00:00";

/// Sanitize a project name for safe Taskwarrior CLI use.
///
/// Keeps Unicode letters and digits (`Büro`, `研究`) plus `.` and `_`, collapses runs of `-`, `/`
/// and whitespace into one `-`, and drops everything else (ANSI escape sequences whole, see
/// [`clean_task_text`]), so the result is always a single `project:<value>` argument with no
/// whitespace or Taskwarrior operator characters.
pub fn sanitize_project(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in clean_task_text(raw).trim().chars() {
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
/// `+`/`#`, ANSI escape sequences removed whole), so the result is always a single `+tag`
/// argument with no whitespace or operators.
pub fn sanitize_tag(raw: &str) -> Option<String> {
    let cleaned = clean_task_text(raw);
    let stripped = cleaned.trim().trim_start_matches(['+', '#']);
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
