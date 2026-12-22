//! Translate validated operations to argv. The command preview uses the same translation.
use crate::domain::{Operation, PatchField, Priority};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BuiltItemCommand {
    pub args: Vec<String>,
    pub project: Option<String>,
    pub due: Option<String>,
    pub wait: Option<String>,
    pub priority: Option<Priority>,
    pub tags: Vec<String>,
}

pub(crate) fn operation_command(operation: &Operation) -> BuiltItemCommand {
    let mut command = BuiltItemCommand::default();
    let args = &mut command.args;
    if let Some(target) = operation.target() {
        args.push(target.to_owned());
    }
    match operation {
        Operation::Create { task, .. } | Operation::Log(task) => {
            command.project = task.project.clone();
            command.tags = task.tags.clone();
            let creating = matches!(operation, Operation::Create { .. });
            args.push(if creating { "add" } else { "log" }.into());
            // Clear the native default for *every* global creation.
            args.push(format!(
                "project:{}",
                task.project.as_deref().unwrap_or_default()
            ));
            if let Operation::Create {
                due,
                wait,
                priority,
                ..
            } = operation
            {
                command.due = due.clone();
                command.wait = wait.clone();
                command.priority = *priority;
            }
            append_schedule(&mut command);
            command
                .args
                .extend(task.tags.iter().map(|tag| format!("+{tag}")));
            command.args.extend(["--".into(), task.description.clone()]);
        }
        Operation::Complete { .. } => args.push("done".into()),
        Operation::Annotate { note, .. } => {
            args.extend(["annotate".into(), "--".into(), note.clone()])
        }
        Operation::Update { patch, .. } => {
            args.push("modify".into());
            match &patch.project {
                PatchField::Set(project) => {
                    command.project = Some(project.clone());
                    args.push(format!("project:{project}"));
                }
                PatchField::Clear => args.push("project:".into()),
                PatchField::Unchanged => {}
            }
            match &patch.due {
                PatchField::Set(due) => command.due = Some(due.clone()),
                PatchField::Clear => args.push("due:".into()),
                PatchField::Unchanged => {}
            }
            match &patch.wait {
                PatchField::Set(wait) => command.wait = Some(wait.clone()),
                PatchField::Clear => args.push("wait:".into()),
                PatchField::Unchanged => {}
            }
            if let PatchField::Set(priority) = patch.priority {
                command.priority = Some(priority);
            }
            append_schedule(&mut command);
            if patch.priority == PatchField::Clear {
                command.args.push("priority:".into());
            }
            command.tags = patch.add_tags.clone();
            command
                .args
                .extend(patch.add_tags.iter().map(|tag| format!("+{tag}")));
            command
                .args
                .extend(patch.remove_tags.iter().map(|tag| format!("-{tag}")));
            if let Some(desc) = &patch.description {
                command.args.extend(["--".into(), desc.clone()]);
            }
        }
        Operation::Snooze { wait, .. } => {
            args.extend(["modify".into(), format!("wait:{wait}")]);
            command.wait = Some(wait.clone());
        }
        Operation::Start { .. } => args.push("start".into()),
        Operation::Stop { .. } => args.push("stop".into()),
        Operation::Delete { .. } => args.push("delete".into()),
    }
    command
}

fn append_schedule(command: &mut BuiltItemCommand) {
    if let Some(due) = &command.due {
        command.args.push(format!("due:{due}"));
    }
    if let Some(wait) = &command.wait {
        command.args.push(format!("wait:{wait}"));
    }
    if let Some(priority) = command.priority {
        command.args.push(format!("priority:{}", priority.as_str()));
    }
}

/// The operation as `task` commands, for a person to read. The commit may write it another way
/// (see [`super::import`] and [`super::edit`]), because the command line would alter some values.
pub fn preview_operation(operation: &Operation) -> Vec<String> {
    let command = operation_command(operation);
    let primary = command
        .args
        .iter()
        .map(|s| shell_escape(s))
        .collect::<Vec<_>>()
        .join(" ");
    let mut commands = vec![format!("task {primary}")];
    let label = operation
        .target()
        .map(shell_escape)
        .unwrap_or_else(|| "<new>".into());
    for note in operation.follow_up_notes() {
        commands.push(format!("task {label} annotate -- {}", shell_escape(note)));
    }
    commands
}
fn shell_escape(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '+' | '/'))
    {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}
