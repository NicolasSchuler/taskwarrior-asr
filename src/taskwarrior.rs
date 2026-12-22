//! Taskwarrior executable boundary. Recorded mutations live in [crate::history].
//! Re-exports preserve callers of the original Taskwarrior module.
mod arguments;
mod error;
mod export;
mod process;
mod queries;
mod validation;
mod writes;
pub(crate) use writes::{FailedExit, Restoration, Restored, is_safe_restorable_project};

pub use crate::domain::{
    CommitOptions, CommittedKind, DirectChange, ItemKind, Priority, StructuredItem, TaskUpdate,
};
#[allow(deprecated)]
pub use crate::history::{
    BatchPlan, CommittedItem, PriorTaskState, UndoBatch, UndoBatchReport, UndoEffect, UndoOutcome,
    UndoRequest, append_undo_batch, format_transcript_annotation, history_path,
    peek_last_undo_batch, plan_batch, pop_last_undo_batch, resolve_item_project,
};
pub use crate::planning::{build_item_args, format_preview_command, format_preview_commands};
pub(crate) use arguments::operation_command;
pub use arguments::{BuiltItemCommand, preview_operation};
pub use error::TaskwarriorError;
pub use export::*;
pub use process::*;
pub use validation::*;

#[cfg(test)]
use std::{
    io::Write,
    process::{Command, Stdio},
};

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
mod tests;
