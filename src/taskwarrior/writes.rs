//! The native write boundary. Neither a timeout nor a non-zero exit after launch can be read as
//! a rejection: Taskwarrior runs `on-exit` hooks (a sync hook, say) after saving, and in
//! Taskwarrior 3 a hook that rejects a change and a hook that fails afterwards both exit with
//! code 4. A non-zero exit is handed to the caller as a [`FailedExit`], and the recorded mutation
//! service re-reads the task to decide. Keep the distinction all the way to recovery.
use super::error::describe_exit_status;
use super::{TaskwarriorClient, TaskwarriorError as Error};
use crate::domain::{Field, InputError, Operation, clean_task_text, parse_tw_utc, sanitize_tag};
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
    /// Run a write with `rc.verbose=nothing`, `input` on its standard input when given.
    fn run_write(&self, args: &[String], input: Option<Vec<u8>>) -> Result<WriteRun, Error> {
        let mut argv = Vec::with_capacity(args.len() + 1);
        argv.push("rc.verbose=nothing".to_owned());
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
    /// ([`super::import`]), any other change with its own command.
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
        let WriteRun { failed, .. } = self.run_write(&command.args, None)?;
        Ok(WriteReceipt {
            command,
            uuid: operation.target().map(str::to_owned),
            failed,
        })
    }

    /// Add an annotation. `Ok(Some(_))`: `task` exited non-zero, so the caller must check the
    /// task for the note.
    pub(crate) fn attach_note(&self, uuid: &str, text: &str) -> Result<Option<FailedExit>, Error> {
        let run = self.run_write(
            &[
                uuid.to_owned(),
                "annotate".into(),
                "--".into(),
                text.to_owned(),
            ],
            None,
        )?;
        Ok(run.failed)
    }
}

/// A single modify invocation for all field and tag changes, plus a separate
/// denotate command. Accept only valid persisted values as command arguments.
#[derive(Default)]
pub(crate) struct Restoration {
    pub fields: Vec<(Field, Option<String>)>,
    pub tags: Vec<(String, bool)>,
    pub annotation: Option<String>,
}

/// Whether a native Taskwarrior project name can be safely passed back as a single
/// `project:<value>` argument without whitespace, control characters, quotes, or parens.
pub(crate) fn is_safe_restorable_project(raw: &str) -> bool {
    !raw.is_empty()
        && !raw.starts_with('-')
        && raw
            .chars()
            .all(|c| !c.is_whitespace() && !c.is_control() && !matches!(c, '"' | '\'' | '(' | ')'))
}

impl Restoration {
    fn modify_args(&self, uuid: &str) -> Result<Option<Vec<String>>, Error> {
        if self.fields.is_empty() && self.tags.is_empty() {
            return Ok(None);
        }
        let mut args = vec![uuid.to_owned(), "modify".into()];
        let mut title = None;
        for (field, value) in &self.fields {
            let text = value.as_deref().unwrap_or_default();
            let date = value.is_none() || parse_tw_utc(text).is_some();
            let key = match field {
                Field::Status if matches!(text, "pending" | "waiting" | "deleted") => "status",
                Field::Start if date => "start",
                Field::Due if date => "due",
                Field::Wait if date => "wait",
                Field::Priority if matches!(text, "" | "H" | "M" | "L") => "priority",
                Field::Project if value.is_none() || is_safe_restorable_project(text) => "project",
                // An older value may hold control characters that make `task export` invalid
                // JSON; restore the cleaned text instead.
                Field::Description
                    if !clean_task_text(text).trim().is_empty() && !text.contains('\0') =>
                {
                    title = Some(clean_task_text(text).trim().to_owned());
                    continue;
                }
                _ => {
                    return Err(Error::Conflict {
                        uuid: uuid.to_owned(),
                        id: None,
                        reason: format!(
                            "Cannot safely restore the recorded {} value",
                            field.label()
                        ),
                    });
                }
            };
            args.push(format!("{key}:{text}"));
        }
        for (name, add) in &self.tags {
            if sanitize_tag(name).as_deref() != Some(name.as_str()) {
                return Err(InputError::InvalidFilter {
                    field: "tag",
                    raw: name.clone(),
                }
                .into());
            }
            args.push(format!("{}{name}", if *add { '+' } else { '-' }));
        }
        if let Some(title) = title {
            args.extend(["--".into(), title]);
        }
        Ok(Some(args))
    }
}

/// What [`TaskwarriorClient::restore_fields`] did.
pub(crate) enum Restored {
    /// No field or tag needed restoring.
    Nothing,
    /// Restored (or, in a preview, would restore). `Some` when `task` exited non-zero, so the
    /// caller must check the task.
    Changed(Option<FailedExit>),
}

impl TaskwarriorClient {
    /// Validate in both modes. Actual changes use a single modify invocation.
    pub(crate) fn restore_fields(
        &self,
        uuid: &str,
        restore: &Restoration,
        preview: bool,
    ) -> Result<Restored, Error> {
        let Some(args) = restore.modify_args(uuid)? else {
            return Ok(Restored::Nothing);
        };
        if preview {
            return Ok(Restored::Changed(None));
        }
        Ok(Restored::Changed(self.run_write(&args, None)?.failed))
    }

    /// Remove an annotation. `Ok(Some(_))`: `task` exited non-zero, so the caller must check the
    /// task.
    pub(crate) fn remove_note(&self, uuid: &str, text: &str) -> Result<Option<FailedExit>, Error> {
        let run = self.run_write(
            &[
                uuid.to_owned(),
                "denotate".into(),
                "--".into(),
                text.to_owned(),
            ],
            None,
        )?;
        Ok(run.failed)
    }
}
