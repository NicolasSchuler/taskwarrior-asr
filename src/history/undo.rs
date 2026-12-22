//! Check observed state first, then reverse only effects still owned by this batch.
//! Dry runs simulate the same reverse order without sending write commands.
use super::{
    CommittedItem, CreationSnapshot, Field, UndoBatchReport, UndoOutcome, UndoStep, journal,
};
use crate::taskwarrior::{
    ExportedTask, Restoration, TaskwarriorClient, TaskwarriorError as Error, TwTask,
};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use uuid::Uuid;

impl TaskwarriorClient {
    pub fn preview_undo(&self, state_dir: &Path) -> Result<Option<UndoBatchReport>, Error> {
        self.undo_batch(state_dir, true)
    }

    pub fn undo_last_batch(&self, state_dir: &Path) -> Result<Option<UndoBatchReport>, Error> {
        self.undo_batch(state_dir, false)
    }

    fn undo_batch(
        &self,
        state_dir: &Path,
        preview: bool,
    ) -> Result<Option<UndoBatchReport>, Error> {
        let _lock = journal::acquire_history_lock(state_dir)?;
        let Some(mut report) = journal::peek_last_undo_batch_unlocked(state_dir)? else {
            return Ok(None);
        };
        let mut remaining = Vec::new();
        let mut blocked = HashSet::new();
        // Preview can read the entire batch in one export and then simulate
        // earlier steps against the same snapshot. Real undo always fetches
        // the latest row immediately before applying each reversal.
        let mut simulated = if preview {
            let ids: HashSet<_> = report
                .batch
                .items
                .iter()
                .filter(|item| item.undo_available())
                .filter_map(|item| Uuid::parse_str(item.uuid.as_deref()?).ok())
                .map(|uuid| uuid.to_string())
                .collect();
            if ids.len() > 1 {
                // Missing rows and failures are rechecked individually in
                // reverse() so a bad UUID cannot hide an unrelated conflict.
                self.fetch_by_uuids(&Vec::from_iter(ids))
                    .unwrap_or_default()
            } else {
                HashMap::new()
            }
        } else {
            HashMap::new()
        };
        let mut failure = None;
        for original in report.batch.items.iter().rev() {
            let mut item = original.clone();
            let normalized_uuid = item.uuid.as_deref().map(canonical_uuid_key);
            let result = if normalized_uuid
                .as_deref()
                .is_some_and(|uuid| blocked.contains(uuid))
            {
                Err(Error::Conflict {
                    uuid: item.uuid.clone().unwrap(),
                    reason: "A later change to this task must be undone first".into(),
                })
            } else {
                self.reverse(&mut item, preview.then_some(&mut simulated))
            };
            let outcome = match result {
                Ok(outcome) => outcome,
                Err(err) => {
                    blocked.extend(normalized_uuid);
                    let reason = err.to_string();
                    failure.get_or_insert_with(|| reason.clone());
                    remaining.push(item);
                    UndoOutcome::Conflict { reason }
                }
            };
            report.reversals.push(outcome);
        }
        report.reversals.reverse();
        if preview {
            return Ok(Some(report));
        }
        let id = &report.batch.batch_id;
        if let Some(reason) = failure {
            remaining.reverse();
            if let Err(err) = journal::replace_undo_batch_unlocked(state_dir, id, &remaining) {
                report
                    .history_warnings
                    .push(format!("could not record partial undo progress ({err})"));
            }
            return Err(Error::UndoIncomplete {
                reason,
                history_warnings: report.history_warnings,
            });
        }
        if let Err(err) = journal::remove_undo_batch_unlocked(state_dir, id) {
            report.history_warnings.push(format!(
                "reverted in Taskwarrior, but could not remove the batch from undo history ({err})"
            ));
        }
        Ok(Some(report))
    }

    pub(super) fn reverse(
        &self,
        item: &mut CommittedItem,
        simulation: Option<&mut HashMap<String, ExportedTask>>,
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
            .map_err(|_| Error::InvalidIdentifier { raw: uuid.clone() })?
            .to_string();
        let mut row = match simulation
            .as_ref()
            .and_then(|state| state.get(&uuid.to_ascii_lowercase()))
        {
            Some(row) => row.clone(),
            None => self.fetch_export(&uuid)?.ok_or_else(|| Error::Conflict {
                uuid: uuid.clone(),
                reason: "Task missing or purged".into(),
            })?,
        };
        let mut inverse = Restoration::default();
        for step in &effect.steps {
            if matches!(step, UndoStep::Created { .. })
                && row.task.status != "deleted"
                && row.has_extra_fields()
            {
                return Err(Error::Conflict {
                    uuid,
                    reason: "Task has additional native attributes. Refusing to delete it".into(),
                });
            }
            check_step(step, &mut row.task, &mut inverse)?;
        }
        let changed = self.restore_fields(&uuid, &inverse, simulation.is_some())?;
        if !changed && inverse.annotation.is_none() {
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
        // Keep only the substep that can still fail. Retrying a failed denotate
        // must never modify a now-inactive task a second time.
        effect
            .steps
            .retain(|step| matches!(step, UndoStep::Annotation { .. }));
        if let Some(note) = inverse.annotation {
            self.remove_note(&uuid, &note)?;
        }
        Ok(UndoOutcome::Reverted)
    }
}

fn canonical_uuid_key(raw: &str) -> String {
    Uuid::parse_str(raw)
        .map(|id| id.to_string())
        .unwrap_or_else(|_| raw.to_ascii_lowercase())
}

/// Update a private copy for preview of earlier changes to the same UUID.
fn check_step(step: &UndoStep, task: &mut TwTask, inverse: &mut Restoration) -> Result<(), Error> {
    let conflict = |reason: &str| Error::Conflict {
        uuid: task.uuid.clone(),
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
            inverse.fields.push((Field::Status, Some("deleted".into())));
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
            field.restore(task, before.clone());
            inverse.fields.push((*field, before.clone()));
        }
        UndoStep::Tag { name, added } => {
            if task.tags.contains(name) == *added {
                if *added {
                    task.tags.retain(|tag| tag != name);
                } else {
                    task.tags.push(name.clone());
                }
                inverse.tags.push((name.clone(), !*added));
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
