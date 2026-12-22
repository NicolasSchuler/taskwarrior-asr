//! The native write boundary. Neither a timeout nor a non-zero exit after launch can be read as
//! a rejection: Taskwarrior runs `on-exit` hooks (a sync hook, say) after saving, and in
//! Taskwarrior 3 a hook that rejects a change and a hook that fails afterwards both exit with
//! code 4. A non-zero exit is handed to the caller as a [`FailedExit`], and the recorded mutation
//! service re-reads the task to decide. Keep the distinction all the way to recovery.
use super::error::describe_exit_status;
use super::{TaskwarriorClient, TaskwarriorError as Error};
use crate::domain::{Operation, clean_task_text};
use std::process::Output;

/// A write whose `task` process launched and then exited with a non-zero code. Whether the
/// change was saved is not known until the task is read again; the caller decides with
/// [`Self::rejected`], [`Self::uncertain`] or [`Self::saved_warning`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FailedExit {
    pub code: i32,
    /// What Taskwarrior said, trimmed and never empty: its error output (for example a hook's
    /// message), else its standard output without the creation receipt (some refusals, such as
    /// "Task 2 '…' already started.", are printed there), else [`NO_MESSAGE`]. It can quote task
    /// text, so it belongs on the terminal and in results, never in logs (see
    /// [`Self::log_summary`]).
    pub message: String,
}

/// [`FailedExit::message`] when Taskwarrior printed nothing.
pub(crate) const NO_MESSAGE: &str = "Taskwarrior printed no message";

/// Longest message quoted in a warning.
const MESSAGE_CHARS: usize = 200;

/// A line `task` prints for every successful write, not a message about a failure: a creation
/// receipt, or an import's progress (`Importing 'STDIN'`, ` add <uuid> <description>`).
fn is_progress_line(line: &str) -> bool {
    let mut words = line.split_whitespace();
    let imported = matches!(
        (words.next(), words.next()),
        (Some("add" | "mod" | "skip"), Some(uuid)) if uuid::Uuid::parse_str(uuid).is_ok()
    );
    imported
        || line.starts_with("Created task ")
        || line.starts_with("Logged task ")
        || line.starts_with("Importing '")
        || line.starts_with("Imported ")
}

impl FailedExit {
    pub(crate) fn from_output(code: i32, output: &Output) -> Self {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let message = if stderr.is_empty() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let text = stdout
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !is_progress_line(line))
                .collect::<Vec<_>>()
                .join("\n");
            if text.is_empty() {
                NO_MESSAGE.to_owned()
            } else {
                text
            }
        } else {
            stderr
        };
        Self { code, message }
    }

    /// "exit code 4: sync failed: offline", on one line and shortened for receipts.
    pub(crate) fn summary(&self) -> String {
        let message = clean_task_text(&self.message);
        let message = message.trim();
        let mut summary = self.log_summary();
        if !message.is_empty() {
            summary.push_str(": ");
            summary.extend(message.chars().take(MESSAGE_CHARS));
            if message.chars().count() > MESSAGE_CHARS {
                summary.push('…');
            }
        }
        summary
    }

    /// "exit code 4": safe for logs, which must not contain task text.
    pub(crate) fn log_summary(&self) -> String {
        format!("exit code {}", self.code)
    }

    /// The re-read task shows the write did not happen: a definitive rejection.
    pub(crate) fn rejected(&self) -> Error {
        Error::CommandFailed {
            code: Some(self.code),
            stderr: self.message.clone(),
        }
    }

    /// The re-read could not tell whether the write happened (`why` says what was seen).
    pub(crate) fn uncertain(&self, why: &str) -> Error {
        Error::UnknownWrite {
            reason: format!("Taskwarrior stopped with {}, and {why}", self.summary()),
        }
    }

    /// Shown with a change that the re-read task shows was saved.
    pub(crate) fn saved_warning(&self) -> String {
        format!(
            "Taskwarrior saved this change but reported an error ({})",
            self.summary()
        )
    }

    /// Shown with a change the task already had, so nothing was written.
    pub(crate) fn unchanged_warning(&self) -> String {
        format!(
            "The task already had the requested values; Taskwarrior reported an error ({})",
            self.summary()
        )
    }
}

/// A finished write: its output, and how it exited if not cleanly.
pub(crate) struct WriteRun {
    pub output: Output,
    pub failed: Option<FailedExit>,
}

impl TaskwarriorClient {
    /// Run a write with `rc.verbose=nothing` and `rc.recurrence.confirmation=no`, `input` on its
    /// standard input when given.
    pub(super) fn run_write(
        &self,
        args: &[String],
        input: Option<Vec<u8>>,
    ) -> Result<WriteRun, Error> {
        let mut argv = Vec::with_capacity(args.len() + 2);
        argv.push("rc.verbose=nothing".to_owned());
        // Only this task, never the other instances or template of a recurring one.
        argv.push("rc.recurrence.confirmation=no".to_owned());
        argv.extend_from_slice(args);
        let output = self.run_command_with_input(&argv, true, input)?;
        if output.status.success() {
            return Ok(WriteRun {
                output,
                failed: None,
            });
        }
        let Some(code) = output.status.code() else {
            return Err(Error::UnknownWrite {
                reason: format!(
                    "the process ended without a reliable final status ({})",
                    describe_exit_status(output.status)
                ),
            });
        };
        let failed = FailedExit::from_output(code, &output);
        Ok(WriteRun {
            output,
            failed: Some(failed),
        })
    }
}

use super::edit::Edit;
use super::{BuiltItemCommand, operation_command};

pub(crate) struct WriteReceipt {
    pub command: BuiltItemCommand,
    /// The task written: the target of a change, or the UUID a new task was imported with.
    pub uuid: Option<String>,
    /// Set when `task` exited non-zero: the caller must read the task again before treating
    /// the write as applied or not (a new task that cannot be found was not created).
    pub failed: Option<FailedExit>,
}

impl TaskwarriorClient {
    /// Write `operation`: a new task or finding together with its notes in one `task import`
    /// ([`super::import`]), any other change with its own command, or through an import where
    /// the command line would alter a value ([`super::edit`]).
    pub(crate) fn apply_operation(&self, operation: &Operation) -> Result<WriteReceipt, Error> {
        let command = operation_command(operation);
        if operation.target().is_none() {
            let import = super::import::ImportedCreation::new(operation, chrono::Utc::now())?;
            let WriteRun { output, failed } =
                self.run_write(&import.args(), Some(import.input().into_bytes()))?;
            // Taskwarrior lists each task as it adds it (` add <uuid> …`), before `on-exit`
            // hooks run. Without that line nothing was created: an `on-add` or `on-launch`
            // hook refused it, or the input was not read.
            if let Some(failed) = &failed
                && !import.listed_in(&String::from_utf8_lossy(&output.stdout))
            {
                return Err(failed.rejected());
            }
            return Ok(WriteReceipt {
                command,
                uuid: Some(import.uuid),
                failed,
            });
        }
        let failed = match operation {
            Operation::Update { target, patch, .. } => {
                self.write_edit(target, &Edit::from_patch(patch)?)?
            }
            Operation::Annotate { target, note } => self.attach_note(target, note)?,
            _ => self.run_write(&command.args, None)?.failed,
        };
        Ok(WriteReceipt {
            command,
            uuid: operation.target().map(str::to_owned),
            failed,
        })
    }
}
