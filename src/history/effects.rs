//! Derive inverse steps from observed changes, including actual UTC timestamps.
//! Only include fields the operation owns. Hooks or concurrent tools can touch others.
use super::{Field, UndoStep};
use crate::domain::Operation;
use crate::taskwarrior::{TwAnnotation, TwTask, is_safe_restorable_project};

impl Field {
    pub(super) fn value(self, task: &TwTask) -> Option<String> {
        match self {
            Self::Description => Some(task.description.clone()),
            Self::Status => Some(task.status.clone()),
            Self::Priority => task.priority.clone(),
            Self::Start => task.start.clone(),
            Self::Project => task.project.clone(),
            Self::Due => task.due.clone(),
            Self::Wait => task.wait.clone(),
        }
    }

    pub(super) fn restore(self, task: &mut TwTask, value: Option<String>) {
        match self {
            Self::Description => task.description = value.unwrap_or_default(),
            Self::Status => task.status = value.unwrap_or_default(),
            Self::Priority => task.priority = value,
            Self::Start => task.start = value,
            Self::Project => task.project = value,
            Self::Due => task.due = value,
            Self::Wait => task.wait = value,
        }
    }
}

pub(super) fn changes(
    operation: &Operation,
    before: &TwTask,
    after: &TwTask,
    annotation: Option<&str>,
) -> Vec<UndoStep> {
    let mut steps = Vec::new();
    let mut record = |field: Field| {
        let before = field.value(before);
        let after = field.value(after);
        if before != after {
            if field == Field::Project
                && let Some(ref prior_project) = before
                && !is_safe_restorable_project(prior_project)
            {
                steps.push(UndoStep::Unavailable);
                return;
            }
            steps.push(UndoStep::Field {
                field,
                before,
                after,
            });
        }
    };
    match operation {
        Operation::Complete { .. } | Operation::Delete { .. } => {
            record(Field::Status);
            record(Field::Start);
        }
        Operation::Start { .. } | Operation::Stop { .. } => record(Field::Start),
        Operation::Snooze { .. } => record(Field::Wait),
        Operation::Update { patch, .. } => {
            for (applied, field) in [
                (patch.description.is_some(), Field::Description),
                (patch.project.changed(), Field::Project),
                (patch.priority.changed(), Field::Priority),
                (patch.due.changed(), Field::Due),
                (patch.wait.changed(), Field::Wait),
            ] {
                if applied {
                    record(field);
                }
            }
            for (tags, added) in [(&patch.add_tags, true), (&patch.remove_tags, false)] {
                for name in tags {
                    if before.tags.contains(name) != added && after.tags.contains(name) == added {
                        steps.push(UndoStep::Tag {
                            name: name.clone(),
                            added,
                        });
                    }
                }
            }
        }
        Operation::Annotate { .. } => {}
        Operation::Create { .. } | Operation::Log(_) => unreachable!("creation has no prior task"),
    }
    if let Some(text) = annotation {
        let step = match find_added_annotation(before, after, text) {
            Some(note) => UndoStep::Annotation { note },
            None => UndoStep::Unavailable,
        };
        steps.push(step);
    }
    steps
}

/// Locate the annotation added by this operation so undo can denotate it safely.
/// Falls back to a uniquely added annotation when Taskwarrior strips outer quotes via `Lexer::dequote`.
pub(super) fn find_added_annotation(
    before: &TwTask,
    after: &TwTask,
    text: &str,
) -> Option<TwAnnotation> {
    let mut exact = after
        .annotations
        .iter()
        .filter(|note| note.description == text);
    if let Some(note) = exact.next() {
        return (exact.next().is_none() && !before.annotations.contains(note))
            .then(|| note.clone());
    }
    let mut added = after
        .annotations
        .iter()
        .filter(|note| !before.annotations.contains(note));
    let note = added.next()?;
    if added.next().is_some() {
        return None;
    }
    let unique_text = after
        .annotations
        .iter()
        .filter(|other| other.description == note.description)
        .count()
        == 1;
    unique_text.then(|| note.clone())
}
