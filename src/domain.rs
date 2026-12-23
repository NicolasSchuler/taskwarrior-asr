//! Operations and values shared by capture, Review, commands, MCP and history: item kinds,
//! structured items and planned operations, the exported task (`TwTask`), and the rules that
//! put task identifiers, projects, tags, text and dates into canonical form.

use serde::{Deserialize, Serialize};

mod links;
mod task;
mod values;

pub use links::IssueLink;
pub(crate) use task::tw_utc;
pub use task::{TW_UTC_FORMAT, TwAnnotation, TwTask, parse_tw_utc, tw_timestamp_to_local_iso};
#[cfg(test)]
pub(crate) use values::normalize_due_in_tz;
pub use values::{
    DEFAULT_WAIT_TIME, InputError, clean_task_text, normalize_due, parse_time_of_day,
    sanitize_project, sanitize_tag, validate_task_identifier,
};
pub(crate) use values::{is_bidi_control, skip_csi, skip_escape_sequence, skip_string};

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

/// What each kind means, in one place. Every function matches all variants without a catch-all
/// arm, so a new kind does not compile until it is classified here; the model prompts, the
/// response schema, the validator and the editor draft header are built from these answers.
impl ItemKind {
    /// Every kind, in the order the prompts and messages list them. Add a new kind here too (a
    /// test compares this list with the variants serde knows).
    pub const ALL: [Self; 7] = [
        Self::Todo,
        Self::Finding,
        Self::Complete,
        Self::Update,
        Self::Annotate,
        Self::Start,
        Self::Stop,
    ];

    /// The serialized name (`history.jsonl`, `failed/`, editor drafts, MCP).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Todo => "todo",
            Self::Finding => "finding",
            Self::Complete => "complete",
            Self::Update => "update",
            Self::Annotate => "annotate",
            Self::Start => "start",
            Self::Stop => "stop",
        }
    }

    /// The name the model prompts teach: the serialized name, except `done` for `Complete`.
    pub const fn prompt_name(self) -> &'static str {
        match self {
            Self::Complete => "done",
            Self::Todo
            | Self::Finding
            | Self::Update
            | Self::Annotate
            | Self::Start
            | Self::Stop => self.as_str(),
        }
    }

    /// Further spellings accepted from a model's reply (small models use them), besides
    /// [`Self::as_str`] and [`Self::prompt_name`].
    pub const fn aliases(self) -> &'static [&'static str] {
        match self {
            Self::Todo => &["task"],
            Self::Finding => &["note", "log"],
            Self::Update => &["modify", "edit"],
            Self::Complete | Self::Annotate | Self::Start | Self::Stop => &[],
        }
    }

    /// The kind a model wrote, ignoring case and surrounding whitespace: its serialized name,
    /// prompt name or one of its [`Self::aliases`].
    pub fn parse_loose(raw: &str) -> Option<Self> {
        let raw = raw.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|kind| {
            kind.as_str() == raw || kind.prompt_name() == raw || kind.aliases().contains(&&*raw)
        })
    }

    /// A new task: `Todo` adds a pending one, `Finding` logs a completed one. These never have a
    /// `target`; every other kind acts on an existing task ([`Self::targets_existing`]).
    pub const fn creates_task(self) -> bool {
        match self {
            Self::Todo | Self::Finding => true,
            Self::Complete | Self::Update | Self::Annotate | Self::Start | Self::Stop => false,
        }
    }

    /// Acts on the existing task named by `target`, which is then required.
    pub const fn targets_existing(self) -> bool {
        !self.creates_task()
    }

    /// Uses `project`: where a new task goes, or (for `Update`) where the task moves.
    pub const fn accepts_project(self) -> bool {
        match self {
            Self::Todo | Self::Finding | Self::Update => true,
            Self::Complete | Self::Annotate | Self::Start | Self::Stop => false,
        }
    }

    /// Uses `due`, `wait` and `priority`.
    pub const fn accepts_schedule(self) -> bool {
        match self {
            Self::Todo | Self::Update => true,
            Self::Finding | Self::Complete | Self::Annotate | Self::Start | Self::Stop => false,
        }
    }

    /// Adds `tags`: to the new task, or (for `Update`) to the existing one.
    pub const fn accepts_tags(self) -> bool {
        match self {
            Self::Todo | Self::Finding | Self::Update => true,
            Self::Complete | Self::Annotate | Self::Start | Self::Stop => false,
        }
    }

    /// Uses `description` at all: the new task's text, the new description of an `Update`, or the
    /// note of a `Complete` or `Annotate`. `Start` and `Stop` ignore it.
    pub const fn uses_description(self) -> bool {
        match self {
            Self::Todo | Self::Finding | Self::Complete | Self::Update | Self::Annotate => true,
            Self::Start | Self::Stop => false,
        }
    }

    /// Means nothing without a `description`: the new task's text, or the annotation to add.
    pub const fn requires_description(self) -> bool {
        match self {
            Self::Todo | Self::Finding | Self::Annotate => true,
            Self::Complete | Self::Update | Self::Start | Self::Stop => false,
        }
    }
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
    /// Complete the task without a closing note; undo reopens it.
    Complete,
    /// Start the task (it becomes active); undo stops it again.
    Start,
    /// Stop the active task; undo starts it again with its old start time.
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

    /// The priority in words, for a sentence.
    pub fn word(self) -> &'static str {
        match self {
            Self::H => "high",
            Self::M => "medium",
            Self::L => "low",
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
    /// [`crate::domain::normalize_due`]. Used by `Todo` and `Update`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
    /// Taskwarrior `wait:`, which hides the task until then. Same forms as `due`; a date-only
    /// value gets [`crate::domain::DEFAULT_WAIT_TIME`]. Used by `Todo` and `Update`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Something the model proposed that taskvoice cannot save, so that people see it instead of
/// losing it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftOut {
    /// The item's own words; empty when the model gave none (a change to a task without a note).
    #[serde(default)]
    pub words: String,
    pub reason: LeftOutReason,
}

/// Why something was left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeftOutReason {
    /// A change to a task that is not among the open tasks the model was shown.
    NoOpenTask,
    /// A request to delete a task. Deletion is not an [`ItemKind`]: only a person deletes, in
    /// Today, Triage or with `taskvoice drop`.
    DeleteUnsupported,
    /// A date, priority or other value that cannot be read.
    InvalidValue,
}

impl LeftOut {
    /// What was left out and why, for people: `“Close the ticket”: no open task matches.`
    pub fn line(&self) -> String {
        let why = match self.reason {
            LeftOutReason::NoOpenTask => "no open task matches.",
            LeftOutReason::DeleteUnsupported => {
                "taskvoice does not delete by voice. Press x in `taskvoice today`."
            }
            LeftOutReason::InvalidValue => "its date or another value could not be read.",
        };
        match (self.words.trim(), self.reason) {
            ("", LeftOutReason::NoOpenTask) => format!("A change to a task: {why}"),
            ("", LeftOutReason::DeleteUnsupported) => format!("A task to delete: {why}"),
            ("", LeftOutReason::InvalidValue) => format!("An item without words: {why}"),
            (words, _) => format!("“{words}”: {why}"),
        }
    }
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
    /// Code references attached to logged findings, already checked and rendered
    /// (`ref: PATH:LINE@COMMIT`, by `context::code_ref`).
    pub code_refs: Vec<String>,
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
            code_refs: Vec::new(),
            extra_tag: None,
        }
    }
}

/// Changes to an existing task as a caller asked for them: field changes whose values planning
/// has yet to check and put in canonical form (`plan_update`), and an optional note. A blank
/// `description` or `note` counts as unset.
///
/// The command line, MCP and the wire format write "clear this field" as an empty string; they
/// convert it once with [`PatchField::from_input`], so planning sees only [`PatchField::Clear`].
#[derive(Debug, Clone, Default)]
pub struct TaskUpdate {
    pub patch: TaskPatch,
    /// A note is optional after a field change. With no fields it is the primary
    /// operation, so a failed annotation rejects the change.
    pub note: Option<String>,
}

impl TaskUpdate {
    /// Whether this would change nothing: no field changes and no note.
    pub fn is_empty(&self) -> bool {
        let blank = |text: &Option<String>| text.as_deref().is_none_or(|s| s.trim().is_empty());
        // Every field by name, so a new one cannot be forgotten here.
        let TaskPatch {
            description,
            project,
            due,
            wait,
            priority,
            add_tags,
            remove_tags,
        } = &self.patch;
        blank(description)
            && !project.changed()
            && !due.changed()
            && !wait.changed()
            && !priority.changed()
            && add_tags.is_empty()
            && remove_tags.is_empty()
            && blank(&self.note)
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

/// One field of a patch: left alone, cleared, or set. This is the only way taskvoice writes
/// "clear this field" past the edges that read user input.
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

/// Field changes to an existing task. In a [`TaskUpdate`] the values are as the caller gave them;
/// in an [`Operation::Update`] planning has checked them and put them in canonical form
/// (sanitized project and tags, normalized dates, a non-blank description).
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

    pub(crate) fn value(self, task: &TwTask) -> Option<String> {
        match self {
            Self::Description => Some(task.description.clone()),
            Self::Status => Some(task.status.clone()),
            Self::Priority => task.priority.clone(),
            Self::Start => task.start.clone(),
            Self::Project => task.project.clone(),
            Self::Due => task.due.clone(),
            Self::Wait => task.wait.clone(),
        }
    }

    pub(crate) fn set(self, task: &mut TwTask, value: Option<String>) {
        match self {
            Self::Description => task.description = value.unwrap_or_default(),
            Self::Status => task.status = value.unwrap_or_default(),
            Self::Priority => task.priority = value,
            Self::Start => task.start = value,
            Self::Project => task.project = value,
            Self::Due => task.due = value,
            Self::Wait => task.wait = value,
        }
    }
}

impl PatchField<String> {
    /// A field change as the command line, MCP and the wire format write it: absent leaves the
    /// field alone, an empty or blank string clears it, anything else sets it.
    pub fn from_input(raw: Option<String>) -> Self {
        match raw {
            None => Self::Unchanged,
            Some(value) if value.trim().is_empty() => Self::Clear,
            Some(value) => Self::Set(value),
        }
    }

    /// The inverse of [`Self::from_input`].
    pub(crate) fn as_input(&self) -> Option<String> {
        match self {
            Self::Set(value) => Some(value.clone()),
            Self::Clear => Some(String::new()),
            Self::Unchanged => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `ItemKind::ALL` has every variant: serde's "expected one of" list names each variant
    /// (and possibly its aliases), and every name in it must belong to a kind in `ALL`, and the
    /// other way round.
    #[test]
    fn all_lists_every_kind_serde_knows() {
        let err = serde_json::from_str::<ItemKind>(r#""?""#)
            .unwrap_err()
            .to_string();
        let (_, listed) = err.split_once("expected one of ").unwrap();
        let serde_kinds: Vec<ItemKind> = listed
            .split('`')
            .skip(1)
            .step_by(2)
            .map(|name| serde_json::from_value(serde_json::json!(name)).unwrap())
            .collect();
        for kind in ItemKind::ALL {
            assert!(serde_kinds.contains(&kind), "{kind:?}");
        }
        for kind in serde_kinds {
            assert!(
                ItemKind::ALL.contains(&kind),
                "{kind:?} is missing from ALL"
            );
        }
    }

    /// The names a kind is written with agree with serde, with each other and with
    /// `CommittedKind`, and no spelling is claimed by two kinds.
    #[test]
    fn kind_names_agree_with_serde_and_are_unambiguous() {
        let mut seen = Vec::new();
        for kind in ItemKind::ALL {
            assert_eq!(serde_json::to_value(kind).unwrap(), kind.as_str());
            assert_eq!(
                serde_json::to_value(CommittedKind::from(kind)).unwrap(),
                kind.as_str()
            );
            let prompt: ItemKind = serde_json::from_value(kind.prompt_name().into()).unwrap();
            assert_eq!(prompt, kind);
            for name in [kind.as_str(), kind.prompt_name()]
                .into_iter()
                .chain(kind.aliases().iter().copied())
            {
                assert_eq!(ItemKind::parse_loose(name), Some(kind), "{name}");
                assert_eq!(
                    ItemKind::parse_loose(&format!(" {} ", name.to_uppercase())),
                    Some(kind)
                );
                if !seen.contains(&(name, kind)) {
                    assert!(seen.iter().all(|(other, _)| *other != name), "{name}");
                    seen.push((name, kind));
                }
            }
        }
        for unknown in ["", "delete", "snooze", "done!", "to do"] {
            assert_eq!(ItemKind::parse_loose(unknown), None, "{unknown}");
        }
    }

    /// The classification the prompts, validator, planning and Review rely on.
    #[test]
    fn kind_predicates() {
        use ItemKind::*;
        let creates: Vec<_> = ItemKind::ALL
            .into_iter()
            .filter(|k| k.creates_task())
            .collect();
        assert_eq!(creates, [Todo, Finding]);
        for kind in ItemKind::ALL {
            assert_eq!(kind.targets_existing(), !kind.creates_task());
        }
        let pick = |test: fn(ItemKind) -> bool| -> Vec<ItemKind> {
            ItemKind::ALL.into_iter().filter(|k| test(*k)).collect()
        };
        assert_eq!(pick(ItemKind::accepts_project), [Todo, Finding, Update]);
        assert_eq!(pick(ItemKind::accepts_schedule), [Todo, Update]);
        assert_eq!(pick(ItemKind::accepts_tags), [Todo, Finding, Update]);
        assert_eq!(
            pick(ItemKind::uses_description),
            [Todo, Finding, Complete, Update, Annotate]
        );
        assert_eq!(
            pick(ItemKind::requires_description),
            [Todo, Finding, Annotate]
        );
    }
}
