//! Typed inputs for the MCP tools. Decode the entire argument object before resolving a
//! workspace or touching Taskwarrior. The published schemas live beside each tool in `tools`.

use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::Value;

use crate::domain::{PatchField, Priority, sanitize_tag};

pub(super) const MAX_LIST_LIMIT: usize = 500;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProjectContext {
    pub cwd: Option<String>,
    pub project: Option<String>,
    pub include_findings: Option<bool>,
    #[serde(default, deserialize_with = "limit")]
    pub limit: Option<usize>,
    #[serde(default, deserialize_with = "limit")]
    pub findings_limit: Option<usize>,
}

#[derive(Deserialize, Default, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub(super) enum Status {
    #[default]
    Pending,
    Completed,
    All,
}

impl Status {
    pub const ALL: [Self; 3] = [Self::Pending, Self::Completed, Self::All];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Completed => "completed",
            Self::All => "all",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListTodos {
    pub cwd: Option<String>,
    pub project: Option<String>,
    #[serde(default)]
    pub status: Status,
    pub tag: Option<String>,
    pub query: Option<String>,
    #[serde(default, deserialize_with = "limit")]
    pub limit: Option<usize>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct SearchFindings {
    pub cwd: Option<String>,
    pub project: Option<String>,
    #[serde(default)]
    pub all_projects: bool,
    pub query: Option<String>,
    #[serde(default, deserialize_with = "tags")]
    pub tags: Vec<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub branch: Option<String>,
    #[serde(default, deserialize_with = "limit")]
    pub limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListMeetings {
    pub cwd: Option<String>,
    pub project: Option<String>,
    #[serde(default)]
    pub all_projects: bool,
    pub query: Option<String>,
    #[serde(default, deserialize_with = "limit")]
    pub limit: Option<usize>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct GetMeeting {
    pub cwd: Option<String>,
    pub project: Option<String>,
    #[serde(default)]
    pub all_projects: bool,
    pub id: Option<String>,
    #[serde(default)]
    pub include_transcript: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AddTodo {
    pub cwd: Option<String>,
    pub project: Option<String>,
    #[serde(deserialize_with = "required_text")]
    pub description: String,
    pub due: Option<String>,
    pub wait: Option<String>,
    #[serde(default, deserialize_with = "priority")]
    pub priority: Option<Priority>,
    #[serde(default, deserialize_with = "tags")]
    pub tags: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LogFinding {
    pub cwd: Option<String>,
    pub project: Option<String>,
    #[serde(deserialize_with = "required_text")]
    pub description: String,
    #[serde(default, deserialize_with = "tags")]
    pub tags: Vec<String>,
    /// Code references, checked by `context::code_ref` before anything is written.
    #[serde(default)]
    pub refs: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UpdateTodo {
    #[serde(deserialize_with = "id_or_uuid")]
    pub id_or_uuid: String,
    pub cwd: Option<String>,
    #[serde(default)]
    pub any_project: bool,
    pub description: Option<String>,
    pub project: Option<String>,
    pub due: Option<String>,
    pub wait: Option<String>,
    #[serde(default, deserialize_with = "priority_change")]
    pub priority: PatchField<Priority>,
    #[serde(default, deserialize_with = "tags")]
    pub add_tags: Vec<String>,
    #[serde(default, deserialize_with = "tags")]
    pub remove_tags: Vec<String>,
    pub annotate: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    #[serde(deserialize_with = "id_or_uuid")]
    pub id_or_uuid: String,
    pub cwd: Option<String>,
    #[serde(default)]
    pub any_project: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SnoozeTodo {
    #[serde(deserialize_with = "id_or_uuid")]
    pub id_or_uuid: String,
    pub cwd: Option<String>,
    #[serde(default)]
    pub any_project: bool,
    #[serde(deserialize_with = "required_text")]
    pub wait: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NoArguments {}

fn required_text<'de, D: Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    let value = String::deserialize(input)?;
    if value.trim().is_empty() {
        return Err(serde::de::Error::custom("required text cannot be empty"));
    }
    Ok(value.trim().to_owned())
}

/// A task's numeric ID (as a JSON number or a string) or its UUID.
fn id_or_uuid<'de, D: Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Number(u64),
        Text(String),
    }
    let raw = Raw::deserialize(input)
        .map_err(|_| serde::de::Error::custom("expected a task ID (number or string) or a UUID"))?;
    match raw {
        Raw::Number(id) => Ok(id.to_string()),
        Raw::Text(text) if !text.trim().is_empty() => Ok(text.trim().to_owned()),
        Raw::Text(_) => Err(serde::de::Error::custom("required text cannot be empty")),
    }
}

fn limit<'de, D: Deserializer<'de>>(input: D) -> Result<Option<usize>, D::Error> {
    let n = usize::deserialize(input)?;
    if !(1..=MAX_LIST_LIMIT).contains(&n) {
        return Err(serde::de::Error::custom(format!(
            "limit must be between 1 and {MAX_LIST_LIMIT}"
        )));
    }
    Ok(Some(n))
}

fn tags<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<String>, D::Error> {
    Vec::<String>::deserialize(input)?
        .iter()
        .map(|tag| {
            sanitize_tag(tag).ok_or_else(|| {
                serde::de::Error::custom(format!("invalid or reserved Taskwarrior tag `{tag}`"))
            })
        })
        .collect()
}

/// `H`, `M` or `L` in any letter case, or the words the CLI accepts (`high`, `medium`, `low`).
fn parse_priority<E: serde::de::Error>(raw: &str) -> Result<Priority, E> {
    Priority::parse_loose(raw)
        .ok_or_else(|| E::custom(format!("invalid priority `{raw}` (expected H, M or L)")))
}

fn priority<'de, D: Deserializer<'de>>(input: D) -> Result<Option<Priority>, D::Error> {
    parse_priority(&String::deserialize(input)?).map(Some)
}

/// `""` clears the priority; an omitted field (the `#[serde(default)]`) leaves it alone.
fn priority_change<'de, D: Deserializer<'de>>(input: D) -> Result<PatchField<Priority>, D::Error> {
    let value = String::deserialize(input)?;
    if value.is_empty() {
        return Ok(PatchField::Clear);
    }
    parse_priority(&value).map(PatchField::Set)
}

pub(super) fn decode<T: DeserializeOwned>(args: Value) -> Result<T, String> {
    let fields = args.as_object().ok_or("arguments must be a JSON object")?;
    // Option<T> normally accepts null and unit enums accept {"H": null}. Neither
    // form is published. Omission and explicit clearing must stay distinct.
    if let Some((field, _)) = fields
        .iter()
        .find(|(_, value)| value.is_null() || value.is_object())
    {
        return Err(format!("Field `{field}` cannot be null or an object"));
    }
    serde_json::from_value(args).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn list_limits_and_enum_forms_match_the_schema() {
        for limit in [
            json!(0),
            json!(501),
            json!(-1),
            json!(2.5),
            json!(u64::MAX),
            json!(null),
        ] {
            let args = json!({"limit": limit});
            assert!(decode::<ListTodos>(args.clone()).is_err());
            assert!(decode::<SearchFindings>(args.clone()).is_err());
            assert!(decode::<ProjectContext>(args).is_err());
        }
        for limit in [1, MAX_LIST_LIMIT] {
            let args = json!({"limit": limit});
            assert_eq!(
                decode::<ListTodos>(args.clone()).unwrap().limit,
                Some(limit)
            );
            assert_eq!(decode::<ListMeetings>(args).unwrap().limit, Some(limit));
        }
        let default = decode::<ListTodos>(json!({})).unwrap();
        assert_eq!(default.status.as_str(), "pending");
        assert_eq!(default.limit, None);
        for value in [json!("highest"), json!(""), json!(null), json!({"H": null})] {
            assert!(decode::<AddTodo>(json!({"description": "x", "priority": value})).is_err());
        }
        assert!(decode::<Target>(json!({"id_or_uuid":"7", "any_project":null})).is_err());
    }

    #[test]
    fn ids_may_be_numbers_and_priorities_any_case() {
        for (value, expected) in [
            (json!(7), "7"),
            (json!("7"), "7"),
            (json!(" #7 "), "#7"),
            (json!("a1b2c3d4"), "a1b2c3d4"),
        ] {
            let target: Target = decode(json!({ "id_or_uuid": value })).unwrap();
            assert_eq!(target.id_or_uuid, expected);
        }
        for bad in [json!(-1), json!(1.5), json!(""), json!(true), json!([1])] {
            assert!(decode::<Target>(json!({ "id_or_uuid": bad })).is_err());
        }
        for (raw, expected) in [("h", Priority::H), ("M", Priority::M), ("low", Priority::L)] {
            let add: AddTodo = decode(json!({"description": "x", "priority": raw})).unwrap();
            assert_eq!(add.priority, Some(expected));
        }
    }

    #[test]
    fn updates_distinguish_omission_clearing_and_replacement() {
        for (fields, expected) in [
            (json!({}), PatchField::Unchanged),
            (json!({"priority": ""}), PatchField::Clear),
            (json!({"priority": "H"}), PatchField::Set(Priority::H)),
            (json!({"priority": "l"}), PatchField::Set(Priority::L)),
        ] {
            let mut args = fields;
            args["id_or_uuid"] = json!(2);
            assert_eq!(decode::<UpdateTodo>(args).unwrap().priority, expected);
        }
        assert!(decode::<UpdateTodo>(json!({"id_or_uuid":"2", "priority":"urgent"})).is_err());
    }
}
