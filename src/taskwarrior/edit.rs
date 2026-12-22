//! A change to an existing task as plain values, and how it is written.
//!
//! Taskwarrior reads the arguments of `modify`, `annotate` and `denotate` before it stores them,
//! 2.6 and 3.x alike: `\t` or `U+00E9` in a text becomes the character, a pair of outer quotes is
//! dropped, `+1on1` (and `+follow-up` on 2.6) is not a tag but replaces the description, and a
//! project such as `status` or `end-to-end` is computed from the task's own fields. Nothing can be
//! escaped reliably, because the same text is read differently depending on what surrounds it.
//! `task import` stores every value as it is.
//!
//! An [`Edit`] the command line stores as given keeps using it: only the named attributes are
//! touched. Any other one is applied to the task's own exported JSON and written back with one
//! `task import`, which also runs `on-modify` hooks and leaves every attribute it does not name
//! as it was.
use chrono::{DateTime, Duration, Utc};
use serde_json::{Map, Value, json};

use super::writes::{FailedExit, WriteRun};
use super::{TaskwarriorClient, TaskwarriorError as Error};
use crate::domain::{
    Field, InputError, PatchField, TW_UTC_FORMAT, TaskPatch, TwTask, clean_task_text, parse_tw_utc,
    sanitize_tag, tw_utc,
};

/// Attributes and tags to change on an existing task, as [`TwTask`] shows them afterwards.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Edit {
    /// New values; `None` removes the attribute.
    pub fields: Vec<(Field, Option<String>)>,
    /// Tags to add (`true`) or remove.
    pub tags: Vec<(String, bool)>,
}

/// One note to add to a task or remove from it.
enum Note<'a> {
    Add(&'a str),
    Remove(&'a str),
}

impl Edit {
    /// The change a planned patch asks for.
    pub(crate) fn from_patch(patch: &TaskPatch) -> Result<Self, InputError> {
        let mut edit = Self::default();
        if let Some(description) = &patch.description {
            edit.fields
                .push((Field::Description, Some(description.clone())));
        }
        match &patch.project {
            PatchField::Unchanged => {}
            PatchField::Clear => edit.fields.push((Field::Project, None)),
            PatchField::Set(project) => edit.fields.push((Field::Project, Some(project.clone()))),
        }
        match patch.priority {
            PatchField::Unchanged => {}
            PatchField::Clear => edit.fields.push((Field::Priority, None)),
            PatchField::Set(priority) => edit
                .fields
                .push((Field::Priority, Some(priority.as_str().to_owned()))),
        }
        for (field, value) in [(Field::Due, &patch.due), (Field::Wait, &patch.wait)] {
            match value {
                PatchField::Unchanged => {}
                PatchField::Clear => edit.fields.push((field, None)),
                PatchField::Set(raw) => edit.fields.push((field, Some(stored_date(raw)?))),
            }
        }
        for (tags, add) in [(&patch.add_tags, true), (&patch.remove_tags, false)] {
            edit.tags.extend(tags.iter().map(|tag| (tag.clone(), add)));
        }
        Ok(edit)
    }

    /// Hide a task until `wait`, a planned date.
    pub(crate) fn waiting_until(wait: &str) -> Result<Self, InputError> {
        Ok(Self {
            fields: vec![(Field::Wait, Some(stored_date(wait)?))],
            tags: Vec::new(),
        })
    }

    /// Check and clean values read from undo history before they are put back on `uuid`, task
    /// number `id` when it has one. The journal is a file, so nothing in it is trusted to be a
    /// value taskvoice wrote.
    pub(crate) fn restoring(mut self, uuid: &str, id: Option<u64>) -> Result<Self, Error> {
        for (field, value) in &mut self.fields {
            if let (Field::Description, Some(text)) = (*field, &mut *value) {
                // An older value may hold control characters that make `task export` invalid
                // JSON; restore the cleaned text instead.
                if !text.contains('\0') {
                    *text = clean_task_text(text).trim().to_owned();
                }
            }
            if !is_restorable(*field, value.as_deref()) {
                return Err(Error::Conflict {
                    uuid: uuid.to_owned(),
                    id,
                    reason: format!("Cannot safely restore the recorded {} value", field.label()),
                });
            }
        }
        for (name, _) in &self.tags {
            if sanitize_tag(name).as_deref() != Some(name.as_str()) {
                return Err(InputError::InvalidFilter {
                    field: "tag",
                    raw: name.clone(),
                }
                .into());
            }
        }
        Ok(self)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.tags.is_empty()
    }

    /// What `task` shows differently from this change, by name; empty when all of it is there.
    pub(crate) fn unmet(&self, task: &TwTask) -> Vec<&'static str> {
        let mut unmet: Vec<&'static str> = self
            .fields
            .iter()
            .filter(|(field, value)| field.value(task) != *value)
            .map(|(field, _)| field.label())
            .collect();
        if self
            .tags
            .iter()
            .any(|(tag, add)| task.tags.contains(tag) != *add)
        {
            unmet.push("tags");
        }
        unmet
    }

    /// Whether `task modify` stores every value of this change as it is. A project never counts
    /// as such: any attribute name in it is computed, and users can define their own attributes.
    fn is_literal(&self) -> bool {
        self.fields.iter().all(|(field, value)| match value {
            None => true,
            Some(text) => match field {
                Field::Description => is_literal_text(text),
                Field::Project => false,
                Field::Due | Field::Wait | Field::Priority | Field::Start | Field::Status => true,
            },
        }) && self.tags.iter().all(|(tag, _)| is_literal_tag(tag))
    }

    /// `task <uuid> modify …`, for a change that [`Self::is_literal`].
    fn modify_args(&self, uuid: &str) -> Vec<String> {
        let mut args = vec![uuid.to_owned(), "modify".into()];
        let mut description = None;
        for (field, value) in &self.fields {
            let value = value.as_deref().unwrap_or_default();
            match field {
                Field::Description => description = Some(value),
                _ => args.push(format!("{}:{value}", attribute(*field))),
            }
            if *field == Field::Status && reopens(value) {
                args.push("end:".into());
            }
        }
        for (tag, add) in &self.tags {
            args.push(format!("{}{tag}", if *add { '+' } else { '-' }));
        }
        if let Some(description) = description {
            args.extend(["--".into(), description.to_owned()]);
        }
        args
    }

    /// Make this change in a task's exported JSON.
    fn apply_to(&self, task: &mut Map<String, Value>) {
        for (field, value) in &self.fields {
            match value {
                Some(value) => task.insert(attribute(*field).into(), json!(value)),
                None => task.remove(attribute(*field)),
            };
            if *field == Field::Status && value.as_deref().is_some_and(reopens) {
                task.remove("end");
            }
            // `modify wait:` also ends the waiting status that older versions store.
            if (*field, value) == (Field::Wait, &None)
                && task.get("status").is_some_and(|status| status == "waiting")
            {
                task.insert("status".into(), json!("pending"));
            }
        }
        if !self.tags.is_empty() {
            let mut tags: Vec<Value> = match task.remove("tags") {
                Some(Value::Array(tags)) => tags,
                _ => Vec::new(),
            };
            for (tag, add) in &self.tags {
                tags.retain(|have| have != tag);
                if *add {
                    tags.push(json!(tag));
                }
            }
            if !tags.is_empty() {
                task.insert("tags".into(), Value::Array(tags));
            }
        }
    }
}

impl Note<'_> {
    fn text(&self) -> &str {
        match self {
            Self::Add(text) | Self::Remove(text) => text,
        }
    }

    fn command(&self) -> &'static str {
        match self {
            Self::Add(_) => "annotate",
            Self::Remove(_) => "denotate",
        }
    }

    /// Add or remove the note in a task's exported JSON.
    fn apply_to(&self, task: &mut Map<String, Value>, now: DateTime<Utc>) {
        let mut notes: Vec<Value> = match task.remove("annotations") {
            Some(Value::Array(notes)) => notes,
            _ => Vec::new(),
        };
        match self {
            Self::Add(text) => {
                // Taskwarrior keeps one note per second, so take the next free one as it does.
                let mut at = now;
                let entry = loop {
                    let entry = at.format(TW_UTC_FORMAT).to_string();
                    if notes.iter().all(|note| note["entry"] != entry) {
                        break entry;
                    }
                    at += Duration::seconds(1);
                };
                notes.push(json!({"entry": entry, "description": text}));
            }
            Self::Remove(text) => notes.retain(|note| note["description"] != *text),
        }
        if !notes.is_empty() {
            task.insert("annotations".into(), Value::Array(notes));
        }
    }
}

/// Whether Taskwarrior stores `text` unchanged when it follows `--`. A quote at the start is
/// enough to say no: whether it is dropped depends on how the text ends.
fn is_literal_text(text: &str) -> bool {
    !text.contains('\\') && !text.contains("U+") && !text.starts_with(['"', '\''])
}

/// Whether both Taskwarrior 2.6 and 3.x read `+tag` and `-tag` as a tag.
fn is_literal_tag(tag: &str) -> bool {
    tag.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whether a project another program chose can be put back: any text without control characters.
pub(crate) fn is_restorable_project(raw: &str) -> bool {
    !raw.is_empty() && !raw.chars().any(char::is_control)
}

/// Whether undo may write `value` (`None` clears the field).
fn is_restorable(field: Field, value: Option<&str>) -> bool {
    let Some(text) = value else {
        return !matches!(field, Field::Description | Field::Status);
    };
    match field {
        Field::Status => matches!(text, "pending" | "waiting" | "deleted"),
        Field::Start | Field::Due | Field::Wait => parse_tw_utc(text).is_some(),
        Field::Priority => matches!(text, "H" | "M" | "L"),
        Field::Project => is_restorable_project(text),
        Field::Description => !text.is_empty() && !text.contains('\0'),
    }
}

/// Whether a task with this status is open. Taskwarrior 2.6 keeps the end date of a waiting task
/// that is reopened, so it is cleared by name.
fn reopens(status: &str) -> bool {
    matches!(status, "pending" | "waiting")
}

/// Taskwarrior's name for `field`.
fn attribute(field: Field) -> &'static str {
    match field {
        Field::Description => "description",
        Field::Project => "project",
        Field::Due => "due",
        Field::Wait => "wait",
        Field::Priority => "priority",
        Field::Start => "start",
        Field::Status => "status",
    }
}

fn stored_date(raw: &str) -> Result<String, InputError> {
    tw_utc(raw).ok_or_else(|| InputError::InvalidDue { raw: raw.into() })
}

impl TaskwarriorClient {
    /// Change attributes and tags of the task `uuid` in one write. `Ok(Some(_))`: `task` exited
    /// non-zero, so the caller must check the task.
    pub(crate) fn write_edit(&self, uuid: &str, edit: &Edit) -> Result<Option<FailedExit>, Error> {
        let run = if edit.is_literal() {
            self.run_write(&edit.modify_args(uuid), None)?
        } else {
            self.import_changed(uuid, |task| edit.apply_to(task))?
        };
        Ok(run.failed)
    }

    /// Add an annotation. `Ok(Some(_))`: `task` exited non-zero, so the caller must check the
    /// task for the note.
    pub(crate) fn attach_note(&self, uuid: &str, text: &str) -> Result<Option<FailedExit>, Error> {
        self.write_note(uuid, &Note::Add(text))
    }

    /// Remove an annotation. `Ok(Some(_))`: `task` exited non-zero, so the caller must check the
    /// task.
    pub(crate) fn remove_note(&self, uuid: &str, text: &str) -> Result<Option<FailedExit>, Error> {
        self.write_note(uuid, &Note::Remove(text))
    }

    fn write_note(&self, uuid: &str, note: &Note<'_>) -> Result<Option<FailedExit>, Error> {
        let run = if is_literal_text(note.text()) {
            let args = [uuid, note.command(), "--", note.text()].map(str::to_owned);
            self.run_write(&args, None)?
        } else {
            self.import_changed(uuid, |task| note.apply_to(task, Utc::now()))?
        };
        Ok(run.failed)
    }

    /// Export the task `uuid`, `change` its JSON, and import it again.
    fn import_changed(
        &self,
        uuid: &str,
        change: impl FnOnce(&mut Map<String, Value>),
    ) -> Result<WriteRun, Error> {
        let rows: Vec<Map<String, Value>> = self.export_task(uuid)?;
        let Some(mut task) = rows.into_iter().find(|task| {
            task.get("uuid")
                .and_then(Value::as_str)
                .is_some_and(|found| found.eq_ignore_ascii_case(uuid))
        }) else {
            return Err(Error::CommandFailed {
                code: Some(1),
                stderr: format!("task `{uuid}` not found"),
            });
        };
        change(&mut task);
        // Computed by Taskwarrior; without `modified` it records the time of this change.
        for computed in ["id", "urgency", "modified"] {
            task.remove(computed);
        }
        let mut args = self.without_defaults()?;
        // Only this task, never the other instances of a recurring one.
        args.push("rc.recurrence.confirmation=no".into());
        args.push("import".into());
        let input = Value::Array(vec![Value::Object(task)]).to_string();
        self.run_write(&args, Some(input.into_bytes()))
    }

    /// Overrides that switch off every default value the user has configured. An import gives
    /// them to each attribute the task lacks, so it would fill in a project or due date that was
    /// cleared, or an attribute this change has nothing to do with.
    ///
    /// Taskwarrior takes an override whose name has another character than these (a user-defined
    /// `issue-ref`) for a file to import, so such a default stays on. It only matters for a task
    /// that was added before the default was configured.
    fn without_defaults(&self) -> Result<Vec<String>, Error> {
        Ok(self
            .run_read_query("_show")?
            .lines()
            .filter_map(|line| line.split_once('='))
            .filter(|(key, value)| {
                let overridable = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_');
                !value.is_empty()
                    && key.chars().all(overridable)
                    && (key.starts_with("default.")
                        || (key.starts_with("uda.") && key.ends_with(".default")))
            })
            .map(|(key, _)| format!("rc.{key}="))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_values_are_given_to_modify_and_others_are_not() {
        for text in [
            "Rerun it",
            "say \"hi\" now",
            "-- x",
            "+tag",
            "due:x",
            "it's u+1",
        ] {
            assert!(is_literal_text(text), "{text}");
        }
        for text in [r"C:\temp", "\"all\"", "'tis", "\"", "U+00E9"] {
            assert!(!is_literal_text(text), "{text}");
        }
        for tag in ["gpu", "x1", "_x", "a_b"] {
            assert!(is_literal_tag(tag), "{tag}");
        }
        for tag in ["1on1", "follow-up", "été", "2026", ""] {
            assert!(!is_literal_tag(tag), "{tag}");
        }
        let set = |field, value: &str| Edit {
            fields: vec![(field, Some(value.to_owned()))],
            tags: vec![("gpu".into(), true)],
        };
        assert!(set(Field::Priority, "H").is_literal());
        assert!(!set(Field::Project, "paper").is_literal());
        let clear = Edit {
            fields: vec![(Field::Project, None)],
            tags: Vec::new(),
        };
        assert!(clear.is_literal());
        assert_eq!(clear.modify_args("u"), ["u", "modify", "project:"]);
    }

    #[test]
    fn a_new_note_takes_the_next_free_second() {
        let now = parse_tw_utc("20261222T150000Z").unwrap();
        let mut task = Map::new();
        for text in ["one", "two", "three"] {
            Note::Add(text).apply_to(&mut task, now);
        }
        Note::Remove("two").apply_to(&mut task, now);
        assert_eq!(
            task["annotations"],
            json!([
                {"entry": "20261222T150000Z", "description": "one"},
                {"entry": "20261222T150002Z", "description": "three"},
            ])
        );
        Note::Remove("one").apply_to(&mut task, now);
        Note::Remove("three").apply_to(&mut task, now);
        assert!(task.get("annotations").is_none(), "{task:?}");
    }

    #[test]
    fn clearing_wait_ends_a_stored_waiting_status() {
        let mut task = Map::new();
        task.insert("status".into(), json!("waiting"));
        task.insert("wait".into(), json!("20270101T000000Z"));
        Edit {
            fields: vec![(Field::Wait, None)],
            tags: Vec::new(),
        }
        .apply_to(&mut task);
        assert_eq!(Value::Object(task), json!({"status": "pending"}));
    }
}
