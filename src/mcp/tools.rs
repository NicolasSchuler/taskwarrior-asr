//! The MCP tool table: one row per tool drives `tools/list`, dispatch, `--read-only` and the
//! list of tools a client may approve without asking. Add a tool by adding a row.

use serde_json::{Value, json};

use super::McpServer;
use super::arguments::{
    AddTodo, GetMeeting, ListMeetings, ListTodos, LogFinding, MAX_LIST_LIMIT, NoArguments,
    ProjectContext, SearchFindings, SnoozeTodo, Status, Target, UpdateTodo, decode,
};
use super::protocol::ProtocolVersion;
use super::{DEFAULT_CONTEXT_FINDINGS, DEFAULT_CONTEXT_TODOS, TaskAction};
use crate::context::code_ref::MAX_CODE_REFS;

/// Whether a tool only reads or also changes tasks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Access {
    Read,
    /// Changes tasks. `destructive` changes or removes existing values (as opposed to only adding
    /// new tasks); `idempotent` repeats have no further effect. Both are MCP annotation hints.
    Write {
        destructive: bool,
        idempotent: bool,
    },
}

/// One MCP tool.
pub(super) struct ToolSpec {
    pub name: &'static str,
    /// Display name for clients (`title`, `annotations.title`).
    pub title: &'static str,
    pub description: &'static str,
    pub access: Access,
    /// A client may run it without asking: it only reads tasks and findings. Meeting tools are
    /// left out because summaries and transcripts may be private.
    pub auto_approve: bool,
    pub input_schema: fn() -> Value,
    pub output_schema: fn() -> Value,
    /// Decode arguments without running the tool (for tests of the published schema).
    #[cfg(test)]
    pub check: fn(Value) -> Result<(), String>,
    pub call: fn(&McpServer, Value) -> Result<Value, String>,
}

impl ToolSpec {
    pub fn writes(&self) -> bool {
        matches!(self.access, Access::Write { .. })
    }

    /// The `tools/list` entry, with the fields `version` defines.
    pub fn definition(&self, version: ProtocolVersion) -> Value {
        let mut tool = json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": (self.input_schema)(),
        });
        if version.has_tool_annotations() {
            let mut annotations = json!({
                "title": self.title,
                "readOnlyHint": !self.writes(),
                "openWorldHint": false,
            });
            if let Access::Write {
                destructive,
                idempotent,
            } = self.access
            {
                annotations["destructiveHint"] = json!(destructive);
                annotations["idempotentHint"] = json!(idempotent);
            }
            tool["annotations"] = annotations;
        }
        if version.has_structured_content() {
            tool["title"] = json!(self.title);
            tool["outputSchema"] = (self.output_schema)();
        }
        tool
    }
}

pub(super) fn find(name: &str) -> Option<&'static ToolSpec> {
    TOOLS.iter().find(|tool| tool.name == name)
}

/// Tools a client may allow without asking: they only read tasks and findings. Meeting tools
/// are left out because summaries and transcripts may be private.
pub fn auto_approved_tool_names() -> impl Iterator<Item = &'static str> {
    TOOLS.iter().filter(|t| t.auto_approve).map(|t| t.name)
}

macro_rules! handler {
    ($args:ty, |$server:ident, $a:ident| $body:expr) => {
        (
            |args| decode::<$args>(args).map(drop),
            |$server, args| decode::<$args>(args).and_then(|$a| $body),
        )
    };
}

macro_rules! tool {
    (
        $name:literal, $title:literal, $access:expr, auto_approve: $auto:literal,
        $description:literal, $input:expr, $output:expr, $handler:expr $(,)?
    ) => {{
        const HANDLER: (
            fn(Value) -> Result<(), String>,
            fn(&McpServer, Value) -> Result<Value, String>,
        ) = $handler;
        ToolSpec {
            name: $name,
            title: $title,
            description: $description,
            access: $access,
            auto_approve: $auto,
            input_schema: $input,
            output_schema: $output,
            #[cfg(test)]
            check: HANDLER.0,
            call: HANDLER.1,
        }
    }};
}

const ADDS: Access = Access::Write {
    destructive: false,
    idempotent: false,
};

pub(super) static TOOLS: &[ToolSpec] = &[
    tool!(
        "get_project_context",
        "Project context",
        Access::Read,
        auto_approve: true,
        "Start here: the project's most urgent open tasks (ID, UUID, description, dates, priority, tags) and its most recent findings. The counts cover everything; `has_more_todos` and `has_more_findings` say when list_todos or search_findings would return more.",
        project_context_input,
        project_context_output,
        handler!(ProjectContext, |s, a| s.tool_get_project_context(a)),
    ),
    tool!(
        "list_todos",
        "List tasks",
        Access::Read,
        auto_approve: true,
        "List the project's tasks by status, tag or words in the text. Findings are left out unless `tag` is the finding tag.",
        list_todos_input,
        list_todos_output,
        handler!(ListTodos, |s, a| s.tool_list_todos(a)),
    ),
    tool!(
        "search_findings",
        "Search findings",
        Access::Read,
        auto_approve: true,
        "Search findings (notes on what was tried, measured or decided) by exact words, tags, dates or Git branch, newest first. Check before repeating an experiment or approach.",
        search_findings_input,
        findings_output,
        handler!(SearchFindings, |s, a| s.tool_search_findings(a)),
    ),
    tool!(
        "add_todo",
        "Add task",
        ADDS,
        auto_approve: false,
        "Add a task to the project. Saved without review; `taskvoice undo` reverts it.",
        add_todo_input,
        create_output,
        handler!(AddTodo, |s, a| s.tool_add_todo(a)),
    ),
    tool!(
        "log_finding",
        "Log finding",
        ADDS,
        auto_approve: false,
        "Save a finding: what was tried, measured, decided or ruled out. The current Git branch and commit are attached when enabled, and `refs` point it to the code it is about. Saved without review; `taskvoice undo` reverts it.",
        log_finding_input,
        create_output,
        handler!(LogFinding, |s, a| s.tool_log_finding(a)),
    ),
    tool!(
        "update_todo",
        "Update task",
        Access::Write { destructive: true, idempotent: false },
        auto_approve: false,
        "Change a task's description, project, due or wait date, priority or tags, or add a note. `taskvoice undo` reverts it.",
        update_todo_input,
        change_output,
        handler!(UpdateTodo, |s, a| s.tool_update_todo(a)),
    ),
    tool!(
        "complete_todo",
        "Complete task",
        Access::Write { destructive: true, idempotent: true },
        auto_approve: false,
        "Mark a task done. `taskvoice undo` reverts it.",
        target_input,
        change_output,
        handler!(Target, |s, a| s.task_action(a, TaskAction::Complete)),
    ),
    tool!(
        "start_todo",
        "Start task",
        Access::Write { destructive: false, idempotent: true },
        auto_approve: false,
        "Mark a task as being worked on now (`task start`).",
        target_input,
        change_output,
        handler!(Target, |s, a| s.task_action(a, TaskAction::Start)),
    ),
    tool!(
        "stop_todo",
        "Stop task",
        Access::Write { destructive: false, idempotent: true },
        auto_approve: false,
        "Stop working on a task (`task stop`).",
        target_input,
        change_output,
        handler!(Target, |s, a| s.task_action(a, TaskAction::Stop)),
    ),
    tool!(
        "snooze_todo",
        "Snooze task",
        Access::Write { destructive: true, idempotent: true },
        auto_approve: false,
        "Hide a task until a date (Taskwarrior `wait`). A date in the past is accepted with a warning and hides nothing.",
        snooze_todo_input,
        change_output,
        handler!(SnoozeTodo, |s, a| s.tool_snooze_todo(a)),
    ),
    tool!(
        "list_projects_summary",
        "Project summary",
        Access::Read,
        auto_approve: true,
        "Every project with its open, active, overdue, waiting and stale task counts.",
        no_input,
        projects_output,
        handler!(NoArguments, |s, _a| s.tool_list_projects_summary()),
    ),
    tool!(
        "list_meetings",
        "List meetings",
        Access::Read,
        auto_approve: false,
        "Recorded meetings of the project, newest first: ID, date, duration, attendees, number of decisions and the notes file. `query` searches titles, attendees, summaries, decisions and transcripts.",
        list_meetings_input,
        meetings_output,
        handler!(ListMeetings, |s, a| s.tool_list_meetings(a)),
    ),
    tool!(
        "get_meeting",
        "Get meeting",
        Access::Read,
        auto_approve: false,
        "One recorded meeting: summary, decisions, topics, open questions, bookmarks, the tasks saved from it and its notes as Markdown; the transcript only with `include_transcript`.",
        get_meeting_input,
        meeting_output,
        handler!(GetMeeting, |s, a| s.tool_get_meeting(a)),
    ),
];

// ---- Input schemas ------------------------------------------------------------------------

fn object(properties: Value, required: &[&str]) -> Value {
    let mut schema = json!({
        "type": "object",
        "properties": properties,
        "additionalProperties": false,
    });
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    schema
}

fn text(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

fn flag(description: &str) -> Value {
    json!({ "type": "boolean", "description": description })
}

fn limit(default: usize, what: &str) -> Value {
    json!({
        "type": "integer", "minimum": 1, "maximum": MAX_LIST_LIMIT,
        "description": format!("Most {what} to return (default {default})."),
    })
}

fn tag_list(description: &str) -> Value {
    json!({ "type": "array", "items": { "type": "string" }, "description": description })
}

const CWD: &str = "The workspace root (or any folder in the repository). Selects the project; pass it on every call.";
const PROJECT: &str = "A Taskwarrior project instead of the one `cwd` selects.";
const ALL_PROJECTS: &str = "Search every project instead of only the selected one.";
const TARGET_CWD: &str = "The workspace root. The task must belong to its project unless `any_project` is true, and the project's Markdown brief is refreshed.";
const ANY_PROJECT: &str = "Allow changing a task outside the selected project (default false).";
const ID_OR_UUID: &str =
    "The task's UUID (preferred: IDs change) or its numeric ID, as a number or a string.";
const DATE: &str = "`YYYY-MM-DD`, `YYYY-MM-DDTHH:MM[:SS]`, `today`, `tomorrow`, a weekday such as `friday` or `next friday` (the next one, never today), `next week` (in 7 days), `+3d` or `+2w`.";

fn priority(clearable: bool) -> Value {
    let mut values = vec!["H", "M", "L"];
    let mut description = "H, M or L (any letter case).".to_string();
    if clearable {
        values.push("");
        description.push_str(" An empty string removes the priority.");
    }
    json!({ "type": "string", "enum": values, "description": description })
}

fn project_context_input() -> Value {
    object(
        json!({
            "cwd": text(CWD),
            "project": text(PROJECT),
            "include_findings": flag("Include recent findings (default true)."),
            "limit": limit(DEFAULT_CONTEXT_TODOS, "open tasks, most urgent first,"),
            "findings_limit": limit(DEFAULT_CONTEXT_FINDINGS, "findings, newest first,"),
        }),
        &[],
    )
}

fn list_todos_input() -> Value {
    let statuses: Vec<&str> = Status::ALL.iter().map(|s| s.as_str()).collect();
    object(
        json!({
            "cwd": text(CWD),
            "project": text(PROJECT),
            "status": { "type": "string", "enum": statuses, "description": "Which tasks (default pending)." },
            "tag": text("Only tasks with this tag (without `+`)."),
            "query": text("Only tasks whose description, project, tags or notes contain every word; exact and case-insensitive (`LR`, `C++`, `--flag` work). Put a phrase in double quotes."),
            "limit": limit(super::DEFAULT_LIST_LIMIT, "tasks"),
        }),
        &[],
    )
}

fn search_findings_input() -> Value {
    object(
        json!({
            "query": text("Words that must all appear in the description, project, tags or notes; exact and case-insensitive (`LR`, `C++`, `lr=1e-2` work). Put a phrase in double quotes. Leave out to list the newest."),
            "tags": tag_list("Only findings with every one of these tags."),
            "since": text("Logged on or after: `YYYY-MM-DD`, `today`, `yesterday` or a number of days back (`7`)."),
            "until": text("Logged on or before, in the same forms as `since`."),
            "branch": text("Only findings logged on this Git branch."),
            "cwd": text(CWD),
            "project": text(PROJECT),
            "all_projects": flag(ALL_PROJECTS),
            "limit": limit(super::DEFAULT_LIST_LIMIT, "findings"),
        }),
        &[],
    )
}

fn add_todo_input() -> Value {
    object(
        json!({
            "description": text("What to do, in one line."),
            "cwd": text(CWD),
            "project": text("A project instead of the one `cwd` selects; an empty string saves the task without a project."),
            "due": text(&format!("Due date: {DATE}")),
            "wait": text(&format!("Hide the task until: {DATE}")),
            "priority": priority(false),
            "tags": tag_list("Tags to add (without `+`)."),
        }),
        &["description"],
    )
}

fn log_finding_input() -> Value {
    object(
        json!({
            "description": text("The finding, in one or two sentences."),
            "cwd": text(CWD),
            "project": text("A project instead of the one `cwd` selects; an empty string saves it without a project."),
            "tags": tag_list("Tags to add besides the finding tag (without `+`)."),
            "refs": {
                "type": "array",
                "items": { "type": "string" },
                "maxItems": MAX_CODE_REFS,
                "description": "Code the finding is about: files or folders in the repository, relative to `cwd` or the repository root, each optionally with a line or range (`src/x.rs:42`, `src/x.rs:40-52`). Saved as `ref: PATH:LINE@COMMIT` notes."
            },
        }),
        &["description"],
    )
}

fn id_or_uuid() -> Value {
    json!({ "type": ["string", "integer"], "description": ID_OR_UUID })
}

fn update_todo_input() -> Value {
    object(
        json!({
            "id_or_uuid": id_or_uuid(),
            "description": text("New description."),
            "project": text("Move to this project; an empty string removes the project."),
            "due": text(&format!("New due date: {DATE} An empty string removes it.")),
            "wait": text(&format!("Hide until: {DATE} An empty string removes it.")),
            "priority": priority(true),
            "add_tags": tag_list("Tags to add."),
            "remove_tags": tag_list("Tags to remove."),
            "annotate": text("A note to add to the task."),
            "any_project": flag(ANY_PROJECT),
            "cwd": text(TARGET_CWD),
        }),
        &["id_or_uuid"],
    )
}

fn target_input() -> Value {
    object(
        json!({
            "id_or_uuid": id_or_uuid(),
            "any_project": flag(ANY_PROJECT),
            "cwd": text(TARGET_CWD),
        }),
        &["id_or_uuid"],
    )
}

fn snooze_todo_input() -> Value {
    object(
        json!({
            "id_or_uuid": id_or_uuid(),
            "wait": text(&format!("Hide the task until: {DATE}")),
            "any_project": flag(ANY_PROJECT),
            "cwd": text(TARGET_CWD),
        }),
        &["id_or_uuid", "wait"],
    )
}

fn no_input() -> Value {
    object(json!({}), &[])
}

fn list_meetings_input() -> Value {
    object(
        json!({
            "query": text("Words that must all appear in the title, attendees, summary, decisions or transcript."),
            "cwd": text(CWD),
            "project": text(PROJECT),
            "all_projects": flag("List meetings of every project."),
            "limit": limit(super::DEFAULT_MEETING_LIST_LIMIT, "meetings"),
        }),
        &[],
    )
}

fn get_meeting_input() -> Value {
    object(
        json!({
            "id": text("Meeting ID, a unique start of one, or `latest` (default)."),
            "cwd": text(CWD),
            "project": text(PROJECT),
            "all_projects": flag("Look in every project."),
            "include_transcript": flag("Include the full transcript (default false)."),
        }),
        &[],
    )
}

// ---- Output schemas -----------------------------------------------------------------------
// Results must conform (MCP 2025-06-18). Extra fields are allowed so results can grow.

fn nullable(kind: &str) -> Value {
    json!({ "type": [kind, "null"] })
}

fn result(properties: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": properties, "required": required })
}

fn scope() -> Value {
    result(
        json!({
            "project": nullable("string"),
            "source": { "type": "string" },
            "reason": { "type": "string" },
            "directory": nullable("string"),
        }),
        &["project", "source", "reason"],
    )
}

fn task_item() -> Value {
    result(
        json!({
            "id": nullable("integer"),
            "uuid": { "type": "string" },
            "description": { "type": "string" },
            "status": { "type": "string" },
            "project": nullable("string"),
            "due": nullable("string"),
            "wait": { "type": "string" },
            "start": { "type": "string" },
            "priority": nullable("string"),
            "tags": { "type": "array", "items": { "type": "string" } },
            "annotations": { "type": "array", "items": { "type": "string" } },
            "links": list_of(result(
                json!({
                    "tracker": { "type": "string" },
                    "id": { "type": "string" },
                    "url": { "type": "string" },
                }),
                &["tracker"],
            )),
        }),
        &["uuid", "description", "tags"],
    )
}

fn finding_item() -> Value {
    result(
        json!({
            "uuid": { "type": "string" },
            "description": { "type": "string" },
            "project": nullable("string"),
            "logged_at": nullable("string"),
            "tags": { "type": "array", "items": { "type": "string" } },
            "annotations": { "type": "array", "items": { "type": "string" } },
        }),
        &["uuid", "description", "tags"],
    )
}

fn list_of(item: Value) -> Value {
    json!({ "type": "array", "items": item })
}

fn count() -> Value {
    json!({ "type": "integer", "minimum": 0 })
}

fn project_context_output() -> Value {
    result(
        json!({
            "project": nullable("string"),
            "finding_tag": { "type": "string" },
            "scope": scope(),
            "todo_count": count(),
            "todos": list_of(task_item()),
            "has_more_todos": { "type": "boolean" },
            "finding_count": count(),
            "findings": list_of(finding_item()),
            "has_more_findings": { "type": "boolean" },
        }),
        &[
            "project",
            "scope",
            "todo_count",
            "todos",
            "has_more_todos",
            "finding_count",
            "findings",
            "has_more_findings",
        ],
    )
}

fn list_todos_output() -> Value {
    result(
        json!({
            "project": nullable("string"),
            "status": { "type": "string" },
            "query": nullable("string"),
            "scope": scope(),
            "total_count": count(),
            "count": count(),
            "has_more": { "type": "boolean" },
            "todos": list_of(task_item()),
        }),
        &["scope", "total_count", "count", "has_more", "todos"],
    )
}

fn findings_output() -> Value {
    result(
        json!({
            "project": nullable("string"),
            "finding_tag": { "type": "string" },
            "query": nullable("string"),
            "scope": scope(),
            "total_count": count(),
            "count": count(),
            "has_more": { "type": "boolean" },
            "findings": list_of(finding_item()),
        }),
        &["scope", "total_count", "count", "has_more", "findings"],
    )
}

fn write_fields(mut properties: Value) -> Value {
    for (key, value) in [
        ("scope", scope()),
        ("undo_available", json!({ "type": "boolean" })),
        ("synced_markdown", nullable("string")),
        ("sync_warning", json!({ "type": "string" })),
        ("wait_warning", json!({ "type": "string" })),
    ] {
        properties[key] = value;
    }
    properties
}

fn create_output() -> Value {
    result(
        write_fields(json!({
            "item": { "type": "object" },
            "finding_tag": { "type": "string" },
        })),
        &["item", "scope", "undo_available"],
    )
}

fn change_output() -> Value {
    result(
        write_fields(json!({
            "uuid": { "type": "string" },
            "id": nullable("integer"),
            "description": { "type": "string" },
            "warning": nullable("string"),
        })),
        &["uuid", "scope", "undo_available"],
    )
}

fn projects_output() -> Value {
    result(
        json!({
            "count": count(),
            "projects": list_of(result(
                json!({
                    "project": { "type": "string" },
                    "open": count(),
                    "active": count(),
                    "overdue": count(),
                    "waiting": count(),
                    "stale": count(),
                }),
                &["project", "open"],
            )),
        }),
        &["count", "projects"],
    )
}

fn meetings_output() -> Value {
    result(
        json!({
            "project": nullable("string"),
            "query": nullable("string"),
            "scope": scope(),
            "total_count": count(),
            "count": count(),
            "has_more": { "type": "boolean" },
            "meetings": list_of(json!({ "type": "object" })),
        }),
        &["scope", "total_count", "count", "has_more", "meetings"],
    )
}

fn meeting_output() -> Value {
    result(
        json!({
            "id": { "type": "string" },
            "title": { "type": "string" },
            "project": nullable("string"),
            "scope": scope(),
            "transcript": nullable("string"),
            "markdown": { "type": "string" },
        }),
        &["id", "title", "scope", "markdown"],
    )
}
