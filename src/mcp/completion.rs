//! `completion/complete` for prompt arguments and resource template variables (FEAT-10).
//! Suggestions come from the same scope as a tool call without `cwd`, so `--lock-project`
//! confines them like everything else.

use serde_json::{Value, json};

use super::McpServer;
use super::protocol::{INTERNAL_ERROR, INVALID_PARAMS, RpcError};
use super::resources::{CONTEXT_URI, TEMPLATES};
use super::scope::ProjectArg;
use crate::meeting::store::list_meeting_entries;
use crate::taskwarrior::project_matches_scope;

/// The most values one answer may hold (MCP: "Must not exceed 100 items").
const MAX_VALUES: usize = 100;

/// What an argument or template variable is completed from.
#[derive(Clone, Copy, Debug)]
pub(super) enum Completer {
    /// Projects with open tasks.
    Project,
    /// Full UUIDs of open tasks, most urgent first; the typed text matches the UUID's start or
    /// the description.
    OpenTask,
    /// `latest` and meeting IDs, newest first; the typed text matches the ID's start or the
    /// title.
    Meeting,
}

impl McpServer {
    pub(super) fn complete(&self, params: &Value) -> Result<Value, RpcError> {
        let invalid = |message: &str| RpcError::new(INVALID_PARAMS, message);
        let reference = params
            .get("ref")
            .filter(|r| r.is_object())
            .ok_or_else(|| invalid("Missing required field `ref`"))?;
        let argument = params
            .get("argument")
            .filter(|a| a.is_object())
            .ok_or_else(|| invalid("Missing required field `argument`"))?;
        let (Some(name), Some(typed)) = (
            argument.get("name").and_then(Value::as_str),
            argument.get("value").and_then(Value::as_str),
        ) else {
            return Err(invalid("`argument` needs string fields `name` and `value`"));
        };

        let completer = match reference.get("type").and_then(Value::as_str) {
            Some("ref/prompt") => {
                let prompt = reference.get("name").and_then(Value::as_str).unwrap_or("");
                self.find_prompt(prompt)?
                    .arguments
                    .iter()
                    .find(|a| a.name == name)
                    .and_then(|a| a.completer)
            }
            Some("ref/resource") => {
                let uri = reference.get("uri").and_then(Value::as_str).unwrap_or("");
                if uri == CONTEXT_URI {
                    None
                } else {
                    let template = TEMPLATES
                        .iter()
                        .find(|t| t.uri_template == uri)
                        .ok_or_else(|| invalid(&format!("Unknown resource template: {uri}")))?;
                    let (variable, completer) = template.variable;
                    completer.filter(|_| variable == name)
                }
            }
            _ => {
                return Err(invalid(
                    "`ref.type` must be \"ref/prompt\" or \"ref/resource\"",
                ));
            }
        };

        let mut values = match completer {
            Some(completer) => self.candidates(completer, typed.trim())?,
            None => Vec::new(),
        };
        let total = values.len();
        values.truncate(MAX_VALUES);
        Ok(json!({
            "completion": {
                "values": values,
                "total": total,
                "hasMore": total > MAX_VALUES,
            }
        }))
    }

    fn candidates(&self, completer: Completer, typed: &str) -> Result<Vec<String>, RpcError> {
        let failed = |what: &str, e: &dyn std::fmt::Display| {
            RpcError::new(INTERNAL_ERROR, format!("Failed to list {what}: {e}"))
        };
        let typed = typed.to_lowercase();
        Ok(match completer {
            Completer::Project => {
                let lock = self.options.lock_project.as_deref();
                let mut projects: Vec<String> = self
                    .tw
                    .project_summaries()
                    .map_err(|e| failed("projects", &e))?
                    .into_iter()
                    .map(|row| row.project)
                    .filter(|p| p != "(global)")
                    .filter(|p| lock.is_none_or(|lock| project_matches_scope(Some(p), lock)))
                    .filter(|p| p.to_lowercase().contains(&typed))
                    .collect();
                // Names that start with the typed text first, then alphabetically.
                projects.sort_by_key(|p| (!p.to_lowercase().starts_with(&typed), p.clone()));
                projects
            }
            Completer::OpenTask => {
                let scope = self
                    .resolve_scope(None, ProjectArg::Omitted)
                    .map_err(|e| failed("tasks", &e))?;
                let query = scope
                    .ctx
                    .query_scope(false)
                    .map_err(|e| failed("tasks", &e))?;
                let mut tasks = self
                    .tw
                    .export_tasks(query.project(), Some("pending"), None)
                    .map_err(|e| failed("tasks", &e))?;
                tasks.retain(|t| {
                    t.uuid.to_lowercase().starts_with(&typed)
                        || t.description.to_lowercase().contains(&typed)
                });
                tasks.sort_by(|a, b| {
                    b.urgency
                        .unwrap_or(0.0)
                        .total_cmp(&a.urgency.unwrap_or(0.0))
                        .then_with(|| a.uuid.cmp(&b.uuid))
                });
                tasks.into_iter().map(|t| t.uuid).collect()
            }
            Completer::Meeting => {
                let scope = self
                    .resolve_scope(None, ProjectArg::Omitted)
                    .map_err(|e| failed("meetings", &e))?;
                let query = scope
                    .ctx
                    .query_scope(false)
                    .map_err(|e| failed("meetings", &e))?;
                let entries = list_meeting_entries(&self.state_dir, query.project(), 0);
                let latest = (!entries.is_empty() && "latest".starts_with(&typed))
                    .then(|| "latest".to_string());
                latest
                    .into_iter()
                    .chain(
                        entries
                            .into_iter()
                            .filter(|m| {
                                m.id.to_lowercase().starts_with(&typed)
                                    || m.title.to_lowercase().contains(&typed)
                            })
                            .map(|m| m.id),
                    )
                    .collect()
            }
        })
    }
}
