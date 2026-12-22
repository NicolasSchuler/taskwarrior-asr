//! A task as `task export` prints it, and Taskwarrior's timestamp format.
use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use serde::{Deserialize, Deserializer, Serialize};

use super::links::lenient_text;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TwAnnotation {
    #[serde(default)]
    pub entry: Option<String>,
    pub description: String,
}

fn deserialize_depends<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum DependsField {
        List(Vec<String>),
        Csv(String),
        Null,
    }
    match Option::<DependsField>::deserialize(deserializer)? {
        Some(DependsField::List(v)) => Ok(v),
        Some(DependsField::Csv(s)) => Ok(s
            .split(',')
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .map(ToString::to_string)
            .collect()),
        Some(DependsField::Null) | None => Ok(Vec::new()),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TwTask {
    #[serde(default)]
    pub id: Option<u64>,
    pub uuid: String,
    pub description: String,
    pub status: String,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub due: Option<String>,
    #[serde(default)]
    pub wait: Option<String>,
    #[serde(default)]
    pub scheduled: Option<String>,
    #[serde(default)]
    pub start: Option<String>,
    #[serde(default)]
    pub entry: Option<String>,
    #[serde(default)]
    pub end: Option<String>,
    #[serde(default)]
    pub modified: Option<String>,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_depends")]
    pub depends: Vec<String>,
    #[serde(default)]
    pub annotations: Vec<TwAnnotation>,
    #[serde(default)]
    pub urgency: Option<f64>,
    // The issue links bugwarrior stores, read as they are (see `TwTask::issue_links`) and never
    // written back or printed raw: taskvoice passes them on only as checked `IssueLink`s.
    #[serde(default, deserialize_with = "lenient_text", skip_serializing)]
    pub githuburl: Option<String>,
    #[serde(default, deserialize_with = "lenient_text", skip_serializing)]
    pub gitlaburl: Option<String>,
    #[serde(default, deserialize_with = "lenient_text", skip_serializing)]
    pub bitbucketurl: Option<String>,
    #[serde(default, deserialize_with = "lenient_text", skip_serializing)]
    pub jiraid: Option<String>,
    #[serde(default, deserialize_with = "lenient_text", skip_serializing)]
    pub jiraurl: Option<String>,
    #[serde(default, deserialize_with = "lenient_text", skip_serializing)]
    pub linearidentifier: Option<String>,
    #[serde(default, deserialize_with = "lenient_text", skip_serializing)]
    pub linearurl: Option<String>,
}

impl TwTask {
    pub fn due_iso(&self) -> Option<String> {
        self.due.as_deref().map(tw_timestamp_to_local_iso)
    }

    pub fn wait_iso(&self) -> Option<String> {
        self.wait.as_deref().map(tw_timestamp_to_local_iso)
    }

    pub fn start_iso(&self) -> Option<String> {
        self.start.as_deref().map(tw_timestamp_to_local_iso)
    }

    pub fn entry_iso(&self) -> Option<String> {
        self.entry.as_deref().map(tw_timestamp_to_local_iso)
    }

    pub fn end_iso(&self) -> Option<String> {
        self.end.as_deref().map(tw_timestamp_to_local_iso)
    }

    /// When the task was completed, as Taskwarrior's UTC timestamp (`20261210T093000Z`), which
    /// sorts chronologically as text: `end`, or `entry` for a task without one.
    pub fn completed_at(&self) -> &str {
        self.end.as_deref().or(self.entry.as_deref()).unwrap_or("")
    }

    /// The number Taskwarrior's commands take for this task. Only an open task has one: a closed
    /// task is exported with its old number until Taskwarrior next collects garbage, when that
    /// number goes to another task.
    pub(crate) fn number(&self) -> Option<u64> {
        let open = matches!(self.status.as_str(), "pending" | "waiting");
        self.id.filter(|&id| open && id > 0)
    }

    pub fn is_active(&self) -> bool {
        self.start.is_some()
    }

    /// Returns true if the task has a `wait` timestamp in the future relative to UTC now.
    pub fn is_waiting_now(&self) -> bool {
        self.is_waiting_at(Utc::now())
    }

    pub(crate) fn is_waiting_at(&self, now: DateTime<Utc>) -> bool {
        let Some(raw) = self.wait.as_deref() else {
            return false;
        };
        parse_tw_utc(raw).is_some_and(|dt| dt > now)
    }

    /// Returns true if the task has a `due` timestamp before UTC now.
    pub fn is_overdue(&self) -> bool {
        self.is_overdue_at(Utc::now())
    }

    pub(crate) fn is_overdue_at(&self, now: DateTime<Utc>) -> bool {
        let Some(raw) = self.due.as_deref() else {
            return false;
        };
        parse_tw_utc(raw).is_some_and(|dt| dt < now)
    }

    /// Days elapsed since `modified` (or `entry` if never modified).
    pub fn untouched_days(&self, now: DateTime<Utc>) -> Option<i64> {
        let raw = self.modified.as_deref().or(self.entry.as_deref())?;
        let dt = parse_tw_utc(raw)?;
        Some((now - dt).num_days().max(0))
    }

    /// Days elapsed since `entry`.
    pub fn age_days(&self, now: DateTime<Utc>) -> Option<i64> {
        let raw = self.entry.as_deref()?;
        let dt = parse_tw_utc(raw)?;
        Some((now - dt).num_days().max(0))
    }
}

/// Taskwarrior's compact UTC timestamp format (`20261211T225959Z`), as stored and exported.
pub const TW_UTC_FORMAT: &str = "%Y%m%dT%H%M%SZ";

pub fn parse_tw_utc(raw: &str) -> Option<DateTime<Utc>> {
    NaiveDateTime::parse_from_str(raw.trim(), TW_UTC_FORMAT)
        .ok()
        .map(|naive| Utc.from_utc_datetime(&naive))
}

/// A planned due or wait date as Taskwarrior stores it: local `YYYY-MM-DDTHH:MM:SS` (what `due:`
/// would read in the local time zone), UTC `YYYY-MM-DDTHH:MM:SSZ`, or already compact. `None` when
/// it is none of these. Planning has refused local times that don't exist and turned ambiguous
/// ones into UTC ([`crate::domain::normalize_due`]).
pub(crate) fn tw_utc(raw: &str) -> Option<String> {
    let naive = |text: &str| NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S").ok();
    parse_tw_utc(raw)
        .or_else(|| match raw.strip_suffix('Z') {
            Some(utc) => naive(utc).map(|time| Utc.from_utc_datetime(&time)),
            None => naive(raw)
                .and_then(|time| Local.from_local_datetime(&time).earliest())
                .map(|local| local.with_timezone(&Utc)),
        })
        .map(|date| date.format(TW_UTC_FORMAT).to_string())
}

/// Convert Taskwarrior compact UTC timestamp (`20261211T225959Z`) to local ISO `YYYY-MM-DDTHH:MM:SS`.
pub fn tw_timestamp_to_local_iso(raw: &str) -> String {
    if let Some(dt_utc) = parse_tw_utc(raw) {
        return dt_utc
            .with_timezone(&Local)
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
    }
    raw.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(tw_utc("2027-06-23T23:59:59").unwrap(), local);
        assert_eq!(
            tw_utc("2027-06-23T23:59:59Z").as_deref(),
            Some("20270623T235959Z")
        );
        assert_eq!(
            tw_utc("20270623T235959Z").as_deref(),
            Some("20270623T235959Z")
        );
        assert_eq!(tw_utc("tomorrow"), None);
    }
}
