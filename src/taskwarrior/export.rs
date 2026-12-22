//! Native Taskwarrior exports and mutation receipts.
use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

/// Receipt returned from single-task mutations (`complete`, `update`, `start`, `stop`, `snooze`,
/// `delete`); serialized in MCP tool results.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg(test)]
pub struct TaskActionReceipt {
    pub uuid: String,
    pub id: Option<u64>,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TwAnnotation {
    #[serde(default)]
    pub entry: Option<String>,
    pub description: String,
}

fn deserialize_depends<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum DependsField {
        List(Vec<String>),
        Csv(String),
        Null,
    }
    match Option::<DependsField>::deserialize(deserializer)? {
        Some(DependsField::List(v)) => Ok(v),
        Some(DependsField::Csv(s)) => Ok(s
            .split(',')
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .map(ToString::to_string)
            .collect()),
        Some(DependsField::Null) | None => Ok(Vec::new()),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TwTask {
    #[serde(default)]
    pub id: Option<u64>,
    pub uuid: String,
    pub description: String,
    pub status: String,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub due: Option<String>,
    #[serde(default)]
    pub wait: Option<String>,
    #[serde(default)]
    pub scheduled: Option<String>,
    #[serde(default)]
    pub start: Option<String>,
    #[serde(default)]
    pub entry: Option<String>,
    #[serde(default)]
    pub end: Option<String>,
    #[serde(default)]
    pub modified: Option<String>,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_depends")]
    pub depends: Vec<String>,
    #[serde(default)]
    pub annotations: Vec<TwAnnotation>,
    #[serde(default)]
    pub urgency: Option<f64>,
}

/// Preserve the public TwTask wire shape while detecting additional native
/// attributes before deleting a task. Values of custom attributes are discarded
/// rather than copied to the journal.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct ExportedTask {
    #[serde(flatten)]
    pub task: TwTask,
    #[serde(flatten)]
    extra: std::collections::BTreeMap<String, serde::de::IgnoredAny>,
}

impl ExportedTask {
    pub fn has_extra_fields(&self) -> bool {
        !self.extra.is_empty()
    }
}

impl TwTask {
    pub fn due_iso(&self) -> Option<String> {
        self.due.as_deref().map(tw_timestamp_to_local_iso)
    }

    pub fn wait_iso(&self) -> Option<String> {
        self.wait.as_deref().map(tw_timestamp_to_local_iso)
    }

    pub fn start_iso(&self) -> Option<String> {
        self.start.as_deref().map(tw_timestamp_to_local_iso)
    }

    pub fn entry_iso(&self) -> Option<String> {
        self.entry.as_deref().map(tw_timestamp_to_local_iso)
    }

    pub fn end_iso(&self) -> Option<String> {
        self.end.as_deref().map(tw_timestamp_to_local_iso)
    }

    /// When the task was completed, as Taskwarrior's UTC timestamp (`20261210T093000Z`), which
    /// sorts chronologically as text: `end`, or `entry` for a task without one.
    pub fn completed_at(&self) -> &str {
        self.end.as_deref().or(self.entry.as_deref()).unwrap_or("")
    }

    pub fn is_active(&self) -> bool {
        self.start.is_some()
    }

    /// Returns true if the task has a `wait` timestamp in the future relative to UTC now.
    pub fn is_waiting_now(&self) -> bool {
        self.is_waiting_at(Utc::now())
    }

    pub(crate) fn is_waiting_at(&self, now: DateTime<Utc>) -> bool {
        let Some(raw) = self.wait.as_deref() else {
            return false;
        };
        parse_tw_utc(raw).is_some_and(|dt| dt > now)
    }

    /// Returns true if the task has a `due` timestamp before UTC now.
    pub fn is_overdue(&self) -> bool {
        self.is_overdue_at(Utc::now())
    }

    pub(crate) fn is_overdue_at(&self, now: DateTime<Utc>) -> bool {
        let Some(raw) = self.due.as_deref() else {
            return false;
        };
        parse_tw_utc(raw).is_some_and(|dt| dt < now)
    }

    /// Days elapsed since `modified` (or `entry` if never modified).
    pub fn untouched_days(&self, now: DateTime<Utc>) -> Option<i64> {
        let raw = self.modified.as_deref().or(self.entry.as_deref())?;
        let dt = parse_tw_utc(raw)?;
        Some((now - dt).num_days().max(0))
    }

    /// Days elapsed since `entry`.
    pub fn age_days(&self, now: DateTime<Utc>) -> Option<i64> {
        let raw = self.entry.as_deref()?;
        let dt = parse_tw_utc(raw)?;
        Some((now - dt).num_days().max(0))
    }
}

/// Taskwarrior's compact UTC timestamp format (`20261211T225959Z`), as stored and exported.
pub const TW_UTC_FORMAT: &str = "%Y%m%dT%H%M%SZ";

pub fn parse_tw_utc(raw: &str) -> Option<DateTime<Utc>> {
    NaiveDateTime::parse_from_str(raw.trim(), TW_UTC_FORMAT)
        .ok()
        .map(|naive| Utc.from_utc_datetime(&naive))
}

/// Convert Taskwarrior compact UTC timestamp (`20261211T225959Z`) to local ISO `YYYY-MM-DDTHH:MM:SS`.
pub fn tw_timestamp_to_local_iso(raw: &str) -> String {
    if let Some(dt_utc) = parse_tw_utc(raw) {
        return dt_utc
            .with_timezone(&Local)
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
    }
    raw.to_string()
}

/// Parse `task export` output. Taskwarrior escapes only some control characters inside JSON
/// strings (`\n` and `\t`, but not ESC or BEL), so a task saved with such a character would make
/// every export invalid JSON and lock the user out of every read command. Those raw characters
/// are escaped as `\u00XX` first, so they come back as the characters themselves.
pub(crate) fn parse_export_json<T: serde::de::DeserializeOwned>(
    json: &str,
) -> serde_json::Result<T> {
    serde_json::from_str(&escape_raw_controls(json))
}

/// `json` with every raw byte below 0x20 inside a string literal replaced by its `\u00XX`
/// escape. Bytes outside strings (the whitespace between values) and all UTF-8 text are left as
/// they are; text without such bytes is returned without copying.
fn escape_raw_controls(json: &str) -> std::borrow::Cow<'_, str> {
    use std::fmt::Write as _;
    let mut out: Option<String> = None;
    let mut copied = 0;
    let mut in_string = false;
    let mut escaped = false;
    for (index, byte) in json.bytes().enumerate() {
        if !in_string {
            in_string = byte == b'"';
            continue;
        }
        if escaped {
            escaped = false;
            continue;
        }
        match byte {
            b'\\' => escaped = true,
            b'"' => in_string = false,
            0x00..=0x1f => {
                // Every byte below 0x80 is a whole character, so both slices end on a boundary.
                let text = out.get_or_insert_with(|| String::with_capacity(json.len() + 16));
                text.push_str(&json[copied..index]);
                let _ = write!(text, "\\u{byte:04x}");
                copied = index + 1;
            }
            _ => {}
        }
    }
    match out {
        None => std::borrow::Cow::Borrowed(json),
        Some(mut text) => {
            text.push_str(&json[copied..]);
            std::borrow::Cow::Owned(text)
        }
    }
}

/// Parse created/logged task ID and UUID from Taskwarrior output (supporting TW 2.x and 3.x).
pub fn parse_mutation_receipt(stdout: &str, stderr: &str) -> (Option<u64>, Option<String>) {
    let mut id = None;
    let mut uuid = None;

    for line in stdout.lines().chain(stderr.lines()) {
        let trimmed = line.trim();
        for prefix in ["Created task ", "Logged task "] {
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                let token = rest.trim_end_matches('.').trim();
                if let Ok(parsed_id) = token.parse::<u64>() {
                    id = Some(parsed_id);
                } else if let Ok(parsed_uuid) = Uuid::parse_str(token) {
                    uuid = Some(parsed_uuid.hyphenated().to_string());
                }
            }
        }
    }

    (id, uuid)
}

/// Cross-project task counts returned by `TaskwarriorClient::project_summaries`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectSummaryRow {
    pub project: String,
    pub open: usize,
    pub active: usize,
    pub overdue: usize,
    pub waiting: usize,
    pub stale: usize,
}
