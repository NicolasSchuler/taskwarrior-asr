//! Everything taskvoice does to Taskwarrior: building and running `task` commands, parsing
//! exports, committing structured items, and the undo journal (`history.jsonl`).
//!
//! Invariants:
//! - All Taskwarrior access goes through [`TaskwarriorClient`]; no other module spawns `task`.
//!   Its base command (see [`TaskwarriorClient`]) carries the overrides that keep every call
//!   non-interactive and independent of the user's active context.
//! - Every value from a transcript, the LLM, an editor draft or an MCP client reaches `task` only
//!   after validation: identifiers through [`validate_task_identifier`], projects and tags through
//!   [`sanitize_project`] / [`sanitize_tag`], dates through [`normalize_due`], and free text after
//!   a `--` separator, so it cannot become a filter, modifier or command.
//! - Every mutation is recorded in `history.jsonl` in the state directory as one [`UndoBatch`]
//!   per line, under the `history.lock` `flock`. Only this module reads or writes that file.
//!   Deletion is never expressible by parsed input: [`ItemKind`] has no delete variant, and
//!   [`DirectChange::Delete`] is constructed only by code.
//!
//! This module does not decide what to commit, resolve the repository context, or save failed
//! captures; see [`crate::capture_commit`] and [`crate::context`].

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::config::{ensure_private_dir, open_private_append, write_private_file_atomic};

/// Unified default local wall-clock time applied to date-only `wait:` values across CLI, LLM,
/// `$EDITOR`, and MCP paths.
pub const DEFAULT_WAIT_TIME: &str = "09:00:00";

/// Default deadline for a single `task` invocation. Generous so slow hooks or a sync on a
/// network filesystem still finish, but bounded so a hung hook cannot freeze the CLI, the
/// hotkey worker or the MCP server forever.
pub const DEFAULT_TASK_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Error)]
pub enum TaskwarriorError {
    /// Spawning `bin` failed with `ErrorKind::NotFound`: no such executable (see
    /// [`resolve_task_bin`]).
    #[error("taskwarrior binary `{bin}` not found: {error}")]
    NotFound { bin: PathBuf, error: std::io::Error },

    /// Spawning or reading from `bin` failed for another reason (permissions, a pipe error).
    #[error("failed to run taskwarrior binary `{bin}`: {error}")]
    Spawn { bin: PathBuf, error: std::io::Error },

    /// The call ran past [`TaskwarriorClient::timeout`] and the process was killed. Whether a
    /// mutation took effect is unknown.
    #[error(
        "taskwarrior binary `{bin}` did not finish within {}s and was stopped",
        .timeout.as_secs_f64()
    )]
    TimedOut { bin: PathBuf, timeout: Duration },

    /// `task` exited unsuccessfully, or a task looked up by ID or UUID does not exist (`code` 1
    /// with a "not found" message).
    #[error("taskwarrior command failed (exit {code:?}): {stderr}")]
    CommandFailed { code: Option<i32>, stderr: String },

    /// A due or wait value is not one of the accepted forms, or names a local time skipped by a
    /// daylight-saving change. Raised before anything is written.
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

    #[error(
        "partial batch failure after committing {} item(s): {reason}",
        .committed_batch.items.len()
    )]
    /// An item of a batch failed after earlier items were committed. Items are committed in
    /// order and the batch stops at the first failure, so `remaining` (the failed item and every
    /// one after it) has not touched Taskwarrior.
    PartialBatch {
        /// The items that reached Taskwarrior before the failure, as recorded in undo history
        /// (unless `history_warning` says that write failed).
        committed_batch: Box<UndoBatch>,
        remaining: Vec<StructuredItem>,
        history_warning: Option<String>,
        /// The failing item's error.
        reason: String,
    },

    #[error(
        "undo stopped before every item was reverted: {reason}{}",
        format_history_warnings(.history_warnings)
    )]
    /// Reverting at least one item of the batch failed. The items that were reverted are removed
    /// from the batch in `history.jsonl`, so the next `undo` retries only the rest.
    UndoIncomplete {
        /// The first revert error.
        reason: String,
        /// Problems with `history.jsonl` noticed while undoing (see `UndoBatchReport`).
        history_warnings: Vec<String>,
    },

    /// `task export` printed something that is not a JSON array of tasks. Also raised by
    /// `serde_json` failures while serializing an undo batch.
    #[error("failed to parse taskwarrior export JSON: {0}")]
    ParseExport(#[from] serde_json::Error),

    /// Reading, locking or writing `history.jsonl` / `history.lock` failed.
    #[error("I/O error accessing taskvoice history: {0}")]
    Io(#[from] std::io::Error),
}

/// What a structured item does. Parsed from LLM output, `$EDITOR` drafts, MCP input and
/// `failed/*.items.json`, and serialized in lowercase (`"todo"`, `"finding"`, ...). `"done"` is
/// accepted as an alias of `complete`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemKind {
    /// A new pending task (`task add`).
    Todo,
    /// A note logged as an already completed task carrying the finding tag (`task log`).
    Finding,
    /// Mark the `target` task done, adding `description` as an annotation when non-empty.
    #[serde(alias = "done")]
    Complete,
    /// Modify the `target` task's description, project, due, wait, priority or add tags.
    Update,
    /// Add `description` as an annotation to the `target` task.
    Annotate,
    /// Start the `target` task (`task start`).
    Start,
    /// Stop the `target` task (`task stop`).
    Stop,
}

/// What one undo-history item did: every [`ItemKind`] plus the direct actions that the
/// `today` / `triage` views and the MCP tools record (`Delete`, `Snooze`).
///
/// LLM output, `$EDITOR` drafts and MCP input are only ever parsed into `ItemKind`, which has no
/// delete or snooze variant, so none of those sources can express a deletion. This type is only
/// read back from `history.jsonl`; its serialized names match `ItemKind`'s, so history lines
/// written before it existed still parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommittedKind {
    Todo,
    Finding,
    #[serde(alias = "done")]
    Complete,
    Update,
    Annotate,
    Start,
    Stop,
    Delete,
    Snooze,
}

impl From<ItemKind> for CommittedKind {
    fn from(kind: ItemKind) -> Self {
        match kind {
            ItemKind::Todo => Self::Todo,
            ItemKind::Finding => Self::Finding,
            ItemKind::Complete => Self::Complete,
            ItemKind::Update => Self::Update,
            ItemKind::Annotate => Self::Annotate,
            ItemKind::Start => Self::Start,
            ItemKind::Stop => Self::Stop,
        }
    }
}

/// A change to one existing task applied directly by the `today` / `triage` views or an MCP
/// tool, recorded in undo history by [`TaskwarriorClient::apply_recorded_change`]. Kept apart
/// from `StructuredItem` so that a deletion can only come from code, never from parsed input.
#[derive(Debug, Clone)]
pub enum DirectChange {
    /// Field changes and an optional annotation; undo restores the prior fields and removes the
    /// annotation.
    Update(TaskUpdate),
    /// Hide the task until `wait` (`YYYY-MM-DD` or ISO datetime); undo restores the prior `wait`
    /// or clears it.
    Snooze { wait: String },
    /// Delete the task; undo returns it to pending.
    Delete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Priority {
    H,
    M,
    L,
}

impl Priority {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::H => "H",
            Self::M => "M",
            Self::L => "L",
        }
    }

    pub fn parse_loose(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "H" | "HIGH" => Some(Self::H),
            "M" | "MED" | "MEDIUM" => Some(Self::M),
            "L" | "LOW" => Some(Self::L),
            _ => None,
        }
    }
}

/// One proposed change: from the LLM, the `$EDITOR` draft, a direct CLI command, an MCP tool,
/// or a `failed/*.items.json` file being retried.
///
/// The same serde shape is the LLM's output format, the editor draft format and the
/// `.items.json` format, so field names and the lowercase kind names must not change; new fields
/// need `#[serde(default)]` so older files and drafts still parse.
///
/// Project semantics:
/// - `project: None` → inherit the active repository project (`CommitOptions::default_project`).
/// - `project: Some("")` → explicitly global (no project), e.g. a personal task captured inside
///   a repository.
/// - `project: Some("name")` → explicit project override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredItem {
    pub kind: ItemKind,
    /// The task text for `Todo` / `Finding`, the annotation for `Annotate` / `Complete`, the new
    /// description for `Update` (empty keeps it). Ignored by `Start` / `Stop`.
    #[serde(default)]
    pub description: String,
    /// Numeric ID or UUID of the existing task that `Complete`, `Update`, `Annotate`, `Start` or
    /// `Stop` acts on; required for those kinds and ignored for `Todo` / `Finding`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// `YYYY-MM-DD` (gets `behavior.default_due_time`) or a local / RFC 3339 datetime; see
    /// [`normalize_due`]. Used by `Todo` and `Update`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
    /// Taskwarrior `wait:`, which hides the task until then. Same forms as `due`; a date-only
    /// value gets [`DEFAULT_WAIT_TIME`]. Used by `Todo` and `Update`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// How a batch of [`StructuredItem`]s is turned into `task` commands, beyond the items
/// themselves. Built for captures by `CommitOptions::for_capture` in [`crate::capture_commit`].
#[derive(Debug, Clone)]
pub struct CommitOptions {
    /// Project for items whose `project` is `None`.
    pub default_project: Option<String>,
    /// Tags added to every new todo and finding (the repository's `default_tags`).
    pub default_tags: Vec<String>,
    /// Local time of day for date-only `due` values (`behavior.default_due_time`).
    pub default_due_time: String,
    /// Tag added to every finding.
    pub finding_tag: String,
    /// Optional raw transcript to attach as a Taskwarrior annotation when it differs
    /// from the compressed description.
    pub raw_transcript: Option<String>,
    /// Optional custom provenance annotation attached to created todos/findings
    /// (e.g. `meeting: Weekly Sync (2026-12-06_weekly-sync.md)`).
    pub source_annotation: Option<String>,
    /// Optional `branch@short-sha` attached to logged findings (`git: <ref>`).
    pub git_ref: Option<String>,
    /// Optional extra tag (e.g. `inbox`) applied to unreviewed captures when configured.
    pub extra_tag: Option<String>,
}

impl Default for CommitOptions {
    fn default() -> Self {
        Self {
            default_project: None,
            default_tags: Vec::new(),
            default_due_time: "23:59:59".to_string(),
            finding_tag: "finding".to_string(),
            raw_transcript: None,
            source_annotation: None,
            git_ref: None,
            extra_tag: None,
        }
    }
}

/// A task's fields just before taskvoice changed it (`Complete`, `Update`, `Start`, `Stop`,
/// `Snooze`, `Delete`), stored in the [`CommittedItem`] so `undo` can restore them. Part of the
/// `history.jsonl` format: `description` is required; every other field defaults when absent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PriorTaskState {
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Local `YYYY-MM-DDTHH:MM:SS`, converted from Taskwarrior's UTC export; the form undo passes
    /// back to `task modify`. Same for `wait`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<String>,
    /// Taskwarrior's priority value as exported (`H`, `M`, `L`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// The task was started (had `start`); undo of `Complete` / `Delete` restarts it, and undo
    /// of `Start` / `Stop` does nothing when the state did not change.
    #[serde(default)]
    pub was_active: bool,
}

impl From<&TwTask> for PriorTaskState {
    fn from(t: &TwTask) -> Self {
        Self {
            description: t.description.clone(),
            project: t.project.clone(),
            due: t.due_iso(),
            wait: t.wait_iso(),
            priority: t.priority.clone(),
            tags: t.tags.clone(),
            was_active: t.is_active(),
        }
    }
}

/// One change that reached Taskwarrior: an element of [`UndoBatch::items`] in `history.jsonl`,
/// and the receipt printed (or returned as JSON) after a commit.
///
/// Compatibility: `kind`, `description` and `tags` are required when reading; `id`, `uuid`,
/// `project`, `due` and `priority` may be `null` or absent; fields added later (`wait`,
/// `annotation`, `warning`, `prior_state`) carry `#[serde(default)]` and are omitted when empty.
/// A history line that does not parse is skipped by `undo` (and reported), so new fields must
/// keep a default.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommittedItem {
    pub kind: CommittedKind,
    /// Working ID at commit time, for display only: IDs shift, undo uses `uuid`.
    pub id: Option<u64>,
    /// The task's UUID; `None` when Taskwarrior did not report one, which makes the item
    /// impossible to revert.
    pub uuid: Option<String>,
    /// The new task's text for todos and findings; the target task's (resulting) description
    /// for changes to an existing task.
    pub description: String,
    /// For todos and findings, the project applied; for `Update`, the project requested; for
    /// `Delete`, the deleted task's project. `None` otherwise.
    pub project: Option<String>,
    /// For todos, the normalized due date applied; for updates, the value requested.
    pub due: Option<String>,
    /// Like `due`; for `Snooze`, the normalized wait date applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<String>,
    pub priority: Option<Priority>,
    /// For todos and findings, every tag applied (finding, default, inbox and item tags); for
    /// updates, the tags added.
    pub tags: Vec<String>,
    /// The annotation undo removes for `Complete`, `Annotate` and `Update`. For todos and
    /// findings, the first annotation attached (transcript or source), for display; undo deletes
    /// those tasks instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotation: Option<String>,
    /// Something that went wrong after the change itself succeeded (an annotation, ID lookup or
    /// history write failed), shown with the receipt. Not used by undo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// The target task's fields before the change, for undo; set for changes to existing tasks
    /// and absent on lines written before it was recorded (those are not reverted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_state: Option<PriorTaskState>,
}

/// One line of `history.jsonl`: everything one commit (or one direct change) did, which
/// `taskvoice undo` reverts as a unit, newest batch first.
///
/// The file is append-only JSON Lines (`fsync`ed per append), written under `history.lock`, and
/// trimmed to the newest `MAX_HISTORY_LINES` (2000) lines. Lines that do not parse are kept on rewrite
/// and skipped (with a warning) by `undo`. Compatibility rules are those of [`CommittedItem`];
/// `source` was added later and defaults to `None`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UndoBatch {
    /// Random UUID identifying the batch within the file.
    pub batch_id: String,
    /// When the batch was committed (UTC).
    pub timestamp: DateTime<Utc>,
    /// Label of what committed it, shown by `undo`: a capture flow such as `voice`, `text`,
    /// `toggle` or `retry`, or a direct action such as `today snooze`. `None` when unlabelled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The batch's default project (`CommitOptions::default_project`), not necessarily every
    /// item's project.
    pub project: Option<String>,
    /// The finding tag in effect when the batch was committed.
    pub finding_tag: String,
    /// In commit order; undo reverts them in reverse.
    pub items: Vec<CommittedItem>,
}

/// Changes to an existing task. `None` leaves a field alone. For `project`, `due` and `wait`,
/// `Some("")` clears the field; `priority: Some(None)` clears the priority. A blank
/// `description` or `annotate` counts as unset.
#[derive(Debug, Clone, Default)]
pub struct TaskUpdate {
    pub description: Option<String>,
    pub project: Option<String>,
    pub due: Option<String>,
    pub wait: Option<String>,
    pub priority: Option<Option<Priority>>,
    pub add_tags: Vec<String>,
    pub remove_tags: Vec<String>,
    /// Annotation added after the modification; its failure is a warning on the receipt.
    pub annotate: Option<String>,
}

impl TaskUpdate {
    pub fn is_empty(&self) -> bool {
        self.description
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
            && self.project.is_none()
            && self.due.is_none()
            && self.wait.is_none()
            && self.priority.is_none()
            && self.add_tags.is_empty()
            && self.remove_tags.is_empty()
            && self.annotate.as_deref().is_none_or(|s| s.trim().is_empty())
    }
}

/// Receipt returned from single-task mutations (`complete`, `update`, `start`, `stop`, `snooze`,
/// `delete`); serialized in MCP tool results.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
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
        let Some(raw) = self.wait.as_deref() else {
            return false;
        };
        parse_tw_utc(raw).is_some_and(|dt| dt > Utc::now())
    }

    /// Returns true if the task has a `due` timestamp before UTC now.
    pub fn is_overdue(&self) -> bool {
        let Some(raw) = self.due.as_deref() else {
            return false;
        };
        parse_tw_utc(raw).is_some_and(|dt| dt < Utc::now())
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
        "blocked",
        "blocking",
        "child",
        "completed",
        "deleted",
        "due",
        "latest",
        "month",
        "nocal",
        "overdue",
        "parent",
        "pending",
        "priority",
        "project",
        "quarter",
        "ready",
        "scheduled",
        "tagged",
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

/// Constructed Taskwarrior CLI arguments and resolved metadata for a single item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltItemCommand {
    pub args: Vec<String>,
    pub project: Option<String>,
    pub due: Option<String>,
    pub wait: Option<String>,
    pub priority: Option<Priority>,
    pub tags: Vec<String>,
}

/// Resolve the effective project for `item`:
/// - `Some("")` means explicit Global (no project)
/// - `Some(name)` sanitizes `name`, falling back to `opts.default_project` if unsanitizable
/// - `None` inherits `opts.default_project`
pub fn resolve_item_project(item: &StructuredItem, opts: &CommitOptions) -> Option<String> {
    match item.project.as_deref() {
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => sanitize_project(raw)
            .or_else(|| opts.default_project.as_deref().and_then(sanitize_project)),
        None => opts.default_project.as_deref().and_then(sanitize_project),
    }
}

/// Build safe Taskwarrior CLI arguments (without binary name or `rc.*` flags) for all item kinds.
/// Always terminates modifiers with `--` before the description, and validates `Update` fields
/// identically to `update_task_receipt` so pre-commit validation catches errors before item 0.
pub fn build_item_args(
    item: &StructuredItem,
    opts: &CommitOptions,
) -> Result<BuiltItemCommand, TaskwarriorError> {
    // Taskwarrior rejects `add`/`log` without a description; catch it before the first write.
    if matches!(item.kind, ItemKind::Todo | ItemKind::Finding) && item.description.trim().is_empty()
    {
        return Err(TaskwarriorError::EmptyDescription);
    }
    let explicit_global = item
        .project
        .as_deref()
        .is_some_and(|raw| raw.trim().is_empty());
    let resolved_project = resolve_item_project(item, opts);
    let finding_tag = sanitize_tag(&opts.finding_tag).unwrap_or_else(|| "finding".to_string());

    let mut tags = Vec::new();
    let mut push_tag = |raw: &str| {
        if let Some(clean) = sanitize_tag(raw)
            && !tags.contains(&clean)
        {
            tags.push(clean);
        }
    };

    if item.kind == ItemKind::Finding {
        push_tag(&finding_tag);
    }
    for t in &opts.default_tags {
        push_tag(t);
    }
    if let Some(extra) = opts.extra_tag.as_deref() {
        push_tag(extra);
    }
    for t in &item.tags {
        push_tag(t);
    }

    let mut args = Vec::new();
    let mut normalized_due = None;
    let mut normalized_wait = None;
    let mut effective_priority = None;

    match item.kind {
        ItemKind::Todo => {
            args.push("add".to_string());
            if explicit_global {
                // Explicitly clear project so Taskwarrior's `default.project` cannot hijack --global.
                args.push("project:".to_string());
            } else if let Some(proj) = &resolved_project {
                args.push(format!("project:{proj}"));
            }
            if let Some(raw_due) = item.due.as_deref().filter(|s| !s.trim().is_empty()) {
                let norm = normalize_due(raw_due, &opts.default_due_time)?;
                args.push(format!("due:{norm}"));
                normalized_due = Some(norm);
            }
            if let Some(raw_wait) = item.wait.as_deref().filter(|s| !s.trim().is_empty()) {
                let norm = normalize_due(raw_wait, DEFAULT_WAIT_TIME)?;
                args.push(format!("wait:{norm}"));
                normalized_wait = Some(norm);
            }
            if let Some(prio) = item.priority {
                args.push(format!("priority:{}", prio.as_str()));
                effective_priority = Some(prio);
            }
            for tag in &tags {
                args.push(format!("+{tag}"));
            }
            args.push("--".to_string());
            args.push(item.description.trim().to_string());
        }
        ItemKind::Finding => {
            args.push("log".to_string());
            if explicit_global {
                args.push("project:".to_string());
            } else if let Some(proj) = &resolved_project {
                args.push(format!("project:{proj}"));
            }
            for tag in &tags {
                args.push(format!("+{tag}"));
            }
            args.push("--".to_string());
            args.push(item.description.trim().to_string());
        }
        ItemKind::Complete => {
            let target = validate_task_identifier(item.target.as_deref().unwrap_or(""))?;
            args.push(target);
            args.push("done".to_string());
        }
        ItemKind::Annotate => {
            let target = validate_task_identifier(item.target.as_deref().unwrap_or(""))?;
            if item.description.trim().is_empty() {
                return Err(TaskwarriorError::NoOpUpdate { id: target });
            }
            args.push(target);
            args.push("annotate".to_string());
            args.push("--".to_string());
            args.push(item.description.trim().to_string());
        }
        ItemKind::Update => {
            let target = validate_task_identifier(item.target.as_deref().unwrap_or(""))?;
            let update = TaskUpdate {
                description: (!item.description.trim().is_empty())
                    .then(|| item.description.trim().to_string()),
                project: item.project.clone(),
                due: item.due.clone(),
                wait: item.wait.clone(),
                priority: item.priority.map(Some),
                add_tags: item.tags.clone(),
                remove_tags: vec![],
                annotate: None,
            };
            if update.is_empty() {
                return Err(TaskwarriorError::NoOpUpdate { id: target });
            }
            args.push(target);
            args.push("modify".to_string());
            if let Some(proj_raw) = item.project.as_deref() {
                let trimmed = proj_raw.trim();
                if trimmed.is_empty() {
                    args.push("project:".to_string());
                } else {
                    let clean = sanitize_project(trimmed).ok_or_else(|| {
                        TaskwarriorError::InvalidFilter {
                            field: "project",
                            raw: proj_raw.to_string(),
                        }
                    })?;
                    args.push(format!("project:{clean}"));
                }
            }
            if let Some(raw_due) = item.due.as_deref().filter(|s| !s.trim().is_empty()) {
                let norm = normalize_due(raw_due, &opts.default_due_time)?;
                args.push(format!("due:{norm}"));
                normalized_due = Some(norm);
            }
            if let Some(raw_wait) = item.wait.as_deref().filter(|s| !s.trim().is_empty()) {
                let norm = normalize_due(raw_wait, DEFAULT_WAIT_TIME)?;
                args.push(format!("wait:{norm}"));
                normalized_wait = Some(norm);
            }
            if let Some(prio) = item.priority {
                args.push(format!("priority:{}", prio.as_str()));
                effective_priority = Some(prio);
            }
            for t in &item.tags {
                let clean = sanitize_tag(t).ok_or_else(|| TaskwarriorError::InvalidFilter {
                    field: "tags",
                    raw: t.clone(),
                })?;
                args.push(format!("+{clean}"));
            }
            if !item.description.trim().is_empty() {
                args.push("--".to_string());
                args.push(item.description.trim().to_string());
            }
        }
        ItemKind::Start => {
            let target = validate_task_identifier(item.target.as_deref().unwrap_or(""))?;
            args.push(target);
            args.push("start".to_string());
        }
        ItemKind::Stop => {
            let target = validate_task_identifier(item.target.as_deref().unwrap_or(""))?;
            args.push(target);
            args.push("stop".to_string());
        }
    }

    Ok(BuiltItemCommand {
        args,
        project: resolved_project,
        due: normalized_due,
        wait: normalized_wait,
        priority: effective_priority,
        tags,
    })
}

/// Format a raw transcript into a single-line Taskwarrior annotation (`transcript: ...`).
/// Returns `None` if the transcript is empty or already matches the task description verbatim
/// (case-insensitively), avoiding redundant duplicate annotations.
pub fn format_transcript_annotation(raw_transcript: &str, description: &str) -> Option<String> {
    let cleaned = raw_transcript
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        return None;
    }
    let clean_desc = description.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.eq_ignore_ascii_case(&clean_desc) {
        return None;
    }
    Some(format!("transcript: {cleaned}"))
}

/// Format a human-readable shell preview of the `task ...` command for the `[d]` drawer.
pub fn format_preview_command(item: &StructuredItem, opts: &CommitOptions) -> String {
    match build_item_args(item, opts) {
        Ok(built) => {
            let quoted: Vec<String> = built.args.iter().map(|a| shell_escape(a)).collect();
            format!("task {}", quoted.join(" "))
        }
        Err(e) => format!("# invalid command: {e}"),
    }
}

/// Format all shell commands that will be executed for `item` (primary command plus
/// any follow-up `annotate` commands) for the `[d]` drawer.
pub fn format_preview_commands(item: &StructuredItem, opts: &CommitOptions) -> Vec<String> {
    let mut cmds = vec![format_preview_command(item, opts)];
    if matches!(item.kind, ItemKind::Todo | ItemKind::Finding) {
        if let Some(raw) = opts.raw_transcript.as_deref()
            && let Some(note) = format_transcript_annotation(raw, &item.description)
        {
            cmds.push(format!("task <new> annotate -- {}", shell_escape(&note)));
        }
        if let Some(src) = opts
            .source_annotation
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            cmds.push(format!(
                "task <new> annotate -- {}",
                shell_escape(src.trim())
            ));
        }
        if item.kind == ItemKind::Finding
            && let Some(gref) = opts.git_ref.as_deref().filter(|s| !s.trim().is_empty())
        {
            let note = format!("git: {gref}");
            cmds.push(format!("task <new> annotate -- {}", shell_escape(&note)));
        }
    } else if item.kind == ItemKind::Complete
        && !item.description.trim().is_empty()
        && let Some(target) = item.target.as_deref()
    {
        cmds.push(format!(
            "task {} annotate -- {}",
            shell_escape(target),
            shell_escape(item.description.trim())
        ));
    }
    cmds
}

fn shell_escape(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '+' | '/'))
    {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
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

/// First eight characters of a UUID or batch id for display, safe on any UTF-8 input
/// (history and exports are read from files, so ids are not guaranteed to be ASCII).
pub fn short_id(id: &str) -> &str {
    id.char_indices().nth(8).map_or(id, |(end, _)| &id[..end])
}

/// Run `cmd` with stdin closed and stdout/stderr captured, like `Command::output`, but kill
/// and reap the child once `timeout` elapses and return an `ErrorKind::TimedOut` error.
///
/// Both pipes are drained on their own threads so a child writing more than a pipe buffer
/// (a multi-megabyte `task export`, or a chatty hook on stderr) cannot deadlock. On timeout
/// the reader threads are left to finish on their own: a grandchild such as a Taskwarrior
/// hook may still hold the pipes open, and the caller must not wait for it.
pub(crate) fn output_with_deadline(
    cmd: &mut Command,
    timeout: Duration,
) -> std::io::Result<Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let deadline = Instant::now() + timeout;

    let pipes: [Option<Box<dyn Read + Send>>; 2] = [
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    ];
    let (tx, rx) = mpsc::channel();
    for (index, pipe) in pipes.into_iter().enumerate() {
        let Some(mut pipe) = pipe else { continue };
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let result = pipe.read_to_end(&mut buf).map(|_| buf);
            let _ = tx.send((index, result));
        });
    }
    drop(tx);

    let kill_and_reap = |child: &mut std::process::Child| {
        let _ = child.kill();
        let _ = child.wait();
    };
    let timed_out = || {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("did not finish within {}s", timeout.as_secs_f64()),
        )
    };

    let mut captured = [Vec::new(), Vec::new()];
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok((index, Ok(buf))) => captured[index] = buf,
            Ok((_, Err(err))) => {
                kill_and_reap(&mut child);
                return Err(err);
            }
            // Every reader has reported: both pipes reached end of file.
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                kill_and_reap(&mut child);
                return Err(timed_out());
            }
        }
    }

    // The pipes are closed, so the child is normally exiting; poll briefly for its status
    // in case it closed its output early and kept running.
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            kill_and_reap(&mut child);
            return Err(timed_out());
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    let [stdout, stderr] = captured;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn append_warning(slot: &mut Option<String>, msg: &str) {
    *slot = Some(match slot.take() {
        Some(prev) => format!("{prev}; {msg}"),
        None => msg.to_string(),
    });
}

/// Append a batch whose Taskwarrior writes all succeeded to undo history. A failed write becomes
/// a visible warning on the first item instead of an error, so callers never replay (and
/// duplicate) work that already happened.
fn record_committed_batch(state_dir: &Path, batch: &mut UndoBatch) {
    if let Err(e) = append_undo_batch(state_dir, batch)
        && let Some(first) = batch.items.first_mut()
    {
        let msg = format!("committed to Taskwarrior, but undo history write failed: {e}");
        append_warning(&mut first.warning, &msg);
    }
}

fn format_history_warnings(warnings: &[String]) -> String {
    warnings.iter().map(|w| format!(" ({w})")).collect()
}

/// The only way taskvoice runs Taskwarrior.
///
/// # Invocation contract
///
/// Every call except [`Self::version`] is built by `run_raw` as
/// `<task_bin> <extra_rc…> rc.confirmation=no rc.bulk=0 rc.context=none <args…>` with `LC_ALL=C`:
/// - `rc.confirmation=no`: stdin is `/dev/null`, so a confirmation prompt (deleting, modifying a
///   recurring task) could never be answered.
/// - `rc.bulk=0`: no "this command will modify N tasks, proceed?" prompt either, whatever the
///   user's bulk threshold.
/// - `rc.context=none`: the user's active context would otherwise add its filter to every read
///   (hiding tasks from exports and lookups) and its defaults to every write.
/// - `LC_ALL=C`: the "Created task N." / "Logged task …" receipts are parsed as text.
///
/// Per-call overrides add `rc.verbose=nothing` (or `new-id,new-uuid` for `add`/`log`, whose
/// receipt is parsed), and reads add `rc.gc=0` and `rc.recurrence=no` so a query never renumbers
/// IDs or creates recurring instances, plus `rc.json.array=on` for exports.
///
/// Every call, `version` included, runs with stdin closed and is killed after [`Self::timeout`]
/// ([`DEFAULT_TASK_TIMEOUT`] by default), which surfaces as [`TaskwarriorError::TimedOut`].
/// The binary is resolved once, when the client is created, by [`resolve_task_bin`]
/// ([`TASK_BIN_ENV`], then `PATH`, then [`FALLBACK_TASK_DIRS`]). Task identifiers are always
/// passed as separate arguments: a filter on several tasks gets one argument per UUID, never a
/// comma-joined list (see `lookup_ids_by_uuids`).
#[derive(Debug, Clone)]
pub struct TaskwarriorClient {
    /// Binary to run: a bare name looked up on `PATH` at spawn time, or a path.
    pub task_bin: PathBuf,
    /// Arguments placed before the fixed overrides, e.g. `rc:<file>` and
    /// `rc.data.location=<dir>` for an isolated store ([`Self::with_isolated_store`]).
    pub extra_rc: Vec<String>,
    /// Deadline for each `task` invocation (`DEFAULT_TASK_TIMEOUT` unless a test shortens it).
    pub timeout: Duration,
    /// Number of `task` processes run through `run_raw` since the last reset, for perf records.
    call_counter: Arc<AtomicUsize>,
}

/// Environment variable that pins the Taskwarrior binary.
pub const TASK_BIN_ENV: &str = "TASKVOICE_TASK_BIN";

/// Directories searched for `task` when it is not on `PATH`: where Homebrew (Apple silicon and
/// Intel) and system packages install it. Global-hotkey daemons often start taskvoice with a
/// minimal `PATH` that lacks them.
pub const FALLBACK_TASK_DIRS: [&str; 3] = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"];

/// The Taskwarrior binary to run: `pinned` (the value of [`TASK_BIN_ENV`]) when set; else the
/// name `task`, looked up on `PATH` when run, if `path` (the value of `PATH`) has it; else the
/// first `task` executable in `fallback_dirs`; else the name `task`, which then fails with
/// [`TaskwarriorError::NotFound`].
pub fn resolve_task_bin(
    pinned: Option<std::ffi::OsString>,
    path: Option<std::ffi::OsString>,
    fallback_dirs: &[PathBuf],
) -> PathBuf {
    if let Some(pinned) = pinned.filter(|p| !p.to_string_lossy().trim().is_empty()) {
        return PathBuf::from(pinned);
    }
    let on_path = path
        .as_deref()
        .is_some_and(|p| find_executable(std::env::split_paths(p), "task").is_some());
    if !on_path && let Some(found) = find_executable(fallback_dirs.iter().cloned(), "task") {
        return found;
    }
    PathBuf::from("task")
}

/// The first `dir/name` among `dirs` that is an executable file.
pub fn find_executable(dirs: impl IntoIterator<Item = PathBuf>, name: &str) -> Option<PathBuf> {
    dirs.into_iter()
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable_file(candidate))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

impl Default for TaskwarriorClient {
    fn default() -> Self {
        let fallback_dirs: Vec<PathBuf> = FALLBACK_TASK_DIRS.iter().map(PathBuf::from).collect();
        let bin = resolve_task_bin(
            std::env::var_os(TASK_BIN_ENV),
            std::env::var_os("PATH"),
            &fallback_dirs,
        );
        Self {
            task_bin: bin,
            extra_rc: Vec::new(),
            timeout: DEFAULT_TASK_TIMEOUT,
            call_counter: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl TaskwarriorClient {
    pub fn with_isolated_store(
        task_bin: impl Into<PathBuf>,
        taskrc: &Path,
        data_dir: &Path,
    ) -> Self {
        Self {
            task_bin: task_bin.into(),
            extra_rc: vec![
                format!("rc:{}", taskrc.display()),
                format!("rc.data.location={}", data_dir.display()),
            ],
            timeout: DEFAULT_TASK_TIMEOUT,
            call_counter: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Absolute path of the binary this client runs, if it exists: `task_bin` itself when it is
    /// a path, else the first match for the name on `PATH`.
    pub fn resolved_bin_path(&self) -> Option<PathBuf> {
        if self.task_bin.components().count() > 1 {
            return is_executable_file(&self.task_bin)
                .then(|| std::path::absolute(&self.task_bin).ok())
                .flatten();
        }
        let name = self.task_bin.to_str()?;
        find_executable(std::env::split_paths(&std::env::var_os("PATH")?), name)
            .and_then(|p| std::path::absolute(p).ok())
    }

    pub fn call_count(&self) -> usize {
        self.call_counter.load(Ordering::Relaxed)
    }

    pub fn reset_call_count(&self) {
        self.call_counter.store(0, Ordering::Relaxed);
    }

    fn run_raw(&self, args: &[String]) -> Result<Output, TaskwarriorError> {
        self.call_counter.fetch_add(1, Ordering::Relaxed);
        let mut cmd = Command::new(&self.task_bin);
        for rc in &self.extra_rc {
            cmd.arg(rc);
        }
        cmd.arg("rc.confirmation=no");
        cmd.arg("rc.bulk=0");
        cmd.arg("rc.context=none");
        cmd.args(args);
        cmd.env("LC_ALL", "C");
        self.run_with_deadline(&mut cmd)
    }

    /// Run a prepared `task` command under `self.timeout`, mapping spawn and deadline failures
    /// to typed errors (only a missing binary is reported as `NotFound`).
    fn run_with_deadline(&self, cmd: &mut Command) -> Result<Output, TaskwarriorError> {
        output_with_deadline(cmd, self.timeout).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => TaskwarriorError::NotFound {
                bin: self.task_bin.clone(),
                error,
            },
            std::io::ErrorKind::TimedOut => TaskwarriorError::TimedOut {
                bin: self.task_bin.clone(),
                timeout: self.timeout,
            },
            _ => TaskwarriorError::Spawn {
                bin: self.task_bin.clone(),
                error,
            },
        })
    }

    /// Query installed Taskwarrior version (`task --version`).
    pub fn version(&self) -> Result<String, TaskwarriorError> {
        let mut cmd = Command::new(&self.task_bin);
        cmd.arg("--version").env("LC_ALL", "C");
        let output = self.run_with_deadline(&mut cmd)?;
        if !output.status.success() {
            return Err(TaskwarriorError::CommandFailed {
                code: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Check whether Taskwarrior can execute a read query (verifies `.taskrc` / data store).
    pub fn check_ready(&self) -> Result<(), TaskwarriorError> {
        let args = vec![
            "rc.verbose=nothing".to_string(),
            "rc.gc=0".to_string(),
            "_version".to_string(),
        ];
        let out = self.run_raw(&args)?;
        if !out.status.success() {
            return Err(TaskwarriorError::CommandFailed {
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(())
    }

    /// Export tasks matching optional project (exact + subprojects, never sibling prefix),
    /// status (`pending` | `completed` | `waiting` | `all`), and tag.
    /// Read-only safe: disables GC and recurrence synthesis and pins `rc.json.array=on`.
    pub fn export_tasks(
        &self,
        project: Option<&str>,
        status: Option<&str>,
        tag: Option<&str>,
    ) -> Result<Vec<TwTask>, TaskwarriorError> {
        self.export_tasks_filtered(project, status, tag, None)
    }

    /// Completed tasks (carrying `tag`, when given) completed at or after `since`, newest first
    /// (see [`TwTask::completed_at`]).
    ///
    /// `task export` lists tasks in the order they were added, and a store collects years of
    /// them, so the cutoff is also passed to Taskwarrior to keep the export small. That filter
    /// starts a day early, so that no time-zone or rounding difference in Taskwarrior's date
    /// handling can leave a task out; the cutoff applied here afterwards decides.
    pub fn export_completed_since(
        &self,
        project: Option<&str>,
        tag: Option<&str>,
        since: DateTime<Utc>,
    ) -> Result<Vec<TwTask>, TaskwarriorError> {
        let prefilter_from = (since - chrono::Duration::days(1))
            .format(TW_UTC_FORMAT)
            .to_string();
        let prefilter = format!("(end.after:{prefilter_from} or entry.after:{prefilter_from})");
        let mut tasks =
            self.export_tasks_filtered(project, Some("completed"), tag, Some(&prefilter))?;
        let cutoff = since.format(TW_UTC_FORMAT).to_string();
        tasks.retain(|t| t.completed_at() >= cutoff.as_str());
        tasks.sort_by(|a, b| b.completed_at().cmp(a.completed_at()));
        Ok(tasks)
    }

    /// [`Self::export_tasks`] with an extra raw Taskwarrior filter expression (one argument).
    fn export_tasks_filtered(
        &self,
        project: Option<&str>,
        status: Option<&str>,
        tag: Option<&str>,
        extra_filter: Option<&str>,
    ) -> Result<Vec<TwTask>, TaskwarriorError> {
        let mut args = vec![
            "rc.verbose=nothing".to_string(),
            "rc.json.array=on".to_string(),
            "rc.gc=0".to_string(),
            "rc.recurrence=no".to_string(),
        ];
        let mut scope_project: Option<String> = None;
        if let Some(raw_proj) = project {
            let trimmed = raw_proj.trim();
            if !trimmed.is_empty() {
                let p =
                    sanitize_project(trimmed).ok_or_else(|| TaskwarriorError::InvalidFilter {
                        field: "project",
                        raw: raw_proj.to_string(),
                    })?;
                // Push down `project:<p>` to narrow Taskwarrior's query, then enforce exact
                // `p` or dot-delimited subproject `p.*` isolation in Rust (Taskwarrior's
                // `project:` and `project.startswith:` treat `.` as regex/prefix wildcards).
                args.push(format!("project:{p}"));
                scope_project = Some(p);
            }
        }
        if let Some(st) = status {
            match st {
                "pending" | "completed" | "deleted" | "waiting" => {
                    args.push(format!("status:{st}"));
                }
                "all" => {}
                other => {
                    return Err(TaskwarriorError::InvalidFilter {
                        field: "status",
                        raw: other.to_string(),
                    });
                }
            }
        }
        if let Some(raw_tag) = tag {
            let trimmed = raw_tag.trim();
            if !trimmed.is_empty() {
                let t = sanitize_tag(trimmed).ok_or_else(|| TaskwarriorError::InvalidFilter {
                    field: "tag",
                    raw: raw_tag.to_string(),
                })?;
                args.push(format!("+{t}"));
            }
        }
        if let Some(filter) = extra_filter {
            args.push(filter.to_string());
        }
        args.push("export".to_string());

        let out = self.run_raw(&args)?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(TaskwarriorError::CommandFailed {
                code: out.status.code(),
                stderr,
            });
        }

        let stdout = String::from_utf8_lossy(&out.stdout);
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let mut tasks: Vec<TwTask> = serde_json::from_str(trimmed)?;
        if let Some(ref scope) = scope_project {
            tasks.retain(|t| project_matches_scope(t.project.as_deref(), scope));
        }
        Ok(tasks)
    }

    /// Fetch a single task by numeric ID or UUID without running GC.
    pub fn fetch_task(&self, id_or_uuid: &str) -> Result<Option<TwTask>, TaskwarriorError> {
        let validated = validate_task_identifier(id_or_uuid)?;
        let args = vec![
            "rc.verbose=nothing".to_string(),
            "rc.json.array=on".to_string(),
            "rc.gc=0".to_string(),
            "rc.recurrence=no".to_string(),
            validated,
            "export".to_string(),
        ];
        let out = self.run_raw(&args)?;
        if !out.status.success() {
            return Err(TaskwarriorError::CommandFailed {
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        let trimmed = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let tasks: Vec<TwTask> = serde_json::from_str(&trimmed)?;
        Ok(tasks.into_iter().next())
    }

    /// Resolve a numeric ID or UUID to `(canonical_uuid, id, description)`.
    pub fn resolve_task_identity(
        &self,
        id_or_uuid: &str,
    ) -> Result<(String, Option<u64>, String), TaskwarriorError> {
        let validated = validate_task_identifier(id_or_uuid)?;
        if let Some(task) = self.fetch_task(&validated)? {
            return Ok((task.uuid, task.id.filter(|&v| v > 0), task.description));
        }
        Err(TaskwarriorError::CommandFailed {
            code: Some(1),
            stderr: format!("task `{validated}` not found"),
        })
    }

    /// List existing projects from Taskwarrior.
    pub fn list_projects(&self) -> Result<Vec<String>, TaskwarriorError> {
        Ok(self
            .run_read_query("_projects")?
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect())
    }

    /// List existing tags from Taskwarrior (excluding virtual tags).
    pub fn list_tags(&self) -> Result<Vec<String>, TaskwarriorError> {
        Ok(self
            .run_read_query("_tags")?
            .lines()
            .filter_map(sanitize_tag)
            .collect())
    }

    /// Run a read-only helper command such as `_projects` and return its standard output.
    fn run_read_query(&self, command: &str) -> Result<String, TaskwarriorError> {
        let args = vec![
            "rc.verbose=nothing".to_string(),
            "rc.gc=0".to_string(),
            "rc.recurrence=no".to_string(),
            command.to_string(),
        ];
        let out = self.run_raw(&args)?;
        if !out.status.success() {
            return Err(TaskwarriorError::CommandFailed {
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Summarize pending/active/overdue/waiting/stale counts grouped by project across all projects.
    pub fn project_summaries(&self) -> Result<Vec<ProjectSummaryRow>, TaskwarriorError> {
        let tasks = self.export_tasks(None, Some("pending"), None)?;
        let waiting_tasks = self.export_tasks(None, Some("waiting"), None)?;
        let now = Utc::now();
        let mut map: HashMap<String, ProjectSummaryRow> = HashMap::new();

        for t in tasks.into_iter().chain(waiting_tasks) {
            let key = t.project.clone().unwrap_or_else(|| "(global)".to_string());
            let row = map.entry(key.clone()).or_insert(ProjectSummaryRow {
                project: key,
                open: 0,
                active: 0,
                overdue: 0,
                waiting: 0,
                stale: 0,
            });
            if t.status == "waiting" || t.is_waiting_now() {
                row.waiting += 1;
            } else {
                row.open += 1;
                if t.is_active() {
                    row.active += 1;
                }
                if t.is_overdue() {
                    row.overdue += 1;
                }
                if !t.is_active() && t.untouched_days(now).unwrap_or(0) >= 14 {
                    row.stale += 1;
                }
            }
        }

        let mut rows: Vec<ProjectSummaryRow> = map.into_values().collect();
        rows.sort_by(|a, b| {
            b.overdue
                .cmp(&a.overdue)
                .then_with(|| b.active.cmp(&a.active))
                .then_with(|| b.open.cmp(&a.open))
                .then_with(|| a.project.cmp(&b.project))
        });
        Ok(rows)
    }

    /// Commit a single structured item (`add`, `log`, or a change to an existing task), looking
    /// up a new todo's working ID right away. Not recorded in undo history; batches go through
    /// [`Self::commit_batch_with_source`], which defers the ID lookups to one export.
    pub fn commit_item(
        &self,
        item: &StructuredItem,
        opts: &CommitOptions,
    ) -> Result<CommittedItem, TaskwarriorError> {
        self.commit_item_inner(item, opts, true)
    }

    fn commit_item_inner(
        &self,
        item: &StructuredItem,
        opts: &CommitOptions,
        resolve_id_immediately: bool,
    ) -> Result<CommittedItem, TaskwarriorError> {
        match item.kind {
            ItemKind::Complete => {
                let target = item.target.as_deref().unwrap_or("");
                // `task done` drops `start`; the snapshot lets undo restart an active task.
                let prior_state = self.fetch_task(target)?.as_ref().map(PriorTaskState::from);
                let receipt = self.complete_task_receipt(target)?;
                let mut warning = None;
                let mut annotation = None;
                if !item.description.trim().is_empty() {
                    match self.annotate_task(&receipt.uuid, item.description.trim()) {
                        Ok(()) => annotation = Some(item.description.trim().to_string()),
                        Err(e) => warning = Some(format!("completed, but annotation failed: {e}")),
                    }
                }
                return Ok(CommittedItem {
                    kind: CommittedKind::Complete,
                    id: receipt.id,
                    uuid: Some(receipt.uuid),
                    description: receipt.description,
                    project: None,
                    due: None,
                    wait: None,
                    priority: None,
                    tags: vec![],
                    annotation,
                    warning,
                    prior_state,
                });
            }
            ItemKind::Annotate => {
                let target = item.target.as_deref().unwrap_or("");
                let (uuid, id, desc) = self.resolve_task_identity(target)?;
                self.annotate_task(&uuid, item.description.trim())?;
                return Ok(CommittedItem {
                    kind: CommittedKind::Annotate,
                    id,
                    uuid: Some(uuid),
                    description: desc,
                    project: None,
                    due: None,
                    wait: None,
                    priority: None,
                    tags: vec![],
                    annotation: Some(item.description.trim().to_string()),
                    warning: None,
                    prior_state: None,
                });
            }
            ItemKind::Update => {
                let target = item.target.as_deref().unwrap_or("");
                let prior_state = self.fetch_task(target)?.as_ref().map(PriorTaskState::from);
                let update = TaskUpdate {
                    description: (!item.description.trim().is_empty())
                        .then(|| item.description.trim().to_string()),
                    project: item.project.clone(),
                    due: item.due.clone(),
                    wait: item.wait.clone(),
                    priority: item.priority.map(Some),
                    add_tags: item.tags.clone(),
                    remove_tags: vec![],
                    annotate: None,
                };
                let receipt = self.update_task_receipt(target, &update, &opts.default_due_time)?;
                return Ok(CommittedItem {
                    kind: CommittedKind::Update,
                    id: receipt.id,
                    uuid: Some(receipt.uuid),
                    description: receipt.description,
                    project: item.project.clone(),
                    due: item.due.clone(),
                    wait: item.wait.clone(),
                    priority: item.priority,
                    tags: item.tags.clone(),
                    annotation: None,
                    warning: receipt.warning,
                    prior_state,
                });
            }
            ItemKind::Start => {
                let target = item.target.as_deref().unwrap_or("");
                let prior_state = self.fetch_task(target)?.as_ref().map(PriorTaskState::from);
                let receipt = self.start_task(target)?;
                return Ok(CommittedItem {
                    kind: CommittedKind::Start,
                    id: receipt.id,
                    uuid: Some(receipt.uuid),
                    description: receipt.description,
                    project: None,
                    due: None,
                    wait: None,
                    priority: None,
                    tags: vec![],
                    annotation: None,
                    warning: None,
                    prior_state,
                });
            }
            ItemKind::Stop => {
                let target = item.target.as_deref().unwrap_or("");
                let prior_state = self.fetch_task(target)?.as_ref().map(PriorTaskState::from);
                let receipt = self.stop_task(target)?;
                return Ok(CommittedItem {
                    kind: CommittedKind::Stop,
                    id: receipt.id,
                    uuid: Some(receipt.uuid),
                    description: receipt.description,
                    project: None,
                    due: None,
                    wait: None,
                    priority: None,
                    tags: vec![],
                    annotation: None,
                    warning: None,
                    prior_state,
                });
            }
            ItemKind::Todo | ItemKind::Finding => {}
        }

        let BuiltItemCommand {
            args: item_args,
            project,
            due,
            wait,
            priority,
            tags,
        } = build_item_args(item, opts)?;
        let mut args = Vec::with_capacity(item_args.len() + 1);
        args.push("rc.verbose=new-id,new-uuid".to_string());
        args.extend(item_args);

        let out = self.run_raw(&args)?;
        if !out.status.success() {
            return Err(TaskwarriorError::CommandFailed {
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }

        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let (mut id, mut uuid) = parse_mutation_receipt(&stdout, &stderr);

        if uuid.is_none()
            && let Some(numeric_id) = id
        {
            uuid = self.lookup_uuid_by_id(numeric_id);
        }
        if resolve_id_immediately
            && item.kind == ItemKind::Todo
            && id.is_none()
            && let Some(ref resolved_uuid) = uuid
        {
            id = self.lookup_id_by_uuid(resolved_uuid);
        }

        let mut attached_annotation = None;
        let mut warning = None;
        if let Some(ref target_uuid) = uuid {
            if let Some(raw) = opts.raw_transcript.as_deref()
                && let Some(note) = format_transcript_annotation(raw, &item.description)
            {
                match self.annotate_task(target_uuid, &note) {
                    Ok(()) => attached_annotation = Some(note),
                    Err(e) => {
                        warning = Some(format!("saved, but transcript annotation failed: {e}"));
                    }
                }
            }
            if let Some(src) = opts
                .source_annotation
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                match self.annotate_task(target_uuid, src) {
                    Ok(()) => {
                        if attached_annotation.is_none() {
                            attached_annotation = Some(src.to_string());
                        }
                    }
                    Err(e) => {
                        if warning.is_none() {
                            warning = Some(format!("saved, but source annotation failed: {e}"));
                        }
                    }
                }
            }
            if item.kind == ItemKind::Finding
                && let Some(gref) = opts.git_ref.as_deref().filter(|s| !s.trim().is_empty())
            {
                let git_note = format!("git: {gref}");
                if let Err(e) = self.annotate_task(target_uuid, &git_note)
                    && warning.is_none()
                {
                    warning = Some(format!("saved, but git annotation failed: {e}"));
                }
            }
        } else {
            warning = Some(
                "task saved, but Taskwarrior did not emit a UUID (automatic annotation & undo skipped)"
                    .to_string(),
            );
        }

        Ok(CommittedItem {
            kind: item.kind.into(),
            id,
            uuid,
            description: item.description.trim().to_string(),
            project,
            due,
            wait,
            priority,
            tags,
            annotation: attached_annotation,
            warning,
            prior_state: None,
        })
    }

    /// Attach a Taskwarrior annotation safely behind `--` to any pending or completed task.
    pub fn annotate_task(&self, id_or_uuid: &str, text: &str) -> Result<(), TaskwarriorError> {
        let validated = validate_task_identifier(id_or_uuid)?;
        let args = vec![
            "rc.verbose=nothing".to_string(),
            validated,
            "annotate".to_string(),
            "--".to_string(),
            text.to_string(),
        ];
        let out = self.run_raw(&args)?;
        if !out.status.success() {
            return Err(TaskwarriorError::CommandFailed {
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(())
    }

    fn lookup_uuid_by_id(&self, id: u64) -> Option<String> {
        self.fetch_task(&id.to_string())
            .ok()
            .flatten()
            .map(|t| t.uuid)
    }

    fn lookup_id_by_uuid(&self, uuid: &str) -> Option<u64> {
        self.fetch_task(uuid)
            .ok()
            .flatten()
            .and_then(|t| t.id)
            .filter(|&v| v > 0)
    }

    /// Batch-resolve working numeric IDs for multiple UUIDs in a single `task export` call.
    ///
    /// Each UUID is its own filter argument: Taskwarrior 3.x rejects or misparses a single
    /// comma-joined UUID list (`Cannot subtract strings`). A UUID missing from the result simply
    /// has no working ID (e.g. it was already completed); a failed export is an error.
    fn lookup_ids_by_uuids(
        &self,
        uuids: &[String],
    ) -> Result<HashMap<String, u64>, TaskwarriorError> {
        if uuids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut args = vec![
            "rc.verbose=nothing".to_string(),
            "rc.json.array=on".to_string(),
            "rc.gc=0".to_string(),
            "rc.recurrence=no".to_string(),
        ];
        for uuid in uuids {
            args.push(validate_task_identifier(uuid)?);
        }
        args.push("export".to_string());
        let out = self.run_raw(&args)?;
        if !out.status.success() {
            return Err(TaskwarriorError::CommandFailed {
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        let tasks: Vec<TwTask> = serde_json::from_slice(&out.stdout)?;
        Ok(tasks
            .into_iter()
            .filter_map(|t| t.id.filter(|&id| id > 0).map(|id| (t.uuid, id)))
            .collect())
    }

    /// Commit a batch of items and record them in `history.jsonl` for `taskvoice undo`.
    pub fn commit_batch(
        &self,
        items: &[StructuredItem],
        opts: &CommitOptions,
        state_dir: &Path,
    ) -> Result<UndoBatch, TaskwarriorError> {
        self.commit_batch_with_source(items, opts, state_dir, None)
    }

    /// Remove an annotation matching `text` from an existing task (`task <uuid> denotate -- <text>`).
    pub fn denotate_task(&self, id_or_uuid: &str, text: &str) -> Result<(), TaskwarriorError> {
        let validated = validate_task_identifier(id_or_uuid)?;
        let cleaned = text.trim();
        if cleaned.is_empty() {
            return Ok(());
        }
        let args = vec![
            "rc.verbose=nothing".to_string(),
            validated,
            "denotate".to_string(),
            "--".to_string(),
            cleaned.to_string(),
        ];
        let out = self.run_raw(&args)?;
        if !out.status.success() {
            return Err(TaskwarriorError::CommandFailed {
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(())
    }

    /// Commit `items` in order and record what was committed in `history.jsonl` as one batch
    /// labelled `source`.
    ///
    /// Every item is validated before the first write, so an invalid item fails the batch with
    /// nothing written. The batch stops at the first Taskwarrior failure; the items committed
    /// before it are still recorded, and returned in [`TaskwarriorError::PartialBatch`] with the
    /// rest. When the new todos and findings go to more than one project, no transcript
    /// annotation is added, so speech about one project does not land on another's tasks.
    /// Missing working IDs of new todos are looked up in one export at the end.
    pub fn commit_batch_with_source(
        &self,
        items: &[StructuredItem],
        opts: &CommitOptions,
        state_dir: &Path,
        source: Option<&str>,
    ) -> Result<UndoBatch, TaskwarriorError> {
        // Pre-validate every item before performing the first write.
        for item in items {
            build_item_args(item, opts)?;
        }

        // If a batch mixes multiple distinct projects (e.g. a work repo task + a personal global
        // task), suppress the full raw transcript annotation so personal speech never leaks into
        // the work repo's Taskwarrior row or `sync_markdown` mirror.
        let mut effective_opts = opts.clone();
        if effective_opts.raw_transcript.is_some() {
            let distinct_scopes: HashSet<Option<String>> = items
                .iter()
                .filter(|i| matches!(i.kind, ItemKind::Todo | ItemKind::Finding))
                .map(|i| resolve_item_project(i, opts))
                .collect();
            if distinct_scopes.len() > 1 {
                effective_opts.raw_transcript = None;
            }
        }

        let mut committed = Vec::with_capacity(items.len());
        let mut partial_err: Option<(usize, TaskwarriorError)> = None;

        for (idx, item) in items.iter().enumerate() {
            match self.commit_item_inner(item, &effective_opts, false) {
                Ok(done) => committed.push(done),
                Err(err) => {
                    partial_err = Some((idx, err));
                    break;
                }
            }
        }

        // Working IDs of new todos whose receipt lacked one, in a single export.
        let need_ids: Vec<String> = committed
            .iter()
            .filter(|c| c.kind == CommittedKind::Todo && c.id.is_none())
            .filter_map(|c| c.uuid.clone())
            .collect();
        if !need_ids.is_empty() {
            match self.lookup_ids_by_uuids(&need_ids) {
                Ok(resolved) => {
                    for item in &mut committed {
                        if item.id.is_none()
                            && let Some(ref u) = item.uuid
                            && let Some(&id) = resolved.get(u)
                        {
                            item.id = Some(id);
                        }
                    }
                }
                Err(e) => {
                    // The tasks were saved; only their working IDs are unknown. Say so on each
                    // affected item instead of silently printing them without `#id`.
                    let msg = format!("saved, but looking up its working task ID failed: {e}");
                    for item in &mut committed {
                        if item.uuid.as_ref().is_some_and(|u| need_ids.contains(u)) {
                            append_warning(&mut item.warning, &msg);
                        }
                    }
                }
            }
        }

        if let Some((failed_idx, err)) = partial_err {
            if !committed.is_empty() {
                let partial_batch = UndoBatch {
                    batch_id: Uuid::new_v4().to_string(),
                    timestamp: Utc::now(),
                    source: source.map(ToString::to_string),
                    project: effective_opts.default_project.clone(),
                    finding_tag: effective_opts.finding_tag.clone(),
                    items: committed,
                };
                let history_warning = append_undo_batch(state_dir, &partial_batch)
                    .err()
                    .map(|e| format!("failed to persist partial undo history: {e}"));
                return Err(TaskwarriorError::PartialBatch {
                    committed_batch: Box::new(partial_batch),
                    remaining: items[failed_idx..].to_vec(),
                    history_warning,
                    reason: err.to_string(),
                });
            }
            return Err(err);
        }

        let mut batch = UndoBatch {
            batch_id: Uuid::new_v4().to_string(),
            timestamp: Utc::now(),
            source: source.map(ToString::to_string),
            project: effective_opts.default_project.clone(),
            finding_tag: effective_opts.finding_tag.clone(),
            items: committed,
        };
        record_committed_batch(state_dir, &mut batch);
        Ok(batch)
    }

    /// Apply one [`DirectChange`] to an existing task and record it in `history.jsonl` as its
    /// own batch labelled `source`, so `taskvoice undo` reverts exactly this change.
    ///
    /// `opts` supplies the due-date default time, the batch's project and finding tag. A failed
    /// history write after a successful change is reported as a warning on the item, never as an
    /// error (the change already happened).
    pub fn apply_recorded_change(
        &self,
        target: &str,
        change: &DirectChange,
        opts: &CommitOptions,
        state_dir: &Path,
        source: &str,
    ) -> Result<UndoBatch, TaskwarriorError> {
        if let DirectChange::Update(update) = change
            && update.is_empty()
        {
            return Err(TaskwarriorError::NoOpUpdate {
                id: target.to_string(),
            });
        }
        let task = self
            .fetch_task(target)?
            .ok_or_else(|| TaskwarriorError::CommandFailed {
                code: Some(1),
                stderr: format!("task `{target}` not found"),
            })?;
        let prior_state = Some(PriorTaskState::from(&task));
        let mut item = CommittedItem {
            kind: CommittedKind::Update,
            id: task.id.filter(|&v| v > 0),
            uuid: Some(task.uuid.clone()),
            description: task.description.clone(),
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
            annotation: None,
            warning: None,
            prior_state,
        };
        match change {
            DirectChange::Update(update) => {
                let receipt =
                    self.update_task_receipt(&task.uuid, update, &opts.default_due_time)?;
                item.description = receipt.description;
                item.project = update.project.clone();
                item.due = update.due.clone();
                item.wait = update.wait.clone();
                item.priority = update.priority.flatten();
                item.tags = update.add_tags.clone();
                if receipt.warning.is_none() {
                    item.annotation = update
                        .annotate
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                }
                item.warning = receipt.warning;
            }
            DirectChange::Snooze { wait } => {
                let normalized = normalize_due(wait, DEFAULT_WAIT_TIME)?;
                self.snooze_task(&task.uuid, &normalized)?;
                item.kind = CommittedKind::Snooze;
                item.wait = Some(normalized);
            }
            DirectChange::Delete => {
                self.delete_task(&task.uuid)?;
                item.kind = CommittedKind::Delete;
                item.project = task.project.clone();
            }
        }
        let mut batch = UndoBatch {
            batch_id: Uuid::new_v4().to_string(),
            timestamp: Utc::now(),
            source: Some(source.to_string()),
            project: opts.default_project.clone(),
            finding_tag: opts.finding_tag.clone(),
            items: vec![item],
        };
        record_committed_batch(state_dir, &mut batch);
        Ok(batch)
    }

    /// Safely modify fields and/or add an annotation on an existing task by numeric ID or UUID.
    /// Resolves working ID to canonical UUID once so multi-step `modify` + `annotate` cannot target
    /// different tasks if IDs shift.
    pub fn update_task(
        &self,
        id_or_uuid: &str,
        update: &TaskUpdate,
        default_due_time: &str,
    ) -> Result<String, TaskwarriorError> {
        let receipt = self.update_task_receipt(id_or_uuid, update, default_due_time)?;
        Ok(receipt.uuid)
    }

    pub fn update_task_receipt(
        &self,
        id_or_uuid: &str,
        update: &TaskUpdate,
        default_due_time: &str,
    ) -> Result<TaskActionReceipt, TaskwarriorError> {
        if update.is_empty() {
            return Err(TaskwarriorError::NoOpUpdate {
                id: id_or_uuid.to_string(),
            });
        }

        let (uuid, id, mut description) = self.resolve_task_identity(id_or_uuid)?;
        let mut mod_args = Vec::new();

        if let Some(proj_raw) = update.project.as_deref() {
            let trimmed = proj_raw.trim();
            if trimmed.is_empty() {
                mod_args.push("project:".to_string());
            } else {
                let clean =
                    sanitize_project(trimmed).ok_or_else(|| TaskwarriorError::InvalidFilter {
                        field: "project",
                        raw: proj_raw.to_string(),
                    })?;
                mod_args.push(format!("project:{clean}"));
            }
        }
        if let Some(due_raw) = update.due.as_deref() {
            let trimmed = due_raw.trim();
            if trimmed.is_empty() {
                mod_args.push("due:".to_string());
            } else {
                let norm = normalize_due(trimmed, default_due_time)?;
                mod_args.push(format!("due:{norm}"));
            }
        }
        if let Some(wait_raw) = update.wait.as_deref() {
            let trimmed = wait_raw.trim();
            if trimmed.is_empty() {
                mod_args.push("wait:".to_string());
            } else {
                let norm = normalize_due(trimmed, DEFAULT_WAIT_TIME)?;
                mod_args.push(format!("wait:{norm}"));
            }
        }
        if let Some(prio_opt) = update.priority {
            match prio_opt {
                Some(p) => mod_args.push(format!("priority:{}", p.as_str())),
                None => mod_args.push("priority:".to_string()),
            }
        }
        for t in &update.add_tags {
            let clean = sanitize_tag(t).ok_or_else(|| TaskwarriorError::InvalidFilter {
                field: "add_tags",
                raw: t.clone(),
            })?;
            mod_args.push(format!("+{clean}"));
        }
        for t in &update.remove_tags {
            let clean = sanitize_tag(t).ok_or_else(|| TaskwarriorError::InvalidFilter {
                field: "remove_tags",
                raw: t.clone(),
            })?;
            mod_args.push(format!("-{clean}"));
        }
        let new_desc = update
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if !mod_args.is_empty() || new_desc.is_some() {
            let mut args = vec![
                "rc.verbose=nothing".to_string(),
                uuid.clone(),
                "modify".to_string(),
            ];
            args.extend(mod_args);
            if let Some(desc) = new_desc {
                args.push("--".to_string());
                args.push(desc.to_string());
                description = desc.to_string();
            }
            let out = self.run_raw(&args)?;
            if !out.status.success() {
                return Err(TaskwarriorError::CommandFailed {
                    code: out.status.code(),
                    stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
                });
            }
        }

        let mut warning = None;
        if let Some(note) = update
            .annotate
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && let Err(e) = self.annotate_task(&uuid, note)
        {
            warning = Some(format!("task updated, but annotation failed: {e}"));
        }

        Ok(TaskActionReceipt {
            uuid,
            id,
            description,
            warning,
        })
    }

    /// Mark an existing task completed by numeric ID or UUID.
    pub fn complete_task(&self, id_or_uuid: &str) -> Result<String, TaskwarriorError> {
        let receipt = self.complete_task_receipt(id_or_uuid)?;
        Ok(receipt.uuid)
    }

    pub fn complete_task_receipt(
        &self,
        id_or_uuid: &str,
    ) -> Result<TaskActionReceipt, TaskwarriorError> {
        let (uuid, id, description) = self.resolve_task_identity(id_or_uuid)?;
        let args = vec![
            "rc.verbose=nothing".to_string(),
            uuid.clone(),
            "done".to_string(),
        ];
        let out = self.run_raw(&args)?;
        if !out.status.success() {
            return Err(TaskwarriorError::CommandFailed {
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(TaskActionReceipt {
            uuid,
            id,
            description,
            warning: None,
        })
    }

    /// Start tracking active work on an existing task (`task <uuid> start`).
    pub fn start_task(&self, id_or_uuid: &str) -> Result<TaskActionReceipt, TaskwarriorError> {
        let (uuid, id, description) = self.resolve_task_identity(id_or_uuid)?;
        let args = vec![
            "rc.verbose=nothing".to_string(),
            uuid.clone(),
            "start".to_string(),
        ];
        let out = self.run_raw(&args)?;
        if !out.status.success() {
            return Err(TaskwarriorError::CommandFailed {
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(TaskActionReceipt {
            uuid,
            id,
            description,
            warning: None,
        })
    }

    /// Stop active tracking on an existing task (`task <uuid> stop`).
    pub fn stop_task(&self, id_or_uuid: &str) -> Result<TaskActionReceipt, TaskwarriorError> {
        let (uuid, id, description) = self.resolve_task_identity(id_or_uuid)?;
        let args = vec![
            "rc.verbose=nothing".to_string(),
            uuid.clone(),
            "stop".to_string(),
        ];
        let out = self.run_raw(&args)?;
        if !out.status.success() {
            return Err(TaskwarriorError::CommandFailed {
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(TaskActionReceipt {
            uuid,
            id,
            description,
            warning: None,
        })
    }

    /// Snooze/defer an existing task until `wait_date` (`YYYY-MM-DD` or ISO datetime).
    pub fn snooze_task(
        &self,
        id_or_uuid: &str,
        wait_date: &str,
    ) -> Result<TaskActionReceipt, TaskwarriorError> {
        self.update_task_receipt(
            id_or_uuid,
            &TaskUpdate {
                wait: Some(wait_date.to_string()),
                ..Default::default()
            },
            "23:59:59",
        )
    }

    /// Delete an existing pending task by ID or UUID.
    pub fn delete_task(&self, id_or_uuid: &str) -> Result<TaskActionReceipt, TaskwarriorError> {
        let (uuid, id, description) = self.resolve_task_identity(id_or_uuid)?;
        let args = vec![
            "rc.verbose=nothing".to_string(),
            uuid.clone(),
            "delete".to_string(),
        ];
        let out = self.run_raw(&args)?;
        if !out.status.success() {
            return Err(TaskwarriorError::CommandFailed {
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(TaskActionReceipt {
            uuid,
            id,
            description,
            warning: None,
        })
    }

    /// Revert a single committed item by UUID.
    /// Returns `Ok(true)` if the change was reverted (or is already undone), or `Ok(false)` if
    /// the entry cannot be reverted: no UUID, no stored prior state for `Update` / `Snooze`, or
    /// no recorded annotation for `Annotate`.
    pub fn revert_item(&self, item: &CommittedItem) -> Result<bool, TaskwarriorError> {
        let Some(uuid) = &item.uuid else {
            return Ok(false);
        };
        let validated = validate_task_identifier(uuid)?;

        match item.kind {
            CommittedKind::Todo => {
                if let Ok(Some(t)) = self.fetch_task(&validated)
                    && t.status == "deleted"
                {
                    return Ok(true);
                }
                let args = vec![
                    "rc.verbose=nothing".to_string(),
                    validated.clone(),
                    "delete".to_string(),
                ];
                let out = self.run_raw(&args)?;
                if out.status.success() {
                    return Ok(true);
                }
                let fallback = vec![
                    "rc.verbose=nothing".to_string(),
                    validated,
                    "modify".to_string(),
                    "status:deleted".to_string(),
                ];
                let out2 = self.run_raw(&fallback)?;
                if !out2.status.success() {
                    return Err(TaskwarriorError::CommandFailed {
                        code: out2.status.code(),
                        stderr: String::from_utf8_lossy(&out2.stderr).trim().to_string(),
                    });
                }
                Ok(true)
            }
            CommittedKind::Finding => {
                if let Ok(Some(t)) = self.fetch_task(&validated)
                    && t.status == "deleted"
                {
                    return Ok(true);
                }
                let args = vec![
                    "rc.verbose=nothing".to_string(),
                    validated.clone(),
                    "modify".to_string(),
                    "status:deleted".to_string(),
                ];
                let out = self.run_raw(&args)?;
                if out.status.success() {
                    return Ok(true);
                }
                let fallback = vec![
                    "rc.verbose=nothing".to_string(),
                    validated,
                    "delete".to_string(),
                ];
                let out2 = self.run_raw(&fallback)?;
                if !out2.status.success() {
                    return Err(TaskwarriorError::CommandFailed {
                        code: out2.status.code(),
                        stderr: String::from_utf8_lossy(&out2.stderr).trim().to_string(),
                    });
                }
                Ok(true)
            }
            CommittedKind::Complete => {
                let current = self.fetch_task(&validated)?;
                if current.as_ref().is_none_or(|t| t.status != "pending") {
                    self.set_status_pending(&validated)?;
                    if let Some(ref note) = item.annotation {
                        let _ = self.denotate_task(&validated, note);
                    }
                }
                self.restart_if_was_active(&validated, item)?;
                Ok(true)
            }
            CommittedKind::Delete => {
                let current = self.fetch_task(&validated)?;
                let Some(current) = current else {
                    return Err(TaskwarriorError::CommandFailed {
                        code: Some(1),
                        stderr: format!("deleted task `{validated}` no longer exists (purged?)"),
                    });
                };
                if current.status == "deleted" {
                    self.set_status_pending(&validated)?;
                }
                self.restart_if_was_active(&validated, item)?;
                Ok(true)
            }
            CommittedKind::Start => {
                // Starting an already active task changed nothing, so there is nothing to undo.
                if item.prior_state.as_ref().is_some_and(|p| p.was_active) {
                    return Ok(true);
                }
                if let Ok(Some(t)) = self.fetch_task(&validated)
                    && !t.is_active()
                {
                    return Ok(true);
                }
                self.stop_task(&validated)?;
                Ok(true)
            }
            CommittedKind::Stop => {
                if item.prior_state.as_ref().is_some_and(|p| !p.was_active) {
                    return Ok(true);
                }
                if let Ok(Some(t)) = self.fetch_task(&validated)
                    && t.is_active()
                {
                    return Ok(true);
                }
                self.start_task(&validated)?;
                Ok(true)
            }
            CommittedKind::Annotate => {
                let Some(ref note) = item.annotation else {
                    return Ok(false);
                };
                self.denotate_task(&validated, note)?;
                Ok(true)
            }
            CommittedKind::Snooze => {
                let Some(ref prior) = item.prior_state else {
                    return Ok(false);
                };
                let restore = TaskUpdate {
                    wait: Some(prior.wait.clone().unwrap_or_default()),
                    ..Default::default()
                };
                self.update_task_receipt(&validated, &restore, "23:59:59")?;
                Ok(true)
            }
            CommittedKind::Update => {
                let Some(ref prior) = item.prior_state else {
                    return Ok(false);
                };
                let current_tags = self
                    .fetch_task(&validated)?
                    .map(|t| t.tags)
                    .unwrap_or_default();
                let add_tags: Vec<String> = prior
                    .tags
                    .iter()
                    .filter(|t| !current_tags.contains(*t))
                    .cloned()
                    .collect();
                let remove_tags: Vec<String> = current_tags
                    .iter()
                    .filter(|t| !prior.tags.contains(*t))
                    .cloned()
                    .collect();
                let restore = TaskUpdate {
                    description: Some(prior.description.clone()),
                    project: Some(prior.project.clone().unwrap_or_default()),
                    due: Some(prior.due.clone().unwrap_or_default()),
                    wait: Some(prior.wait.clone().unwrap_or_default()),
                    priority: Some(prior.priority.as_deref().and_then(Priority::parse_loose)),
                    add_tags,
                    remove_tags,
                    annotate: None,
                };
                self.update_task_receipt(&validated, &restore, "23:59:59")?;
                if let Some(ref note) = item.annotation {
                    self.denotate_task(&validated, note)?;
                }
                Ok(true)
            }
        }
    }

    /// `task <uuid> modify status:pending`: returns a completed or deleted task to pending
    /// (Taskwarrior clears its `end` date and keeps `start` and `wait`).
    fn set_status_pending(&self, validated_uuid: &str) -> Result<(), TaskwarriorError> {
        let args = vec![
            "rc.verbose=nothing".to_string(),
            validated_uuid.to_string(),
            "modify".to_string(),
            "status:pending".to_string(),
        ];
        let out = self.run_raw(&args)?;
        if !out.status.success() {
            return Err(TaskwarriorError::CommandFailed {
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(())
    }

    /// Restart a task that was active before `item`'s mutation and is no longer active now
    /// (`task done` clears `start`). The restarted task gets a fresh start time.
    fn restart_if_was_active(
        &self,
        validated_uuid: &str,
        item: &CommittedItem,
    ) -> Result<(), TaskwarriorError> {
        if !item.prior_state.as_ref().is_some_and(|p| p.was_active) {
            return Ok(());
        }
        if self
            .fetch_task(validated_uuid)?
            .is_some_and(|t| !t.is_active())
        {
            self.start_task(validated_uuid)?;
        }
        Ok(())
    }

    /// Undo the most recently committed batch from `flock`-protected `history.jsonl`.
    /// Reverts items in reverse order. Every item is attempted; if any fails, the batch is
    /// rewritten with only the items that failed, so the next `undo` does not repeat the ones
    /// already reverted.
    /// Damage noticed in the history file (unreadable newer lines, a failed rewrite) is reported in
    /// `UndoBatchReport::history_warnings` or `TaskwarriorError::UndoIncomplete`, never dropped.
    pub fn undo_last_batch(
        &self,
        state_dir: &Path,
    ) -> Result<Option<UndoBatchReport>, TaskwarriorError> {
        let _lock = acquire_history_lock(state_dir)?;
        let Some(UndoBatchReport {
            mut batch,
            mut history_warnings,
        }) = peek_last_undo_batch_unlocked(state_dir)?
        else {
            return Ok(None);
        };
        let mut remaining_indices = Vec::new();
        let mut first_err: Option<TaskwarriorError> = None;

        for idx in (0..batch.items.len()).rev() {
            match self.revert_item(&batch.items[idx]) {
                Ok(true) => {}
                Ok(false) => {
                    batch.items[idx].warning = Some(
                        "not reverted (legacy history entry had no prior state or UUID)"
                            .to_string(),
                    );
                }
                Err(err) => {
                    remaining_indices.push(idx);
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }

        if let Some(err) = first_err {
            remaining_indices.sort_unstable();
            let un_reverted: Vec<CommittedItem> = remaining_indices
                .into_iter()
                .map(|i| batch.items[i].clone())
                .collect();
            if let Err(e) = replace_undo_batch_unlocked(state_dir, &batch.batch_id, &un_reverted) {
                history_warnings.push(format!(
                    "could not record which items of batch {} were already reverted, so the next undo will retry all of them: {e}",
                    short_id(&batch.batch_id)
                ));
            }
            return Err(TaskwarriorError::UndoIncomplete {
                reason: err.to_string(),
                history_warnings,
            });
        }

        remove_undo_batch_unlocked(state_dir, &batch.batch_id)?;
        Ok(Some(UndoBatchReport {
            batch,
            history_warnings,
        }))
    }
}

/// The batch `undo` acts on, plus any damage noticed in `history.jsonl` along the way.
/// Serializes as the batch's own fields with an extra `history_warnings` array when non-empty.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct UndoBatchReport {
    #[serde(flatten)]
    pub batch: UndoBatch,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub history_warnings: Vec<String>,
}

pub fn history_path(state_dir: &Path) -> PathBuf {
    state_dir.join("history.jsonl")
}

struct FileLockGuard {
    file: File,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: file descriptor is valid and owned by this guard.
            unsafe {
                let _ = libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

#[cfg(unix)]
fn acquire_history_lock(state_dir: &Path) -> Result<FileLockGuard, TaskwarriorError> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    ensure_private_dir(state_dir)?;
    let lock_path = state_dir.join("history.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(lock_path)?;
    // SAFETY: flock on an open file descriptor owned by this guard; unlocked on File drop.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if rc != 0 {
        return Err(TaskwarriorError::Io(std::io::Error::last_os_error()));
    }
    Ok(FileLockGuard { file })
}

#[cfg(not(unix))]
fn acquire_history_lock(state_dir: &Path) -> Result<FileLockGuard, TaskwarriorError> {
    ensure_private_dir(state_dir)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(state_dir.join("history.lock"))?;
    Ok(FileLockGuard { file })
}

/// Batches kept in `history.jsonl`; older ones can no longer be undone.
const MAX_HISTORY_LINES: usize = 2_000;
/// `append_undo_batch` lets the history grow this far past `MAX_HISTORY_LINES` before trimming
/// back to the cap, so the file is rewritten once per this many appends rather than every time.
const HISTORY_TRIM_MARGIN: usize = 200;

pub fn append_undo_batch(state_dir: &Path, batch: &UndoBatch) -> Result<(), TaskwarriorError> {
    let _lock = acquire_history_lock(state_dir)?;
    let path = history_path(state_dir);

    let existing_lines = match fs::read(&path) {
        Ok(bytes) => bytes
            .split(|&b| b == b'\n')
            .filter(|line| !line.trim_ascii().is_empty())
            .count(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e.into()),
    };
    if existing_lines >= MAX_HISTORY_LINES + HISTORY_TRIM_MARGIN {
        let mut kept = read_history_lines(&path)?;
        kept.push(serde_json::to_string(batch)?);
        kept.drain(..kept.len().saturating_sub(MAX_HISTORY_LINES));
        let mut out = kept.join("\n");
        out.push('\n');
        write_private_file_atomic(&path, out.as_bytes(), true)?;
        return Ok(());
    }

    // If a crash left an unterminated fragment at the end of `history.jsonl`, start with a
    // newline so this batch is not glued onto the torn line.
    let needs_leading_newline = if let Ok(mut f) = File::open(&path)
        && let Ok(meta) = f.metadata()
        && meta.len() > 0
    {
        f.seek(SeekFrom::End(-1)).is_ok() && {
            let mut last = [0u8; 1];
            f.read_exact(&mut last).is_ok() && last[0] != b'\n'
        }
    } else {
        false
    };

    let mut file = open_private_append(&path)?;
    let mut line = String::new();
    if needs_leading_newline {
        line.push('\n');
    }
    line.push_str(&serde_json::to_string(batch)?);
    line.push('\n');
    file.write_all(line.as_bytes())?;
    file.sync_data()?;
    Ok(())
}

pub fn peek_last_undo_batch(state_dir: &Path) -> Result<Option<UndoBatchReport>, TaskwarriorError> {
    let _lock = acquire_history_lock(state_dir)?;
    peek_last_undo_batch_unlocked(state_dir)
}

fn read_history_lines(path: &Path) -> Result<Vec<String>, TaskwarriorError> {
    let bytes = fs::read(path)?;
    Ok(bytes
        .split(|&b| b == b'\n')
        .map(|slice| String::from_utf8_lossy(slice).trim().to_string())
        .filter(|s| !s.is_empty())
        .collect())
}

/// Return the newest parseable batch. Unreadable lines after it are skipped rather than wedging
/// undo permanently, but reported: they may be a newer batch that this undo will not touch.
fn peek_last_undo_batch_unlocked(
    state_dir: &Path,
) -> Result<Option<UndoBatchReport>, TaskwarriorError> {
    let path = history_path(state_dir);
    if !path.exists() {
        return Ok(None);
    }
    let lines = read_history_lines(&path)?;
    for (skipped, line) in lines.iter().rev().enumerate() {
        if let Ok(batch) = serde_json::from_str::<UndoBatch>(line) {
            let mut history_warnings = Vec::new();
            if skipped > 0 {
                history_warnings.push(format!(
                    "skipped {skipped} unreadable line(s) at the end of {}; they may hold a newer batch that this undo does not revert",
                    path.display()
                ));
            }
            return Ok(Some(UndoBatchReport {
                batch,
                history_warnings,
            }));
        }
    }
    Ok(None)
}

fn remove_undo_batch_unlocked(
    state_dir: &Path,
    target_batch_id: &str,
) -> Result<Option<UndoBatch>, TaskwarriorError> {
    let path = history_path(state_dir);
    if !path.exists() {
        return Ok(None);
    }
    let lines = read_history_lines(&path)?;
    let mut kept = Vec::new();
    let mut removed = None;

    for line in lines {
        match serde_json::from_str::<UndoBatch>(&line) {
            Ok(batch) if removed.is_none() && batch.batch_id == target_batch_id => {
                removed = Some(batch);
            }
            Ok(_) | Err(_) => {
                // Preserve valid and unparseable lines alike so corrupt fragments don't lose data.
                kept.push(line);
            }
        }
    }

    if kept.len() > MAX_HISTORY_LINES {
        kept.drain(..kept.len() - MAX_HISTORY_LINES);
    }

    let mut remaining = kept.join("\n");
    if !remaining.is_empty() {
        remaining.push('\n');
    }
    write_private_file_atomic(&path, remaining.as_bytes(), true)?;
    Ok(removed)
}

fn replace_undo_batch_unlocked(
    state_dir: &Path,
    target_batch_id: &str,
    remaining_items: &[CommittedItem],
) -> Result<(), TaskwarriorError> {
    let path = history_path(state_dir);
    if !path.exists() {
        return Ok(());
    }
    let lines = read_history_lines(&path)?;
    let mut kept = Vec::new();
    for line in lines {
        if let Ok(mut batch) = serde_json::from_str::<UndoBatch>(&line)
            && batch.batch_id == target_batch_id
        {
            if !remaining_items.is_empty() {
                batch.items = remaining_items.to_vec();
                kept.push(serde_json::to_string(&batch)?);
            }
            continue;
        }
        kept.push(line);
    }
    let mut out = kept.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    write_private_file_atomic(&path, out.as_bytes(), true)?;
    Ok(())
}

pub fn pop_last_undo_batch(state_dir: &Path) -> Result<Option<UndoBatch>, TaskwarriorError> {
    let _lock = acquire_history_lock(state_dir)?;
    let Some(last) = peek_last_undo_batch_unlocked(state_dir)? else {
        return Ok(None);
    };
    remove_undo_batch_unlocked(state_dir, &last.batch.batch_id)
}

/// Guard for unit tests that need a real `task` binary. Panics under CI (which installs
/// Taskwarrior on purpose) and otherwise prints a visible skip notice, written straight to the
/// stderr handle so the test harness does not capture it.
#[cfg(test)]
pub(crate) fn task_available_for_tests(test_name: &str) -> bool {
    let installed = Command::new("task")
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success());
    if installed {
        return true;
    }
    if std::env::var_os("CI").is_some() {
        panic!("Taskwarrior (`task`) is required in CI; refusing to skip `{test_name}`");
    }
    let _ = writeln!(
        std::io::stderr(),
        "SKIPPED (task not installed): {test_name}"
    );
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A file named `task` in `dir` with the given mode; never run.
    #[cfg(unix)]
    fn substitute_task(dir: &Path, mode: u32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(dir).unwrap();
        let bin = dir.join("task");
        fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(mode)).unwrap();
        bin
    }

    #[cfg(unix)]
    #[test]
    fn task_missing_from_path_is_found_in_the_well_known_install_locations() {
        let tmp = TempDir::new().unwrap();
        let empty_path_dir = tmp.path().join("minimal-path");
        fs::create_dir_all(&empty_path_dir).unwrap();
        let fallback = tmp.path().join("homebrew-bin");
        let fallback_task = substitute_task(&fallback, 0o755);
        let minimal_path = Some(std::env::join_paths([&empty_path_dir]).unwrap());

        // A hotkey daemon's minimal PATH lacks `task`: the install location is used instead.
        assert_eq!(
            resolve_task_bin(None, minimal_path.clone(), std::slice::from_ref(&fallback)),
            fallback_task
        );
        // No PATH at all behaves the same.
        assert_eq!(
            resolve_task_bin(None, None, std::slice::from_ref(&fallback)),
            fallback_task
        );

        // `task` on PATH keeps the bare name, so the lookup happens exactly as before.
        let on_path_dir = tmp.path().join("user-bin");
        substitute_task(&on_path_dir, 0o755);
        let path_with_task = Some(std::env::join_paths([&empty_path_dir, &on_path_dir]).unwrap());
        assert_eq!(
            resolve_task_bin(None, path_with_task, std::slice::from_ref(&fallback)),
            PathBuf::from("task")
        );

        // TASKVOICE_TASK_BIN wins over everything; a blank value is ignored.
        let pinned = tmp.path().join("pinned/task");
        assert_eq!(
            resolve_task_bin(
                Some(pinned.clone().into_os_string()),
                minimal_path.clone(),
                std::slice::from_ref(&fallback)
            ),
            pinned
        );
        assert_eq!(
            resolve_task_bin(
                Some(" ".into()),
                minimal_path.clone(),
                std::slice::from_ref(&fallback)
            ),
            fallback_task
        );

        // A non-executable file is not a match; nothing found keeps the name for a NotFound error.
        let not_executable = tmp.path().join("not-executable");
        substitute_task(&not_executable, 0o644);
        assert_eq!(
            resolve_task_bin(None, minimal_path, &[not_executable]),
            PathBuf::from("task")
        );

        // The resolved absolute path of a client pointed at a path is that path.
        let client = TaskwarriorClient {
            task_bin: fallback_task.clone(),
            ..TaskwarriorClient::default()
        };
        assert_eq!(client.resolved_bin_path(), Some(fallback_task));
        let missing = TaskwarriorClient {
            task_bin: tmp.path().join("no-such-task"),
            ..TaskwarriorClient::default()
        };
        assert_eq!(missing.resolved_bin_path(), None);
    }

    #[test]
    fn normalize_due_handles_date_only_datetimes_and_dst_offsets() {
        assert_eq!(
            normalize_due("2026-12-11", "23:59:59").unwrap(),
            "2026-12-11T23:59:59"
        );
        assert_eq!(
            normalize_due("2026-12-11", "18:00:00").unwrap(),
            "2026-12-11T18:00:00"
        );
        assert_eq!(
            normalize_due("2026-12-11T14:30", "23:59:59").unwrap(),
            "2026-12-11T14:30:00"
        );
        // DST fold instants in Europe/Berlin remain distinct UTC timestamps.
        let fold_a = normalize_due("2026-10-25T02:30:00+02:00", "23:59:59").unwrap();
        let fold_b = normalize_due("2026-10-25T02:30:00+01:00", "23:59:59").unwrap();
        assert_ne!(fold_a, fold_b);
        assert_eq!(fold_a, "2026-10-25T00:30:00Z");
        assert_eq!(fold_b, "2026-10-25T01:30:00Z");
        assert!(normalize_due("next Friday", "23:59:59").is_err());
    }

    #[test]
    fn build_item_args_uses_double_dash_safety_global_override_and_wait() {
        let item = StructuredItem {
            kind: ItemKind::Todo,
            description: "Fix due:tomorrow +urgent (x:y) parsing bug".into(),
            target: None,
            project: Some("my / Paper 2026!".into()),
            due: Some("2026-12-11".into()),
            wait: Some("2026-12-08".into()),
            priority: Some(Priority::H),
            tags: vec!["#CUDA".into(), "+gpu kernel".into(), "pending".into()],
        };
        let opts = CommitOptions {
            default_project: Some("fallback".into()),
            default_tags: vec!["research".into()],
            default_due_time: "23:59:59".into(),
            finding_tag: "finding".into(),
            ..Default::default()
        };

        let built = build_item_args(&item, &opts).unwrap();
        assert_eq!(built.project.as_deref(), Some("my-Paper-2026"));
        assert_eq!(built.due.as_deref(), Some("2026-12-11T23:59:59"));
        assert_eq!(built.wait.as_deref(), Some("2026-12-08T09:00:00"));
        assert_eq!(built.tags, vec!["research", "cuda", "gpu_kernel"]);
        assert_eq!(
            built.args,
            vec![
                "add",
                "project:my-Paper-2026",
                "due:2026-12-11T23:59:59",
                "wait:2026-12-08T09:00:00",
                "priority:H",
                "+research",
                "+cuda",
                "+gpu_kernel",
                "--",
                "Fix due:tomorrow +urgent (x:y) parsing bug",
            ]
        );

        // Explicit empty project string means global (`project:` clears any native default.project).
        let global_item = StructuredItem {
            kind: ItemKind::Todo,
            description: "Buy coffee beans".into(),
            target: None,
            project: Some(String::new()),
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
        };
        let built_global = build_item_args(&global_item, &opts).unwrap();
        assert_eq!(built_global.project, None);
        assert!(built_global.args.iter().any(|a| a == "project:"));
    }

    #[test]
    fn finding_routes_to_log_without_priority_and_configurable_tag() {
        let item = StructuredItem {
            kind: ItemKind::Finding,
            description: "Cosine warmup diverged at lr=1e-2".into(),
            target: None,
            project: None,
            due: Some("2026-12-11".into()),
            wait: None,
            priority: Some(Priority::H),
            tags: vec!["ablation".into(), "note".into()],
        };
        let opts = CommitOptions {
            default_project: Some("llm-paper".into()),
            finding_tag: "note".into(),
            ..Default::default()
        };
        let built = build_item_args(&item, &opts).unwrap();
        assert_eq!(built.project.as_deref(), Some("llm-paper"));
        assert_eq!(built.due, None);
        assert_eq!(built.priority, None);
        assert_eq!(built.tags, vec!["note", "ablation"]);
        assert_eq!(
            built.args,
            vec![
                "log",
                "project:llm-paper",
                "+note",
                "+ablation",
                "--",
                "Cosine warmup diverged at lr=1e-2",
            ]
        );
    }

    #[test]
    fn receipt_parser_extracts_id_and_uuid() {
        let (id, uuid) = parse_mutation_receipt(
            "Created task 42.\nCreated task 123e4567-e89b-12d3-a456-426614174000.\n",
            "",
        );
        assert_eq!(id, Some(42));
        assert_eq!(
            uuid.as_deref(),
            Some("123e4567-e89b-12d3-a456-426614174000")
        );

        let (id2, uuid2) =
            parse_mutation_receipt("Logged task 987e6543-e21b-12d3-a456-426614174000.\n", "");
        assert_eq!(id2, None);
        assert_eq!(
            uuid2.as_deref(),
            Some("987e6543-e21b-12d3-a456-426614174000")
        );
    }

    #[test]
    fn undo_history_exact_batch_removal_and_corrupt_tail_tolerance() {
        let tmp = TempDir::new().unwrap();
        let batch1 = UndoBatch {
            batch_id: "b1".into(),
            timestamp: Utc::now(),
            source: Some("voice".into()),
            project: Some("p1".into()),
            finding_tag: "finding".into(),
            items: vec![],
        };
        let batch2 = UndoBatch {
            batch_id: "b2".into(),
            timestamp: Utc::now(),
            source: Some("mcp".into()),
            project: Some("p2".into()),
            finding_tag: "finding".into(),
            items: vec![],
        };
        append_undo_batch(tmp.path(), &batch1).unwrap();
        append_undo_batch(tmp.path(), &batch2).unwrap();

        // Append a corrupt trailing line; peek must still recover b2.
        let mut f = OpenOptions::new()
            .append(true)
            .open(history_path(tmp.path()))
            .unwrap();
        writeln!(f, "{{\"truncated\": ").unwrap();

        let peeked = peek_last_undo_batch(tmp.path()).unwrap().unwrap();
        assert_eq!(peeked.batch.batch_id, "b2");
        assert_eq!(
            peeked.history_warnings.len(),
            1,
            "corrupt tail must be reported"
        );
        // Removing b1 specifically leaves b2 intact.
        remove_undo_batch_unlocked(tmp.path(), "b1").unwrap();
        assert_eq!(
            pop_last_undo_batch(tmp.path()).unwrap().unwrap().batch_id,
            "b2"
        );
        assert!(pop_last_undo_batch(tmp.path()).unwrap().is_none());
    }

    #[test]
    fn identifier_validation_canonicalizes_uuids_and_blocks_injection() {
        assert_eq!(validate_task_identifier("42").unwrap(), "42");
        assert_eq!(validate_task_identifier("#7").unwrap(), "7");
        // Compact/braced UUID forms are canonicalized to hyphenated lowercase.
        assert_eq!(
            validate_task_identifier("123E4567E89B12D3A456426614174000").unwrap(),
            "123e4567-e89b-12d3-a456-426614174000"
        );
        assert!(validate_task_identifier("0").is_err());
        assert!(validate_task_identifier("1 or 2").is_err());
        assert!(validate_task_identifier("project:foo").is_err());
        assert!(validate_task_identifier("").is_err());
    }

    #[test]
    fn format_due_pill_covers_relative_days_and_clock_times() {
        let now = Local
            .with_ymd_and_hms(2026, 12, 6, 10, 0, 0)
            .single()
            .unwrap();
        assert_eq!(format_due_pill("2026-12-06T23:59:59", now), "Today");
        assert_eq!(format_due_pill("2026-12-06T15:30:00", now), "Today 15:30");
        assert_eq!(format_due_pill("2026-12-07T23:59:59", now), "Tomorrow");
        assert_eq!(format_due_pill("2026-12-05T23:59:59", now), "Yesterday");
        assert_eq!(
            format_due_pill("2026-12-11T23:59:59", now),
            "Fri Dec 11 · in 5d"
        );
        assert_eq!(
            format_due_pill("2026-12-03T23:59:59", now),
            "Thu Dec 03 · 3d ago"
        );
    }

    #[test]
    fn real_taskwarrior_exact_project_isolation_annotations_and_undo_if_installed() {
        if !task_available_for_tests(
            "real_taskwarrior_exact_project_isolation_annotations_and_undo_if_installed",
        ) {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let taskrc = tmp.path().join("taskrc");
        let data = tmp.path().join("data");
        let state = tmp.path().join("state");
        fs::create_dir_all(&data).unwrap();
        fs::write(&taskrc, format!("data.location={}\n", data.display())).unwrap();

        let tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);

        // Create tasks in `paper`, `paper.sub`, and sibling `paper-private`.
        let opts_paper = CommitOptions {
            default_project: Some("paper".into()),
            finding_tag: "finding".into(),
            raw_transcript: Some("Uh benchmark RoPE on 8xH100 and log OOM note".into()),
            git_ref: Some("main@a1b2c3d".into()),
            ..Default::default()
        };
        let batch = tw
            .commit_batch(
                &[
                    StructuredItem {
                        kind: ItemKind::Todo,
                        description: "Benchmark RoPE".into(),
                        target: None,
                        project: None,
                        due: Some("2026-12-20".into()),
                        wait: None,
                        priority: Some(Priority::H),
                        tags: vec!["gpu".into()],
                    },
                    StructuredItem {
                        kind: ItemKind::Finding,
                        description: "Batch 64 OOMed".into(),
                        target: None,
                        project: None,
                        due: None,
                        wait: None,
                        priority: Some(Priority::H), // must be cleared on Finding receipt
                        tags: vec![],
                    },
                ],
                &opts_paper,
                &state,
            )
            .unwrap();
        assert_eq!(batch.items.len(), 2);
        assert!(batch.items[0].id.is_some());
        assert_eq!(batch.items[1].priority, None);

        // Sibling project `paper-private` must not leak into the `paper` export.
        tw.commit_item(
            &StructuredItem {
                kind: ItemKind::Todo,
                description: "Secret sibling task".into(),
                target: None,
                project: Some("paper-private".into()),
                due: None,
                wait: None,
                priority: None,
                tags: vec![],
            },
            &CommitOptions::default(),
        )
        .unwrap();
        // Subproject `paper.sub` matches `paper`.
        tw.commit_item(
            &StructuredItem {
                kind: ItemKind::Todo,
                description: "Subproject ablation".into(),
                target: None,
                project: Some("paper.sub".into()),
                due: None,
                wait: None,
                priority: None,
                tags: vec![],
            },
            &CommitOptions::default(),
        )
        .unwrap();

        let exported_paper = tw
            .export_tasks(Some("paper"), Some("pending"), None)
            .unwrap();
        assert_eq!(exported_paper.len(), 2);
        assert!(
            exported_paper
                .iter()
                .any(|t| t.description == "Benchmark RoPE")
        );
        assert!(
            exported_paper
                .iter()
                .any(|t| t.description == "Subproject ablation")
        );
        assert!(
            !exported_paper
                .iter()
                .any(|t| t.description == "Secret sibling task")
        );

        // The git and transcript annotations landed on the finding.
        let findings = tw
            .export_tasks(Some("paper"), Some("completed"), Some("finding"))
            .unwrap();
        assert_eq!(findings.len(), 1);
        assert!(
            findings[0]
                .annotations
                .iter()
                .any(|a| a.description == "git: main@a1b2c3d")
        );

        // Verify start / stop / snooze / no-op update rejection.
        let todo_uuid = batch.items[0].uuid.as_deref().unwrap();
        assert!(
            tw.update_task(todo_uuid, &TaskUpdate::default(), "23:59:59")
                .is_err()
        );
        tw.start_task(todo_uuid).unwrap();
        assert!(tw.fetch_task(todo_uuid).unwrap().unwrap().is_active());
        tw.stop_task(todo_uuid).unwrap();
        assert!(!tw.fetch_task(todo_uuid).unwrap().unwrap().is_active());

        // Undo the initial batch cleanly.
        let undone = tw.undo_last_batch(&state).unwrap().unwrap();
        assert_eq!(undone.batch.items.len(), 2);
        assert!(undone.history_warnings.is_empty());
    }

    #[test]
    fn format_transcript_annotation_normalizes_and_deduplicates() {
        assert_eq!(
            format_transcript_annotation("  uh buy\nmilk tomorrow  ", "Buy milk"),
            Some("transcript: uh buy milk tomorrow".into())
        );
        assert_eq!(format_transcript_annotation("Buy milk", "buy milk"), None);
        assert_eq!(format_transcript_annotation("   ", "Buy milk"), None);
    }

    #[test]
    fn normalize_due_in_tz_rejects_nonexistent_dst_spring_forward_wall_time() {
        #[derive(Clone, Copy, Debug)]
        struct SpringForwardTz;

        impl TimeZone for SpringForwardTz {
            type Offset = chrono::FixedOffset;

            fn from_offset(_offset: &Self::Offset) -> Self {
                Self
            }

            fn offset_from_local_date(
                &self,
                _local: &chrono::NaiveDate,
            ) -> chrono::MappedLocalTime<Self::Offset> {
                chrono::MappedLocalTime::Single(chrono::FixedOffset::east_opt(3600).unwrap())
            }

            fn offset_from_local_datetime(
                &self,
                local: &NaiveDateTime,
            ) -> chrono::MappedLocalTime<Self::Offset> {
                // Simulate a DST spring-forward gap on 2026-03-29 02:00..03:00.
                let gap_start =
                    NaiveDateTime::parse_from_str("2026-03-29T02:00:00", "%Y-%m-%dT%H:%M:%S")
                        .unwrap();
                let gap_end =
                    NaiveDateTime::parse_from_str("2026-03-29T03:00:00", "%Y-%m-%dT%H:%M:%S")
                        .unwrap();
                if *local >= gap_start && *local < gap_end {
                    chrono::MappedLocalTime::None
                } else {
                    chrono::MappedLocalTime::Single(chrono::FixedOffset::east_opt(3600).unwrap())
                }
            }

            fn offset_from_utc_date(&self, _utc: &chrono::NaiveDate) -> Self::Offset {
                chrono::FixedOffset::east_opt(3600).unwrap()
            }

            fn offset_from_utc_datetime(&self, _utc: &NaiveDateTime) -> Self::Offset {
                chrono::FixedOffset::east_opt(3600).unwrap()
            }
        }

        let err =
            normalize_due_in_tz("2026-03-29T02:30:00", "23:59:59", &SpringForwardTz).unwrap_err();
        assert!(matches!(err, TaskwarriorError::InvalidDue { .. }));
        let ok = normalize_due_in_tz("2026-03-29T03:30:00", "23:59:59", &SpringForwardTz).unwrap();
        assert_eq!(ok, "2026-03-29T03:30:00");
    }

    #[test]
    fn history_torn_tail_survives_append_and_undo_reverts_newest_batch() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path();
        let b1 = UndoBatch {
            batch_id: "batch-1".into(),
            timestamp: Utc::now(),
            project: None,
            finding_tag: "finding".into(),
            source: Some("test".into()),
            items: vec![],
        };
        let b2 = UndoBatch {
            batch_id: "batch-2".into(),
            timestamp: Utc::now(),
            project: None,
            finding_tag: "finding".into(),
            source: Some("test".into()),
            items: vec![],
        };

        append_undo_batch(state, &b1).unwrap();
        // Inject an unterminated corrupt JSON fragment (no trailing newline).
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(history_path(state))
            .unwrap();
        f.write_all(b"{\"batch_id\":\"torn-tail-no-newline")
            .unwrap();
        drop(f);

        append_undo_batch(state, &b2).unwrap();
        let popped = pop_last_undo_batch(state).unwrap().unwrap();
        assert_eq!(popped.batch_id, "batch-2");
        let prev = peek_last_undo_batch(state).unwrap().unwrap();
        assert_eq!(prev.batch.batch_id, "batch-1");
        // The torn fragment now sits after batch-1, so acting on batch-1 must say so.
        assert_eq!(prev.history_warnings.len(), 1);
    }

    #[test]
    fn precommit_validation_global_project_mixed_transcript_and_real_undo() {
        if !task_available_for_tests(
            "precommit_validation_global_project_mixed_transcript_and_real_undo",
        ) {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let data = tmp.path().join("data");
        let state = tmp.path().join("state");
        let taskrc = tmp.path().join("taskrc");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&state).unwrap();
        // Set default.project=work in taskrc to prove `--global` overrides it.
        fs::write(
            &taskrc,
            format!("data.location={}\ndefault.project=work\n", data.display()),
        )
        .unwrap();

        let tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);

        // Pre-commit validation rejects [valid Todo, empty Update] with no Taskwarrior write.
        let invalid_batch = vec![
            StructuredItem {
                kind: ItemKind::Todo,
                description: "Should never be created".into(),
                target: None,
                project: None,
                due: None,
                wait: None,
                priority: None,
                tags: vec![],
            },
            StructuredItem {
                kind: ItemKind::Update,
                description: String::new(),
                target: Some("1".into()),
                project: None,
                due: None,
                wait: None,
                priority: None,
                tags: vec![],
            },
        ];
        assert!(
            tw.commit_batch_with_source(&invalid_batch, &CommitOptions::default(), &state, None)
                .is_err()
        );
        assert!(
            tw.export_tasks(None, Some("pending"), None)
                .unwrap()
                .is_empty()
        );

        // `--global` (`project: Some("")`) clears `default.project=work` cleanly.
        let global_opts = CommitOptions {
            default_project: Some("work".into()),
            ..Default::default()
        };
        let global_batch = tw
            .commit_batch_with_source(
                &[StructuredItem {
                    kind: ItemKind::Todo,
                    description: "Buy milk globally".into(),
                    target: None,
                    project: Some(String::new()),
                    due: None,
                    wait: None,
                    priority: Some(Priority::L),
                    tags: vec!["errand".into()],
                }],
                &global_opts,
                &state,
                Some("test"),
            )
            .unwrap();
        let global_uuid = global_batch.items[0].uuid.clone().unwrap();
        let fetched_global = tw.fetch_task(&global_uuid).unwrap().unwrap();
        assert_eq!(
            fetched_global.project, None,
            "--global must clear default.project"
        );

        // Mixed-project batch suppresses `raw_transcript` annotation to prevent cross-project leaks.
        let mixed_opts = CommitOptions {
            default_project: Some("alpha".into()),
            raw_transcript: Some("secret alpha and beta combined speech".into()),
            ..Default::default()
        };
        let mixed = tw
            .commit_batch_with_source(
                &[
                    StructuredItem {
                        kind: ItemKind::Todo,
                        description: "Alpha task".into(),
                        target: None,
                        project: Some("alpha".into()),
                        due: None,
                        wait: None,
                        priority: None,
                        tags: vec![],
                    },
                    StructuredItem {
                        kind: ItemKind::Todo,
                        description: "Beta task".into(),
                        target: None,
                        project: Some("beta".into()),
                        due: None,
                        wait: None,
                        priority: None,
                        tags: vec![],
                    },
                ],
                &mixed_opts,
                &state,
                Some("test"),
            )
            .unwrap();
        for item in &mixed.items {
            let t = tw
                .fetch_task(item.uuid.as_deref().unwrap())
                .unwrap()
                .unwrap();
            assert!(
                t.annotations.is_empty(),
                "mixed-project batch must suppress raw_transcript annotation"
            );
        }

        // Undo reverts Update, Annotate and Start.
        tw.commit_batch_with_source(
            &[
                StructuredItem {
                    kind: ItemKind::Update,
                    description: "Updated milk task".into(),
                    target: Some(global_uuid.clone()),
                    project: None,
                    due: None,
                    wait: None,
                    priority: Some(Priority::H),
                    tags: vec!["urgent".into()],
                },
                StructuredItem {
                    kind: ItemKind::Annotate,
                    description: "Remember oat milk".into(),
                    target: Some(global_uuid.clone()),
                    project: None,
                    due: None,
                    wait: None,
                    priority: None,
                    tags: vec![],
                },
                StructuredItem {
                    kind: ItemKind::Start,
                    description: String::new(),
                    target: Some(global_uuid.clone()),
                    project: None,
                    due: None,
                    wait: None,
                    priority: None,
                    tags: vec![],
                },
            ],
            &CommitOptions::default(),
            &state,
            Some("test"),
        )
        .unwrap();

        let modified = tw.fetch_task(&global_uuid).unwrap().unwrap();
        assert_eq!(modified.description, "Updated milk task");
        assert_eq!(modified.priority.as_deref(), Some("H"));
        assert!(modified.is_active());
        assert!(
            modified
                .annotations
                .iter()
                .any(|a| a.description == "Remember oat milk")
        );

        // Undo restores description, priority and tags, removes the annotation and stops the timer.
        let undone = tw.undo_last_batch(&state).unwrap().unwrap();
        assert_eq!(undone.batch.items.len(), 3);
        assert!(undone.batch.items.iter().all(|i| i.warning.is_none()));
        let restored = tw.fetch_task(&global_uuid).unwrap().unwrap();
        assert_eq!(restored.description, "Buy milk globally");
        assert_eq!(restored.priority.as_deref(), Some("L"));
        assert!(!restored.is_active());
        assert!(
            !restored
                .annotations
                .iter()
                .any(|a| a.description == "Remember oat milk")
        );
    }

    fn todo(description: &str) -> StructuredItem {
        StructuredItem {
            kind: ItemKind::Todo,
            description: description.into(),
            target: None,
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
        }
    }

    fn empty_batch(batch_id: &str) -> UndoBatch {
        UndoBatch {
            batch_id: batch_id.into(),
            timestamp: Utc::now(),
            source: Some("test".into()),
            project: None,
            finding_tag: "finding".into(),
            items: vec![],
        }
    }

    /// Fresh Taskwarrior store under a temp dir: `(client, taskrc, data_dir, state_dir)`.
    fn isolated_store(tmp: &TempDir) -> (TaskwarriorClient, PathBuf, PathBuf, PathBuf) {
        let taskrc = tmp.path().join("taskrc");
        let data = tmp.path().join("data");
        let state = tmp.path().join("state");
        fs::create_dir_all(&data).unwrap();
        fs::write(&taskrc, format!("data.location={}\n", data.display())).unwrap();
        let tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);
        (tw, taskrc, data, state)
    }

    #[cfg(unix)]
    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn batch_commit_resolves_distinct_working_ids_for_multiple_todos() {
        if !task_available_for_tests(
            "batch_commit_resolves_distinct_working_ids_for_multiple_todos",
        ) {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let (tw, _, _, state) = isolated_store(&tmp);
        let opts = CommitOptions::default();

        let first = tw
            .commit_batch(&[todo("Alpha one"), todo("Alpha two")], &opts, &state)
            .unwrap();
        let second = tw
            .commit_batch(
                &[todo("Beta one"), todo("Beta two"), todo("Beta three")],
                &opts,
                &state,
            )
            .unwrap();

        let mut ids = HashSet::new();
        for item in first.items.iter().chain(&second.items) {
            assert_eq!(item.warning, None, "unexpected warning on {item:?}");
            let id = item.id.unwrap_or_else(|| panic!("missing id on {item:?}"));
            assert!(ids.insert(id), "duplicate id {id}");
        }
        assert_eq!(ids.len(), 5);
    }

    #[test]
    fn sanitizers_keep_unicode_letters_and_still_neutralise_operators() {
        assert_eq!(sanitize_project("Büro").as_deref(), Some("Büro"));
        assert_eq!(sanitize_project("研究").as_deref(), Some("研究"));
        assert_eq!(
            sanitize_project(" Büro /\u{00A0}Ablage ").as_deref(),
            Some("Büro-Ablage")
        );
        assert_eq!(sanitize_tag("Größe").as_deref(), Some("größe"));
        assert_eq!(sanitize_tag("+#Ärger los").as_deref(), Some("ärger_los"));
        // Lowercasing `İ` yields a combining mark, which must not leak into the tag.
        assert_eq!(sanitize_tag("İstanbul").as_deref(), Some("istanbul"));
        // Virtual tags stay rejected regardless of case.
        assert_eq!(sanitize_tag("PENDING"), None);
        assert_eq!(sanitize_tag("+Today"), None);
        assert_eq!(sanitize_project("（）＋"), None);

        let hostile = [
            "x) or (project:y",
            "a b\tc\u{3000}d",
            "due:tomorrow +urgent -x",
            "Büro＋ügé=1 ; rm -rf /",
            "status:pending or 1=1",
            "\"quoted\" 'single' `tick`",
            "a\u{2028}b\u{0085}c",
        ];
        for raw in hostile {
            for clean in [sanitize_project(raw), sanitize_tag(raw)]
                .into_iter()
                .flatten()
            {
                assert!(
                    clean
                        .chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-')),
                    "`{raw}` sanitized to unsafe `{clean}`"
                );
            }
        }
    }

    #[test]
    fn unicode_project_and_tag_round_trip_through_a_real_store() {
        if !task_available_for_tests("unicode_project_and_tag_round_trip_through_a_real_store") {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let (tw, _, _, _) = isolated_store(&tmp);
        let mut item = todo("Aktenordner kaufen");
        item.project = Some("Büro".into());
        item.tags = vec!["Größe".into()];
        let committed = tw.commit_item(&item, &CommitOptions::default()).unwrap();
        assert_eq!(committed.project.as_deref(), Some("Büro"));

        let by_project = tw
            .export_tasks(Some("Büro"), Some("pending"), None)
            .unwrap();
        assert_eq!(by_project.len(), 1);
        assert_eq!(by_project[0].project.as_deref(), Some("Büro"));
        assert_eq!(by_project[0].tags, vec!["größe".to_string()]);
        let by_tag = tw
            .export_tasks(None, Some("pending"), Some("größe"))
            .unwrap();
        assert_eq!(by_tag.len(), 1);
        assert!(tw.list_projects().unwrap().contains(&"Büro".to_string()));
    }

    #[test]
    fn append_trims_history_once_the_cap_is_exceeded_by_the_margin() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path();
        ensure_private_dir(state).unwrap();
        let prefill = MAX_HISTORY_LINES + HISTORY_TRIM_MARGIN - 1;
        let mut lines = String::new();
        for i in 0..prefill {
            lines.push_str(&serde_json::to_string(&empty_batch(&format!("old-{i}"))).unwrap());
            lines.push('\n');
        }
        fs::write(history_path(state), lines).unwrap();
        let ids = || -> Vec<String> {
            read_history_lines(&history_path(state))
                .unwrap()
                .iter()
                .map(|l| serde_json::from_str::<UndoBatch>(l).unwrap().batch_id)
                .collect()
        };

        // Below the threshold the append stays a plain append.
        append_undo_batch(state, &empty_batch("new-1")).unwrap();
        let after_first = ids();
        assert_eq!(after_first.len(), MAX_HISTORY_LINES + HISTORY_TRIM_MARGIN);
        assert_eq!(after_first[0], "old-0");

        // Reaching it trims back to the cap, keeping the newest batches.
        append_undo_batch(state, &empty_batch("new-2")).unwrap();
        let after_second = ids();
        assert_eq!(after_second.len(), MAX_HISTORY_LINES);
        assert_eq!(after_second[after_second.len() - 1], "new-2");
        assert_eq!(after_second[after_second.len() - 2], "new-1");
        assert_eq!(
            after_second[0],
            format!("old-{}", prefill + 2 - MAX_HISTORY_LINES)
        );
        assert_eq!(
            peek_last_undo_batch(state).unwrap().unwrap().batch.batch_id,
            "new-2"
        );
    }

    #[test]
    fn history_lines_in_the_existing_format_still_parse_and_inputs_cannot_say_delete() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        fs::create_dir_all(&state).unwrap();
        // A line exactly as `taskvoice` wrote it before journal kinds existed (including the
        // `done` alias and an update's prior state).
        let line = r#"{"batch_id":"existing-format","timestamp":"2026-12-01T10:00:00Z","source":"record","project":"paper","finding_tag":"finding","items":[{"kind":"todo","id":3,"uuid":"11111111-1111-4111-8111-111111111111","description":"Benchmark RoPE","project":"paper","due":"2026-12-11T23:59:59","priority":"H","tags":["exp"]},{"kind":"update","id":4,"uuid":"22222222-2222-4222-8222-222222222222","description":"Renamed","project":null,"due":null,"priority":null,"tags":[],"prior_state":{"description":"Old","wait":"2026-12-20T09:00:00","priority":"L","tags":["a"],"was_active":false}},{"kind":"done","id":5,"uuid":"33333333-3333-4333-8333-333333333333","description":"Ship it","project":null,"due":null,"priority":null,"tags":[]}]}"#;
        fs::write(history_path(&state), format!("{line}\n")).unwrap();
        let report = peek_last_undo_batch(&state).unwrap().unwrap();
        assert!(report.history_warnings.is_empty());
        let kinds: Vec<CommittedKind> = report.batch.items.iter().map(|i| i.kind).collect();
        assert_eq!(
            kinds,
            [
                CommittedKind::Todo,
                CommittedKind::Update,
                CommittedKind::Complete
            ]
        );
        let prior = report.batch.items[1].prior_state.as_ref().unwrap();
        assert_eq!(prior.wait.as_deref(), Some("2026-12-20T09:00:00"));
        assert_eq!(prior.priority.as_deref(), Some("L"));

        // The journal can say `delete`/`snooze`; the input kind every parser uses cannot.
        for kind in ["delete", "snooze"] {
            assert!(serde_json::from_str::<CommittedKind>(&format!("\"{kind}\"")).is_ok());
            assert!(serde_json::from_str::<ItemKind>(&format!("\"{kind}\"")).is_err());
        }
    }

    #[test]
    fn short_id_never_splits_a_multibyte_character() {
        assert_eq!(short_id("123e4567-e89b-12d3"), "123e4567");
        assert_eq!(short_id("abc"), "abc");
        assert_eq!(short_id(""), "");
        // Eight 2-byte characters plus more: a byte slice at 8 would cut `ü` in half.
        assert_eq!(short_id("aüüüüüüüüü"), "aüüüüüüü");
        assert_eq!(short_id("研究研究研究研究研究"), "研究研究研究研究");
    }

    #[test]
    fn empty_todo_or_finding_description_is_rejected_before_any_write() {
        for kind in [ItemKind::Todo, ItemKind::Finding] {
            let mut item = todo("   ");
            item.kind = kind;
            assert!(matches!(
                build_item_args(&item, &CommitOptions::default()),
                Err(TaskwarriorError::EmptyDescription)
            ));
        }
        let tmp = TempDir::new().unwrap();
        let tw = TaskwarriorClient::with_isolated_store(
            tmp.path().join("no-such-task"),
            &tmp.path().join("taskrc"),
            &tmp.path().join("data"),
        );
        let err = tw
            .commit_batch(
                &[todo("Valid first"), todo("")],
                &CommitOptions::default(),
                &tmp.path().join("state"),
            )
            .unwrap_err();
        assert!(matches!(err, TaskwarriorError::EmptyDescription), "{err}");
        assert_eq!(
            tw.call_count(),
            0,
            "validation must run before the first write"
        );
    }

    #[test]
    fn missing_binary_reports_cause_once_and_other_spawn_errors_keep_their_cause() {
        let tmp = TempDir::new().unwrap();
        let tw = TaskwarriorClient {
            task_bin: tmp.path().join("no-such-task"),
            ..Default::default()
        };
        let err = tw.check_ready().unwrap_err();
        assert!(matches!(err, TaskwarriorError::NotFound { .. }), "{err}");
        assert!(
            std::error::Error::source(&err).is_none(),
            "the cause is already in the message; a source would print it twice"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let not_executable = tmp.path().join("task-not-executable");
            fs::write(&not_executable, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&not_executable, fs::Permissions::from_mode(0o644)).unwrap();
            let tw = TaskwarriorClient {
                task_bin: not_executable,
                ..Default::default()
            };
            let err = tw.check_ready().unwrap_err();
            match &err {
                TaskwarriorError::Spawn { error, .. } => {
                    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
                }
                other => panic!("expected Spawn, got {other:?}"),
            }
            assert!(!err.to_string().contains("not found"), "{err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn completed_since_passes_its_cutoff_to_taskwarrior_with_a_day_of_margin() {
        let tmp = TempDir::new().unwrap();
        let args_file = tmp.path().join("args");
        let script = write_script(
            tmp.path(),
            "task",
            &format!(
                "printf '%s\\n' \"$@\" > '{}'\necho '[]'",
                args_file.display()
            ),
        );
        let tw = TaskwarriorClient {
            task_bin: script,
            ..Default::default()
        };
        let since = Utc.with_ymd_and_hms(2026, 12, 9, 12, 0, 0).unwrap();
        let tasks = tw
            .export_completed_since(Some("paper"), Some("finding"), since)
            .unwrap();
        assert!(tasks.is_empty());
        let args = fs::read_to_string(&args_file).unwrap();
        let args: Vec<&str> = args.lines().collect();
        let filter = "(end.after:20261208T120000Z or entry.after:20261208T120000Z)";
        assert!(args.contains(&"status:completed"), "{args:?}");
        assert!(args.contains(&"+finding"), "{args:?}");
        assert_eq!(args[args.len() - 2..], [filter, "export"], "{args:?}");
    }

    #[test]
    fn completed_since_matches_filtering_the_full_export_in_rust() {
        if !task_available_for_tests("completed_since_matches_filtering_the_full_export_in_rust") {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let (tw, taskrc, data, _state) = isolated_store(&tmp);
        let since = Utc.with_ymd_and_hms(2025, 6, 1, 0, 0, 0).unwrap();
        let task = |n: u32, end: &str, tags: &[&str], project: &str| {
            serde_json::json!({
                "uuid": format!("00000000-0000-4000-8000-{n:012}"),
                "description": format!("task {n}"),
                "status": "completed",
                "entry": "20200101T000000Z",
                "end": end,
                "tags": tags,
                "project": project,
            })
        };
        // Added oldest first except one, as a long-lived store would hold them.
        let seed = serde_json::json!([
            task(1, "20200102T000000Z", &["finding"], "paper"),
            task(2, "20250530T000000Z", &["finding"], "paper"), // before the day of margin
            task(3, "20250531T230000Z", &["finding"], "paper"), // inside the margin, before the cutoff
            task(4, "20250601T000000Z", &["finding"], "paper"), // exactly at the cutoff
            task(5, "20250601T000001Z", &["finding"], "paper"),
            task(6, "20261201T000000Z", &["finding"], "paper"),
            task(7, "20261202T000000Z", &[], "paper"),
            task(8, "20261203T000000Z", &["finding"], "other"),
            task(9, "20250901T000000Z", &["finding"], "paper.sub"),
        ]);
        let mut import = Command::new("task")
            .arg(format!("rc:{}", taskrc.display()))
            .arg(format!("rc.data.location={}", data.display()))
            .args(["rc.confirmation=no", "rc.verbose=nothing", "import", "-"])
            .env("TASKRC", &taskrc)
            .env("TASKDATA", &data)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        import
            .stdin
            .take()
            .unwrap()
            .write_all(seed.to_string().as_bytes())
            .unwrap();
        assert!(import.wait().unwrap().success());

        for (project, tag) in [
            (Some("paper"), Some("finding")),
            (Some("paper"), None),
            (None, Some("finding")),
        ] {
            let mut expected = tw.export_tasks(project, Some("completed"), tag).unwrap();
            let cutoff = since.format(TW_UTC_FORMAT).to_string();
            expected.retain(|t| t.completed_at() >= cutoff.as_str());
            expected.sort_by(|a, b| b.completed_at().cmp(a.completed_at()));
            let actual = tw.export_completed_since(project, tag, since).unwrap();
            let uuids = |tasks: &[TwTask]| tasks.iter().map(|t| t.uuid.clone()).collect::<Vec<_>>();
            assert_eq!(uuids(&actual), uuids(&expected), "{project:?} {tag:?}");
        }

        let paper_findings: Vec<String> = tw
            .export_completed_since(Some("paper"), Some("finding"), since)
            .unwrap()
            .iter()
            .map(|t| t.description.clone())
            .collect();
        assert_eq!(paper_findings, ["task 6", "task 9", "task 5", "task 4"]);

        // The filter Taskwarrior receives already leaves out what is older than the margin.
        let prefiltered = tw
            .export_tasks_filtered(
                Some("paper"),
                Some("completed"),
                Some("finding"),
                Some("(end.after:20250531T000000Z or entry.after:20250531T000000Z)"),
            )
            .unwrap();
        let mut prefiltered: Vec<String> = prefiltered.into_iter().map(|t| t.description).collect();
        prefiltered.sort();
        assert_eq!(
            prefiltered,
            ["task 3", "task 4", "task 5", "task 6", "task 9"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn hung_task_binary_times_out_within_the_deadline() {
        let tmp = TempDir::new().unwrap();
        // `sleep` runs as a grandchild that keeps the output pipes open after `sh` is killed,
        // like a hung Taskwarrior hook would.
        let script = write_script(tmp.path(), "task", "sleep 5");
        let tw = TaskwarriorClient {
            task_bin: script,
            timeout: Duration::from_millis(300),
            ..Default::default()
        };
        let started = Instant::now();
        let err = tw.check_ready().unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            matches!(err, TaskwarriorError::TimedOut { timeout, .. } if timeout == tw.timeout),
            "{err}"
        );
        assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
    }

    #[cfg(unix)]
    #[test]
    fn large_output_on_both_pipes_does_not_deadlock() {
        let tmp = TempDir::new().unwrap();
        // Fill stderr before stdout: draining only stdout first would block on a full pipe.
        let script = write_script(
            tmp.path(),
            "task",
            "head -c 2000000 /dev/zero >&2\nhead -c 3000000 /dev/zero\nexit 3",
        );
        let tw = TaskwarriorClient {
            task_bin: script,
            timeout: Duration::from_secs(20),
            ..Default::default()
        };
        let out = tw.run_raw(&[]).unwrap();
        assert_eq!(out.stdout.len(), 3_000_000);
        assert_eq!(out.stderr.len(), 2_000_000);
        assert_eq!(out.status.code(), Some(3));
    }

    #[cfg(unix)]
    #[test]
    fn partial_batch_error_carries_the_committed_items() {
        if !task_available_for_tests("partial_batch_error_carries_the_committed_items") {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let (_, taskrc, data, state) = isolated_store(&tmp);
        let failing = write_script(
            tmp.path(),
            "task-failing",
            "for arg in \"$@\"; do\n  case \"$arg\" in\n    *\"Third fails\"*) echo \"simulated failure\" >&2; exit 1 ;;\n  esac\ndone\nexec task \"$@\"",
        );
        let tw = TaskwarriorClient::with_isolated_store(failing, &taskrc, &data);
        let items = [
            todo("First lands"),
            todo("Second lands"),
            todo("Third fails"),
            todo("Fourth never runs"),
        ];
        let err = tw
            .commit_batch(&items, &CommitOptions::default(), &state)
            .unwrap_err();
        let TaskwarriorError::PartialBatch {
            committed_batch,
            remaining,
            history_warning,
            reason,
        } = &err
        else {
            panic!("expected PartialBatch, got {err:?}");
        };
        assert!(
            err.to_string().contains("after committing 2 item(s)"),
            "{err}"
        );
        assert!(reason.contains("simulated failure"), "{reason}");
        assert_eq!(history_warning, &None);
        assert_eq!(remaining.as_slice(), &items[2..]);
        let descriptions: Vec<&str> = committed_batch
            .items
            .iter()
            .map(|i| i.description.as_str())
            .collect();
        assert_eq!(descriptions, ["First lands", "Second lands"]);
        for item in &committed_batch.items {
            let uuid = item.uuid.as_deref().expect("committed item has a UUID");
            assert!(tw.fetch_task(uuid).unwrap().is_some());
            assert!(item.id.is_some(), "working ID resolved for {item:?}");
        }
        // The batch in the error is the one recorded for undo.
        let recorded = peek_last_undo_batch(&state).unwrap().unwrap();
        assert_eq!(&recorded.batch, committed_batch.as_ref());
    }

    #[test]
    fn undo_reports_a_corrupt_trailing_history_line_and_the_batch_it_acted_on() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        append_undo_batch(&state, &empty_batch("older-batch")).unwrap();
        let mut f = OpenOptions::new()
            .append(true)
            .open(history_path(&state))
            .unwrap();
        writeln!(f, "{{\"batch_id\": \"newer-but-corrupt").unwrap();
        drop(f);

        // An empty batch needs no Taskwarrior calls, so no binary is required.
        let tw = TaskwarriorClient {
            task_bin: tmp.path().join("no-such-task"),
            ..Default::default()
        };
        let report = tw.undo_last_batch(&state).unwrap().unwrap();
        assert_eq!(report.batch.batch_id, "older-batch");
        assert_eq!(report.history_warnings.len(), 1);
        assert!(
            report.history_warnings[0].contains("skipped 1 unreadable line"),
            "{:?}",
            report.history_warnings
        );
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["batch_id"], "older-batch");
        assert_eq!(json["history_warnings"].as_array().unwrap().len(), 1);
        // A clean report keeps the plain batch JSON shape.
        let clean = UndoBatchReport {
            batch: empty_batch("clean"),
            history_warnings: vec![],
        };
        assert!(
            serde_json::to_value(&clean)
                .unwrap()
                .get("history_warnings")
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn failed_history_rewrite_after_a_partial_undo_is_reported() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        let mut batch = empty_batch("needs-revert");
        batch.items.push(CommittedItem {
            kind: CommittedKind::Todo,
            id: Some(1),
            uuid: Some("123e4567-e89b-12d3-a456-426614174000".into()),
            description: "Cannot be reverted".into(),
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
            annotation: None,
            warning: None,
            prior_state: None,
        });
        append_undo_batch(&state, &batch).unwrap();
        // The substitute `task` fails every revert and, after the history lock was taken, makes
        // the state dir read-only so the follow-up history rewrite fails too.
        let script = write_script(
            tmp.path(),
            "task",
            &format!(
                "chmod 500 '{}'\necho simulated revert failure >&2\nexit 1",
                state.display()
            ),
        );
        let tw = TaskwarriorClient {
            task_bin: script,
            ..Default::default()
        };
        let err = tw.undo_last_batch(&state).unwrap_err();
        let rewrite_blocked = fs::write(state.join("probe"), b"").is_err();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();

        let TaskwarriorError::UndoIncomplete {
            reason,
            history_warnings,
        } = &err
        else {
            panic!("expected UndoIncomplete, got {err:?}");
        };
        assert!(reason.contains("simulated revert failure"), "{reason}");
        if rewrite_blocked {
            assert_eq!(history_warnings.len(), 1, "{history_warnings:?}");
            assert!(err.to_string().contains("could not record"), "{err}");
        } else {
            // Running as root: permissions do not block the rewrite, so there is nothing to report.
            let _ = writeln!(
                std::io::stderr(),
                "note: read-only directory not enforced (root?); rewrite-failure branch not exercised"
            );
        }
    }
}
