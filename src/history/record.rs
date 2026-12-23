//! One recorded mutation path for captures, direct actions and MCP.
//! The lock covers identity checks through journal persistence. Nothing after
//! an acknowledged primary write may turn that write into retryable work.
use chrono::Utc;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use uuid::Uuid;

use super::effects::WriteVerdict;
use super::{
    AnnotationOutcome, CommittedItem, CreationSnapshot, PriorTaskState, UndoBatch, UndoEffect,
    UndoStep, effects, journal, plan::plan_direct,
};
use crate::domain::{
    CommitOptions, CommittedKind, DirectChange, Field, InputError, Operation, PatchField, Priority,
    StructuredItem, TwTask, tw_timestamp_to_local_iso, tw_utc,
};
use crate::planning::plan_batch;
use crate::taskwarrior::{
    ExportedTask, FailedExit, TaskwarriorClient, TaskwarriorError as Error, UnavailableTarget,
    project_matches_scope,
};

/// Where a recorded direct change is written: its commit options, the state folder that holds
/// undo history, the source label `undo` shows (`today done`), and the project its target must
/// still belong to (`None` for any).
#[derive(Debug, Clone, Copy)]
pub(crate) struct RecordedChange<'a> {
    pub opts: &'a CommitOptions,
    pub state_dir: &'a Path,
    pub source: &'a str,
    pub scope: Option<&'a str>,
}

/// Reads a task back right after taskvoice wrote it: its UUID in, the task as it is now out
/// (`None` when Taskwarrior no longer lists it).
pub(crate) type ReadBack<'a> = dyn FnMut(&str) -> Result<Option<TwTask>, Error> + 'a;

/// Pause before reading a task back a second time after a failed read.
const READ_BACK_PAUSE: std::time::Duration = std::time::Duration::from_millis(100);

fn check_before_write() -> Result<(), Error> {
    if crate::shutdown::termination_requested() {
        return Err(Error::Cancelled);
    }
    Ok(())
}

impl TaskwarriorClient {
    pub fn commit_batch(
        &self,
        items: &[StructuredItem],
        opts: &CommitOptions,
        state_dir: &Path,
    ) -> Result<UndoBatch, Error> {
        self.commit_batch_with_source(items, opts, state_dir, None)
    }

    pub fn commit_batch_with_source(
        &self,
        items: &[StructuredItem],
        opts: &CommitOptions,
        state_dir: &Path,
        source: Option<&str>,
    ) -> Result<UndoBatch, Error> {
        self.commit_batch_scoped(items, opts, state_dir, source, None)
    }

    /// When a capture was resolved against a repository, check its targets still
    /// belong to that project or a subproject. Explicit global queries pass None.
    pub fn commit_batch_scoped(
        &self,
        items: &[StructuredItem],
        opts: &CommitOptions,
        state_dir: &Path,
        source: Option<&str>,
        expected_project: Option<&str>,
    ) -> Result<UndoBatch, Error> {
        let mut plan = plan_batch(items, opts)?;
        let _lock = journal::acquire_history_lock(state_dir)?;
        let mut first = self.pin_targets(&mut plan.operations, expected_project)?;
        for (item, op) in plan.items.iter_mut().zip(&plan.operations) {
            item.target = op.target().map(str::to_owned);
        }
        // The lock and target exports can take time after confirmation.
        // Once the first write starts, finish recording its actual outcome.
        check_before_write()?;
        let mut committed = Vec::new();
        let mut expected_notes: Vec<Option<Vec<String>>> = Vec::new();
        // Track tasks intentionally moved to a new project earlier in this same batch so
        // follow-up items on the same UUID verify the updated project instead of failing scope.
        let mut moved_projects: HashMap<String, Option<String>> = HashMap::new();
        for (index, operation) in plan.operations.iter().enumerate() {
            let read_back = &mut |uuid: &str| self.read_back(uuid);
            let result = if index == 0 {
                self.write_item(operation, first.take(), read_back)
            } else {
                // Earlier writes may have changed this same task or its working ID.
                self.prior_with_moves(operation, expected_project, &moved_projects)
                    .and_then(|task| self.write_item(operation, task, read_back))
            };
            match result {
                Ok((item, pending_notes)) => {
                    if let Operation::Update { target, patch, .. } = operation
                        && patch.project.changed()
                    {
                        let next_project = match &patch.project {
                            PatchField::Set(name) => Some(name.clone()),
                            PatchField::Clear => None,
                            PatchField::Unchanged => unreachable!(),
                        };
                        moved_projects.insert(target.to_ascii_lowercase(), next_project);
                    }
                    committed.push(item);
                    expected_notes.push(pending_notes);
                }
                Err(error) => {
                    let (batch, history_warning) =
                        self.record(committed, &expected_notes, &plan.options, state_dir, source);
                    let committed_batch = (!batch.items.is_empty()).then(|| Box::new(batch));
                    return Err(match error {
                        Error::UnknownWrite { reason } => Error::MutationUnknown {
                            committed_batch,
                            history_warning,
                            reason,
                            uncertain: Box::new(plan.items[index].clone()),
                            remaining: plan.items[index + 1..].to_vec(),
                        },
                        error => match committed_batch {
                            Some(committed_batch) => Error::PartialBatch {
                                committed_batch,
                                history_warning,
                                reason: error.to_string(),
                                remaining: plan.items[index..].to_vec(),
                            },
                            None => error,
                        },
                    });
                }
            }
        }
        Ok(self
            .record(committed, &expected_notes, &plan.options, state_dir, source)
            .0)
    }

    pub fn apply_recorded_change(
        &self,
        target: &str,
        change: &DirectChange,
        opts: &CommitOptions,
        state_dir: &Path,
        source: &str,
    ) -> Result<UndoBatch, Error> {
        self.apply_recorded_change_scoped(target, change, opts, state_dir, source, None)
    }

    /// Check direct actions against the same project boundary as a captured change.
    pub fn apply_recorded_change_scoped(
        &self,
        target: &str,
        change: &DirectChange,
        opts: &CommitOptions,
        state_dir: &Path,
        source: &str,
        expected_project: Option<&str>,
    ) -> Result<UndoBatch, Error> {
        let record = RecordedChange {
            opts,
            state_dir,
            source,
            scope: expected_project,
        };
        self.apply_recorded_change_reading(target, change, record, &mut |uuid| self.read_back(uuid))
    }

    /// [`Self::apply_recorded_change_scoped`], reading the changed task back with `read_back`
    /// (its UUID in, the task as it is now out) instead of on its own. A screen that reloads its
    /// list after every change reads both with one `task export`, still under the history lock
    /// and right after the write, so undo records the same effects. Where `read_back` fails,
    /// the change is recorded without undo, as when the plain read fails.
    pub(crate) fn apply_recorded_change_reading(
        &self,
        target: &str,
        change: &DirectChange,
        record: RecordedChange<'_>,
        read_back: &mut ReadBack<'_>,
    ) -> Result<UndoBatch, Error> {
        let RecordedChange {
            opts,
            state_dir,
            source,
            scope,
        } = record;
        let mut op = plan_direct(target, change, opts)?;
        let _lock = journal::acquire_history_lock(state_dir)?;
        let prior = self.pin_targets(std::slice::from_mut(&mut op), scope)?;
        check_before_write()?;
        let (item, pending_notes) = self.write_item(&op, prior, read_back)?;
        Ok(self
            .record(vec![item], &[pending_notes], opts, state_dir, Some(source))
            .0)
    }

    fn prior(&self, op: &Operation, scope: Option<&str>) -> Result<Option<TwTask>, Error> {
        let Some(target) = op.target() else {
            return Ok(None);
        };
        Self::checked_prior(target, self.fetch_task(target)?, scope, None).map(Some)
    }

    fn prior_with_moves(
        &self,
        op: &Operation,
        scope: Option<&str>,
        moved_projects: &HashMap<String, Option<String>>,
    ) -> Result<Option<TwTask>, Error> {
        let Some(target) = op.target() else {
            return Ok(None);
        };
        let moved = moved_projects.get(&target.to_ascii_lowercase());
        Self::checked_prior(target, self.fetch_task(target)?, scope, moved).map(Some)
    }

    fn checked_prior(
        target: &str,
        task: Option<TwTask>,
        scope: Option<&str>,
        moved_project: Option<&Option<String>>,
    ) -> Result<TwTask, Error> {
        let unavailable = |reason| Error::TargetUnavailable {
            target: target.to_owned(),
            reason,
        };
        let task = task.ok_or_else(|| unavailable(UnavailableTarget::Missing))?;
        if Uuid::parse_str(&task.uuid).is_err() {
            return Err(InputError::InvalidIdentifier { raw: task.uuid }.into());
        }
        let scope_ok = match moved_project {
            Some(expected) => task.project == *expected,
            None => scope.is_none_or(|scope| project_matches_scope(task.project.as_deref(), scope)),
        };
        if !matches!(task.status.as_str(), "pending" | "waiting") {
            return Err(unavailable(UnavailableTarget::Closed {
                status: task.status,
                title: task.description,
            }));
        }
        if !scope_ok {
            return Err(unavailable(UnavailableTarget::OutsideProject {
                project: task.project,
                expected: match moved_project {
                    Some(expected) => expected.clone(),
                    None => scope.map(str::to_owned),
                },
            }));
        }
        Ok(task)
    }

    /// Validate the complete plan before the first write. Only this initial
    /// snapshot is shared. Later writes still re-read their pinned task.
    fn pin_targets(
        &self,
        ops: &mut [Operation],
        scope: Option<&str>,
    ) -> Result<Option<TwTask>, Error> {
        // Planning canonicalizes UUIDs. Working IDs must be resolved separately.
        let mut uuids: Vec<_> = ops
            .iter()
            .filter_map(Operation::target)
            .filter(|target| Uuid::parse_str(target).is_ok())
            .map(str::to_owned)
            .collect();
        let snapshot = if uuids.len() > 1 {
            uuids.sort_unstable();
            uuids.dedup();
            Some(self.fetch_by_uuids(&uuids)?)
        } else {
            None
        };
        let mut first = None;
        let mut closed = HashSet::new();
        for (i, operation) in ops.iter_mut().enumerate() {
            let prior = match (operation.target(), &snapshot) {
                (Some(target), Some(rows)) if Uuid::parse_str(target).is_ok() => {
                    let task = rows
                        .get(&target.to_ascii_lowercase())
                        .map(|row| row.task.clone());
                    Some(Self::checked_prior(target, task, scope, None)?)
                }
                _ => self.prior(operation, scope)?,
            };
            if let Some(task) = prior {
                if closed.contains(&task.uuid) {
                    return Err(Error::TargetUnavailable {
                        target: operation.target().unwrap_or(&task.uuid).to_owned(),
                        reason: UnavailableTarget::ClosedEarlierInBatch,
                    });
                }
                if matches!(
                    operation,
                    Operation::Complete { .. } | Operation::Delete { .. }
                ) {
                    closed.insert(task.uuid.clone());
                }
                operation.pin(task.uuid.clone());
                if i == 0 {
                    first = Some(task);
                }
            }
        }
        Ok(first)
    }

    /// Read a task back after writing it, once more after a short pause if the first read
    /// fails: a lookup right after a write (a busy database, a slow hook) can fail transiently.
    pub(crate) fn read_back(&self, key: &str) -> Result<Option<TwTask>, Error> {
        self.fetch_task(key).or_else(|_| {
            std::thread::sleep(READ_BACK_PAUSE);
            self.fetch_task(key)
        })
    }

    /// The task a failed write targeted (`key`), read again so the write can be judged.
    pub(super) fn read_back_after(&self, key: &str, failed: &FailedExit) -> Result<TwTask, Error> {
        match self.read_back(key) {
            Ok(Some(task)) => Ok(task),
            Ok(None) => Err(failed.uncertain("the task could not be found afterwards")),
            Err(err) => Err(failed.uncertain(&format!(
                "the task could not be read back afterwards ({err})"
            ))),
        }
    }

    /// Decide a primary write whose `task` process exited non-zero, from the task itself:
    /// `Ok` with the warning to show (and the task read back, for a targeted write) when the
    /// change is there, `CommandFailed` when it is not, `UnknownWrite` when that is unclear.
    fn confirm_failed_write(
        &self,
        op: &Operation,
        prior: Option<&TwTask>,
        uuid: Option<&str>,
        failed: &FailedExit,
    ) -> Result<(String, Option<TwTask>), Error> {
        let Some(prior) = prior else {
            // A creation: Taskwarrior listed the new task as added before it failed.
            let uuid =
                uuid.ok_or_else(|| failed.uncertain("the new task could not be identified"))?;
            let task = self.read_back_after(uuid, failed)?;
            return Ok((failed.saved_warning(), Some(task)));
        };
        let after = self.read_back_after(&prior.uuid, failed)?;
        let warning = match effects::verify_write(op, prior, &after) {
            WriteVerdict::Applied => failed.saved_warning(),
            WriteVerdict::AlreadyInPlace => failed.unchanged_warning(),
            WriteVerdict::NotApplied => return Err(failed.rejected()),
            WriteVerdict::Unknown(why) => return Err(failed.uncertain(why)),
        };
        Ok((warning, Some(after)))
    }

    fn write_item(
        &self,
        op: &Operation,
        prior: Option<TwTask>,
        read_back: &mut ReadBack<'_>,
    ) -> Result<(CommittedItem, Option<Vec<String>>), Error> {
        let receipt = self.apply_operation(op)?;
        // A non-zero exit is not a rejection until the task says so: Taskwarrior also exits
        // non-zero when a hook fails after the change was saved.
        let (exit_warning, mut checked_after) = match &receipt.failed {
            Some(failed) => {
                let (warning, after) =
                    self.confirm_failed_write(op, prior.as_ref(), receipt.uuid.as_deref(), failed)?;
                (Some(warning), after)
            }
            None => (None, None),
        };
        let command = receipt.command;
        let mut item = CommittedItem {
            kind: op.kind(),
            // A new task's number comes from the read after the batch (`finalize_creations`).
            id: prior.as_ref().and_then(|task| task.id).filter(|id| *id > 0),
            uuid: receipt.uuid,
            description: match op {
                Operation::Create { task, .. } | Operation::Log(task) => task.description.clone(),
                _ => prior
                    .as_ref()
                    .map(|t| t.description.clone())
                    .unwrap_or_default(),
            },
            project: if matches!(op, Operation::Delete { .. }) {
                prior.as_ref().and_then(|t| t.project.clone())
            } else {
                command.project
            },
            due: command.due,
            wait: command.wait,
            priority: command.priority,
            tags: command.tags,
            annotation: match op {
                Operation::Annotate { note, .. } => Some(note.clone()),
                _ => None,
            },
            warning: None,
            prior_state: prior.as_ref().map(PriorTaskState::from),
            undo: Some(Box::new(UndoEffect {
                recorded: true,
                steps: Vec::new(),
                follow_up_notes: Vec::new(),
            })),
        };
        if let Some(warning) = exit_warning {
            item.warn(&warning);
        }
        let Some(uuid) = item.uuid.clone() else {
            item.undo.as_mut().unwrap().follow_up_notes =
                vec![AnnotationOutcome::MissingUuid; op.follow_up_notes().len()];
            item.unavailable(
                "Taskwarrior did not report a UUID. Undo and follow-up annotations are unavailable",
            );
            return Ok((item, None));
        };
        if prior.is_none() {
            // A creation: its notes were imported with it. If the task was already read back on a
            // non-zero exit, verify the notes now; on a clean exit, defer until `finalize_creations`
            // reads the stored task back so `on-add` hook drops/rewrites are also caught.
            if let Some(after) = checked_after.as_ref() {
                self.record_imported_notes(op.follow_up_notes(), &mut item, Some(after));
                return Ok((item, None));
            }
            let notes = op.follow_up_notes().to_vec();
            return Ok((item, (!notes.is_empty()).then_some(notes)));
        }
        let mut unknown_follow_up_notes = Vec::new();
        // Notes whose `task` exited non-zero: decided below from the task read back.
        let mut unconfirmed_notes = Vec::new();
        for (position, note) in op.follow_up_notes().iter().enumerate() {
            let outcome = match self.attach_note(&uuid, note) {
                Ok(None) => {
                    item.annotation.get_or_insert_with(|| note.clone());
                    AnnotationOutcome::Applied
                }
                Ok(Some(failed)) => {
                    unconfirmed_notes.push((position, note.as_str(), failed));
                    AnnotationOutcome::Unknown
                }
                Err(Error::UnknownWrite { .. }) => {
                    unknown_follow_up_notes.push(note.as_str());
                    item.warn(
                        "Change applied. Check whether Taskwarrior saved the additional annotation",
                    );
                    AnnotationOutcome::Unknown
                }
                Err(_) => {
                    item.warn(
                        "Change applied but Taskwarrior could not save an additional annotation",
                    );
                    AnnotationOutcome::Rejected
                }
            };
            item.undo.as_mut().unwrap().follow_up_notes.push(outcome);
        }
        if !op.follow_up_notes().is_empty() {
            // The notes changed the task since it was last read.
            checked_after = None;
        }
        let after = match checked_after {
            Some(after) => Some(after),
            None if prior.is_some() || !unconfirmed_notes.is_empty() => {
                read_back(&uuid).ok().flatten()
            }
            None => None,
        };
        for (position, note, failed) in unconfirmed_notes {
            let before = prior.as_ref().map_or(&[][..], |task| &task.annotations);
            let verdict = match &after {
                // A new task: nobody else has had the chance to annotate it.
                Some(after) if prior.is_none() => {
                    if after.annotations.iter().any(|a| a.description == note) {
                        WriteVerdict::Applied
                    } else {
                        WriteVerdict::NotApplied
                    }
                }
                Some(after) => effects::verify_note(before, &after.annotations, note),
                None => WriteVerdict::Unknown("the task could not be read back"),
            };
            let outcome = match verdict {
                WriteVerdict::Applied | WriteVerdict::AlreadyInPlace => {
                    item.annotation.get_or_insert_with(|| note.to_owned());
                    item.warn(&failed.saved_warning());
                    AnnotationOutcome::Applied
                }
                WriteVerdict::NotApplied => {
                    item.warn(&format!(
                        "Change applied but Taskwarrior could not save an additional annotation ({})",
                        failed.summary()
                    ));
                    AnnotationOutcome::Rejected
                }
                WriteVerdict::Unknown(_) => {
                    unknown_follow_up_notes.push(note);
                    item.warn(&format!(
                        "Change applied. Check whether Taskwarrior saved the additional annotation ({})",
                        failed.summary()
                    ));
                    AnnotationOutcome::Unknown
                }
            };
            item.undo.as_mut().unwrap().follow_up_notes[position] = outcome;
        }
        if let Some(prior) = prior {
            if let Some(after) = after {
                item.description.clone_from(&after.description);
                let mut steps = effects::changes(op, &prior, &after, item.annotation.as_deref());
                let had_unavailable = steps.contains(&UndoStep::Unavailable);
                for note_text in unknown_follow_up_notes {
                    match effects::find_added_annotation(&prior, &after, note_text) {
                        Some(note) => steps.push(UndoStep::Annotation { note }),
                        None => steps.push(UndoStep::Unavailable),
                    }
                }
                if had_unavailable {
                    item.warn("Could not uniquely identify all recorded changes for undo");
                }
                item.undo.as_mut().unwrap().steps = steps;
                let differing = effects::not_as_requested(op, &prior, &after);
                if !differing.is_empty() {
                    item.warn(&effects::stored_otherwise(&differing));
                }
            } else {
                item.unavailable("Could not verify the resulting task. Undo is unavailable");
            }
        }
        Ok((item, None))
    }

    /// The outcome of the notes imported with a new task, checked against the task read back
    /// (`after`), since an `on-add` hook may have dropped or rewritten them.
    fn record_imported_notes(
        &self,
        notes: &[String],
        item: &mut CommittedItem,
        after: Option<&TwTask>,
    ) {
        for note in notes {
            let outcome = match after {
                Some(after) => {
                    if after
                        .annotations
                        .iter()
                        .any(|annotation| annotation.description == *note)
                    {
                        item.annotation.get_or_insert_with(|| note.clone());
                        AnnotationOutcome::Applied
                    } else {
                        item.warn(
                            "Change applied but Taskwarrior did not keep an additional annotation",
                        );
                        AnnotationOutcome::Rejected
                    }
                }
                None => AnnotationOutcome::Unknown,
            };
            item.undo.as_mut().unwrap().follow_up_notes.push(outcome);
        }
    }

    /// Resolve working IDs and snapshot new tasks together, including on partial failures.
    ///
    /// When the batch closed a task, Taskwarrior renumbers the open ones at its next report, so
    /// the IDs shown in the receipt for new tasks and for changed tasks that stay open are read
    /// after letting it collect garbage once ([`TaskwarriorClient::fetch_by_uuids_settled`]).
    /// A closed task keeps the number it had when it was named.
    fn finalize_creations(
        &self,
        items: &mut [CommittedItem],
        expected_notes: &[Option<Vec<String>>],
    ) {
        let is_create = |item: &CommittedItem| {
            matches!(item.kind, CommittedKind::Todo | CommittedKind::Finding)
        };
        let closes =
            |kind: CommittedKind| matches!(kind, CommittedKind::Complete | CommittedKind::Delete);
        let settle = items.iter().any(|item| closes(item.kind));
        let renumbered: Vec<String> = if settle {
            items
                .iter()
                .filter(|item| {
                    !closes(item.kind)
                        && !matches!(item.kind, CommittedKind::Todo | CommittedKind::Finding)
                })
                .filter_map(|item| item.uuid.clone())
                .collect()
        } else {
            Vec::new()
        };
        let mut uuids: Vec<_> = items
            .iter()
            .filter(|i| is_create(i))
            .filter_map(|i| i.uuid.clone())
            .collect();
        uuids.extend(renumbered.iter().cloned());
        if uuids.is_empty() {
            return;
        }
        uuids.sort_unstable();
        uuids.dedup();
        let read = |uuids: &[String]| {
            if settle {
                self.fetch_by_uuids_settled(uuids)
            } else {
                self.fetch_by_uuids(uuids)
            }
        };
        let rows = read(&uuids).or_else(|_| {
            std::thread::sleep(READ_BACK_PAUSE);
            read(&uuids)
        });
        let rows: HashMap<String, ExportedTask> = match rows {
            Ok(rows) => rows,
            Err(err) => {
                // Not the same as a missing task: the task is probably there, but unverified.
                let message = format!(
                    "Could not verify the created task: reading it back from Taskwarrior failed twice ({}). Undo is unavailable",
                    crate::domain::clean_task_text(&err.to_string())
                );
                for item in items.iter_mut().filter(|i| is_create(i)) {
                    if item.uuid.is_some() {
                        item.unavailable(&message);
                    }
                }
                return;
            }
        };
        for item in items
            .iter_mut()
            .filter(|item| item.uuid.as_ref().is_some_and(|u| renumbered.contains(u)))
        {
            let uuid = item
                .uuid
                .as_deref()
                .unwrap_or_default()
                .to_ascii_lowercase();
            // A task closed later in the batch keeps the number it had.
            if let Some(id) = rows
                .get(&uuid)
                .and_then(|row| row.task.id)
                .filter(|id| *id > 0)
            {
                item.id = Some(id);
            }
        }
        for (index, item) in items.iter_mut().enumerate() {
            if !is_create(item) {
                continue;
            }
            let pending = expected_notes.get(index).and_then(|notes| notes.as_deref());
            let Some(uuid) = &item.uuid else { continue };
            if let Some(row) = rows.get(&uuid.to_ascii_lowercase()) {
                let task = &row.task;
                item.id = task.id.filter(|id| *id > 0).or(item.id);
                item.show_stored(task);
                if let Some(notes) = pending {
                    self.record_imported_notes(notes, item, Some(task));
                }
                if row.has_extra_fields() {
                    item.unavailable("Created task has additional native attributes. Automatic deletion is unavailable");
                    continue;
                }
                item.undo.as_mut().unwrap().steps.push(UndoStep::Created {
                    task: Box::new(CreationSnapshot::from(task)),
                });
            } else {
                if let Some(notes) = pending {
                    self.record_imported_notes(notes, item, None);
                }
                item.unavailable(
                    "Could not verify the created task: Taskwarrior did not list it afterwards. Undo is unavailable",
                );
            }
        }
    }

    fn record(
        &self,
        mut items: Vec<CommittedItem>,
        expected_notes: &[Option<Vec<String>>],
        opts: &CommitOptions,
        state_dir: &Path,
        source: Option<&str>,
    ) -> (UndoBatch, Option<String>) {
        self.finalize_creations(&mut items, expected_notes);
        let mut batch = UndoBatch {
            batch_id: Uuid::new_v4().to_string(),
            timestamp: Utc::now(),
            source: source.map(str::to_owned),
            project: opts.default_project.clone(),
            finding_tag: opts.finding_tag.clone(),
            items,
        };
        let mut warning = None;
        if !batch.items.is_empty()
            && let Err(error) = journal::append_unlocked(state_dir, &batch)
        {
            for item in &mut batch.items {
                item.undo.as_mut().unwrap().recorded = false;
            }
            let message = format!(
                "Saved in Taskwarrior, but it cannot be undone: the undo history could not be written ({error})"
            );
            batch.items[0].warn(&message);
            warning = Some(message);
        }
        (batch, warning)
    }
}

impl CommittedItem {
    fn warn(&mut self, message: &str) {
        let warning = self.warning.get_or_insert_with(String::new);
        if warning.contains(message) {
            return;
        }
        if !warning.is_empty() {
            warning.push_str(". ");
        }
        warning.push_str(message);
    }

    /// Show a new task as it was stored. A value that was requested and is another one now also
    /// gets a warning; one Taskwarrior's defaults or a hook added to an empty field does not.
    fn show_stored(&mut self, task: &TwTask) {
        let mut differing = Vec::new();
        if self.description != task.description {
            differing.push(Field::Description.label());
            self.description.clone_from(&task.description);
        }
        if self.project != task.project {
            if self.project.is_some() {
                differing.push(Field::Project.label());
            }
            self.project.clone_from(&task.project);
        }
        for (field, shown, stored) in [
            (Field::Due, &mut self.due, &task.due),
            (Field::Wait, &mut self.wait, &task.wait),
        ] {
            if shown.as_deref().and_then(tw_utc) != *stored {
                if shown.is_some() {
                    differing.push(field.label());
                }
                *shown = stored.as_deref().map(tw_timestamp_to_local_iso);
            }
        }
        let priority = task.priority.as_deref();
        if self.priority.map(|p| p.as_str()) != priority {
            if self.priority.is_some() {
                differing.push(Field::Priority.label());
            }
            self.priority = priority.and_then(Priority::parse_loose);
        }
        if self.tags.iter().any(|tag| !task.tags.contains(tag)) {
            differing.push("tags");
            self.tags.clone_from(&task.tags);
        }
        if !differing.is_empty() {
            self.warn(&effects::stored_otherwise(&differing));
        }
    }

    fn unavailable(&mut self, warning: &str) {
        self.warn(warning);
        self.undo
            .as_mut()
            .unwrap()
            .steps
            .push(UndoStep::Unavailable);
    }
}

impl TaskwarriorClient {
    /// For compatibility with callers supplying their own journal.
    #[cfg(test)]
    pub(super) fn unrecorded(&self, mut operation: Operation) -> Result<CommittedItem, Error> {
        let prior = self.pin_targets(std::slice::from_mut(&mut operation), None)?;
        let (mut result, pending) =
            self.write_item(&operation, prior, &mut |uuid| self.read_back(uuid))?;
        self.finalize_creations(std::slice::from_mut(&mut result), &[pending]);
        result.undo.as_mut().unwrap().recorded = false;
        Ok(result)
    }
}
