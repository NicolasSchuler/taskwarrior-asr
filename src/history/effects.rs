//! Derive inverse steps from observed changes, including actual UTC timestamps.
//! Only include fields the operation owns. Hooks or concurrent tools can touch others.
//! The same comparison decides what a write whose `task` process failed actually did.
use super::{Field, UndoStep};
use crate::domain::{Operation, PatchField, TaskPatch};
use crate::taskwarrior::{TW_UTC_FORMAT, TwAnnotation, TwTask, is_safe_restorable_project};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};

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
            } else if as_tw_utc(wait).is_some_and(|wait| before.wait.as_deref() == Some(&*wait)) {
                AlreadyInPlace
            } else {
                NotApplied
            }
        }
        Operation::Update { patch, .. } => {
            if !changes(op, before, after, None).is_empty() {
                Applied
            } else if patch_changes(patch, before) {
                NotApplied
            } else {
                AlreadyInPlace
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
        .filter(|note| has_text(note, text) && !before.contains(note));
    match (added.next(), added.next()) {
        (Some(_), None) => WriteVerdict::Applied,
        _ if after == before => WriteVerdict::NotApplied,
        _ => WriteVerdict::Unknown("the task's annotations changed, but not as requested"),
    }
}

/// Whether a note reads `text`, or `text` without the outer quotes Taskwarrior's parser strips.
/// Never "the only new note": that one could have been added by someone else.
pub(crate) fn has_text(note: &TwAnnotation, text: &str) -> bool {
    let unquoted = text
        .strip_prefix('"')
        .and_then(|t| t.strip_suffix('"'))
        .or_else(|| text.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')));
    note.description == text || unquoted.is_some_and(|t| note.description == t)
}

/// Whether applying `patch` to `task` would change any of its values.
fn patch_changes(patch: &TaskPatch, task: &TwTask) -> bool {
    fn differs(field: &PatchField<String>, current: Option<&str>, tw_utc: bool) -> bool {
        match field {
            PatchField::Unchanged => false,
            PatchField::Clear => current.is_some(),
            PatchField::Set(value) if tw_utc => as_tw_utc(value).as_deref() != current,
            PatchField::Set(value) => current != Some(value.as_str()),
        }
    }
    let priority = match patch.priority {
        PatchField::Unchanged => false,
        PatchField::Clear => task.priority.is_some(),
        PatchField::Set(value) => task.priority.as_deref() != Some(value.as_str()),
    };
    patch
        .description
        .as_deref()
        .is_some_and(|text| text != task.description)
        || differs(&patch.project, task.project.as_deref(), false)
        || differs(&patch.due, task.due.as_deref(), true)
        || differs(&patch.wait, task.wait.as_deref(), true)
        || priority
        || patch.add_tags.iter().any(|tag| !task.tags.contains(tag))
        || patch.remove_tags.iter().any(|tag| task.tags.contains(tag))
}

/// A normalized due or wait value (`YYYY-MM-DDTHH:MM:SS` local, or with `Z`) as Taskwarrior
/// stores it (`20261225T080000Z`), or `None` if it cannot be converted.
fn as_tw_utc(value: &str) -> Option<String> {
    let utc = match value.strip_suffix('Z') {
        Some(utc) => NaiveDateTime::parse_from_str(utc, "%Y-%m-%dT%H:%M:%S")
            .ok()
            .map(|naive| Utc.from_utc_datetime(&naive)),
        None => NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S")
            .ok()
            .and_then(|naive| Local.from_local_datetime(&naive).single())
            .map(|local| local.with_timezone(&Utc)),
    };
    utc.map(|time: DateTime<Utc>| time.format(TW_UTC_FORMAT).to_string())
}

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
