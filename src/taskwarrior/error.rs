//! Typed failures returned by the native adapter and recorded mutation service.
use std::path::PathBuf;
use std::time::Duration;
use thiserror::Error;

use crate::domain::StructuredItem;
use crate::history::{UndoBatch, UndoBatchReport};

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
    /// with a "not found" message). For a write this is only raised once the task was re-read
    /// and shows the change was not applied.
    #[error("taskwarrior command failed ({}): {stderr}", describe_exit_code(*.code))]
    CommandFailed { code: Option<i32>, stderr: String },

    /// `task` was stopped by a signal before it reported a result (reads only; an interrupted
    /// write is [`Self::UnknownWrite`]).
    #[error("taskwarrior command was stopped by signal {signal}: {stderr}")]
    Signaled { signal: i32, stderr: String },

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
        /// How many of the items not reverted conflict with their task's current state, which
        /// `undo --skip-conflicts` would drop from the journal (0 once they were dropped).
        conflicts: usize,
        /// What happened to every item of the batch, in batch order, including those that were
        /// reverted.
        report: Box<UndoBatchReport>,
    },

    /// `task export` printed something that is not a JSON array of tasks. Also raised by
    /// `serde_json` failures while serializing an undo batch.
    #[error("failed to parse taskwarrior export JSON: {0}")]
    ParseExport(#[from] serde_json::Error),

    /// Reading, locking or writing `history.jsonl` / `history.lock` failed.
    #[error("I/O error accessing taskvoice history: {0}")]
    Io(#[from] std::io::Error),

    /// `history.jsonl` holds a newer batch, in a format a newer taskvoice wrote, after the one
    /// this version would act on.
    #[error("undo history cannot be used by this version of taskvoice")]
    NewerHistory(#[source] crate::state::format::NewerFormat),
}
fn format_history_warnings(warnings: &[String]) -> String {
    warnings.iter().map(|w| format!(" ({w})")).collect()
}

/// "exit code 4" for a process that exited, "no exit code" otherwise (never Rust's `Some(4)`).
pub(crate) fn describe_exit_code(code: Option<i32>) -> String {
    match code {
        Some(code) => format!("exit code {code}"),
        None => "no exit code".to_owned(),
    }
}

/// "exit code 4" or "stopped by signal 9", for messages about a finished `task` process.
pub(crate) fn describe_exit_status(status: std::process::ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("stopped by signal {signal}");
        }
    }
    describe_exit_code(status.code())
}

impl TaskwarriorError {
    /// This error without any text that Taskwarrior, a hook or the user supplied (task titles,
    /// notes, raw values, hook messages): what failed plus the exit code or signal. For logs such
    /// as the hotkey worker's `worker.log`, which must never contain task text; show
    /// [`std::fmt::Display`] on the terminal and in results instead.
    pub fn log_summary(&self) -> String {
        match self {
            Self::CommandFailed { code, .. } => {
                format!("taskwarrior command failed ({})", describe_exit_code(*code))
            }
            Self::Signaled { signal, .. } => {
                format!("taskwarrior command was stopped by signal {signal}")
            }
            Self::InvalidDue { .. } => "invalid due/wait date".to_owned(),
            Self::InvalidIdentifier { .. } => "invalid task identifier".to_owned(),
            Self::InvalidFilter { field, .. } => format!("invalid filter `{field}` value"),
            Self::PartialBatch {
                committed_batch, ..
            } => format!(
                "partial batch failure after committing {} item(s)",
                committed_batch.items.len()
            ),
            Self::MutationUnknown { .. } | Self::UnknownWrite { .. } => {
                "Taskwarrior write outcome unknown".to_owned()
            }
            Self::Conflict { uuid, .. } => format!("undo conflict for task {uuid}"),
            Self::NoOpUpdate { .. } => "no update fields supplied".to_owned(),
            Self::UndoIncomplete { .. } => "undo stopped before every item was reverted".to_owned(),
            Self::ParseExport(err) => format!(
                "failed to parse taskwarrior export JSON (line {}, column {})",
                err.line(),
                err.column()
            ),
            // Fixed text, paths, durations, task IDs and OS errors only.
            Self::Cancelled
            | Self::NotFound { .. }
            | Self::Spawn { .. }
            | Self::TimedOut { .. }
            | Self::EmptyDescription
            | Self::InvalidText
            | Self::Io(_) => self.to_string(),
            // A path and two version numbers.
            Self::NewerHistory(newer) => format!("{self}: {newer}"),
        }
    }

    /// The error for a read (or a verified, rejected write) whose `task` process failed.
    pub(crate) fn from_failed_output(output: &std::process::Output) -> Self {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(signal) = output.status.signal() {
                return Self::Signaled { signal, stderr };
            }
        }
        Self::CommandFailed {
            code: output.status.code(),
            stderr,
        }
    }
}
