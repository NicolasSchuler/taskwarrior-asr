//! Operations and values shared by capture, Review, commands, MCP and history.

use serde::{Deserialize, Serialize};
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
/// tool, recorded in undo history by [`crate::taskwarrior::TaskwarriorClient::apply_recorded_change`]. Kept apart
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
    /// [`crate::taskwarrior::normalize_due`]. Used by `Todo` and `Update`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
    /// Taskwarrior `wait:`, which hides the task until then. Same forms as `due`; a date-only
    /// value gets [`crate::taskwarrior::DEFAULT_WAIT_TIME`]. Used by `Todo` and `Update`.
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
    /// A note is optional after a field change. With no fields it is the primary
    /// operation, so a failed annotation rejects the change.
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

impl StructuredItem {
    /// Completing a task adds a closing note only when one was supplied.
    pub fn complete(target: impl Into<String>, note: Option<&str>) -> Self {
        Self {
            kind: ItemKind::Complete,
            target: Some(target.into()),
            description: note.unwrap_or_default().trim().to_owned(),
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
        }
    }
}

/// A validated patch distinguishes an omitted field from an explicit reset.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PatchField<T> {
    #[default]
    Unchanged,
    Clear,
    Set(T),
}

impl<T> PatchField<T> {
    pub fn changed(&self) -> bool {
        !matches!(self, Self::Unchanged)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TaskPatch {
    pub description: Option<String>,
    pub project: PatchField<String>,
    pub due: PatchField<String>,
    pub wait: PatchField<String>,
    pub priority: PatchField<Priority>,
    pub add_tags: Vec<String>,
    pub remove_tags: Vec<String>,
}

impl TaskPatch {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// Fields shared by a new task and a finding after project and tag resolution.
/// No project always means global, even when Taskwarrior has a default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Creation {
    pub description: String,
    pub project: Option<String>,
    pub tags: Vec<String>,
    pub annotations: Vec<String>,
}

/// Validated operations. Only direct, trusted actions can construct a deletion.
/// A numeric target is resolved to the task's UUID before the first write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    Create {
        task: Creation,
        due: Option<String>,
        wait: Option<String>,
        priority: Option<Priority>,
    },
    Log(Creation),
    Complete {
        target: String,
        note: Option<String>,
    },
    Annotate {
        target: String,
        note: String,
    },
    Update {
        target: String,
        patch: TaskPatch,
        note: Option<String>,
    },
    Start {
        target: String,
    },
    Stop {
        target: String,
    },
    Snooze {
        target: String,
        wait: String,
    },
    Delete {
        target: String,
    },
}

impl Operation {
    pub fn target(&self) -> Option<&str> {
        match self {
            Self::Create { .. } | Self::Log(_) => None,
            Self::Complete { target, .. }
            | Self::Annotate { target, .. }
            | Self::Update { target, .. }
            | Self::Start { target }
            | Self::Stop { target }
            | Self::Snooze { target, .. }
            | Self::Delete { target } => Some(target),
        }
    }

    pub(crate) fn pin(&mut self, uuid: String) {
        match self {
            Self::Create { .. } | Self::Log(_) => {}
            Self::Complete { target, .. }
            | Self::Annotate { target, .. }
            | Self::Update { target, .. }
            | Self::Start { target }
            | Self::Stop { target }
            | Self::Snooze { target, .. }
            | Self::Delete { target } => *target = uuid,
        }
    }

    pub fn kind(&self) -> CommittedKind {
        match self {
            Self::Create { .. } => CommittedKind::Todo,
            Self::Log(_) => CommittedKind::Finding,
            Self::Complete { .. } => CommittedKind::Complete,
            Self::Annotate { .. } => CommittedKind::Annotate,
            Self::Update { .. } => CommittedKind::Update,
            Self::Start { .. } => CommittedKind::Start,
            Self::Stop { .. } => CommittedKind::Stop,
            Self::Snooze { .. } => CommittedKind::Snooze,
            Self::Delete { .. } => CommittedKind::Delete,
        }
    }

    /// Notes sent only after the primary write succeeds.
    pub fn follow_up_notes(&self) -> &[String] {
        match self {
            Self::Create { task, .. } | Self::Log(task) => &task.annotations,
            Self::Update { note, .. } | Self::Complete { note, .. } => note.as_slice(),
            _ => &[],
        }
    }
}

/// Individual fields changed by a task operation.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Field {
    Description,
    Project,
    Due,
    Wait,
    Priority,
    Start,
    Status,
}

impl Field {
    /// The field's name in messages ("due date", not Rust's `Due`).
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Description => "description",
            Self::Project => "project",
            Self::Due => "due date",
            Self::Wait => "wait date",
            Self::Priority => "priority",
            Self::Start => "start time",
            Self::Status => "status",
        }
    }
}

impl PatchField<String> {
    pub(crate) fn as_input(&self) -> Option<String> {
        match self {
            Self::Set(value) => Some(value.clone()),
            Self::Clear => Some(String::new()),
            Self::Unchanged => None,
        }
    }
}
