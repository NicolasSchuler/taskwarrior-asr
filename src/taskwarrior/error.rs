//! Typed failures returned by the native adapter and recorded mutation service.
use std::path::PathBuf;
use std::time::Duration;
use thiserror::Error;

use super::{StructuredItem, UndoBatch};
#[derive(Debug, Error)]
pub enum TaskwarriorError {
    #[error("cancelled before writing to Taskwarrior")]
    Cancelled,

    /// Spawning `bin` failed with `ErrorKind::NotFound`: no such executable (see
    /// [`crate::taskwarrior::resolve_task_bin`]).
    #[error("taskwarrior binary `{bin}` not found: {error}")]
    NotFound { bin: PathBuf, error: std::io::Error },

    /// Spawning or reading from `bin` failed for another reason (permissions, a pipe error).
    #[error("failed to run taskwarrior binary `{bin}`: {error}")]
    Spawn { bin: PathBuf, error: std::io::Error },

    /// The call ran past [`crate::taskwarrior::TaskwarriorClient::timeout`] and the process was killed. Whether a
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

    #[error("task descriptions and annotations cannot contain a NUL character")]
    InvalidText,

    #[error(
        "partial batch failure after committing {} item(s): {reason}",
        .committed_batch.items.len()
    )]
    /// An item of a batch failed after earlier items were committed. Items are committed in
    /// order and the batch stops at the first failure, so `remaining` (the rejected item and every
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

    /// The primary write may have taken effect. The uncertain item must be
    /// reconciled separately from the definitely unattempted suffix.
    #[error(
        "Taskwarrior write outcome unknown ({reason}). Check the task database before repeating this change"
    )]
    MutationUnknown {
        committed_batch: Option<Box<UndoBatch>>,
        uncertain: Box<StructuredItem>,
        remaining: Vec<StructuredItem>,
        history_warning: Option<String>,
        reason: String,
    },

    #[error(
        "Taskwarrior may have applied the change. Check the task before repeating it ({reason})"
    )]
    UnknownWrite { reason: String },

    #[error("undo conflict for task {uuid}: {reason}")]
    Conflict { uuid: String, reason: String },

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
fn format_history_warnings(warnings: &[String]) -> String {
    warnings.iter().map(|w| format!(" ({w})")).collect()
}
