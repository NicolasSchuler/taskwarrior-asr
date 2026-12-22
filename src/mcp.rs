//! The stdio MCP server (`taskvoice mcp`): JSON-RPC 2.0 over newline-delimited stdin/stdout,
//! exposing Taskwarrior tasks, findings and meeting sessions to coding agents as tools, prompts
//! and resources.
//!
//! `transport` owns JSON-RPC framing, dispatch and the session; `protocol` the MCP revisions,
//! from the `initialize` era to 2026-07-28's per-request `_meta`. `tools`, `prompts` and
//! `resources` are tables (one row per tool, prompt or resource template), `completion`
//! completes their arguments, `arguments` decodes each tool call into typed inputs and `scope`
//! decides which project a request works in. This module performs the operations. Writes go
//! through the recorded commit path. The server never records audio or calls ASR or the LLM.

mod arguments;
mod completion;
mod prompts;
mod protocol;
mod resources;
mod scope;
#[cfg(test)]
mod tests;
mod tools;
mod transport;

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use chrono::{Local, NaiveDateTime};
use serde_json::{Value, json};

use crate::cli::resolve_cli_date;
use crate::config::Config;
use crate::context::code_ref::code_ref_annotations;
use crate::context::{
    BriefFinding, BriefTask, GitCache, ProjectBrief, ResolvedContext, build_project_brief,
    render_brief_markdown, sync_markdown_if_configured,
};
use crate::domain::{
    CommitOptions, DEFAULT_WAIT_TIME, DirectChange, ItemKind, PatchField, StructuredItem,
    TaskPatch, TaskUpdate, TwTask, sanitize_tag,
};
use crate::history::CommittedItem;
use crate::meeting::render_meeting_markdown;
use crate::meeting::store::{
    MeetingListEntry, list_meeting_entries, list_meeting_sessions, load_meeting_session_scoped,
};
use crate::taskwarrior::{TaskwarriorClient, project_matches_scope, short_id};
use crate::text::search::{FindingFilter, SearchQuery, parse_date_bound};
use crate::ui::sanitize_display_text;
use arguments::{
    AddTodo, GetMeeting, ListMeetings, ListTodos, LogFinding, ProjectContext, SearchFindings,
    SnoozeTodo, Target, UpdateTodo,
};
use scope::{ProjectArg, Scope};
use tools::ToolSpec;
use transport::Session;

pub use tools::auto_approved_tool_names;

/// `limit` of `list_todos` and `search_findings` when the caller passes none.
const DEFAULT_LIST_LIMIT: usize = 50;
/// `limit` of `list_meetings` when the caller passes none.
const DEFAULT_MEETING_LIST_LIMIT: usize = 20;
/// Open tasks in `get_project_context` and the context resource when the caller passes none.
const DEFAULT_CONTEXT_TODOS: usize = 30;
/// Findings in `get_project_context` and the context resource when the caller passes none.
const DEFAULT_CONTEXT_FINDINGS: usize = 10;

enum TaskAction {
    Complete,
    Start,
    Stop,
}

/// Limits chosen when the server starts (`taskvoice mcp --read-only --lock-project NAME`) and
/// the client's project folder.
#[derive(Debug, Clone, Default)]
pub struct McpOptions {
    /// Refuse every tool that changes tasks, and leave them out of `tools/list`.
    pub read_only: bool,
    /// Confine every call to this project and its subprojects.
    pub lock_project: Option<String>,
    /// The client's project folder (`CLAUDE_PROJECT_DIR`), used when a call passes no `cwd`.
    pub client_project_dir: Option<PathBuf>,
}

/// Built-in stdio JSON-RPC 2.0 MCP server (`taskvoice mcp`).
pub struct McpServer {
    pub config: Config,
    /// State directory holding the undo journal and meeting sessions.
    pub state_dir: PathBuf,
    /// Directory the server was started in; used to resolve context when a call passes no `cwd`
    /// and the client names no project folder.
    pub default_cwd: PathBuf,
    /// Project from `-p` at startup; applies when a call passes neither `cwd` nor `project`.
    pub default_project: Option<String>,
    pub tw: TaskwarriorClient,
    options: McpOptions,
    session: Mutex<Session>,
    /// Git metadata per directory, so calls in the same repository do not run `git` again.
    git: GitCache,
}

impl McpServer {
    pub fn new(
        config: Config,
        state_dir: PathBuf,
        default_cwd: PathBuf,
        default_project: Option<String>,
        tw: TaskwarriorClient,
    ) -> Self {
        Self {
            config,
            state_dir,
            default_cwd,
            default_project: default_project
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            tw,
            options: McpOptions::default(),
            session: Mutex::new(Session::default()),
            git: GitCache::default(),
        }
    }

    /// Apply startup limits. A `-p` project outside `--lock-project` is an error.
    pub fn with_options(mut self, options: McpOptions) -> anyhow::Result<Self> {
        if let (Some(lock), Some(startup)) = (&options.lock_project, &self.default_project)
            && !project_matches_scope(Some(startup), lock)
        {
            anyhow::bail!(
                "`-p {startup}` is outside `--lock-project {lock}`; drop one or make them agree"
            );
        }
        self.options = options;
        Ok(self)
    }

    fn session(&self) -> MutexGuard<'_, Session> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Server `instructions` for `initialize`: when to use the tools and how to call them.
    fn instructions(&self) -> String {
        let mut text = String::from(
            "taskvoice holds this project's Taskwarrior tasks and findings (short notes on what was tried, measured, decided or ruled out). \
             Use it when the user mentions tasks, deadlines or progress, and call search_findings before repeating an experiment or approach. \
             Pass `cwd` set to the workspace root on every call; each result's `scope` says which project was used and why. \
             Lists are capped: check `has_more` (`has_more_todos` in get_project_context) and narrow with `query`, filters or `limit`.",
        );
        if self.options.read_only {
            text.push_str(
                " This server is read-only: it can list and search but not change tasks.",
            );
        } else {
            text.push_str(
                " Offer complete_todo when a tracked task is finished and log_finding when a result is worth keeping. \
                 Prefer UUIDs to numeric IDs, which change. \
                 Changes are saved without review and can be reverted with `taskvoice undo`; nothing can be deleted.",
            );
        }
        if let Some(lock) = &self.options.lock_project {
            text.push_str(&format!(
                " This server is locked to project `{lock}`; other projects are refused."
            ));
        }
        text
    }

    /// Run a tool. `--read-only` refuses writers here, not only by hiding them from the list.
    fn call_tool(&self, tool: &ToolSpec, args: Value) -> Result<Value, String> {
        if self.options.read_only && tool.writes() {
            return Err(format!(
                "Refused: `{}` changes tasks, and this server is read-only (taskvoice mcp --read-only).",
                tool.name
            ));
        }
        (tool.call)(self, args)
    }

    fn project_brief(&self, args: ProjectContext) -> Result<(ProjectBrief, Scope), String> {
        let scope = self.resolve_scope(
            args.cwd.as_deref(),
            ProjectArg::from_filter(args.project.as_deref()),
        )?;
        let findings = args
            .include_findings
            .unwrap_or(true)
            .then(|| args.findings_limit.unwrap_or(DEFAULT_CONTEXT_FINDINGS));
        let brief = self.scope_brief(
            &scope,
            args.limit.unwrap_or(DEFAULT_CONTEXT_TODOS),
            findings,
        )?;
        Ok((brief, scope))
    }

    /// The brief of `scope`: the `todos` most urgent open tasks and, unless `findings` is
    /// `None`, that many recent findings.
    fn scope_brief(
        &self,
        scope: &Scope,
        todos: usize,
        findings: Option<usize>,
    ) -> Result<ProjectBrief, String> {
        let query = scope.ctx.query_scope(false).map_err(|e| e.to_string())?;
        build_project_brief(
            &self.tw,
            query.project(),
            &scope.ctx.finding_tag,
            findings.is_some(),
            findings.unwrap_or(0),
            Some(todos),
        )
        .map_err(|e| format!("Failed to read Taskwarrior context: {e}"))
    }

    fn current_context_markdown(&self) -> Result<String, String> {
        let (brief, _) = self.project_brief(ProjectContext {
            cwd: None,
            project: None,
            include_findings: None,
            limit: None,
            findings_limit: None,
        })?;
        Ok(render_brief_markdown(&brief))
    }

    fn tool_get_project_context(&self, args: ProjectContext) -> Result<Value, String> {
        let (brief, scope) = self.project_brief(args)?;
        Ok(json!({
            "project": brief.project,
            "finding_tag": brief.finding_tag,
            "scope": scope.describe(false),
            "todo_count": brief.todo_count,
            "todos": brief.todos,
            "has_more_todos": brief.todo_count > brief.todos.len(),
            "finding_count": brief.finding_count,
            "findings": brief.findings,
            "has_more_findings": brief.finding_count > brief.findings.len(),
        }))
    }

    fn tool_list_todos(&self, args: ListTodos) -> Result<Value, String> {
        let status = args.status.as_str();
        let tag = args
            .tag
            .as_deref()
            .map(|t| sanitize_tag(t).ok_or("Invalid Taskwarrior tag"))
            .transpose()?;
        let query = parse_query(args.query.as_deref())?;
        let limit = args.limit.unwrap_or(DEFAULT_LIST_LIMIT);
        let scope = self.resolve_scope(
            args.cwd.as_deref(),
            ProjectArg::from_filter(args.project.as_deref()),
        )?;
        let ctx = &scope.ctx;
        let query_scope = ctx.query_scope(false).map_err(|e| e.to_string())?;
        let mut tasks = self
            .tw
            .export_tasks(query_scope.project(), Some(status), tag.as_deref())
            .map_err(|e| format!("Failed to list tasks: {e}"))?;

        if status == "all" {
            tasks.retain(|t| t.status != "deleted");
        }
        // A pending task carrying the finding tag is still an open task.
        if tag.as_deref() != Some(&ctx.finding_tag) {
            tasks.retain(|t| t.status != "completed" || !t.tags.contains(&ctx.finding_tag));
        }
        if let Some(query) = &query {
            tasks.retain(|t| query.matches_task(t));
        }

        let total_count = tasks.len();
        tasks.truncate(limit);
        let items: Vec<BriefTask> = tasks.iter().map(BriefTask::from).collect();
        Ok(json!({
            "project": ctx.project,
            "status": status,
            "query": args.query,
            "scope": scope.describe(false),
            "total_count": total_count,
            "count": items.len(),
            "has_more": total_count > items.len(),
            "todos": items
        }))
    }

    fn tool_search_findings(&self, args: SearchFindings) -> Result<Value, String> {
        let (scope, mut matched) = self.matching_findings(&args)?;
        let ctx = &scope.ctx;
        let scope_project = ctx
            .query_scope(args.all_projects)
            .map_err(|e| e.to_string())?
            .project();
        let total_count = matched.len();
        matched.truncate(args.limit.unwrap_or(DEFAULT_LIST_LIMIT));

        Ok(json!({
            "project": scope_project,
            "finding_tag": ctx.finding_tag,
            "query": args.query,
            "scope": scope.describe(args.all_projects),
            "total_count": total_count,
            "count": matched.len(),
            "has_more": total_count > matched.len(),
            "findings": matched
        }))
    }

    /// Every finding `args` asks for (ignoring `limit`), newest first, and where they were
    /// searched.
    fn matching_findings(
        &self,
        args: &SearchFindings,
    ) -> Result<(Scope, Vec<BriefFinding>), String> {
        self.refuse_when_locked(args.all_projects, "all_projects")?;
        let query = parse_query(args.query.as_deref())?;
        let today = Local::now().date_naive();
        let bound = |raw: Option<&str>| raw.map(|r| parse_date_bound(r, today)).transpose();
        let filter = FindingFilter {
            tags: args.tags.clone(),
            since: bound(args.since.as_deref())?,
            until: bound(args.until.as_deref())?,
            branch: args
                .branch
                .as_deref()
                .map(str::trim)
                .filter(|b| !b.is_empty())
                .map(str::to_owned),
        };
        let scope = self.resolve_scope(
            args.cwd.as_deref(),
            ProjectArg::from_filter(args.project.as_deref()),
        )?;
        let ctx = &scope.ctx;
        let scope_project = ctx
            .query_scope(args.all_projects)
            .map_err(|e| e.to_string())?
            .project();

        let mut tasks = self
            .tw
            .export_tasks(scope_project, Some("completed"), Some(&ctx.finding_tag))
            .map_err(|e| format!("Failed to search findings: {e}"))?;
        tasks.sort_by(|a, b| b.completed_at().cmp(a.completed_at()));

        let matched = tasks
            .iter()
            .filter(|t| filter.matches(t) && query.as_ref().is_none_or(|q| q.matches_task(t)))
            .map(BriefFinding::from)
            .collect();
        Ok((scope, matched))
    }

    fn tool_add_todo(&self, args: AddTodo) -> Result<Value, String> {
        let due = args
            .due
            .as_deref()
            .map(|raw| resolve_cli_date(raw, &self.config.behavior.default_due_time))
            .transpose()
            .map_err(|e| e.to_string())?;
        let wait = args
            .wait
            .as_deref()
            .map(|raw| resolve_cli_date(raw, DEFAULT_WAIT_TIME))
            .transpose()
            .map_err(|e| e.to_string())?;
        let item = StructuredItem {
            kind: ItemKind::Todo,
            description: args.description,
            target: None,
            project: args.project,
            due,
            wait: wait.clone(),
            priority: args.priority,
            tags: args.tags,
        };
        let mut result = self.create_item(args.cwd.as_deref(), item, &[])?;
        add_wait_warning(&mut result, wait.as_deref());
        Ok(result)
    }

    fn tool_log_finding(&self, args: LogFinding) -> Result<Value, String> {
        let item = StructuredItem {
            kind: ItemKind::Finding,
            description: args.description,
            target: None,
            project: args.project,
            due: None,
            wait: None,
            priority: None,
            tags: args.tags,
        };
        self.create_item(args.cwd.as_deref(), item, &args.refs)
    }

    /// Create `item`; a finding gets a `ref:` note per entry of `refs`, each checked against the
    /// repository of the call's scope and looked up from its folder, then from the root.
    fn create_item(
        &self,
        cwd: Option<&str>,
        item: StructuredItem,
        refs: &[String],
    ) -> Result<Value, String> {
        let is_finding = item.kind == ItemKind::Finding;
        let project = ProjectArg::from_create(item.project.as_deref());
        // An empty project saves the item without one; it must not pull settings from
        // `last_repo` or rewrite a repository Markdown mirror.
        let explicit_global = matches!(project, ProjectArg::Global);
        let scope = self.resolve_scope(cwd, project)?;
        let ctx = &scope.ctx;
        let action = if is_finding {
            "log finding"
        } else {
            "add task"
        };
        let base = scope
            .directory
            .as_deref()
            .or(ctx.repo_root.as_deref())
            .unwrap_or_else(|| Path::new("."));
        let code_refs =
            code_ref_annotations(refs, base, ctx, self.config.behavior.attach_git_context)
                .map_err(|e| format!("Failed to {action}: {e}"))?;
        let opts = CommitOptions::for_direct(&self.config, ctx, item.kind, explicit_global)
            .with_code_refs(code_refs);
        let batch = self
            .tw
            .commit_batch_with_source(&[item], &opts, &self.state_dir, Some("mcp"))
            .map_err(|e| format!("Failed to {action}: {e}"))?;
        let receipt = batch.items.first().map(CommittedItem::receipt_json).transpose()
            .map_err(|error| format!("Taskwarrior change applied. Could not serialize the receipt ({error}). Do not repeat the change."))?;
        let mut result = json!({
            "item": receipt,
            "undo_available": batch.undo_available(),
            "scope": scope.describe(false),
        });
        if explicit_global {
            result["synced_markdown"] = Value::Null;
        } else {
            self.sync_markdown(ctx, &mut result);
        }
        if is_finding {
            result["finding_tag"] = json!(ctx.finding_tag);
        }
        Ok(result)
    }

    /// Refresh the repository's Markdown brief: `synced_markdown` is its path (or null when none
    /// is configured), and a failure is reported as `sync_warning` instead of being hidden.
    fn sync_markdown(&self, ctx: &ResolvedContext, result: &mut Value) {
        match sync_markdown_if_configured(ctx, &self.tw) {
            Ok(path) => {
                result["synced_markdown"] = json!(path.map(|p| p.display().to_string()));
            }
            Err(error) => {
                result["synced_markdown"] = Value::Null;
                result["sync_warning"] = json!(sanitize_display_text(&format!(
                    "the change was saved, but the Markdown brief could not be updated: {error:#}"
                )));
            }
        }
    }

    fn tool_update_todo(&self, args: UpdateTodo) -> Result<Value, String> {
        // The new project is a destination, never permission to access the task.
        self.check_destination(args.project.as_deref())?;
        let resolve = |raw: Option<String>, default_time: &str| {
            raw.map(|value| {
                if value.trim().is_empty() {
                    Ok(String::new())
                } else {
                    resolve_cli_date(&value, default_time).map_err(|e| e.to_string())
                }
            })
            .transpose()
        };
        let due = resolve(args.due, &self.config.behavior.default_due_time)?;
        let wait = resolve(args.wait, DEFAULT_WAIT_TIME)?;
        // MCP clears a field with an empty string; from here on that is `PatchField::Clear`.
        let update = TaskUpdate {
            patch: TaskPatch {
                description: args.description,
                project: PatchField::from_input(args.project),
                due: PatchField::from_input(due),
                wait: PatchField::from_input(wait.clone()),
                priority: args.priority,
                add_tags: args.add_tags,
                remove_tags: args.remove_tags,
            },
            note: args.annotate,
        };
        if update.is_empty() {
            return Err("Failed to update task: no update fields supplied".into());
        }

        let scope = self.target_scope(args.cwd.as_deref(), args.any_project)?;
        let (task, confined) = self.confined_target(
            &args.id_or_uuid,
            args.any_project,
            &scope.ctx,
            "update task",
        )?;
        let item = self
            .record_change(
                &task,
                &DirectChange::Update(update),
                &scope.ctx,
                "mcp update_todo",
                confined,
            )
            .map_err(|e| format!("Failed to update task: {e}"))?;
        let mut result = self.change_result(&task, &item, &scope);
        result["updated"] = json!(task.uuid);
        add_wait_warning(&mut result, wait.as_deref().filter(|w| !w.is_empty()));
        Ok(result)
    }

    fn task_action(&self, args: Target, action: TaskAction) -> Result<Value, String> {
        let (kind, verb, field) = match action {
            TaskAction::Complete => (ItemKind::Complete, "complete", "completed"),
            TaskAction::Start => (ItemKind::Start, "start", "started"),
            TaskAction::Stop => (ItemKind::Stop, "stop", "stopped"),
        };
        let scope = self.target_scope(args.cwd.as_deref(), args.any_project)?;
        let (task, confined) = self.confined_target(
            &args.id_or_uuid,
            args.any_project,
            &scope.ctx,
            &format!("{verb} task"),
        )?;
        let item = self
            .commit_task_action(
                kind,
                &task,
                &scope.ctx,
                &format!("mcp {verb}_todo"),
                confined,
            )
            .map_err(|e| format!("Failed to {verb} task: {e}"))?;
        let mut result = self.change_result(&task, &item, &scope);
        result[field] = match action {
            TaskAction::Complete => json!(task.uuid),
            TaskAction::Start | TaskAction::Stop => json!(true),
        };
        Ok(result)
    }

    fn tool_snooze_todo(&self, args: SnoozeTodo) -> Result<Value, String> {
        let wait = resolve_cli_date(&args.wait, DEFAULT_WAIT_TIME).map_err(|e| e.to_string())?;
        let scope = self.target_scope(args.cwd.as_deref(), args.any_project)?;
        let (task, confined) = self.confined_target(
            &args.id_or_uuid,
            args.any_project,
            &scope.ctx,
            "snooze task",
        )?;
        let change = DirectChange::Snooze { wait: wait.clone() };
        let item = self
            .record_change(&task, &change, &scope.ctx, "mcp snooze_todo", confined)
            .map_err(|e| format!("Failed to snooze task: {e}"))?;
        let mut result = self.change_result(&task, &item, &scope);
        result["wait"] = json!(wait);
        add_wait_warning(&mut result, Some(&wait));
        Ok(result)
    }

    /// The scope of a change to an existing task.
    fn target_scope(&self, cwd: Option<&str>, any_project: bool) -> Result<Scope, String> {
        self.refuse_when_locked(any_project, "any_project")?;
        self.resolve_scope(cwd, ProjectArg::Omitted)
    }

    fn change_result(&self, task: &TwTask, item: &CommittedItem, scope: &Scope) -> Value {
        let mut result = json!({
            "uuid": task.uuid,
            "id": item.id,
            "description": item.description,
            "warning": item.warning,
            "undo_available": item.undo_available(),
            "scope": scope.describe(false),
        });
        self.sync_markdown(&scope.ctx, &mut result);
        result
    }

    /// Look up the task a mutation tool targets (`id_or_uuid`). When the resolved context has a
    /// project, a task outside it (and its subprojects) is refused unless the caller passes
    /// `any_project: true`, so a stale working-set ID from another repository cannot change it.
    /// On a locked server a task outside the lock reads exactly like a missing one.
    fn confined_target<'a>(
        &self,
        id_or_uuid: &str,
        any_project: bool,
        ctx: &'a ResolvedContext,
        action: &str,
    ) -> Result<(TwTask, Option<&'a str>), String> {
        let scope = ctx.query_scope(any_project).map_err(|e| e.to_string())?;
        let not_found = || format!("Failed to {action}: task `{id_or_uuid}` not found");
        let task = self
            .tw
            .fetch_task(id_or_uuid)
            .map_err(|e| format!("Failed to {action}: {e}"))?
            .ok_or_else(not_found)?;
        if let Some(lock) = self.options.lock_project.as_deref()
            && !project_matches_scope(task.project.as_deref(), lock)
        {
            return Err(not_found());
        }
        if let Some(scope) = scope.project()
            && !project_matches_scope(task.project.as_deref(), scope)
        {
            let label = task
                .id
                .filter(|&n| n > 0)
                .map(|n| format!("#{n}"))
                .unwrap_or_else(|| short_id(&task.uuid).to_string());
            let task_project = task
                .project
                .as_deref()
                .map(|p| format!("project `{p}`"))
                .unwrap_or_else(|| "no project".to_string());
            // Inside the lock but outside a narrower active project, such as a subproject's
            // repository: only another `cwd` reaches it.
            let hint = if self.options.lock_project.is_some() {
                "Pass a `cwd` in the task's project to change it."
            } else {
                "Pass `any_project: true` to change it anyway."
            };
            return Err(format!(
                "Refusing to {action}: task {label} (\"{}\") is in {task_project}, outside the active project `{scope}`. {hint}",
                task.description
            ));
        }
        Ok((task, scope.project()))
    }

    fn mutation_options(&self, ctx: &ResolvedContext) -> CommitOptions {
        CommitOptions::for_existing(&self.config, ctx, ctx.project.as_deref())
    }

    /// Apply a complete/start/stop through the recorded commit path so `undo` can revert it.
    fn commit_task_action(
        &self,
        kind: ItemKind,
        task: &TwTask,
        ctx: &ResolvedContext,
        source: &str,
        scope: Option<&str>,
    ) -> Result<CommittedItem, String> {
        let item = if kind == ItemKind::Complete {
            StructuredItem::complete(task.uuid.clone(), None)
        } else {
            StructuredItem {
                kind,
                description: String::new(),
                target: Some(task.uuid.clone()),
                project: None,
                due: None,
                wait: None,
                priority: None,
                tags: Vec::new(),
            }
        };
        let batch = self
            .tw
            .commit_batch_scoped(
                &[item],
                &self.mutation_options(ctx),
                &self.state_dir,
                Some(source),
                scope,
            )
            .map_err(|e| e.to_string())?;
        batch
            .items
            .into_iter()
            .next()
            .ok_or_else(|| "nothing was committed".to_string())
    }

    /// Apply an update or snooze as its own undo-history batch.
    fn record_change(
        &self,
        task: &TwTask,
        change: &DirectChange,
        ctx: &ResolvedContext,
        source: &str,
        scope: Option<&str>,
    ) -> Result<CommittedItem, String> {
        let batch = self
            .tw
            .apply_recorded_change_scoped(
                &task.uuid,
                change,
                &self.mutation_options(ctx),
                &self.state_dir,
                source,
                scope,
            )
            .map_err(|e| e.to_string())?;
        batch
            .items
            .into_iter()
            .next()
            .ok_or_else(|| "nothing was committed".to_string())
    }

    fn tool_list_projects_summary(&self) -> Result<Value, String> {
        let mut rows = self
            .tw
            .project_summaries()
            .map_err(|e| format!("Failed to list project summaries: {e}"))?;
        if let Some(lock) = &self.options.lock_project {
            rows.retain(|row| project_matches_scope(Some(&row.project), lock));
        }
        Ok(json!({
            "count": rows.len(),
            "projects": rows
        }))
    }

    fn tool_list_meetings(&self, args: ListMeetings) -> Result<Value, String> {
        self.refuse_when_locked(args.all_projects, "all_projects")?;
        let limit = args.limit.unwrap_or(DEFAULT_MEETING_LIST_LIMIT);
        let query = parse_query(args.query.as_deref())?;
        let scope = self.resolve_scope(
            args.cwd.as_deref(),
            ProjectArg::from_filter(args.project.as_deref()),
        )?;
        let scope_project = scope
            .ctx
            .query_scope(args.all_projects)
            .map_err(|e| e.to_string())?
            .project();

        let (total_count, entries): (usize, Vec<MeetingListEntry>) = if let Some(query) = &query {
            let mut sessions = list_meeting_sessions(&self.state_dir, scope_project, 0);
            sessions.retain(|m| {
                let mut fields = vec![m.title.as_str(), m.transcript.as_str()];
                fields.extend(m.project.as_deref());
                fields.extend(m.attendees.iter().map(String::as_str));
                if let Some(analysis) = &m.analysis {
                    fields.push(&analysis.summary);
                    fields.extend(analysis.key_decisions.iter().map(String::as_str));
                    fields.extend(analysis.open_questions.iter().map(String::as_str));
                }
                query.matches_fields(&fields)
            });
            let total = sessions.len();
            sessions.truncate(limit);
            (total, sessions.iter().map(MeetingListEntry::from).collect())
        } else {
            let mut entries = list_meeting_entries(&self.state_dir, scope_project, 0);
            let total = entries.len();
            entries.truncate(limit);
            (total, entries)
        };

        Ok(json!({
            "project": scope_project,
            "query": args.query,
            "scope": scope.describe(args.all_projects),
            "total_count": total_count,
            "count": entries.len(),
            "has_more": total_count > entries.len(),
            "meetings": entries
        }))
    }

    fn tool_get_meeting(&self, args: GetMeeting) -> Result<Value, String> {
        self.refuse_when_locked(args.all_projects, "all_projects")?;
        let id = args
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("latest");
        let include_transcript = args.include_transcript;
        let scope = self.resolve_scope(
            args.cwd.as_deref(),
            ProjectArg::from_filter(args.project.as_deref()),
        )?;
        let scope_project = scope
            .ctx
            .query_scope(args.all_projects)
            .map_err(|e| e.to_string())?
            .project();
        let id = match (self.options.lock_project.as_deref(), scope_project) {
            (Some(_), Some(project)) => self.locked_meeting_id(id, project)?,
            _ => id.to_string(),
        };
        let record = load_meeting_session_scoped(&self.state_dir, &id, scope_project)
            .map_err(|e| format!("Failed to load meeting `{id}`: {e}"))?;
        // The transcript is returned once, in `transcript`, not again inside `markdown`.
        let markdown = render_meeting_markdown(&record, false);

        Ok(json!({
            "id": record.id,
            "title": record.title,
            "created_at": record.created_at,
            "project": record.project,
            "scope": scope.describe(args.all_projects),
            "attendees": record.attendees,
            "duration_secs": record.duration_secs,
            "status": record.status,
            "bookmarks": record.bookmarks,
            "analysis": record.analysis,
            "markdown_path": record.markdown_path,
            "committed_task_count": record.committed_task_count,
            "committed_uuids": record.committed_uuids,
            "transcript": include_transcript.then_some(record.transcript),
            "markdown": markdown
        }))
    }

    /// On a locked server, the meeting that `id` (`latest`, an ID or an ID prefix) names among
    /// the project's own meetings only, so a meeting elsewhere reads exactly like a missing one.
    fn locked_meeting_id(&self, id: &str, project: &str) -> Result<String, String> {
        let entries = list_meeting_entries(&self.state_dir, Some(project), 0);
        let missing = || {
            format!(
                "Failed to load meeting `{id}`: no meeting `{id}` in project `{project}` (list_meetings shows the IDs)"
            )
        };
        if id.eq_ignore_ascii_case("latest") {
            return entries.first().map(|m| m.id.clone()).ok_or_else(missing);
        }
        if let Some(exact) = entries.iter().find(|m| m.id == id) {
            return Ok(exact.id.clone());
        }
        let matches: Vec<&str> = entries
            .iter()
            .map(|m| m.id.as_str())
            .filter(|m| m.starts_with(id))
            .collect();
        match matches.as_slice() {
            [] => Err(missing()),
            [one] => Ok((*one).to_string()),
            several => Err(format!(
                "Failed to load meeting `{id}`: the prefix matches {} meetings ({}); pass a longer prefix",
                several.len(),
                several
                    .iter()
                    .take(5)
                    .copied()
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }
}

/// A text query, or `None` when the caller passed none. Blank text is an error, never "all".
fn parse_query(raw: Option<&str>) -> Result<Option<SearchQuery>, String> {
    raw.map(SearchQuery::parse)
        .transpose()
        .map_err(|e| e.to_string())
}

/// Warn when a `wait` date has already passed: Taskwarrior accepts it but hides nothing.
fn add_wait_warning(result: &mut Value, wait: Option<&str>) {
    let Some(wait) = wait else {
        return;
    };
    let past = NaiveDateTime::parse_from_str(wait, "%Y-%m-%dT%H:%M:%S")
        .is_ok_and(|at| at < Local::now().naive_local());
    if past {
        result["wait_warning"] = json!(format!(
            "the wait date {wait} is in the past, so the task is not hidden"
        ));
    }
}
