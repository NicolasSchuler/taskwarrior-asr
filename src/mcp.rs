//! The stdio MCP server (`taskvoice mcp`): JSON-RPC 2.0 over newline-delimited stdin/stdout,
//! exposing Taskwarrior todos, findings and meeting sessions to coding agents as tools and one
//! resource (`taskvoice://context/current`).
//!
//! `transport` owns JSON-RPC framing, protocol errors and responses. `arguments` publishes
//! schemas and decodes each call into typed inputs. This module resolves scope, performs the
//! requested operation and produces its structured result. Writes go through the recorded commit
//! path. The server never records audio or calls ASR or the LLM.

mod arguments;
#[cfg(test)]
mod tests;
mod transport;

use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::context::{
    BriefFinding, BriefTask, ProjectBrief, ResolvedContext, build_project_brief,
    render_brief_markdown, resolve_context, sync_markdown_if_configured,
};
use crate::meeting::{
    MeetingListEntry, list_meeting_entries, list_meeting_sessions, load_meeting_session_scoped,
    render_meeting_markdown,
};
use crate::taskwarrior::{
    CommitOptions, CommittedItem, DEFAULT_WAIT_TIME, DirectChange, ItemKind, StructuredItem,
    TaskUpdate, TaskwarriorClient, TwTask, normalize_due, project_matches_scope, sanitize_project,
    sanitize_tag, short_id,
};
use arguments::{
    AddTodo, GetMeeting, ListTodos, LogFinding, ProjectContext, Search, SnoozeTodo, Target,
    UpdateTodo,
};

/// `limit` of `list_todos` and `search_findings` when the caller passes none.
const DEFAULT_LIST_LIMIT: usize = 50;
/// `limit` of `list_meetings` when the caller passes none.
const DEFAULT_MEETING_LIST_LIMIT: usize = 20;
/// Most recent findings included in the project brief (resource and `get_project_context`).
const BRIEF_FINDINGS_LIMIT: usize = 20;

enum TaskAction {
    Complete,
    Start,
    Stop,
}

/// Built-in stdio JSON-RPC 2.0 MCP server (`taskvoice mcp`).
pub struct McpServer {
    pub config: Config,
    /// State directory holding the undo journal and meeting sessions.
    pub state_dir: PathBuf,
    /// Directory the server was started in; used to resolve context when a call passes no `cwd`.
    pub default_cwd: PathBuf,
    /// Project from `-p` at startup; applies when a call passes neither `cwd` nor `project`.
    pub default_project: Option<String>,
    pub tw: TaskwarriorClient,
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
        }
    }

    /// Only omitted scope inputs permit the last-repository fallback. An invalid
    /// directory or project must never silently select the global workspace.
    fn resolve_tool_context(
        &self,
        cwd: Option<&str>,
        project: Option<&str>,
    ) -> Result<ResolvedContext, String> {
        self.resolve_tool_context_inner(cwd, project, project.is_some())
    }

    fn resolve_tool_context_inner(
        &self,
        cwd: Option<&str>,
        project: Option<&str>,
        project_explicit: bool,
    ) -> Result<ResolvedContext, String> {
        let project = project.or_else(|| {
            (!project_explicit && cwd.is_none())
                .then_some(self.default_project.as_deref())
                .flatten()
        });
        if project.is_some_and(|p| sanitize_project(p).is_none()) {
            return Err("Invalid Taskwarrior project name".into());
        }
        let use_last_repo_fallback = cwd.is_none() && project.is_none() && !project_explicit;
        let cwd = cwd.map(Path::new).unwrap_or(&self.default_cwd);
        if !cwd.is_dir() {
            return Err("Field `cwd` must name an existing directory".into());
        }

        Ok(resolve_context(
            &self.config,
            cwd,
            &self.state_dir,
            project,
            use_last_repo_fallback,
            false,
        ))
    }

    fn project_brief(&self, args: ProjectContext) -> Result<ProjectBrief, String> {
        let ctx = self.resolve_tool_context(args.cwd.as_deref(), args.project.as_deref())?;
        let scope = ctx.query_scope(false).map_err(|e| e.to_string())?;
        build_project_brief(
            &self.tw,
            scope.project(),
            &ctx.finding_tag,
            args.include_findings.unwrap_or(true),
            BRIEF_FINDINGS_LIMIT,
        )
        .map_err(|e| format!("Failed to read Taskwarrior context: {e}"))
    }

    fn current_context_markdown(&self) -> Result<String, String> {
        let brief = self.project_brief(ProjectContext {
            cwd: None,
            project: None,
            include_findings: None,
        })?;
        Ok(render_brief_markdown(&brief))
    }

    fn tool_get_project_context(&self, args: ProjectContext) -> Result<Value, String> {
        let brief = self.project_brief(args)?;
        let markdown = render_brief_markdown(&brief);
        Ok(json!({
            "project": brief.project,
            "finding_tag": brief.finding_tag,
            "todo_count": brief.todos.len(),
            "finding_count": brief.findings.len(),
            "todos": brief.todos,
            "findings": brief.findings,
            "markdown": markdown
        }))
    }

    fn tool_list_todos(&self, args: ListTodos) -> Result<Value, String> {
        let status = args.status.as_str();
        let tag = args
            .tag
            .as_deref()
            .map(|t| sanitize_tag(t).ok_or("Invalid Taskwarrior tag"))
            .transpose()?;
        let limit = args.limit.unwrap_or(DEFAULT_LIST_LIMIT);
        let ctx = self.resolve_tool_context(args.cwd.as_deref(), args.project.as_deref())?;
        let scope = ctx.query_scope(false).map_err(|e| e.to_string())?;
        let mut tasks = self
            .tw
            .export_tasks(scope.project(), Some(status), tag.as_deref())
            .map_err(|e| format!("Failed to list todos: {e}"))?;

        if status == "all" {
            tasks.retain(|t| t.status != "deleted");
        }
        // A pending task carrying the finding tag is still an open task.
        if tag.as_deref() != Some(&ctx.finding_tag) {
            tasks.retain(|t| t.status != "completed" || !t.tags.contains(&ctx.finding_tag));
        }

        let total_count = tasks.len();
        tasks.truncate(limit);
        let items: Vec<BriefTask> = tasks.iter().map(BriefTask::from).collect();
        Ok(json!({
            "project": ctx.project,
            "status": status,
            "total_count": total_count,
            "count": items.len(),
            "todos": items
        }))
    }

    fn tool_search_findings(&self, args: Search) -> Result<Value, String> {
        let limit = args.limit.unwrap_or(DEFAULT_LIST_LIMIT);
        let query = args
            .query
            .map(|q| q.trim().to_ascii_lowercase())
            .filter(|q| !q.is_empty());
        let ctx = self.resolve_tool_context(args.cwd.as_deref(), args.project.as_deref())?;
        let scope_project = ctx
            .query_scope(args.all_projects)
            .map_err(|e| e.to_string())?
            .project();

        let mut tasks = self
            .tw
            .export_tasks(scope_project, Some("completed"), Some(&ctx.finding_tag))
            .map_err(|e| format!("Failed to search findings: {e}"))?;

        tasks.sort_by(|a, b| {
            let ta = a.end.as_deref().or(a.entry.as_deref()).unwrap_or("");
            let tb = b.end.as_deref().or(b.entry.as_deref()).unwrap_or("");
            tb.cmp(ta)
        });

        let terms: Vec<&str> = query
            .as_deref()
            .map(|q| q.split_whitespace().collect())
            .unwrap_or_default();

        let mut matched: Vec<BriefFinding> = tasks
            .iter()
            .filter(|t| {
                if terms.is_empty() {
                    return true;
                }
                let annotations_joined = t
                    .annotations
                    .iter()
                    .map(|a| a.description.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                let haystack = format!(
                    "{} {} {} {}",
                    t.description.to_ascii_lowercase(),
                    t.project.as_deref().unwrap_or("").to_ascii_lowercase(),
                    t.tags.join(" ").to_ascii_lowercase(),
                    annotations_joined.to_ascii_lowercase(),
                );
                terms.iter().all(|term| haystack.contains(term))
            })
            .map(BriefFinding::from)
            .collect();

        let total_count = matched.len();
        matched.truncate(limit);

        Ok(json!({
            "project": scope_project,
            "finding_tag": ctx.finding_tag,
            "query": query,
            "total_count": total_count,
            "count": matched.len(),
            "findings": matched
        }))
    }

    fn tool_add_todo(&self, args: AddTodo) -> Result<Value, String> {
        let item = StructuredItem {
            kind: ItemKind::Todo,
            description: args.description,
            target: None,
            project: args.project,
            due: args.due,
            wait: args.wait,
            priority: args.priority,
            tags: args.tags,
        };
        self.create_item(args.cwd.as_deref(), item)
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
        self.create_item(args.cwd.as_deref(), item)
    }

    fn create_item(&self, cwd: Option<&str>, item: StructuredItem) -> Result<Value, String> {
        let is_finding = item.kind == ItemKind::Finding;
        let project_explicit = item.project.is_some();
        let explicit_global = item.project.as_deref() == Some("");
        // An empty project assigns the item globally; outside a repository it must not pull
        // settings from `last_repo` or rewrite a repository Markdown mirror.
        let project = item.project.as_deref().filter(|s| !s.is_empty());
        let ctx = self.resolve_tool_context_inner(cwd, project, project_explicit)?;
        let opts = CommitOptions {
            default_tags: ctx.default_tags.clone(),
            git_ref: if is_finding && self.config.behavior.attach_git_context {
                ctx.git_ref.clone()
            } else {
                None
            },
            ..self.mutation_options(&ctx)
        };
        let action = if is_finding {
            "log finding"
        } else {
            "add todo"
        };
        let batch = self
            .tw
            .commit_batch_with_source(&[item], &opts, &self.state_dir, Some("mcp"))
            .map_err(|e| format!("Failed to {action}: {e}"))?;
        let receipt = batch.items.first().map(CommittedItem::receipt_json).transpose()
            .map_err(|error| format!("Taskwarrior change applied. Could not serialize the receipt ({error}). Do not repeat the change."))?;
        let synced_markdown = if explicit_global {
            None
        } else {
            self.sync_markdown(&ctx)
        };
        let mut result = json!({
            "item": receipt,
            "undo_available": batch.undo_available(),
            "synced_markdown": synced_markdown,
        });
        if is_finding {
            result["finding_tag"] = json!(ctx.finding_tag);
        }
        Ok(result)
    }

    fn sync_markdown(&self, ctx: &ResolvedContext) -> Option<String> {
        sync_markdown_if_configured(ctx, &self.tw)
            .ok()
            .flatten()
            .map(|path| path.display().to_string())
    }

    fn tool_update_todo(&self, args: UpdateTodo) -> Result<Value, String> {
        // The new project is a destination, never permission to access the task.
        let update = TaskUpdate {
            description: args.description,
            project: args.project,
            due: args.due,
            wait: args.wait,
            priority: args.priority,
            add_tags: args.add_tags,
            remove_tags: args.remove_tags,
            annotate: args.annotate,
        };
        if update.is_empty() {
            return Err("Failed to update todo: no update fields supplied".into());
        }

        let ctx = self.resolve_tool_context(args.cwd.as_deref(), None)?;
        let (task, scope) =
            self.confined_target(&args.id_or_uuid, args.any_project, &ctx, "update todo")?;
        let item = self
            .record_change(
                &task,
                &DirectChange::Update(update),
                &ctx,
                "mcp update_todo",
                scope,
            )
            .map_err(|e| format!("Failed to update todo: {e}"))?;
        let mut result = self.change_result(&task, &item, &ctx);
        result["updated"] = json!(task.uuid);
        Ok(result)
    }

    fn task_action(&self, args: Target, action: TaskAction) -> Result<Value, String> {
        let (kind, verb, field) = match action {
            TaskAction::Complete => (ItemKind::Complete, "complete", "completed"),
            TaskAction::Start => (ItemKind::Start, "start", "started"),
            TaskAction::Stop => (ItemKind::Stop, "stop", "stopped"),
        };
        let ctx = self.resolve_tool_context(args.cwd.as_deref(), None)?;
        let (task, scope) = self.confined_target(
            &args.id_or_uuid,
            args.any_project,
            &ctx,
            &format!("{verb} todo"),
        )?;
        let item = self
            .commit_task_action(kind, &task, &ctx, &format!("mcp {verb}_todo"), scope)
            .map_err(|e| format!("Failed to {verb} todo: {e}"))?;
        let mut result = self.change_result(&task, &item, &ctx);
        result[field] = match action {
            TaskAction::Complete => json!(task.uuid),
            TaskAction::Start | TaskAction::Stop => json!(true),
        };
        Ok(result)
    }

    fn tool_snooze_todo(&self, args: SnoozeTodo) -> Result<Value, String> {
        let wait = normalize_due(&args.wait, DEFAULT_WAIT_TIME).map_err(|e| e.to_string())?;
        let ctx = self.resolve_tool_context(args.cwd.as_deref(), None)?;
        let (task, scope) =
            self.confined_target(&args.id_or_uuid, args.any_project, &ctx, "snooze todo")?;
        let change = DirectChange::Snooze { wait: wait.clone() };
        let item = self
            .record_change(&task, &change, &ctx, "mcp snooze_todo", scope)
            .map_err(|e| format!("Failed to snooze todo: {e}"))?;
        let mut result = self.change_result(&task, &item, &ctx);
        result["wait"] = json!(wait);
        Ok(result)
    }

    fn change_result(&self, task: &TwTask, item: &CommittedItem, ctx: &ResolvedContext) -> Value {
        json!({
            "uuid": task.uuid,
            "id": item.id,
            "description": item.description,
            "warning": item.warning,
            "undo_available": item.undo_available(),
            "synced_markdown": self.sync_markdown(ctx),
        })
    }

    /// Look up the task a mutation tool targets (`id_or_uuid`). When the resolved context has a
    /// project, a task outside it (and its subprojects) is refused unless the caller passes
    /// `any_project: true`, so a stale working-set ID from another repository cannot change it.
    fn confined_target<'a>(
        &self,
        id_or_uuid: &str,
        any_project: bool,
        ctx: &'a ResolvedContext,
        action: &str,
    ) -> Result<(TwTask, Option<&'a str>), String> {
        let scope = ctx.query_scope(any_project).map_err(|e| e.to_string())?;
        let task = self
            .tw
            .fetch_task(id_or_uuid)
            .map_err(|e| format!("Failed to {action}: {e}"))?
            .ok_or_else(|| format!("Failed to {action}: task `{id_or_uuid}` not found"))?;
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
            return Err(format!(
                "Refusing to {action}: task {label} (\"{}\") is in {task_project}, outside the active project `{scope}`. Pass `any_project: true` to change it anyway.",
                task.description
            ));
        }
        Ok((task, scope.project()))
    }

    fn mutation_options(&self, ctx: &ResolvedContext) -> CommitOptions {
        CommitOptions {
            default_project: ctx.project.clone(),
            default_due_time: self.config.behavior.default_due_time.clone(),
            finding_tag: ctx.finding_tag.clone(),
            ..Default::default()
        }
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
        let rows = self
            .tw
            .project_summaries()
            .map_err(|e| format!("Failed to list project summaries: {e}"))?;
        Ok(json!({
            "count": rows.len(),
            "projects": rows
        }))
    }

    fn tool_list_meetings(&self, args: Search) -> Result<Value, String> {
        let limit = args.limit.unwrap_or(DEFAULT_MEETING_LIST_LIMIT);
        let query = args
            .query
            .map(|q| q.trim().to_ascii_lowercase())
            .filter(|q| !q.is_empty());
        let ctx = self.resolve_tool_context(args.cwd.as_deref(), args.project.as_deref())?;
        let scope_project = ctx
            .query_scope(args.all_projects)
            .map_err(|e| e.to_string())?
            .project();

        let (total_count, entries): (usize, Vec<MeetingListEntry>) = if let Some(ref q) = query {
            let terms: Vec<&str> = q.split_whitespace().collect();
            let mut sessions = list_meeting_sessions(&self.state_dir, scope_project, 0);
            sessions.retain(|m| {
                let summary_text = m
                    .analysis
                    .as_ref()
                    .map(|a| {
                        format!(
                            "{} {} {}",
                            a.summary,
                            a.key_decisions.join(" "),
                            a.open_questions.join(" ")
                        )
                    })
                    .unwrap_or_default();
                let hay = format!(
                    "{} {} {} {} {}",
                    m.title.to_ascii_lowercase(),
                    m.project.as_deref().unwrap_or("").to_ascii_lowercase(),
                    m.attendees.join(" ").to_ascii_lowercase(),
                    summary_text.to_ascii_lowercase(),
                    m.transcript.to_ascii_lowercase(),
                );
                terms.iter().all(|term| hay.contains(term))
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
            "query": query,
            "total_count": total_count,
            "count": entries.len(),
            "meetings": entries
        }))
    }

    fn tool_get_meeting(&self, args: GetMeeting) -> Result<Value, String> {
        let id = args
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("latest");
        let include_transcript = args.include_transcript;
        let ctx = self.resolve_tool_context(args.cwd.as_deref(), args.project.as_deref())?;
        let scope_project = ctx
            .query_scope(args.all_projects)
            .map_err(|e| e.to_string())?
            .project();
        let record = load_meeting_session_scoped(&self.state_dir, id, scope_project)
            .map_err(|e| format!("Failed to load meeting `{id}`: {e}"))?;
        let markdown = render_meeting_markdown(&record, include_transcript);

        Ok(json!({
            "id": record.id,
            "title": record.title,
            "created_at": record.created_at,
            "project": record.project,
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
}
