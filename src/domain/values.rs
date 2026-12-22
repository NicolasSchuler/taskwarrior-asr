//! Canonical forms of the values a task change carries: task identifiers, project names, tags,
//! free text and dates. Pure rules shared by planning, the model reply validator, the command
//! line, MCP and the Taskwarrior adapter; a value that cannot be used is an [`InputError`].
use chrono::{DateTime, Local, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use std::borrow::Cow;
use std::iter::Peekable;
use std::str::Chars;
use thiserror::Error;
use uuid::Uuid;

/// A value or change that cannot become a Taskwarrior write. Raised before anything is written.
/// The messages are the ones users have always seen; the Taskwarrior adapter wraps this as
/// `InputError::Input` without changing them.
#[derive(Debug, Error)]
pub enum InputError {
    /// A due or wait value is not one of the accepted forms, or names a local time skipped by a
    /// daylight-saving change.
    #[error("invalid due/wait date `{raw}`: expected YYYY-MM-DD or YYYY-MM-DDTHH:MM:SS")]
    InvalidDue { raw: String },

    #[error("invalid task identifier `{raw}`: expected a positive task ID or UUID")]
    InvalidIdentifier { raw: String },

    /// A project, tag or status argument is empty after sanitizing or not an accepted value;
    /// `field` names the parameter (`project`, `tag`, `status`, `tags`, `add_tags`, ...).
    #[error("invalid filter `{field}` value `{raw}`")]
    InvalidFilter { field: &'static str, raw: String },

    /// An update or annotation would change nothing (no field set, or empty annotation text).
    #[error("no update fields supplied for task `{id}`")]
    NoOpUpdate { id: String },

    #[error("a todo or finding needs a non-empty description")]
    EmptyDescription,

    #[error("task descriptions and annotations cannot contain a NUL character")]
    InvalidText,
}

impl InputError {
    /// This error without the value that was rejected (which may be task text): for logs such
    /// as the hotkey worker's `worker.log`, which must never contain task text.
    pub fn log_summary(&self) -> String {
        match self {
            Self::InvalidDue { .. } => "invalid due/wait date".to_owned(),
            Self::InvalidIdentifier { .. } => "invalid task identifier".to_owned(),
            Self::InvalidFilter { field, .. } => format!("invalid filter `{field}` value"),
            Self::NoOpUpdate { .. } => "no update fields supplied".to_owned(),
            // Fixed text only.
            Self::EmptyDescription | Self::InvalidText => self.to_string(),
        }
    }
}

/// A Unicode control that reorders the text around it when shown (the bidirectional embeddings,
/// overrides, isolates and marks, `General_Category=Cf`): text from a model or a task can use
/// them to make a list on screen read differently from what it holds.
pub(crate) fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// The line and paragraph separators (U+2028, U+2029): line breaks that are not control
/// characters.
fn is_line_separator(c: char) -> bool {
    matches!(c, '\u{2028}' | '\u{2029}')
}

/// Make free text (a description or an annotation) safe to store in Taskwarrior, which writes
/// most control characters into `task export` unescaped and so makes the export invalid JSON,
/// and safe to show.
///
/// - A run of whitespace that contains a line break (also U+2028 or U+2029), tab or other
///   whitespace control character becomes one space (none at the start or end).
/// - ANSI escape sequences are removed whole, in their 7-bit (`ESC [`, `ESC ]`, ...) and 8-bit
///   (C1) forms: CSI sequences such as colours and cursor keys, OSC/DCS/SOS/PM/APC strings up to
///   their terminator, SS2/SS3 and character-set selections. A lone `ESC` is dropped by itself.
/// - Any other control character (C0, DEL, C1) is dropped, and so are the controls that reorder
///   text ([`is_bidi_control`]), which would make a list read differently from what it holds.
///
/// Printable text, including emoji with their joiners and variation selectors and combining
/// marks, is returned unchanged, and so is text with none of these characters (without
/// allocating). Searches clean what they compare the same way, so a task stored with such
/// characters is still found. NUL is dropped like any other control character; planning rejects
/// it before this runs.
pub fn clean_task_text(raw: &str) -> Cow<'_, str> {
    if !raw
        .chars()
        .any(|c| c.is_control() || is_bidi_control(c) || is_line_separator(c))
    {
        return Cow::Borrowed(raw);
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    let mut pending_space = false;
    while let Some(c) = chars.next() {
        if is_bidi_control(c) {
            continue;
        }
        if c.is_control() || is_line_separator(c) {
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
pub(crate) fn skip_escape_sequence(chars: &mut Peekable<Chars<'_>>) {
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
pub(crate) fn skip_csi(chars: &mut Peekable<Chars<'_>>) {
    while chars
        .next_if(|c| ('\u{20}'..='\u{3f}').contains(c))
        .is_some()
    {}
    chars.next_if(|c| ('\u{40}'..='\u{7e}').contains(c));
}

/// After an OSC, DCS, SOS, PM or APC introducer: everything up to BEL or the string terminator
/// (`ESC \` or U+009C), or to the end of the text when it is unterminated.
pub(crate) fn skip_string(chars: &mut Peekable<Chars<'_>>) {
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
pub fn normalize_due(raw: &str, default_due_time: &str) -> Result<String, InputError> {
    normalize_due_in_tz(raw, default_due_time, &Local)
}

pub fn normalize_due_in_tz<Tz: TimeZone>(
    raw: &str,
    default_due_time: &str,
    tz: &Tz,
) -> Result<String, InputError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(InputError::InvalidDue { raw: raw.into() });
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

    Err(InputError::InvalidDue {
        raw: raw.to_string(),
    })
}

fn format_local_naive_dt<Tz: TimeZone>(
    dt: NaiveDateTime,
    raw: &str,
    tz: &Tz,
) -> Result<String, InputError> {
    match tz.from_local_datetime(&dt) {
        LocalResult::Single(_) => Ok(dt.format("%Y-%m-%dT%H:%M:%S").to_string()),
        LocalResult::Ambiguous(earliest, _) => Ok(earliest
            .with_timezone(&Utc)
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()),
        LocalResult::None => Err(InputError::InvalidDue {
            raw: format!("{raw} (nonexistent local DST transition time)"),
        }),
    }
}

/// `behavior.default_due_time` is validated when the config is loaded; the fallback only covers
/// callers that pass a time of their own.
fn parse_default_time(raw: &str) -> NaiveTime {
    parse_time_of_day(raw).unwrap_or_else(|| NaiveTime::from_hms_opt(23, 59, 59).unwrap())
}

/// Validate a numeric task ID or UUID and return the canonical string form
/// (positive decimal integer or canonical hyphenated lowercase UUID).
pub fn validate_task_identifier(raw: &str) -> Result<String, InputError> {
    let trimmed = raw.trim().trim_start_matches('#');
    if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
        let id: u64 = trimmed.parse().map_err(|_| InputError::InvalidIdentifier {
            raw: raw.to_string(),
        })?;
        if id > 0 {
            return Ok(id.to_string());
        }
    }
    if let Ok(uuid) = Uuid::parse_str(trimmed) {
        return Ok(uuid.hyphenated().to_string());
    }
    Err(InputError::InvalidIdentifier {
        raw: raw.to_string(),
    })
}

/// A time of day written `HH:MM` or `HH:MM:SS` (24-hour clock), as `behavior.default_due_time`.
pub fn parse_time_of_day(raw: &str) -> Option<NaiveTime> {
    let trimmed = raw.trim();
    NaiveTime::parse_from_str(trimmed, "%H:%M:%S")
        .or_else(|_| NaiveTime::parse_from_str(trimmed, "%H:%M"))
        .ok()
}
