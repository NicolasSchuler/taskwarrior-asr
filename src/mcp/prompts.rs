//! MCP prompts: ready-made requests a client offers its user, such as Claude Code's
//! `/mcp__taskvoice__resume-work` (FEAT-10). They fill in the project's tasks and findings,
//! resolved like a tool call without `cwd`, so `--lock-project` confines them too. They carry
//! task data, not a repository's `instructions` or `vocabulary`. Add a prompt by adding a row.

use serde_json::{Map, Value, json};

use super::McpServer;
use super::completion::Completer;
use super::protocol::{INTERNAL_ERROR, INVALID_PARAMS, ProtocolVersion, RpcError};
use super::scope::{ProjectArg, Scope};
use crate::context::{render_brief_markdown, sanitize_plain_text};

/// Open tasks and findings in a prompt's brief.
const PROMPT_TODOS: usize = 20;
const PROMPT_FINDINGS: usize = 10;

/// One argument of a prompt. Values are strings; a blank one counts as omitted.
pub(super) struct PromptArgument {
    pub name: &'static str,
    title: &'static str,
    description: &'static str,
    required: bool,
    /// What `completion/complete` offers for it.
    pub completer: Option<Completer>,
}

/// One MCP prompt.
pub(super) struct PromptSpec {
    pub name: &'static str,
    title: &'static str,
    description: &'static str,
    pub arguments: &'static [PromptArgument],
    /// It asks the model to change tasks: left out and refused on a read-only server.
    writes: bool,
    /// The text of the prompt's single user message.
    render: fn(&McpServer, &Arguments<'_>) -> Result<String, RpcError>,
}

const PROJECT: PromptArgument = PromptArgument {
    name: "project",
    title: "Project",
    description: "Taskwarrior project. Defaults to the project of the client's folder, as for a tool call without `cwd`.",
    required: false,
    completer: Some(Completer::Project),
};

pub(super) const PROMPTS: &[PromptSpec] = &[
    PromptSpec {
        name: "resume-work",
        title: "Resume work",
        description: "Where the project stands: tasks in progress, the most urgent open tasks and recent findings, with a request to summarize them and suggest the next step.",
        arguments: &[PROJECT],
        writes: false,
        render: resume_work,
    },
    PromptSpec {
        name: "plan-next",
        title: "Plan the next tasks",
        description: "Choose the next tasks to work on from the project's open tasks and findings, optionally around a focus.",
        arguments: &[
            PROJECT,
            PromptArgument {
                name: "focus",
                title: "Focus",
                description: "What to concentrate on, such as a feature, a deadline or a tag.",
                required: false,
                completer: None,
            },
        ],
        writes: false,
        render: plan_next,
    },
    PromptSpec {
        name: "log-dead-end",
        title: "Log a dead end",
        description: "Record an approach that did not work as a finding, after checking that it is not recorded already.",
        arguments: &[
            PromptArgument {
                name: "what",
                title: "What was tried",
                description: "The approach and why it did not work.",
                required: true,
                completer: None,
            },
            PROJECT,
        ],
        writes: true,
        render: log_dead_end,
    },
];

impl PromptSpec {
    /// The `prompts/list` entry, with the fields `version` defines.
    fn definition(&self, version: ProtocolVersion) -> Value {
        let arguments: Vec<Value> = self
            .arguments
            .iter()
            .map(|a| {
                let mut argument = json!({
                    "name": a.name,
                    "description": a.description,
                    "required": a.required,
                });
                if version.has_titles() {
                    argument["title"] = json!(a.title);
                }
                argument
            })
            .collect();
        let mut prompt = json!({
            "name": self.name,
            "description": self.description,
            "arguments": arguments,
        });
        if version.has_titles() {
            prompt["title"] = json!(self.title);
        }
        prompt
    }
}

/// A prompt's checked arguments.
struct Arguments<'a>(&'a Map<String, Value>);

impl Arguments<'_> {
    /// The trimmed value of `name`, or `None` when it is omitted or blank.
    fn get(&self, name: &str) -> Option<&str> {
        self.0
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
    }
}

impl McpServer {
    /// The `prompts/list` entries; `--read-only` leaves out prompts that change tasks.
    pub(super) fn prompt_definitions(&self, version: ProtocolVersion) -> Vec<Value> {
        PROMPTS
            .iter()
            .filter(|p| !(self.options.read_only && p.writes))
            .map(|p| p.definition(version))
            .collect()
    }

    /// The prompt called `name`, if this server offers it.
    pub(super) fn find_prompt(&self, name: &str) -> Result<&'static PromptSpec, RpcError> {
        let prompt = PROMPTS
            .iter()
            .find(|p| p.name == name)
            .ok_or_else(|| RpcError::new(INVALID_PARAMS, format!("Unknown prompt: {name}")))?;
        if self.options.read_only && prompt.writes {
            return Err(RpcError::new(
                INVALID_PARAMS,
                format!(
                    "Refused: prompt `{name}` asks to change tasks, and this server is read-only (taskvoice mcp --read-only)."
                ),
            ));
        }
        Ok(prompt)
    }

    pub(super) fn prompt_get(&self, params: &Value) -> Result<Value, RpcError> {
        let invalid = |message: String| RpcError::new(INVALID_PARAMS, message);
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return Err(invalid("Missing required field `name`".into()));
        };
        let prompt = self.find_prompt(name)?;
        let empty = Map::new();
        let arguments = match params.get("arguments") {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(map)) => map,
            Some(_) => return Err(invalid("`arguments` must be a JSON object".into())),
        };
        for (key, value) in arguments {
            if !prompt.arguments.iter().any(|a| a.name == key) {
                return Err(invalid(format!(
                    "Unknown argument `{key}` for prompt `{name}`"
                )));
            }
            if !value.is_string() {
                return Err(invalid(format!("Argument `{key}` must be a string")));
            }
        }
        let arguments = Arguments(arguments);
        if let Some(missing) = prompt
            .arguments
            .iter()
            .find(|a| a.required && arguments.get(a.name).is_none())
        {
            return Err(invalid(format!(
                "Missing required argument `{}` for prompt `{name}`",
                missing.name
            )));
        }

        let text = (prompt.render)(self, &arguments)?;
        Ok(json!({
            "description": prompt.description,
            "messages": [{ "role": "user", "content": { "type": "text", "text": text } }],
        }))
    }

    /// The scope a prompt works in: its `project` argument, else as a tool call without `cwd`.
    /// A project outside `--lock-project` is refused.
    fn prompt_scope(&self, args: &Arguments<'_>) -> Result<Scope, RpcError> {
        self.resolve_scope(None, ProjectArg::from_filter(args.get("project")))
            .map_err(|e| RpcError::new(INVALID_PARAMS, e))
    }

    /// The scope and its brief, as Markdown.
    fn prompt_brief(&self, args: &Arguments<'_>) -> Result<(Scope, String), RpcError> {
        let scope = self.prompt_scope(args)?;
        let brief = self
            .scope_brief(&scope, PROMPT_TODOS, Some(PROMPT_FINDINGS))
            .map_err(|e| RpcError::new(INTERNAL_ERROR, e))?;
        Ok((scope, render_brief_markdown(&brief)))
    }
}

/// "project `name`", or "all projects" when the scope has none.
fn project_label(scope: &Scope) -> String {
    scope.ctx.project.as_deref().map_or_else(
        || "all projects".to_string(),
        |p| format!("project `{}`", sanitize_plain_text(p)),
    )
}

fn resume_work(server: &McpServer, args: &Arguments<'_>) -> Result<String, RpcError> {
    let (scope, brief) = server.prompt_brief(args)?;
    Ok(format!(
        "I am resuming work on {}. Below is taskvoice's brief of its open tasks (▶ marks tasks in progress) and recent findings.\n\n\
         Summarize where things stand: what is in progress, what is due soon and what the findings rule out. Then suggest the next step. \
         Before proposing an approach, check with search_findings whether it was tried already.\n\n{brief}",
        project_label(&scope)
    ))
}

fn plan_next(server: &McpServer, args: &Arguments<'_>) -> Result<String, RpcError> {
    let (scope, brief) = server.prompt_brief(args)?;
    let focus = args
        .get("focus")
        .map(|f| format!(", focusing on: {}", sanitize_plain_text(f)))
        .unwrap_or_default();
    let changes = if server.options.read_only {
        "This taskvoice server is read-only, so suggest changes instead of making them."
    } else {
        "Do not change any task until I agree; then use start_todo, update_todo or snooze_todo."
    };
    Ok(format!(
        "Help me choose what to work on next in {}{focus}. From the open tasks below, pick up to three to do next, in order, and say why: \
         weigh due dates, priority, tasks already in progress (▶) and what the findings say. \
         Point out tasks that look stale, duplicated or blocked. {changes}\n\n{brief}",
        project_label(&scope)
    ))
}

fn log_dead_end(server: &McpServer, args: &Arguments<'_>) -> Result<String, RpcError> {
    let scope = server.prompt_scope(args)?;
    let what = sanitize_plain_text(args.get("what").unwrap_or_default());
    // Name the project only when the caller chose it; otherwise log_finding resolves it from
    // `cwd` exactly as for any other call.
    let project = match (args.get("project"), scope.ctx.project.as_deref()) {
        (Some(_), Some(project)) => {
            format!(" and `project` set to `{}`", sanitize_plain_text(project))
        }
        _ => String::new(),
    };
    Ok(format!(
        "Record this dead end in taskvoice so that nobody tries it again: {what}\n\n\
         First call search_findings with a few key words from it to see whether it is recorded already; if it is, show me that finding instead of adding another. \
         Otherwise call log_finding with a one-line description of what was tried and why it did not work (keep measurements, versions and error names), \
         with `cwd` set to the workspace root{project}."
    ))
}
