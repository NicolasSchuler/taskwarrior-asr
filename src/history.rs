//! Recorded mutations, journal storage and conflict-aware undo.
//!
//! The on-disk format remains JSON Lines. Snapshotting, writing and recording a
//! batch use the same lock as undo. Planning and Review never acquire that lock.
#[cfg(test)]
mod compatibility;
mod effects;
pub(crate) mod journal;
use crate::planning as plan;
mod record;
mod undo;
pub use journal::{history_path, peek_last_undo_batch};
pub(crate) use record::RecordedChange;
pub use undo::UndoRequest;

use crate::domain::{CommittedKind, Field, Priority, TwAnnotation, TwTask};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Persisted, successful effects. An unrecorded write must never offer undo
/// because the next journal entry may describe an unrelated change.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UndoEffect {
    recorded: bool,
    steps: Vec<UndoStep>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub follow_up_notes: Vec<AnnotationOutcome>,
}

/// Additional notes run after the primary write. A rejection or uncertain note
/// never makes the already acknowledged primary action safe to repeat.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AnnotationOutcome {
    Applied,
    Rejected,
    Unknown,
    MissingUuid,
}

impl UndoEffect {
    pub fn recorded(&self) -> bool {
        self.recorded
    }

    pub(crate) fn field_was_cleared(&self, target: Field) -> bool {
        self.steps.iter().any(|step| {
            matches!(
                step,
                UndoStep::Field {
                    field,
                    before: Some(_),
                    after: None,
                } if *field == target
            )
        })
    }

    pub(crate) fn removed_tags(&self) -> Vec<&str> {
        self.steps
            .iter()
            .filter_map(|step| match step {
                UndoStep::Tag { name, added: false } => Some(name.as_str()),
                _ => None,
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn fixture() -> Box<Self> {
        Box::new(Self {
            recorded: true,
            steps: vec![UndoStep::Tag {
                name: "test".into(),
                added: true,
            }],
            follow_up_notes: Vec::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn fixture_cleared(
        field: Field,
        before: &str,
        removed_tag: Option<&str>,
    ) -> Box<Self> {
        let mut steps = vec![UndoStep::Field {
            field,
            before: Some(before.into()),
            after: None,
        }];
        if let Some(tag) = removed_tag {
            steps.push(UndoStep::Tag {
                name: tag.into(),
                added: false,
            });
        }
        Box::new(Self {
            recorded: true,
            steps,
            follow_up_notes: Vec::new(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum UndoStep {
    Created {
        task: Box<CreationSnapshot>,
    },
    Field {
        field: Field,
        before: Option<String>,
        after: Option<String>,
    },
    Tag {
        name: String,
        added: bool,
    },
    Annotation {
        note: TwAnnotation,
    },
    Unavailable,
}

/// An undo of creation removes the whole task, so changing any of these fields
/// makes that reversal unsafe. Ignore volatile working IDs, urgency and timestamps
/// of modifications, which change after legitimate intervening operations and undo.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct CreationSnapshot {
    fields: PriorTaskState,
    status: String,
    entry: Option<String>,
    end: Option<String>,
    start: Option<String>,
    scheduled: Option<String>,
    depends: Vec<String>,
    annotations: Vec<TwAnnotation>,
}

impl From<&TwTask> for CreationSnapshot {
    fn from(task: &TwTask) -> Self {
        let mut fields = PriorTaskState::from(task);
        fields.tags.sort();
        fields.due.clone_from(&task.due);
        fields.wait.clone_from(&task.wait);
        let mut depends = task.depends.clone();
        depends.sort();
        Self {
            fields,
            status: task.status.clone(),
            entry: task.entry.clone(),
            end: task.end.clone(),
            start: task.start.clone(),
            scheduled: task.scheduled.clone(),
            depends,
            annotations: task.annotations.clone(),
        }
    }
}

/// Keep the journal format independent of user-facing receipts. In particular,
/// never include inverse steps or snapshots of additional notes in output.
fn public_receipt<T: Serialize>(
    value: &T,
    undo_available: bool,
) -> serde_json::Result<serde_json::Value> {
    let mut receipt = serde_json::to_value(value)?;
    if let Some(fields) = receipt.as_object_mut() {
        fields.remove("undo");
        fields.insert("undo_available".into(), undo_available.into());
        if let Some(items) = fields
            .get_mut("items")
            .and_then(serde_json::Value::as_array_mut)
        {
            for item in items {
                if let Some(fields) = item.as_object_mut() {
                    fields.remove("undo");
                }
            }
        }
    }
    Ok(receipt)
}

impl CommittedItem {
    pub fn receipt_json(&self) -> serde_json::Result<serde_json::Value> {
        public_receipt(self, self.undo_available())
    }

    pub fn undo_available(&self) -> bool {
        self.uuid.is_some()
            && self.undo.as_ref().is_some_and(|effect| {
                effect.recorded
                    && !effect.steps.is_empty()
                    && !effect.steps.contains(&UndoStep::Unavailable)
            })
    }

    /// The change was recorded and left the task as it was (for example, setting a priority it
    /// already had), so undo has nothing to revert.
    pub fn changed_nothing(&self) -> bool {
        self.undo
            .as_ref()
            .is_some_and(|effect| effect.recorded && effect.steps.is_empty())
    }
}

impl UndoBatch {
    pub fn receipt_json(&self) -> serde_json::Result<serde_json::Value> {
        public_receipt(self, self.undo_available())
    }

    pub fn undo_available(&self) -> bool {
        !self.items.is_empty() && self.items.iter().all(CommittedItem::undo_available)
    }
}

/// A reversal has its own status, independent of warnings reported when committing.
/// Serialized as `{"status": "<snake_case name>"}`, plus `reason` where present.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UndoOutcome {
    /// Preview only: this change can be reverted.
    Ready,
    Reverted,
    /// The task already shows the values from before the change (or the change altered
    /// nothing), so nothing was written.
    AlreadyReverted,
    /// Not enough information was recorded to revert it safely; removed from the journal.
    Skipped {
        reason: String,
    },
    /// Not reverted: the task changed since, or the reversal failed. Kept in the journal.
    Conflict {
        reason: String,
    },
    /// Not reverted because it conflicts with the task's current state, and removed from the
    /// journal because `--skip-conflicts` was given (in a preview: would be removed).
    Dropped {
        reason: String,
    },
}

impl UndoOutcome {
    pub fn can_revert(&self) -> bool {
        matches!(self, Self::Ready)
    }
    pub fn reverted(&self) -> bool {
        matches!(self, Self::Reverted | Self::AlreadyReverted)
    }
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Skipped { reason } | Self::Conflict { reason } | Self::Dropped { reason } => {
                Some(reason)
            }
            _ => None,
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
    /// Local date for compatibility with prior receipts. Reversals use the exact
    /// UTC timestamps in the recorded steps. The same applies to wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<String>,
    /// Taskwarrior's priority value as exported (`H`, `M`, `L`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// True if the task had a start time. Stored for compatibility with prior receipts.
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
    /// The task's number when the change was made, for display only: numbers shift, undo uses
    /// `uuid`. In an [`UndoBatchReport`], the number the task has now, if it is open.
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
    /// Recorded inverse actions, kept separate from receipt warnings. Missing in older journals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo: Option<Box<UndoEffect>>,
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
/// The batch `undo` acts on, plus any damage noticed in `history.jsonl` along the way.
/// Serializes as the batch's own fields with extra `history_warnings`, `warnings` and
/// `reversals` arrays when non-empty.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct UndoBatchReport {
    #[serde(flatten)]
    pub batch: UndoBatch,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub history_warnings: Vec<String>,
    /// Reversals Taskwarrior saved but reported an error for (for example a failing `on-exit`
    /// hook), one line each.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// One outcome per item of `batch.items`, in the same order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reversals: Vec<UndoOutcome>,
}

impl UndoBatchReport {
    pub fn receipt_json(&self) -> serde_json::Result<serde_json::Value> {
        let available = if self.reversals.is_empty() {
            self.batch.undo_available()
        } else {
            self.reversals.iter().any(UndoOutcome::can_revert)
        };
        public_receipt(self, available)
    }
}
