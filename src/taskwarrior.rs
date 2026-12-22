//! Taskwarrior executable boundary. Recorded mutations live in `history`; the task model, the
//! exported task (`TwTask`) and the value rules in `domain`; planning in `planning`. Import those
//! from their own modules.
mod arguments;
mod edit;
mod error;
mod export;
mod fields;
mod hooks;
mod import;
mod process;
mod queries;
mod writes;
pub(crate) use edit::{Edit, is_restorable_project};
pub(crate) use writes::FailedExit;

pub(crate) use arguments::operation_command;
pub use arguments::{BuiltItemCommand, preview_operation};
pub use error::{TaskwarriorError, UnavailableTarget};
pub use export::*;
pub use fields::*;
pub(crate) use hooks::HookSettings;
pub use process::*;
pub(crate) use queries::retry_alone;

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

/// Write a test store's `taskrc`: `data.location` at `data`, then `settings` (lines such as
/// `default.project=work\n`), and `hooks.location` at an empty directory next to it, so the hooks
/// in the developer's own `~/.task/hooks` never run against the test store.
#[cfg(test)]
pub(crate) fn write_isolated_taskrc(
    taskrc: &std::path::Path,
    data: &std::path::Path,
    settings: &str,
) {
    let hooks = taskrc.with_extension("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(
        taskrc,
        format!(
            "data.location={}\n{settings}hooks.location={}\n",
            data.display(),
            hooks.display()
        ),
    )
    .unwrap();
}

#[cfg(test)]
mod tests;
