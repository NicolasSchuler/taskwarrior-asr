//! Unrecorded writes for unit tests, which seed a disposable store through them without
//! polluting its undo history. Every first-party workflow uses the locked, recorded entry points.
use super::{CommittedItem, plan};
use crate::domain::{
    CommitOptions, Operation, StructuredItem, TaskUpdate, validate_task_identifier,
};
use crate::planning::plan_batch;
use crate::taskwarrior::{TaskActionReceipt, TaskwarriorClient, TaskwarriorError as Error};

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
    pub(crate) fn commit_item(
        &self,
        item: &StructuredItem,
        opts: &CommitOptions,
    ) -> Result<CommittedItem, Error> {
        let mut plan = plan_batch(std::slice::from_ref(item), opts)?;
        self.unrecorded(plan.operations.remove(0))
    }

    pub(crate) fn update_task(
        &self,
        target: &str,
        update: &TaskUpdate,
        default: &str,
    ) -> Result<String, Error> {
        Ok(self.update_task_receipt(target, update, default)?.uuid)
    }

    pub(crate) fn update_task_receipt(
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

    pub(crate) fn start_task(&self, target: &str) -> Result<TaskActionReceipt, Error> {
        self.unrecorded_receipt(Operation::Start {
            target: target.to_owned(),
        })
    }

    pub(crate) fn stop_task(&self, target: &str) -> Result<TaskActionReceipt, Error> {
        self.unrecorded_receipt(Operation::Stop {
            target: target.to_owned(),
        })
    }

    pub(crate) fn delete_task(&self, target: &str) -> Result<TaskActionReceipt, Error> {
        self.unrecorded_receipt(Operation::Delete {
            target: target.to_owned(),
        })
    }
}
