//! Check observed state first, then reverse only effects still owned by this batch.
//! Dry runs simulate the same reverse order without sending write commands.
use super::effects::WriteVerdict;
use super::{
    CommittedItem, CreationSnapshot, Field, UndoBatch, UndoBatchReport, UndoOutcome, UndoStep,
    journal,
};
use crate::domain::{InputError, TwTask};
use crate::taskwarrior::{Edit, ExportedTask, TaskwarriorClient, TaskwarriorError as Error};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use uuid::Uuid;

/// How [`TaskwarriorClient::undo_newest_batch`] runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UndoRequest {
    /// Check and report each change without modifying Taskwarrior or the journal.
    pub preview: bool,
    /// Remove changes that conflict with the task's current state (and earlier changes to the
    /// same task) from the journal instead of keeping them, so the next undo reaches older
    /// batches. Reported as [`UndoOutcome::Dropped`]. Changes whose reversal failed for another
    /// reason (a rejected or uncertain write) are always kept.
    pub skip_conflicts: bool,
}

impl TaskwarriorClient {
    pub fn preview_undo(&self, state_dir: &Path) -> Result<Option<UndoBatchReport>, Error> {
        self.undo_newest_batch(
            state_dir,
            UndoRequest {
                preview: true,
                ..UndoRequest::default()
            },
        )
    }

    pub fn undo_last_batch(&self, state_dir: &Path) -> Result<Option<UndoBatchReport>, Error> {
        self.undo_newest_batch(state_dir, UndoRequest::default())
    }

    /// Revert (or preview) the newest batch in the journal, newest change first.
    ///
    /// `Ok(None)` when the journal is empty. When a change cannot be reverted, the others are
    /// still reverted where safe, the journal keeps the unfinished changes, and the result is
    /// [`Error::UndoIncomplete`], which carries the per-change report.
    pub(crate) fn undo_newest_batch(
        &self,
        state_dir: &Path,
        request: UndoRequest,
    ) -> Result<Option<UndoBatchReport>, Error> {
        let _lock = journal::acquire_history_lock(state_dir)?;
        let Some(report) = journal::peek_last_undo_batch_unlocked(state_dir)? else {
            return Ok(None);
        };
        self.undo_found_batch(state_dir, report, request)
    }

    /// Revert the batch `batch_id` names, as [`Self::undo_newest_batch`] reverts the newest one
    /// and with the same checks, even when later batches (from another terminal, the hotkey or
    /// an agent) were recorded since: those stay in the journal untouched. A screen uses it to
    /// undo exactly the change it made. `Ok(None)` when the batch is no longer in the journal
    /// (already undone, or trimmed away).
    pub(crate) fn undo_batch(
        &self,
        state_dir: &Path,
        batch_id: &str,
    ) -> Result<Option<UndoBatchReport>, Error> {
        let _lock = journal::acquire_history_lock(state_dir)?;
        let Some(report) = journal::find_undo_batch_unlocked(state_dir, batch_id)? else {
            return Ok(None);
        };
        self.undo_found_batch(state_dir, report, UndoRequest::default())
    }

    /// Revert (or preview) `report`'s batch, read from the journal under the history lock the
    /// caller holds.
    fn undo_found_batch(
        &self,
        state_dir: &Path,
        mut report: UndoBatchReport,
        request: UndoRequest,
    ) -> Result<Option<UndoBatchReport>, Error> {
        let preview = request.preview;
        let mut remaining = Vec::new();
        // Tasks with a change that was not reverted, mapped to whether that was a conflict.
        // Earlier changes to the same task must wait for it, and share its fate.
        let mut blocked: HashMap<String, bool> = HashMap::new();
        // Preview can read the entire batch in one export and then simulate
        // earlier steps against the same snapshot. Real undo always fetches
        // the latest row immediately before applying each reversal.
        let uuids = report.batch.task_uuids();
        let mut simulated = if preview {
            // Missing rows and failures are rechecked individually in
            // reverse() so a bad UUID cannot hide an unrelated conflict.
            self.fetch_by_uuids(&uuids).unwrap_or_default()
        } else {
            HashMap::new()
        };
        if preview {
            report.batch.renumber(&simulated);
        }
        let mut failure = None;
        let mut conflicts = 0;
        let mut done = Reversed::default();
        // The task numbers conflicts reported, so an earlier change to the same task names it
        // the same way.
        let mut numbers: HashMap<String, u64> = HashMap::new();
        for original in report.batch.items.iter().rev() {
            let mut item = original.clone();
            let normalized_uuid = item.uuid.as_deref().map(canonical_uuid_key);
            let result = match normalized_uuid
                .as_deref()
                .and_then(|uuid| blocked.get(uuid))
            {
                Some(&conflict) => Err((
                    Error::Conflict {
                        uuid: item.uuid.clone().unwrap(),
                        id: normalized_uuid
                            .as_deref()
                            .and_then(|uuid| numbers.get(uuid).copied()),
                        reason: "A later change to this task must be undone first".into(),
                    },
                    conflict,
                )),
                None => self
                    .reverse(&mut item, preview.then_some(&mut simulated), &mut done)
                    .map_err(|err| {
                        let conflict = is_conflict(&err);
                        (err, conflict)
                    }),
            };
            let outcome = match result {
                Ok(outcome) => outcome,
                Err((err, conflict)) => {
                    if let (Error::Conflict { id: Some(id), .. }, Some(uuid)) =
                        (&err, normalized_uuid.as_ref())
                    {
                        numbers.insert(uuid.clone(), *id);
                    }
                    blocked.extend(normalized_uuid.map(|uuid| (uuid, conflict)));
                    let reason = err.to_string();
                    if conflict && request.skip_conflicts {
                        UndoOutcome::Dropped { reason }
                    } else {
                        conflicts += usize::from(conflict);
                        failure.get_or_insert_with(|| reason.clone());
                        remaining.push(item);
                        UndoOutcome::Conflict { reason }
                    }
                }
            };
            report.reversals.push(outcome);
        }
        report.reversals.reverse();
        if preview {
            return Ok(Some(report));
        }
        // One more read of every task, for the check of what undo put back and for the numbers
        // the tasks have now: closed ones got a new number when they were reopened. The writes
        // themselves succeeded, so a failed read only leaves the numbers out.
        let now = self.fetch_by_uuids_settled(&uuids).unwrap_or_default();
        report.batch.renumber(&now);
        check_restored(&mut done, &now);
        report.warnings.append(&mut done.warnings);
        let id = report.batch.batch_id.clone();
        if let Some(reason) = failure {
            remaining.reverse();
            if let Err(err) = journal::replace_undo_batch_unlocked(state_dir, &id, &remaining) {
                report
                    .history_warnings
                    .push(format!("could not record partial undo progress ({err})"));
            }
            return Err(Error::UndoIncomplete {
                reason,
                history_warnings: report.history_warnings.clone(),
                conflicts,
                report: Box::new(report),
            });
        }
        if let Err(err) = journal::remove_undo_batch_unlocked(state_dir, &id) {
            report.history_warnings.push(format!(
                "reverted in Taskwarrior, but could not remove the batch from undo history ({err})"
            ));
        }
        Ok(Some(report))
    }

    /// Revert one change, or in a preview (`simulation`) check it against the snapshot. A write
    /// that Taskwarrior saved but reported an error for adds a warning to `done`.
    fn reverse(
        &self,
        item: &mut CommittedItem,
        simulation: Option<&mut HashMap<String, ExportedTask>>,
        done: &mut Reversed,
    ) -> Result<UndoOutcome, Error> {
        let Some(uuid) = &item.uuid else {
            return Ok(UndoOutcome::Skipped {
                reason: "No recorded UUID".into(),
            });
        };
        let Some(effect) = item.undo.as_mut() else {
            return Ok(UndoOutcome::Skipped {
                reason: "Older entry lacks the resulting task state".into(),
            });
        };
        if effect.steps.contains(&UndoStep::Unavailable) {
            return Ok(UndoOutcome::Skipped {
                reason: "Insufficient information for a safe reversal".into(),
            });
        }
        // A working ID in the journal must never be treated as a stable identity.
        let uuid = Uuid::parse_str(uuid)
            .map_err(|_| InputError::InvalidIdentifier { raw: uuid.clone() })?
            .to_string();
        let mut row = match simulation
            .as_ref()
            .and_then(|state| state.get(&uuid.to_ascii_lowercase()))
        {
            Some(row) => row.clone(),
            None => self.fetch_export(&uuid)?.ok_or_else(|| Error::Conflict {
                uuid: uuid.clone(),
                id: None,
                reason: "Task missing or purged".into(),
            })?,
        };
        let current = row.task.clone();
        let mut inverse = Inverse::default();
        for step in &effect.steps {
            if matches!(step, UndoStep::Created { .. })
                && row.task.status != "deleted"
                && row.has_extra_fields()
            {
                return Err(Error::Conflict {
                    uuid,
                    id: row.task.number(),
                    reason: "Task has additional native attributes. Refusing to delete it".into(),
                });
            }
            check_step(step, &mut row.task, &mut inverse)?;
        }
        let Inverse { edit, annotation } = inverse;
        // Checked in a preview too, so it promises nothing undo would refuse.
        let edit = edit.restoring(&uuid, current.number())?;
        if edit.is_empty() && annotation.is_none() {
            if effect.steps.contains(&UndoStep::Unavailable) {
                return Ok(UndoOutcome::Skipped {
                    reason: "Insufficient information for a safe reversal".into(),
                });
            }
            return Ok(UndoOutcome::AlreadyReverted);
        }
        if let Some(state) = simulation {
            state.insert(uuid.to_ascii_lowercase(), row);
            return Ok(UndoOutcome::Ready);
        }
        let mut reported = None;
        if !edit.is_empty()
            && let Some(failed) = self.write_edit(&uuid, &edit)?
        {
            let after = self.read_back_after(&uuid, &failed)?;
            match restoration_verdict(&edit, &current, &after) {
                WriteVerdict::Applied | WriteVerdict::AlreadyInPlace => reported = Some(failed),
                WriteVerdict::NotApplied => return Err(failed.rejected()),
                WriteVerdict::Unknown(why) => return Err(failed.uncertain(why)),
            }
        }
        // Keep only the substep that can still fail. Retrying a failed denotate
        // must never modify a now-inactive task a second time.
        effect
            .steps
            .retain(|step| matches!(step, UndoStep::Annotation { .. }));
        if let Some(note) = &annotation
            && let Some(failed) = self.remove_note(&uuid, note)?
        {
            let after = self.read_back_after(&uuid, &failed)?;
            if after.annotations.iter().any(|a| a.description == *note) {
                return Err(failed.rejected());
            }
            reported = Some(failed);
        }
        if let Some(failed) = reported {
            done.warnings.push(format!(
                "\"{}\" was reverted, but Taskwarrior reported an error ({})",
                item.description,
                failed.summary()
            ));
        }
        done.tasks.push(RestoredTask {
            uuid,
            description: item.description.clone(),
            edit,
        });
        Ok(UndoOutcome::Reverted)
    }
}

impl UndoBatch {
    /// The UUIDs of the batch's tasks, each once.
    fn task_uuids(&self) -> Vec<String> {
        let uuids: HashSet<String> = self
            .items
            .iter()
            .filter_map(|item| Uuid::parse_str(item.uuid.as_deref()?).ok())
            .map(|uuid| uuid.to_string())
            .collect();
        Vec::from_iter(uuids)
    }

    /// Give each change the number its task has in `rows` instead of the one it had when the
    /// change was made, which may name another task by now. A task that is closed or was not
    /// read has none.
    fn renumber(&mut self, rows: &HashMap<String, ExportedTask>) {
        for item in &mut self.items {
            item.id = item
                .uuid
                .as_deref()
                .and_then(|uuid| rows.get(&canonical_uuid_key(uuid)))
                .and_then(|row| row.task.number());
        }
    }
}

/// Add a warning for each reverted task that does not show in `rows`, read after the undo, what
/// was put back.
fn check_restored(done: &mut Reversed, rows: &HashMap<String, ExportedTask>) {
    // Several changes to one task are undone newest first, so the last value put back into a
    // field or tag is the one that must be there now.
    let mut checked: HashMap<&str, Edit> = HashMap::new();
    for task in &done.tasks {
        let last = checked.entry(&task.uuid).or_default();
        for (field, value) in &task.edit.fields {
            last.fields.retain(|(other, _)| other != field);
            last.fields.push((*field, value.clone()));
        }
        for (tag, add) in &task.edit.tags {
            last.tags.retain(|(other, _)| other != tag);
            last.tags.push((tag.clone(), *add));
        }
    }
    for task in &done.tasks {
        let Some(edit) = checked.remove(task.uuid.as_str()) else {
            continue;
        };
        let differing = rows
            .get(&task.uuid)
            .map(|row| edit.unmet(&row.task))
            .unwrap_or_default();
        if !differing.is_empty() {
            done.warnings.push(format!(
                "\"{}\" was reverted, but Taskwarrior now shows another {} than before the change. A hook or another program may have changed it",
                task.description,
                super::effects::joined(&differing)
            ));
        }
    }
}

/// What the reversals of one undo wrote, for its warnings and the check afterwards.
#[derive(Default)]
struct Reversed {
    warnings: Vec<String>,
    tasks: Vec<RestoredTask>,
}

struct RestoredTask {
    uuid: String,
    /// The task's title in the journal.
    description: String,
    edit: Edit,
}

/// A reversal that can never succeed as recorded: the task changed since, or the journal holds
/// a value that cannot be restored. `--skip-conflicts` drops these; anything else (a rejected,
/// failed or uncertain write) is kept for the next undo.
fn is_conflict(err: &Error) -> bool {
    matches!(
        err,
        Error::Conflict { .. }
            | Error::Input(InputError::InvalidFilter { .. } | InputError::InvalidIdentifier { .. })
    )
}

/// What reverses one recorded change: fields and tags in one write, then the annotation.
#[derive(Default)]
struct Inverse {
    edit: Edit,
    annotation: Option<String>,
}

/// What a restoring write that exited non-zero did, from the task before (`before`) and after it.
fn restoration_verdict(edit: &Edit, before: &TwTask, after: &TwTask) -> WriteVerdict {
    let shown = |task: &TwTask| {
        let fields: Vec<_> = edit.fields.iter().map(|(f, _)| f.value(task)).collect();
        let tags: Vec<_> = edit
            .tags
            .iter()
            .map(|(name, _)| task.tags.contains(name))
            .collect();
        (fields, tags)
    };
    if edit.unmet(after).is_empty() {
        WriteVerdict::Applied
    } else if shown(after) == shown(before) {
        WriteVerdict::NotApplied
    } else {
        WriteVerdict::Unknown("the task shows only part of the restored values")
    }
}

fn canonical_uuid_key(raw: &str) -> String {
    Uuid::parse_str(raw)
        .map(|id| id.to_string())
        .unwrap_or_else(|_| raw.to_ascii_lowercase())
}

/// Update a private copy for preview of earlier changes to the same UUID.
fn check_step(step: &UndoStep, task: &mut TwTask, inverse: &mut Inverse) -> Result<(), Error> {
    let conflict = |reason: &str| Error::Conflict {
        uuid: task.uuid.clone(),
        id: task.number(),
        reason: reason.to_owned(),
    };
    match step {
        UndoStep::Unavailable => {}
        UndoStep::Created { task: expected } => {
            if task.status == "deleted" {
                return Ok(());
            }
            if &CreationSnapshot::from(&*task) != expected.as_ref() {
                return Err(conflict(
                    "Task has changed since creation. Refusing to delete it",
                ));
            }
            task.status = "deleted".into();
            inverse
                .edit
                .fields
                .push((Field::Status, Some("deleted".into())));
        }
        UndoStep::Field {
            field,
            before,
            after,
        } => {
            let current = field.value(task);
            if &current == before {
                return Ok(());
            }
            if &current != after {
                return Err(conflict(&format!(
                    "The {} changed after this operation",
                    field.label()
                )));
            }
            field.set(task, before.clone());
            inverse.edit.fields.push((*field, before.clone()));
        }
        UndoStep::Tag { name, added } => {
            if task.tags.contains(name) == *added {
                if *added {
                    task.tags.retain(|tag| tag != name);
                } else {
                    task.tags.push(name.clone());
                }
                inverse.edit.tags.push((name.clone(), !*added));
            }
        }
        UndoStep::Annotation { note } => {
            let Some(index) = task.annotations.iter().position(|a| a == note) else {
                if task
                    .annotations
                    .iter()
                    .any(|a| a.description == note.description)
                {
                    return Err(conflict("The original annotation has been replaced"));
                }
                return Ok(());
            };
            let selector = note.description.to_lowercase();
            if selector.is_empty()
                || task
                    .annotations
                    .iter()
                    .enumerate()
                    .any(|(i, a)| i != index && a.description.to_lowercase().contains(&selector))
            {
                return Err(conflict(
                    "Taskwarrior cannot uniquely select the annotation",
                ));
            }
            task.annotations.remove(index);
            inverse.annotation = Some(note.description.clone());
        }
    }
    Ok(())
}
