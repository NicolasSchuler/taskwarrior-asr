//! Native Taskwarrior exports and mutation receipts.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::TwTask;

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
    /// Whether the task carries attributes besides those taskvoice reads for itself, such as
    /// a hook's or bugwarrior's (whose issue links `TwTask` reads only to pass them on).
    pub fn has_extra_fields(&self) -> bool {
        !self.extra.is_empty() || self.task.has_issue_fields()
    }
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
