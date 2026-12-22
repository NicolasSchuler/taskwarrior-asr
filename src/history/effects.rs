//! Derive inverse steps from observed changes, including actual UTC timestamps.
//! Only include fields the operation owns. Hooks or concurrent tools can touch others.
//! The same comparison decides what a write whose `task` process failed actually did.
use super::{Field, UndoStep};
use crate::domain::{Operation, TwAnnotation, TwTask};
use crate::taskwarrior::{Edit, is_restorable_project};

/// What a write did, judged from the task before it and the task read again afterwards. Used
/// only when `task` exited non-zero, which Taskwarrior also does when a hook fails after the
/// change was saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteVerdict {
    /// The task shows the requested change (possibly with values a hook adjusted).
    Applied,
    /// The task already had the requested values before the write, so there was nothing to do.
    AlreadyInPlace,
    /// The task does not show the change and would have: the write was rejected.
    NotApplied,
    /// The task changed, but not in a way this write explains; `str` says what was seen.
    Unknown(&'static str),
}

/// Judge a targeted write from the task before (`before`) and after it.
///
/// Only the fields the operation owns are compared, so an unrelated edit by another program
/// cannot make a rejected write look applied. An annotation must be found by its text, never by
/// being the only new note, because the new note could be someone else's.
pub(crate) fn verify_write(op: &Operation, before: &TwTask, after: &TwTask) -> WriteVerdict {
    use WriteVerdict::{AlreadyInPlace, Applied, NotApplied, Unknown};
    match op {
        Operation::Annotate { note, .. } => {
            verify_note(&before.annotations, &after.annotations, note)
        }
        Operation::Complete { .. } | Operation::Delete { .. } => {
            let wanted = if matches!(op, Operation::Complete { .. }) {
                "completed"
            } else {
                "deleted"
            };
            if after.status == wanted {
                Applied
            } else if after.status == before.status {
                NotApplied
            } else {
                Unknown("the task's status changed to something else")
            }
        }
        Operation::Start { .. } | Operation::Stop { .. } => {
            let start = matches!(op, Operation::Start { .. });
            match (before.start.is_some(), after.start.is_some()) {
                (was, _) if was == start => AlreadyInPlace,
                (_, now) if now == start => Applied,
                _ => NotApplied,
            }
        }
        Operation::Snooze { wait, .. } => {
            if after.wait != before.wait {
                Applied
            } else if Edit::waiting_until(wait).is_ok_and(|edit| edit.unmet(before).is_empty()) {
                AlreadyInPlace
            } else {
                NotApplied
            }
        }
        Operation::Update { patch, .. } => {
            if !changes(op, before, after, None).is_empty() {
                Applied
            } else if Edit::from_patch(patch).is_ok_and(|edit| edit.unmet(before).is_empty()) {
                AlreadyInPlace
            } else {
                NotApplied
            }
        }
        Operation::Create { .. } | Operation::Log(_) => {
            unreachable!("creations are verified by their receipt")
        }
    }
}

/// Whether the note `text` was added, judged from a task's annotations before and after.
pub(crate) fn verify_note(
    before: &[TwAnnotation],
    after: &[TwAnnotation],
    text: &str,
) -> WriteVerdict {
    let mut added = after
        .iter()
        .filter(|note| note.description == text && !before.contains(note));
    match (added.next(), added.next()) {
        (Some(_), None) => WriteVerdict::Applied,
        _ if after == before => WriteVerdict::NotApplied,
        _ => WriteVerdict::Unknown("the task's annotations changed, but not as requested"),
    }
}

/// The warning for a write that Taskwarrior accepted but that shows other values than requested;
/// `fields` names them.
pub(super) fn stored_otherwise(fields: &[&str]) -> String {
    format!(
        "Taskwarrior now shows another {} than requested. A hook or another program may have changed it",
        joined(fields)
    )
}

/// "project", "project and tags", "description, project and tags".
pub(super) fn joined(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [only] => (*only).to_owned(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// What a finished targeted write asked for and the task read back (`after`) does not show, by
/// name: a hook or another program changed it. A description the write left alone counts too when
/// it is not the one from `before`.
pub(super) fn not_as_requested(
    op: &Operation,
    before: &TwTask,
    after: &TwTask,
) -> Vec<&'static str> {
    let mut differing = match op {
        Operation::Update { patch, .. } => Edit::from_patch(patch),
        Operation::Snooze { wait, .. } => Edit::waiting_until(wait),
        _ => Ok(Edit::default()),
    }
    .map_or_else(|_| Vec::new(), |edit| edit.unmet(after));
    let renames = matches!(op, Operation::Update { patch, .. } if patch.description.is_some());
    if !renames && before.description != after.description {
        differing.push(Field::Description.label());
    }
    let notes = match op {
        Operation::Annotate { note, .. } => std::slice::from_ref(note),
        _ => op.follow_up_notes(),
    };
    let missing = |text: &String| after.annotations.iter().all(|a| a.description != *text);
    if notes.iter().any(missing) && after.annotations.len() > before.annotations.len() {
        differing.push("note");
    }
    differing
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
                && !is_restorable_project(prior_project)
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
/// Falls back to the only annotation that is new when a hook changed its text.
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
