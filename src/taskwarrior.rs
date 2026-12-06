use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{DateTime, Local, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::config::{ensure_private_dir, open_private_append, write_private_file_atomic};

/// Unified default local wall-clock time applied to date-only `wait:` values across CLI, LLM,
/// `$EDITOR`, and MCP paths.
pub const DEFAULT_WAIT_TIME: &str = "09:00:00";

#[derive(Debug, Error)]
pub enum TaskwarriorError {
    #[error("taskwarrior binary `{bin}` not found: {source}")]
    NotFound {
        bin: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("taskwarrior command failed (exit {code:?}): {stderr}")]
    CommandFailed { code: Option<i32>, stderr: String },

    #[error("invalid due/wait date `{raw}`: expected YYYY-MM-DD or YYYY-MM-DDTHH:MM:SS")]
    InvalidDue { raw: String },

    #[error("invalid task identifier `{raw}`: expected a positive task ID or UUID")]
    InvalidIdentifier { raw: String },

    #[error("invalid filter `{field}` value `{raw}`")]
    InvalidFilter { field: &'static str, raw: String },

    #[error("no update fields supplied for task `{id}`")]
    NoOpUpdate { id: String },

    #[error("partial batch failure after committing {committed} item(s): {reason}")]
    PartialBatch {
        committed: usize,
        remaining: Vec<StructuredItem>,
        history_warning: Option<String>,
        reason: String,
    },

    #[error("failed to parse taskwarrior export JSON: {0}")]
    ParseExport(#[from] serde_json::Error),

    #[error("I/O error accessing taskvoice history: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemKind {
    Todo,
    Finding,
    #[serde(alias = "done")]
    Complete,
    Update,
    Annotate,
    Start,
    Stop,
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

/// Structured item proposed by the LLM or constructed via CLI.
///
/// Project semantics:
/// - `project: None` → inherit active repository project (`CommitOptions::default_project`).
/// - `project: Some("")` → explicitly **global / no project** (solves personal tasks inside a repo).
/// - `project: Some("name")` → explicit project override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredItem {
    pub kind: ItemKind,
    #[serde(default)]
    pub description: String,
    /// Target numeric ID or UUID for `Complete`, `Update`, `Annotate`, or `Start`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
    /// Native Taskwarrior `wait:` deferral date/datetime (hides task until ready).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CommitOptions {
    pub default_project: Option<String>,
    pub default_tags: Vec<String>,
    pub default_due_time: String,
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

/// Snapshot of a task's fields before an `Update` / `Start` / `Stop` mutation so `undo`
/// can genuinely restore the previous state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PriorTaskState {
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommittedItem {
    pub kind: ItemKind,
    pub id: Option<u64>,
    pub uuid: Option<String>,
    pub description: String,
    pub project: Option<String>,
    pub due: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<String>,
    pub priority: Option<Priority>,
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_state: Option<PriorTaskState>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UndoBatch {
    pub batch_id: String,
    pub timestamp: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub project: Option<String>,
    pub finding_tag: String,
    pub items: Vec<CommittedItem>,
}

/// Optional field updates for modifying an existing Taskwarrior task safely.
#[derive(Debug, Clone, Default)]
pub struct TaskUpdate {
    pub description: Option<String>,
    pub project: Option<String>,
    pub due: Option<String>,
    pub wait: Option<String>,
    pub priority: Option<Option<Priority>>,
    pub add_tags: Vec<String>,
    pub remove_tags: Vec<String>,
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

/// Receipt returned from single-task mutations (`complete`, `update`, `start`, `stop`, `snooze`).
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

pub fn parse_tw_utc(raw: &str) -> Option<DateTime<Utc>> {
    NaiveDateTime::parse_from_str(raw.trim(), "%Y%m%dT%H%M%SZ")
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
pub fn sanitize_project(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' {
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

/// Sanitize a Taskwarrior tag (lowercase alphanumeric, `-`, `_`, no leading `+`/`#`).
pub fn sanitize_tag(raw: &str) -> Option<String> {
    let stripped = raw.trim().trim_start_matches(['+', '#']);
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in stripped.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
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

fn parse_default_time(raw: &str) -> NaiveTime {
    NaiveTime::parse_from_str(raw.trim(), "%H:%M:%S")
        .or_else(|_| NaiveTime::parse_from_str(raw.trim(), "%H:%M"))
        .unwrap_or_else(|_| NaiveTime::from_hms_opt(23, 59, 59).unwrap())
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

#[derive(Debug, Clone)]
pub struct TaskwarriorClient {
    pub task_bin: PathBuf,
    pub extra_rc: Vec<String>,
    call_counter: Arc<AtomicUsize>,
}

impl Default for TaskwarriorClient {
    fn default() -> Self {
        let bin = std::env::var("TASKVOICE_TASK_BIN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("task"));
        Self {
            task_bin: bin,
            extra_rc: Vec::new(),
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
            call_counter: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn call_count(&self) -> usize {
        self.call_counter.load(Ordering::Relaxed)
    }

    pub fn reset_call_count(&self) {
        self.call_counter.store(0, Ordering::Relaxed);
    }

    fn run_raw(&self, args: &[String]) -> Result<std::process::Output, TaskwarriorError> {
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

        cmd.output().map_err(|source| TaskwarriorError::NotFound {
            bin: self.task_bin.clone(),
            source,
        })
    }

    /// Query installed Taskwarrior version (`task --version`).
    pub fn version(&self) -> Result<String, TaskwarriorError> {
        let output = Command::new(&self.task_bin)
            .arg("--version")
            .env("LC_ALL", "C")
            .output()
            .map_err(|source| TaskwarriorError::NotFound {
                bin: self.task_bin.clone(),
                source,
            })?;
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
    pub fn list_projects(&self) -> Vec<String> {
        let args = vec![
            "rc.verbose=nothing".to_string(),
            "rc.gc=0".to_string(),
            "rc.recurrence=no".to_string(),
            "_projects".to_string(),
        ];
        let Ok(out) = self.run_raw(&args) else {
            return Vec::new();
        };
        if !out.status.success() {
            return Vec::new();
        }
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect()
    }

    /// List existing tags from Taskwarrior (excluding virtual tags).
    pub fn list_tags(&self) -> Vec<String> {
        let args = vec![
            "rc.verbose=nothing".to_string(),
            "rc.gc=0".to_string(),
            "rc.recurrence=no".to_string(),
            "_tags".to_string(),
        ];
        let Ok(out) = self.run_raw(&args) else {
            return Vec::new();
        };
        if !out.status.success() {
            return Vec::new();
        }
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(sanitize_tag)
            .collect()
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
                if t.untouched_days(now).unwrap_or(0) >= 14 {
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

    /// Commit a single structured item (`add`, `log`, or mutation) without per-item ID export
    /// lookup when `resolve_id_immediately` is false (used by `commit_batch_with_source` to batch ID lookups).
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
                    kind: ItemKind::Complete,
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
                    prior_state: None,
                });
            }
            ItemKind::Annotate => {
                let target = item.target.as_deref().unwrap_or("");
                let (uuid, id, desc) = self.resolve_task_identity(target)?;
                self.annotate_task(&uuid, item.description.trim())?;
                return Ok(CommittedItem {
                    kind: ItemKind::Annotate,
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
                    kind: ItemKind::Update,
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
                    kind: ItemKind::Start,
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
                    kind: ItemKind::Stop,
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
            kind: item.kind,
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
    fn lookup_ids_by_uuids(&self, uuids: &[String]) -> HashMap<String, u64> {
        if uuids.is_empty() {
            return HashMap::new();
        }
        let mut args = vec![
            "rc.verbose=nothing".to_string(),
            "rc.json.array=on".to_string(),
            "rc.gc=0".to_string(),
            "rc.recurrence=no".to_string(),
        ];
        args.push(uuids.join(","));
        args.push("export".to_string());
        let Ok(out) = self.run_raw(&args) else {
            return HashMap::new();
        };
        if !out.status.success() {
            return HashMap::new();
        }
        let Ok(tasks) = serde_json::from_slice::<Vec<TwTask>>(&out.stdout) else {
            return HashMap::new();
        };
        tasks
            .into_iter()
            .filter_map(|t| t.id.filter(|&id| id > 0).map(|id| (t.uuid, id)))
            .collect()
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

    /// Pre-validate every item in the batch, execute commits, batch-resolve working IDs in one
    /// call, suppress raw transcript annotations across mixed-project batches, and persist even
    /// partial commits into `flock`-protected `history.jsonl` so no created task is ever orphaned.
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

        // Batch-resolve numeric IDs for all newly created todos missing an ID (1 subprocess total).
        let need_ids: Vec<String> = committed
            .iter()
            .filter(|c| c.kind == ItemKind::Todo && c.id.is_none())
            .filter_map(|c| c.uuid.clone())
            .collect();
        if !need_ids.is_empty() {
            let resolved = self.lookup_ids_by_uuids(&need_ids);
            for item in &mut committed {
                if item.id.is_none()
                    && let Some(ref u) = item.uuid
                    && let Some(&id) = resolved.get(u)
                {
                    item.id = Some(id);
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
                    items: committed.clone(),
                };
                let history_warning = append_undo_batch(state_dir, &partial_batch)
                    .err()
                    .map(|e| format!("failed to persist partial undo history: {e}"));
                return Err(TaskwarriorError::PartialBatch {
                    committed: committed.len(),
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
        if let Err(e) = append_undo_batch(state_dir, &batch)
            && let Some(first) = batch.items.first_mut()
        {
            // All Taskwarrior writes succeeded! Attach a visible warning rather than failing and
            // tricking callers into replaying the entire batch as duplicates.
            let msg = format!("committed to Taskwarrior, but undo history write failed: {e}");
            first.warning = Some(match first.warning.take() {
                Some(prev) => format!("{prev}; {msg}"),
                None => msg,
            });
        }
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
    /// Returns `Ok(true)` if the mutation was genuinely reverted, or `Ok(false)` if it was a
    /// legacy non-reversible entry (no UUID or no stored prior state for `Update`).
    pub fn revert_item(&self, item: &CommittedItem) -> Result<bool, TaskwarriorError> {
        let Some(uuid) = &item.uuid else {
            return Ok(false);
        };
        let validated = validate_task_identifier(uuid)?;

        match item.kind {
            ItemKind::Todo => {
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
            ItemKind::Finding => {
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
            ItemKind::Complete => {
                if let Ok(Some(t)) = self.fetch_task(&validated)
                    && t.status == "pending"
                {
                    return Ok(true);
                }
                let args = vec![
                    "rc.verbose=nothing".to_string(),
                    validated.clone(),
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
                if let Some(ref note) = item.annotation {
                    let _ = self.denotate_task(&validated, note);
                }
                Ok(true)
            }
            ItemKind::Start => {
                if let Ok(Some(t)) = self.fetch_task(&validated)
                    && !t.is_active()
                {
                    return Ok(true);
                }
                self.stop_task(&validated)?;
                Ok(true)
            }
            ItemKind::Stop => {
                if let Ok(Some(t)) = self.fetch_task(&validated)
                    && t.is_active()
                {
                    return Ok(true);
                }
                self.start_task(&validated)?;
                Ok(true)
            }
            ItemKind::Annotate => {
                let Some(ref note) = item.annotation else {
                    return Ok(false);
                };
                self.denotate_task(&validated, note)?;
                Ok(true)
            }
            ItemKind::Update => {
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
                Ok(true)
            }
        }
    }

    /// Undo the most recently committed batch from `flock`-protected `history.jsonl`.
    /// Reverts items in reverse order; if an error occurs mid-batch, rewrites the batch with ONLY
    /// the remaining un-reverted items so subsequent `undo` calls never wedge on already-reverted work.
    pub fn undo_last_batch(&self, state_dir: &Path) -> Result<Option<UndoBatch>, TaskwarriorError> {
        let _lock = acquire_history_lock(state_dir)?;
        let Some(mut batch) = peek_last_undo_batch_unlocked(state_dir)? else {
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
            let _ = replace_undo_batch_unlocked(state_dir, &batch.batch_id, &un_reverted);
            return Err(err);
        }

        remove_undo_batch_unlocked(state_dir, &batch.batch_id)?;
        Ok(Some(batch))
    }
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

const MAX_HISTORY_LINES: usize = 2_000;

pub fn append_undo_batch(state_dir: &Path, batch: &UndoBatch) -> Result<(), TaskwarriorError> {
    let _lock = acquire_history_lock(state_dir)?;
    let path = history_path(state_dir);

    // If a prior crash left an unterminated fragment at the tail of `history.jsonl`,
    // emit a separating newline first so this valid batch is never glued onto the torn line!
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

pub fn peek_last_undo_batch(state_dir: &Path) -> Result<Option<UndoBatch>, TaskwarriorError> {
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

fn peek_last_undo_batch_unlocked(state_dir: &Path) -> Result<Option<UndoBatch>, TaskwarriorError> {
    let path = history_path(state_dir);
    if !path.exists() {
        return Ok(None);
    }
    let lines = read_history_lines(&path)?;
    // Skip blank or truncated/corrupt lines rather than wedging undo permanently.
    for line in lines.iter().rev() {
        if let Ok(batch) = serde_json::from_str::<UndoBatch>(line) {
            return Ok(Some(batch));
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
    remove_undo_batch_unlocked(state_dir, &last.batch_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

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
        // DST fold instants in Europe/Berlin remain distinct UTC timestamps!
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

        // Append a corrupt trailing line — peek must still recover b2!
        let mut f = OpenOptions::new()
            .append(true)
            .open(history_path(tmp.path()))
            .unwrap();
        writeln!(f, "{{\"truncated\": ").unwrap();

        assert_eq!(
            peek_last_undo_batch(tmp.path()).unwrap().unwrap().batch_id,
            "b2"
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
        // Compact/braced UUID forms are canonicalized to hyphenated lowercase!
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
        if Command::new("task").arg("--version").output().is_err() {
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
                        priority: Some(Priority::H), // must be cleared on Finding receipt!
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

        // Sibling project `paper-private` MUST NOT leak into `paper` export!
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
        // Subproject `paper.sub` SHOULD match `paper`!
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

        // Verify git provenance + transcript annotations landed on the Finding!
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
        assert_eq!(undone.items.len(), 2);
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
        assert_eq!(prev.batch_id, "batch-1");
    }

    #[test]
    fn precommit_validation_global_project_mixed_transcript_and_real_undo() {
        if Command::new("task").arg("--version").output().is_err() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let data = tmp.path().join("data");
        let state = tmp.path().join("state");
        let taskrc = tmp.path().join("taskrc");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&state).unwrap();
        // Set default.project=work in taskrc to prove `--global` overrides it!
        fs::write(
            &taskrc,
            format!("data.location={}\ndefault.project=work\n", data.display()),
        )
        .unwrap();

        let tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);

        // 1. Pre-commit validation rejects [valid Todo, empty Update] with ZERO TW writes.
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

        // 2. `--global` (`project: Some("")`) clears `default.project=work` cleanly.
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

        // 3. Mixed-project batch suppresses `raw_transcript` annotation to prevent cross-project leaks.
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

        // 4. Real undo for Update, Annotate, and Start!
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

        // Undo MUST restore description, priority, tags, remove annotation, and stop active timer!
        let undone = tw.undo_last_batch(&state).unwrap().unwrap();
        assert_eq!(undone.items.len(), 3);
        assert!(undone.items.iter().all(|i| i.warning.is_none()));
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
}
