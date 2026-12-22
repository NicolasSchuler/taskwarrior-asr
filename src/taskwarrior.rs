//! Taskwarrior executable boundary. Recorded mutations live in `history`; the task model, the
//! exported task (`TwTask`) and the value rules in `domain`; planning in `planning`. Import those
//! from their own modules.
mod arguments;
mod error;
mod export;
mod fields;
mod import;
mod process;
mod queries;
mod writes;
pub(crate) use writes::{FailedExit, Restoration, Restored, is_safe_restorable_project};

pub(crate) use arguments::operation_command;
pub use arguments::{BuiltItemCommand, preview_operation};
pub use error::TaskwarriorError;
pub use export::*;
pub use fields::*;
pub use process::*;
pub(crate) use queries::retry_alone;

#[cfg(test)]
pub(crate) use crate::domain::TwAnnotation;
/// Only for `src/ui/views.rs`, which still imports these from here; they belong to `domain`.
/// Remove once it imports them from there.
pub(crate) use crate::domain::TwTask;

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
