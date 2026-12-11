//! Typed inputs for the MCP tools, their names and their published schemas.
//! Decode the entire argument object before resolving a workspace or touching Taskwarrior.

use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Value, json};

use super::{McpServer, TaskAction};
use crate::taskwarrior::{Priority, sanitize_tag};

const MAX_LIST_LIMIT: usize = 500;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProjectContext {
    pub cwd: Option<String>,
    pub project: Option<String>,
    pub include_findings: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub(super) enum Status {
    #[default]
    Pending,
    Completed,
    All,
}

impl Status {
    pub fn as_str(&self) -> &'static str {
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
    #[serde(default, deserialize_with = "limit")]
    pub limit: Option<usize>,
}

/// Findings and meetings share these filters but have different default limits.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Search {
    pub cwd: Option<String>,
    pub project: Option<String>,
    #[serde(default)]
    pub all_projects: bool,
    pub query: Option<String>,
    #[serde(default, deserialize_with = "limit")]
    pub limit: Option<usize>,
}

#[derive(Deserialize)]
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
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UpdateTodo {
    #[serde(deserialize_with = "required_text")]
    pub id_or_uuid: String,
    pub cwd: Option<String>,
    #[serde(default)]
    pub any_project: bool,
    pub description: Option<String>,
    pub project: Option<String>,
    pub due: Option<String>,
    pub wait: Option<String>,
    #[serde(default, deserialize_with = "priority_change")]
    pub priority: Option<Option<Priority>>,
    #[serde(default, deserialize_with = "tags")]
    pub add_tags: Vec<String>,
    #[serde(default, deserialize_with = "tags")]
    pub remove_tags: Vec<String>,
    pub annotate: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    #[serde(deserialize_with = "required_text")]
    pub id_or_uuid: String,
    pub cwd: Option<String>,
    #[serde(default)]
    pub any_project: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SnoozeTodo {
    #[serde(deserialize_with = "required_text")]
    pub id_or_uuid: String,
    pub cwd: Option<String>,
    #[serde(default)]
    pub any_project: bool,
    #[serde(deserialize_with = "required_text")]
    pub wait: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArguments {}

fn required_text<'de, D: Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    let value = String::deserialize(input)?;
    if value.trim().is_empty() {
        return Err(serde::de::Error::custom("required text cannot be empty"));
    }
    Ok(value.trim().to_owned())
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

fn priority_change<'de, D: Deserializer<'de>>(
    input: D,
) -> Result<Option<Option<Priority>>, D::Error> {
    let value = String::deserialize(input)?;
    if value.is_empty() {
        return Ok(Some(None));
    }
    let priority = Priority::deserialize(Value::String(value)).map_err(serde::de::Error::custom)?;
    Ok(Some(Some(priority)))
}

fn decode<T: DeserializeOwned>(args: Value) -> Result<T, String> {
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

impl McpServer {
    /// Unknown names are protocol errors. A known tool with invalid input is a tool error.
    pub(super) fn call_tool(&self, name: &str, args: Value) -> Option<Result<Value, String>> {
        Some(match name {
            "get_project_context" => decode(args).and_then(|a| self.tool_get_project_context(a)),
            "list_todos" => decode(args).and_then(|a| self.tool_list_todos(a)),
            "search_findings" => decode(args).and_then(|a| self.tool_search_findings(a)),
            "add_todo" => decode(args).and_then(|a| self.tool_add_todo(a)),
            "log_finding" => decode(args).and_then(|a| self.tool_log_finding(a)),
            "update_todo" => decode(args).and_then(|a| self.tool_update_todo(a)),
            "complete_todo" => decode(args).and_then(|a| self.task_action(a, TaskAction::Complete)),
            "start_todo" => decode(args).and_then(|a| self.task_action(a, TaskAction::Start)),
            "stop_todo" => decode(args).and_then(|a| self.task_action(a, TaskAction::Stop)),
            "snooze_todo" => decode(args).and_then(|a| self.tool_snooze_todo(a)),
            "list_projects_summary" => {
                decode::<NoArguments>(args).and_then(|_| self.tool_list_projects_summary())
            }
            "list_meetings" => decode(args).and_then(|a| self.tool_list_meetings(a)),
            "get_meeting" => decode(args).and_then(|a| self.tool_get_meeting(a)),
            _ => return None,
        })
    }
}

pub(super) fn tool_definitions() -> Value {
    json!([
        {
            "name": "get_project_context",
            "description": "Returns a compact, structured summary of ready open TODOs (ID, UUID, description, due/wait/start dates, priority, tags) and recent logged findings for the resolved Git repository (or last active repo / global scope if none).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cwd": { "type": "string", "description": "Optional working directory inside a Git repo." },
                    "project": { "type": "string", "description": "Optional explicit Taskwarrior project override." },
                    "include_findings": { "type": "boolean", "description": "Include recent logged findings (default true)." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "list_todos",
            "description": "List Taskwarrior TODOs filtered by project, status, and optional tag (excludes logged findings unless explicitly requested via tag).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cwd": { "type": "string", "description": "Optional working directory for repo auto-detection." },
                    "project": { "type": "string", "description": "Optional explicit Taskwarrior project override." },
                    "status": {
                        "type": "string",
                        "enum": ["pending", "completed", "all"],
                        "description": "Task status filter (default: pending)."
                    },
                    "tag": { "type": "string", "description": "Optional tag filter (without leading +)." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LIST_LIMIT, "description": "Maximum number of TODOs to return (default 50)." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "search_findings",
            "description": "Search logged experimental findings / dead-end notes so previously tested approaches are not repeated.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Optional space-separated keywords to match (case-insensitive)." },
                    "cwd": { "type": "string", "description": "Optional working directory for repo auto-detection." },
                    "project": { "type": "string", "description": "Optional explicit Taskwarrior project override." },
                    "all_projects": { "type": "boolean", "description": "Search across all projects instead of the active repo." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LIST_LIMIT, "description": "Maximum number of findings to return (default 50)." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "add_todo",
            "description": "Safely create a new Taskwarrior TODO with automatic project scoping and ISO-8601 due/wait normalization.",
            "inputSchema": {
                "type": "object",
                "required": ["description"],
                "properties": {
                    "description": { "type": "string", "description": "Concise task description." },
                    "cwd": { "type": "string", "description": "Optional working directory for repo auto-detection." },
                    "project": { "type": "string", "description": "Optional explicit project override (empty string = global)." },
                    "due": { "type": "string", "description": "Optional ISO date (YYYY-MM-DD) or datetime (YYYY-MM-DDTHH:MM:SS)." },
                    "wait": { "type": "string", "description": "Optional ISO wait/deferral date (hides task until ready)." },
                    "priority": { "type": "string", "enum": ["H", "M", "L"], "description": "Optional Taskwarrior priority." },
                    "tags": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional lowercase tags."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "log_finding",
            "description": "Log a timestamped finding / experimental observation or dead end into Taskwarrior (auto-attaches git branch@sha when enabled).",
            "inputSchema": {
                "type": "object",
                "required": ["description"],
                "properties": {
                    "description": { "type": "string", "description": "Finding or observation to record." },
                    "cwd": { "type": "string", "description": "Optional working directory for repo auto-detection." },
                    "project": { "type": "string", "description": "Optional explicit project override (empty string = global)." },
                    "tags": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional additional lowercase tags."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "update_todo",
            "description": "Update an existing Taskwarrior TODO's description, project, due/wait dates, priority, tags, or append an annotation.",
            "inputSchema": {
                "type": "object",
                "required": ["id_or_uuid"],
                "properties": {
                    "id_or_uuid": { "type": "string", "description": "Taskwarrior numeric ID (e.g. \"42\") or UUID." },
                    "description": { "type": "string", "description": "Optional new description." },
                    "project": { "type": "string", "description": "Optional new project (empty string clears)." },
                    "due": { "type": "string", "description": "Optional ISO due date/datetime (empty string clears)." },
                    "wait": { "type": "string", "description": "Optional ISO wait/deferral date/datetime (empty string clears)." },
                    "priority": { "type": "string", "enum": ["H", "M", "L", ""], "description": "Optional new priority (empty string clears)." },
                    "add_tags": { "type": "array", "items": { "type": "string" }, "description": "Optional tags to add." },
                    "remove_tags": { "type": "array", "items": { "type": "string" }, "description": "Optional tags to remove." },
                    "annotate": { "type": "string", "description": "Optional annotation note to attach to the task." },
                    "any_project": { "type": "boolean", "description": "Allow changing a task outside the active project (default false)." },
                    "cwd": { "type": "string", "description": "Optional working directory; selects the project the task must belong to and the sync_markdown mirror to refresh." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "complete_todo",
            "description": "Mark an existing Taskwarrior TODO as completed by numeric ID or UUID.",
            "inputSchema": {
                "type": "object",
                "required": ["id_or_uuid"],
                "properties": {
                    "id_or_uuid": { "type": "string", "description": "Taskwarrior numeric ID (e.g. \"42\") or UUID." },
                    "any_project": { "type": "boolean", "description": "Allow changing a task outside the active project (default false)." },
                    "cwd": { "type": "string", "description": "Optional working directory; selects the project the task must belong to and the sync_markdown mirror to refresh." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "start_todo",
            "description": "Mark an existing Taskwarrior TODO as actively being worked on (`task start`).",
            "inputSchema": {
                "type": "object",
                "required": ["id_or_uuid"],
                "properties": {
                    "id_or_uuid": { "type": "string", "description": "Taskwarrior numeric ID or UUID." },
                    "any_project": { "type": "boolean", "description": "Allow changing a task outside the active project (default false)." },
                    "cwd": { "type": "string", "description": "Optional working directory; selects the project the task must belong to and the sync_markdown mirror to refresh." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "stop_todo",
            "description": "Stop active tracking on an existing Taskwarrior TODO (`task stop`).",
            "inputSchema": {
                "type": "object",
                "required": ["id_or_uuid"],
                "properties": {
                    "id_or_uuid": { "type": "string", "description": "Taskwarrior numeric ID or UUID." },
                    "any_project": { "type": "boolean", "description": "Allow changing a task outside the active project (default false)." },
                    "cwd": { "type": "string", "description": "Optional working directory; selects the project the task must belong to and the sync_markdown mirror to refresh." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "snooze_todo",
            "description": "Defer/snooze an existing Taskwarrior TODO until a future ISO date (`wait:`), hiding it from ready lists until then.",
            "inputSchema": {
                "type": "object",
                "required": ["id_or_uuid", "wait"],
                "properties": {
                    "id_or_uuid": { "type": "string", "description": "Taskwarrior numeric ID or UUID." },
                    "wait": { "type": "string", "description": "ISO date (YYYY-MM-DD) or datetime (YYYY-MM-DDTHH:MM:SS) to defer until." },
                    "any_project": { "type": "boolean", "description": "Allow changing a task outside the active project (default false)." },
                    "cwd": { "type": "string", "description": "Optional working directory; selects the project the task must belong to and the sync_markdown mirror to refresh." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "list_projects_summary",
            "description": "List all Taskwarrior projects with open, active, overdue, waiting, and stale task counts for cross-project orientation.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "list_meetings",
            "description": "List recorded meeting summaries with ID, date, duration, attendees, decision count, and Markdown path (scoped to the active repo unless all_projects is true).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Optional space-separated keywords to search titles, attendees, decisions, summaries, and transcripts." },
                    "cwd": { "type": "string", "description": "Optional working directory for repo auto-detection." },
                    "project": { "type": "string", "description": "Optional explicit Taskwarrior project override." },
                    "all_projects": { "type": "boolean", "description": "List meetings across all projects instead of only the active repo." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LIST_LIMIT, "description": "Maximum number of meetings to return (default 20)." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "get_meeting",
            "description": "Retrieve a recorded meeting's structured summary, key decisions, discussion topics, open questions, bookmarks, extracted tasks, rendered Markdown, and optionally full transcript (scoped to the active repo unless all_projects is true).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Meeting ID, unique ID prefix, or \"latest\" (default: \"latest\")." },
                    "cwd": { "type": "string", "description": "Optional working directory for repo auto-detection." },
                    "project": { "type": "string", "description": "Optional explicit Taskwarrior project override." },
                    "all_projects": { "type": "boolean", "description": "Allow retrieving meetings across all projects instead of only the active repo." },
                    "include_transcript": { "type": "boolean", "description": "Include the full meeting transcript (default false)." }
                },
                "additionalProperties": false
            }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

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
            assert!(decode::<Search>(args).is_err());
        }
        for limit in [1, MAX_LIST_LIMIT] {
            let args = json!({"limit": limit});
            assert_eq!(
                decode::<ListTodos>(args.clone()).unwrap().limit,
                Some(limit)
            );
            assert_eq!(decode::<Search>(args).unwrap().limit, Some(limit));
        }
        let default = decode::<ListTodos>(json!({})).unwrap();
        assert_eq!(default.status.as_str(), "pending");
        assert_eq!(default.limit, None);
        for value in [json!("high"), json!(""), json!(null), json!({"H": null})] {
            assert!(decode::<AddTodo>(json!({"description": "x", "priority": value})).is_err());
        }
        assert!(decode::<Target>(json!({"id_or_uuid":"7", "any_project":null})).is_err());
    }

    #[test]
    fn updates_distinguish_omission_clearing_and_replacement() {
        for (fields, expected) in [
            (json!({}), None),
            (json!({"priority": ""}), Some(None)),
            (json!({"priority": "H"}), Some(Some(Priority::H))),
        ] {
            let mut args = fields;
            args["id_or_uuid"] = json!("2");
            assert_eq!(decode::<UpdateTodo>(args).unwrap().priority, expected);
        }
        assert!(decode::<UpdateTodo>(json!({"id_or_uuid":"2", "priority":"high"})).is_err());
    }
}
