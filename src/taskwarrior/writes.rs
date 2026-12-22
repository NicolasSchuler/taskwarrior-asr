//! The native write boundary. A timeout after launch cannot be interpreted as
//! a rejection. Keep the distinction all the way to recovery.
use super::error::describe_exit_status;
use super::{
    TaskwarriorClient, TaskwarriorError as Error, clean_task_text, parse_mutation_receipt,
};
use std::process::Output;

impl TaskwarriorClient {
    fn run_write(&self, args: &[String], creation: bool) -> Result<Output, Error> {
        let verbose = if creation {
            "rc.verbose=new-id,new-uuid"
        } else {
            "rc.verbose=nothing"
        };
        let mut argv = Vec::with_capacity(args.len() + 1);
        argv.push(verbose.to_owned());
        argv.extend_from_slice(args);
        let output = self.run_command(&argv, true)?;
        if output.status.success() {
            return Ok(output);
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let receipt = parse_mutation_receipt(&String::from_utf8_lossy(&output.stdout), &stderr);
        if output.status.code().is_none() || receipt != (None, None) {
            return Err(Error::UnknownWrite {
                reason: format!(
                    "the process stopped without a reliable final status ({})",
                    describe_exit_status(output.status)
                ),
            });
        }
        Err(Error::CommandFailed {
            code: output.status.code(),
            stderr: stderr.trim().to_owned(),
        })
    }
}

use super::{BuiltItemCommand, operation_command};
use crate::domain::Operation;

pub(crate) struct WriteReceipt {
    pub command: BuiltItemCommand,
    pub id: Option<u64>,
    pub uuid: Option<String>,
}

impl TaskwarriorClient {
    pub(crate) fn apply_operation(&self, operation: &Operation) -> Result<WriteReceipt, Error> {
        let command = operation_command(operation);
        let creation = operation.target().is_none();
        let output = self.run_write(&command.args, creation)?;
        let (id, mut uuid) = if creation {
            parse_mutation_receipt(
                &String::from_utf8_lossy(&output.stdout),
                &String::from_utf8_lossy(&output.stderr),
            )
        } else {
            (None, operation.target().map(str::to_owned))
        };
        // Older versions may only report a working ID. An absent or mismatched
        // row must not become an annotation or deletion target.
        if uuid.is_none()
            && let Some(id) = id
            && let Ok(Some(row)) = self.fetch_task(&id.to_string())
            && let Operation::Create { task, .. } | Operation::Log(task) = operation
            && row.description == task.description
            && row.project == task.project
        {
            uuid = uuid::Uuid::parse_str(&row.uuid)
                .ok()
                .map(|id| id.to_string());
        }
        Ok(WriteReceipt { command, id, uuid })
    }

    pub(crate) fn attach_note(&self, uuid: &str, text: &str) -> Result<(), Error> {
        self.run_write(
            &[
                uuid.to_owned(),
                "annotate".into(),
                "--".into(),
                text.to_owned(),
            ],
            false,
        )?;
        Ok(())
    }
}

use super::{parse_tw_utc, sanitize_tag};
use crate::domain::Field;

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
                return Err(Error::InvalidFilter {
                    field: "tag",
                    raw: name.clone(),
                });
            }
            args.push(format!("{}{name}", if *add { '+' } else { '-' }));
        }
        if let Some(title) = title {
            args.extend(["--".into(), title]);
        }
        Ok(Some(args))
    }
}

impl TaskwarriorClient {
    /// Validate in both modes. Actual changes use a single modify invocation.
    pub(crate) fn restore_fields(
        &self,
        uuid: &str,
        restore: &Restoration,
        preview: bool,
    ) -> Result<bool, Error> {
        let Some(args) = restore.modify_args(uuid)? else {
            return Ok(false);
        };
        if !preview {
            self.run_write(&args, false)?;
        }
        Ok(true)
    }

    pub(crate) fn remove_note(&self, uuid: &str, text: &str) -> Result<(), Error> {
        self.run_write(
            &[
                uuid.to_owned(),
                "denotate".into(),
                "--".into(),
                text.to_owned(),
            ],
            false,
        )?;
        Ok(())
    }
}
