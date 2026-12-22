//! A new task or finding written together with its notes in one `task import`.
//!
//! `task add` (or `log`) followed by one `task annotate` per note costs a process each, and a
//! change by UUID is Taskwarrior 3's most expensive write: on a store with 5,000 tasks an
//! import of a finding with two notes took about 31 ms against about 230 ms for `log` plus two
//! `annotate`. The UUID is chosen here, so a `task` that exits non-zero leaves no doubt about
//! which task to read back: one that is not there was not created.
//!
//! The JSON holds what `add` or `log` would store: a pending task, or for a finding a completed
//! one with `end`; the project, or none (`rc.default.project=` keeps Taskwarrior's default
//! project out, as `project:` does for `add`); tags; due, wait and priority, with local times
//! converted to UTC here as Taskwarrior would; and the notes, one second apart so they keep
//! their order. Taskwarrior 2.6 and 3.x still apply their other defaults (`default.due`, UDA
//! defaults) and run `on-add` hooks for an import, which reads the JSON from standard input.
use chrono::{DateTime, Duration, Local, NaiveDateTime, TimeZone, Utc};
use serde_json::{Map, Value, json};

use crate::domain::{Creation, InputError, Operation, TW_UTC_FORMAT, parse_tw_utc};

/// One new task, ready for `task import`.
pub(crate) struct ImportedCreation {
    /// The UUID the task is created with.
    pub uuid: String,
    task: Value,
}

impl ImportedCreation {
    /// The import for a `Create` or `Log` operation, created at `now`.
    pub(crate) fn new(operation: &Operation, now: DateTime<Utc>) -> Result<Self, InputError> {
        let uuid = uuid::Uuid::new_v4().to_string();
        let entry = now.format(TW_UTC_FORMAT).to_string();
        let (creation, status) = match operation {
            Operation::Create { task, .. } => (task, "pending"),
            Operation::Log(task) => (task, "completed"),
            _ => unreachable!("only creations are imported"),
        };
        let mut task = Map::new();
        task.insert("uuid".into(), json!(uuid));
        task.insert("status".into(), json!(status));
        task.insert("entry".into(), json!(entry));
        if status == "completed" {
            task.insert("end".into(), json!(entry));
        }
        task.insert("description".into(), json!(creation.description));
        insert_fields(&mut task, creation, now);
        if let Operation::Create {
            due,
            wait,
            priority,
            ..
        } = operation
        {
            if let Some(due) = due {
                task.insert("due".into(), json!(import_date(due)?));
            }
            if let Some(wait) = wait {
                task.insert("wait".into(), json!(import_date(wait)?));
            }
            if let Some(priority) = priority {
                task.insert("priority".into(), json!(priority.as_str()));
            }
        }
        Ok(Self {
            uuid,
            task: Value::Object(task),
        })
    }

    /// Arguments after the fixed overrides: no default project, then `import` from stdin.
    pub(crate) fn args(&self) -> Vec<String> {
        vec!["rc.default.project=".into(), "import".into()]
    }

    /// The JSON array `task import` reads.
    pub(crate) fn input(&self) -> String {
        Value::Array(vec![self.task.clone()]).to_string()
    }

    /// Whether `task import`'s output lists this task as added (` add <uuid> <description>`),
    /// which Taskwarrior 2.6 and 3.x print even with `rc.verbose=nothing`.
    pub(crate) fn listed_in(&self, stdout: &str) -> bool {
        stdout.lines().any(|line| {
            let mut words = line.split_whitespace();
            words.next() == Some("add") && words.next() == Some(self.uuid.as_str())
        })
    }
}

fn insert_fields(task: &mut Map<String, Value>, creation: &Creation, now: DateTime<Utc>) {
    if let Some(project) = &creation.project {
        task.insert("project".into(), json!(project));
    }
    if !creation.tags.is_empty() {
        task.insert("tags".into(), json!(creation.tags));
    }
    if !creation.annotations.is_empty() {
        let notes: Vec<Value> = creation
            .annotations
            .iter()
            .zip(0i64..)
            .map(|(text, offset)| {
                json!({
                    "entry": (now + Duration::seconds(offset)).format(TW_UTC_FORMAT).to_string(),
                    "description": text,
                })
            })
            .collect();
        task.insert("annotations".into(), Value::Array(notes));
    }
}

/// A planned due or wait date as Taskwarrior stores it: local `YYYY-MM-DDTHH:MM:SS` (what
/// `due:` would read in the local time zone), UTC `YYYY-MM-DDTHH:MM:SSZ`, or already compact.
fn import_date(raw: &str) -> Result<String, InputError> {
    let utc = parse_tw_utc(raw).or_else(|| match raw.strip_suffix('Z') {
        Some(utc) => NaiveDateTime::parse_from_str(utc, "%Y-%m-%dT%H:%M:%S")
            .ok()
            .map(|naive| Utc.from_utc_datetime(&naive)),
        None => NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S")
            .ok()
            .and_then(|naive| Local.from_local_datetime(&naive).earliest())
            .map(|local| local.with_timezone(&Utc)),
    });
    utc.map(|date| date.format(TW_UTC_FORMAT).to_string())
        .ok_or_else(|| InputError::InvalidDue { raw: raw.into() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::Priority;

    fn creation(annotations: &[&str]) -> Creation {
        Creation {
            description: "Rerun the baseline \"v2\"".into(),
            project: Some("paper.ablation".into()),
            tags: vec!["research".into()],
            annotations: annotations.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[test]
    fn a_new_task_carries_its_fields_and_notes_in_order() {
        let now = Utc.with_ymd_and_hms(2026, 12, 22, 15, 0, 0).unwrap();
        let op = Operation::Create {
            task: creation(&["transcript: rerun it", "git: main@abc1234"]),
            due: Some("2026-12-23T23:59:59Z".into()),
            wait: Some("20261223T080000Z".into()),
            priority: Some(Priority::H),
        };
        let import = ImportedCreation::new(&op, now).unwrap();
        let rows: Value = serde_json::from_str(&import.input()).unwrap();
        let task = &rows[0];
        assert_eq!(task["uuid"], import.uuid);
        assert_eq!(task["status"], "pending");
        assert_eq!(task["entry"], "20261222T150000Z");
        assert!(task.get("end").is_none());
        assert_eq!(task["description"], "Rerun the baseline \"v2\"");
        assert_eq!(task["project"], "paper.ablation");
        assert_eq!(task["tags"], json!(["research"]));
        assert_eq!(task["due"], "20261223T235959Z");
        assert_eq!(task["wait"], "20261223T080000Z");
        assert_eq!(task["priority"], "H");
        assert_eq!(
            task["annotations"],
            json!([
                {"entry": "20261222T150000Z", "description": "transcript: rerun it"},
                {"entry": "20261222T150001Z", "description": "git: main@abc1234"},
            ])
        );
        assert_eq!(import.args(), ["rc.default.project=", "import"]);
        let listed = format!(
            "Importing 'STDIN'\n add  {} Rerun the baseline\n",
            import.uuid
        );
        assert!(import.listed_in(&listed));
        assert!(!import.listed_in("Importing 'STDIN'\nrejected by hook\n"));
        assert!(!import.listed_in(&format!(" skip {} Rerun\n", import.uuid)));
    }

    #[test]
    fn a_finding_is_completed_and_a_global_item_has_no_project_or_tags() {
        let now = Utc.with_ymd_and_hms(2026, 12, 22, 15, 0, 0).unwrap();
        let op = Operation::Log(Creation {
            project: None,
            tags: Vec::new(),
            ..creation(&[])
        });
        let import = ImportedCreation::new(&op, now).unwrap();
        let task: Value = serde_json::from_str::<Value>(&import.input()).unwrap()[0].clone();
        assert_eq!(task["status"], "completed");
        assert_eq!(task["end"], task["entry"]);
        for absent in ["project", "tags", "annotations", "due", "wait", "priority"] {
            assert!(task.get(absent).is_none(), "{absent}: {task}");
        }
        // Every import gets its own UUID.
        assert_ne!(ImportedCreation::new(&op, now).unwrap().uuid, import.uuid);
    }

    #[test]
    fn local_dates_become_the_utc_time_taskwarrior_would_store() {
        let local = Local
            .from_local_datetime(
                &NaiveDateTime::parse_from_str("2027-06-23T23:59:59", "%Y-%m-%dT%H:%M:%S").unwrap(),
            )
            .earliest()
            .unwrap()
            .with_timezone(&Utc)
            .format(TW_UTC_FORMAT)
            .to_string();
        assert_eq!(import_date("2027-06-23T23:59:59").unwrap(), local);
        assert!(import_date("tomorrow").is_err());
    }
}
