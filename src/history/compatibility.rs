//! Unrecorded public methods retained for existing external callers. First-party
//! workflows use the locked, recorded entry points. Tests may seed a disposable
//! store through these methods without polluting its undo history.
use super::{CommittedItem, plan};
use crate::domain::{CommitOptions, DirectChange, Operation, StructuredItem, TaskUpdate};
use crate::planning::plan_batch;
use crate::taskwarrior::{
    FailedExit, TaskActionReceipt, TaskwarriorClient, TaskwarriorError as Error, clean_task_text,
    validate_task_identifier,
};

/// These unrecorded calls never read the task back, so a non-zero exit stays unknown: the change
/// may have been saved before a hook failed.
fn unverified(failed: Option<FailedExit>) -> Result<(), Error> {
    match failed {
        None => Ok(()),
        Some(failed) => Err(failed.uncertain("this call does not check the task afterwards")),
    }
}

#[allow(deprecated)]
impl TaskwarriorClient {
    fn unrecorded_receipt(&self, op: Operation) -> Result<TaskActionReceipt, Error> {
        let item = self.unrecorded(op)?;
        Ok(TaskActionReceipt {
            uuid: item.uuid.expect("existing target has a UUID"),
            id: item.id,
            description: item.description,
            warning: item.warning,
        })
    }

    /// Does not record undo history.
    #[cfg_attr(not(test), deprecated(note = "Use commit_batch for recorded changes"))]
    pub fn commit_item(
        &self,
        item: &StructuredItem,
        opts: &CommitOptions,
    ) -> Result<CommittedItem, Error> {
        let mut plan = plan_batch(std::slice::from_ref(item), opts)?;
        self.unrecorded(plan.operations.remove(0))
    }

    #[cfg_attr(
        not(test),
        deprecated(note = "Use apply_recorded_change for recorded changes")
    )]
    pub fn update_task(
        &self,
        target: &str,
        update: &TaskUpdate,
        default: &str,
    ) -> Result<String, Error> {
        Ok(self.update_task_receipt(target, update, default)?.uuid)
    }

    #[cfg_attr(
        not(test),
        deprecated(note = "Use apply_recorded_change for recorded changes")
    )]
    pub fn update_task_receipt(
        &self,
        target: &str,
        update: &TaskUpdate,
        default: &str,
    ) -> Result<TaskActionReceipt, Error> {
        self.unrecorded_receipt(plan::plan_update(
            validate_task_identifier(target)?,
            update,
            default,
        )?)
    }

    #[cfg_attr(not(test), deprecated(note = "Use commit_batch for recorded changes"))]
    pub fn annotate_task(&self, target: &str, text: &str) -> Result<(), Error> {
        if text.contains('\0') {
            return Err(Error::InvalidText);
        }
        let text = clean_task_text(text);
        if text.trim().is_empty() {
            return Err(Error::NoOpUpdate {
                id: target.to_owned(),
            });
        }
        unverified(self.attach_note(&validate_task_identifier(target)?, text.trim())?)
    }

    #[cfg_attr(
        not(test),
        deprecated(note = "Use undo_last_batch for recorded reversals")
    )]
    pub fn denotate_task(&self, target: &str, text: &str) -> Result<(), Error> {
        if text.trim().is_empty() {
            return Err(Error::NoOpUpdate {
                id: target.to_owned(),
            });
        }
        unverified(self.remove_note(&validate_task_identifier(target)?, text.trim())?)
    }

    #[cfg_attr(not(test), deprecated(note = "Use commit_batch for recorded changes"))]
    pub fn complete_task(&self, target: &str) -> Result<String, Error> {
        Ok(self.complete_task_receipt(target)?.uuid)
    }

    #[cfg_attr(not(test), deprecated(note = "Use commit_batch for recorded changes"))]
    pub fn complete_task_receipt(&self, target: &str) -> Result<TaskActionReceipt, Error> {
        self.unrecorded_receipt(Operation::Complete {
            target: target.to_owned(),
            note: None,
        })
    }

    #[cfg_attr(not(test), deprecated(note = "Use commit_batch for recorded changes"))]
    pub fn start_task(&self, target: &str) -> Result<TaskActionReceipt, Error> {
        self.unrecorded_receipt(Operation::Start {
            target: target.to_owned(),
        })
    }

    #[cfg_attr(not(test), deprecated(note = "Use commit_batch for recorded changes"))]
    pub fn stop_task(&self, target: &str) -> Result<TaskActionReceipt, Error> {
        self.unrecorded_receipt(Operation::Stop {
            target: target.to_owned(),
        })
    }

    #[cfg_attr(
        not(test),
        deprecated(note = "Use apply_recorded_change for recorded changes")
    )]
    pub fn snooze_task(&self, target: &str, wait: &str) -> Result<TaskActionReceipt, Error> {
        self.unrecorded_receipt(plan::plan_direct(
            target,
            &DirectChange::Snooze { wait: wait.into() },
            &CommitOptions::default(),
        )?)
    }

    #[cfg_attr(
        not(test),
        deprecated(note = "Use apply_recorded_change for recorded changes")
    )]
    pub fn delete_task(&self, target: &str) -> Result<TaskActionReceipt, Error> {
        self.unrecorded_receipt(Operation::Delete {
            target: target.to_owned(),
        })
    }

    #[cfg_attr(
        not(test),
        deprecated(note = "Use undo_last_batch for recorded reversals")
    )]
    pub fn revert_item(&self, item: &CommittedItem) -> Result<bool, Error> {
        Ok(self
            .reverse(&mut item.clone(), None, &mut Vec::new())?
            .reverted())
    }
}
