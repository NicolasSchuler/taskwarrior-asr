use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

use crate::config::Config;
use crate::context::{
    BriefFinding, BriefTask, ResolvedContext, build_project_brief, render_brief_markdown,
    resolve_context, sync_markdown_if_configured,
};
use crate::meeting::{
    MeetingListEntry, list_meeting_entries, list_meeting_sessions, load_meeting_session_scoped,
    render_meeting_markdown,
};
use crate::taskwarrior::{
    CommitOptions, DEFAULT_WAIT_TIME, ItemKind, Priority, StructuredItem, TaskUpdate,
    TaskwarriorClient, normalize_due, sanitize_tag,
};

const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-03-26", "2024-11-05"];
const RESOURCE_CURRENT_URI: &str = "taskvoice://context/current";
const DEFAULT_LIST_LIMIT: usize = 50;
const MAX_LIST_LIMIT: usize = 500;

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i64,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

impl JsonRpcResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }
}

/// Built-in stdio JSON-RPC 2.0 MCP server (`taskvoice mcp`).
pub struct McpServer {
    pub config: Config,
    pub state_dir: PathBuf,
    pub default_cwd: PathBuf,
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

    /// Run the MCP server on process stdin/stdout. Never writes logs or UI chrome to stdout.
    pub async fn run_stdio(&self) -> anyhow::Result<()> {
        let (_tx, rx) = tokio::sync::watch::channel(false);
        self.run_stdio_with_shutdown(rx).await
    }

    /// Run the MCP server on process stdin/stdout, stopping cleanly when `shutdown` signals `true`.
    pub async fn run_stdio_with_shutdown(
        &self,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<std::io::Result<String>>(32);
        // Use a dedicated OS thread rather than `tokio::io::stdin()` (whose `spawn_blocking`
        // task would block Tokio runtime drop on SIGTERM whenever stdin remains open).
        std::thread::spawn(move || {
            let stdin = std::io::stdin();
            let mut reader = std::io::BufReader::new(stdin.lock());
            loop {
                let mut line = String::new();
                match std::io::BufRead::read_line(&mut reader, &mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if tx.blocking_send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.blocking_send(Err(e));
                        break;
                    }
                }
            }
        });

        let mut stdout = tokio::io::stdout();
        let mut shutdown_active = true;
        loop {
            if shutdown_active && *shutdown.borrow() {
                break;
            }
            let next = if shutdown_active {
                tokio::select! {
                    biased;
                    changed = shutdown.changed() => {
                        match changed {
                            Ok(()) if *shutdown.borrow() => break,
                            Ok(()) => continue,
                            Err(_) => {
                                shutdown_active = false;
                                continue;
                            }
                        }
                    }
                    item = rx.recv() => item,
                }
            } else {
                rx.recv().await
            };
            let Some(line_res) = next else {
                break;
            };
            let line = line_res?;
            self.handle_line(&line, &mut stdout).await?;
        }
        Ok(())
    }

    /// Serve newline-delimited JSON-RPC 2.0 messages (including batch arrays) over arbitrary
    /// async streams (used in production with stdin/stdout and in tests with duplex streams).
    pub async fn serve_streams<R, W>(&self, reader: R, writer: W) -> anyhow::Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let (_tx, rx) = tokio::sync::watch::channel(false);
        self.serve_streams_with_shutdown(reader, writer, rx).await
    }

    /// Serve newline-delimited JSON-RPC 2.0 messages until EOF or `shutdown` flips to `true`.
    pub async fn serve_streams_with_shutdown<R, W>(
        &self,
        mut reader: R,
        mut writer: W,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> anyhow::Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut line = String::new();
        let mut shutdown_active = true;
        loop {
            if shutdown_active && *shutdown.borrow() {
                break;
            }
            line.clear();
            let bytes = if shutdown_active {
                tokio::select! {
                    biased;
                    changed = shutdown.changed() => {
                        match changed {
                            Ok(()) if *shutdown.borrow() => break,
                            Ok(()) => continue,
                            Err(_) => {
                                shutdown_active = false;
                                continue;
                            }
                        }
                    }
                    res = reader.read_line(&mut line) => res?,
                }
            } else {
                reader.read_line(&mut line).await?
            };
            if bytes == 0 {
                break;
            }
            self.handle_line(&line, &mut writer).await?;
        }
        Ok(())
    }

    async fn handle_line<W: AsyncWrite + Unpin>(
        &self,
        line: &str,
        writer: &mut W,
    ) -> anyhow::Result<()> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(());
        }

        let raw: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let resp = JsonRpcResponse::err(Value::Null, -32700, format!("Parse error: {e}"));
                write_json_line(writer, &resp).await?;
                return Ok(());
            }
        };

        match raw {
            Value::Array(batch) => {
                if batch.is_empty() {
                    let resp =
                        JsonRpcResponse::err(Value::Null, -32600, "Invalid Request: empty batch");
                    write_json_line(writer, &resp).await?;
                    return Ok(());
                }
                let mut responses = Vec::new();
                for item in batch {
                    if let Some(resp) = self.handle_raw_value(item) {
                        responses.push(resp);
                    }
                }
                if !responses.is_empty() {
                    write_json_line(writer, &responses).await?;
                }
            }
            other => {
                if let Some(resp) = self.handle_raw_value(other) {
                    write_json_line(writer, &resp).await?;
                }
            }
        }
        Ok(())
    }

    fn handle_raw_value(&self, raw: Value) -> Option<JsonRpcResponse> {
        let Some(obj) = raw.as_object() else {
            return Some(JsonRpcResponse::err(
                Value::Null,
                -32600,
                "Invalid Request: expected JSON object",
            ));
        };

        // Validate optional `id` field type per MCP 2025-03-26 (non-null string | number).
        let id = match obj.get("id") {
            None => None,
            Some(v @ (Value::String(_) | Value::Number(_))) => Some(v.clone()),
            Some(_) => {
                return Some(JsonRpcResponse::err(
                    Value::Null,
                    -32600,
                    "Invalid Request: `id` must be a non-null string or number",
                ));
            }
        };

        // Require `"jsonrpc": "2.0"` per JSON-RPC 2.0 spec.
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Some(JsonRpcResponse::err(
                id.unwrap_or(Value::Null),
                -32600,
                "Invalid Request: `jsonrpc` must be \"2.0\"",
            ));
        }

        let Some(method) = obj
            .get("method")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
        else {
            return Some(JsonRpcResponse::err(
                id.unwrap_or(Value::Null),
                -32600,
                "Invalid Request: missing or invalid `method`",
            ));
        };

        // Validate `params` per JSON-RPC 2.0 (if present, must be structured: object or array).
        let params = match obj.get("params") {
            None => json!({}),
            Some(v @ (Value::Object(_) | Value::Array(_))) => v.clone(),
            Some(_) => {
                return Some(JsonRpcResponse::err(
                    id.unwrap_or(Value::Null),
                    -32600,
                    "Invalid Request: `params` must be an object or array",
                ));
            }
        };

        // JSON-RPC notifications have no `id` and expect no reply.
        let id = id?;

        let resp = match method {
            "initialize" => self.handle_initialize(id, &params),
            "ping" => JsonRpcResponse::ok(id, json!({})),
            "tools/list" => JsonRpcResponse::ok(id, json!({ "tools": tool_definitions() })),
            "tools/call" => self.handle_tool_call(id, &params),
            "resources/list" => {
                JsonRpcResponse::ok(id, json!({ "resources": resource_definitions() }))
            }
            "resources/read" => self.handle_resource_read(id, &params),
            other => JsonRpcResponse::err(id, -32601, format!("Method not found: {other}")),
        };
        Some(resp)
    }

    fn handle_initialize(&self, id: Value, params: &Value) -> JsonRpcResponse {
        let requested = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or("2024-11-05");
        let negotiated = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
            requested
        } else {
            SUPPORTED_PROTOCOL_VERSIONS[0]
        };

        JsonRpcResponse::ok(
            id,
            json!({
                "protocolVersion": negotiated,
                "capabilities": {
                    "tools": {},
                    "resources": {}
                },
                "serverInfo": {
                    "name": "taskvoice",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        )
    }

    fn handle_resource_read(&self, id: Value, params: &Value) -> JsonRpcResponse {
        let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
        if uri.is_empty() {
            return JsonRpcResponse::err(id, -32602, "Missing required field `uri`");
        }
        if uri != RESOURCE_CURRENT_URI {
            // MCP 2025-03-26 standard error code for Resource Not Found.
            return JsonRpcResponse::err(id, -32002, format!("Resource not found: {uri}"));
        }

        let ctx = resolve_context(
            &self.config,
            &self.default_cwd,
            &self.state_dir,
            self.default_project.as_deref(),
            self.default_project.is_none(),
            false,
        );
        match build_project_brief(&self.tw, ctx.project.as_deref(), &ctx.finding_tag, true, 20) {
            Ok(brief) => {
                let md = render_brief_markdown(&brief);
                JsonRpcResponse::ok(
                    id,
                    json!({
                        "contents": [{
                            "uri": RESOURCE_CURRENT_URI,
                            "mimeType": "text/markdown",
                            "text": md
                        }]
                    }),
                )
            }
            Err(e) => JsonRpcResponse::err(id, -32603, format!("Failed to read context: {e}")),
        }
    }

    fn handle_tool_call(&self, id: Value, params: &Value) -> JsonRpcResponse {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return JsonRpcResponse::err(id, -32602, "Missing required field `name`");
        };
        let args = match params.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(v @ Value::Object(_)) => v.clone(),
            Some(_) => {
                return JsonRpcResponse::err(id, -32602, "`arguments` must be a JSON object");
            }
        };

        let result = match name {
            "get_project_context" => self.tool_get_project_context(&args),
            "list_todos" => self.tool_list_todos(&args),
            "search_findings" => self.tool_search_findings(&args),
            "add_todo" => self.tool_add_todo(&args),
            "log_finding" => self.tool_log_finding(&args),
            "update_todo" => self.tool_update_todo(&args),
            "complete_todo" => self.tool_complete_todo(&args),
            "start_todo" => self.tool_start_todo(&args),
            "stop_todo" => self.tool_stop_todo(&args),
            "snooze_todo" => self.tool_snooze_todo(&args),
            "list_projects_summary" => self.tool_list_projects_summary(),
            "list_meetings" => self.tool_list_meetings(&args),
            "get_meeting" => self.tool_get_meeting(&args),
            other => return JsonRpcResponse::err(id, -32602, format!("Unknown tool: {other}")),
        };

        match result {
            Ok(payload) => {
                let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".into());
                JsonRpcResponse::ok(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": text }],
                        "structuredContent": payload,
                        "isError": false
                    }),
                )
            }
            Err(err_msg) => JsonRpcResponse::ok(
                id,
                json!({
                    "content": [{ "type": "text", "text": err_msg }],
                    "isError": true
                }),
            ),
        }
    }

    /// Resolve repository/project context for a tool call. When neither `cwd` nor `project`
    /// is explicitly supplied, falls back to `last_repo` so global stdio servers launched from
    /// `$HOME` still resolve the active repository cleanly.
    fn resolve_tool_context(&self, args: &Value) -> Result<ResolvedContext, String> {
        let explicit_cwd = opt_string(args, "cwd")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let explicit_project = opt_string(args, "project")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(self.default_project.as_deref());

        let use_last_repo_fallback = explicit_cwd.is_none() && explicit_project.is_none();
        let cwd = explicit_cwd.unwrap_or_else(|| self.default_cwd.clone());

        Ok(resolve_context(
            &self.config,
            &cwd,
            &self.state_dir,
            explicit_project,
            use_last_repo_fallback,
            false,
        ))
    }

    fn tool_get_project_context(&self, args: &Value) -> Result<Value, String> {
        let include_findings = opt_bool(args, "include_findings")?.unwrap_or(true);
        let ctx = self.resolve_tool_context(args)?;
        let brief = build_project_brief(
            &self.tw,
            ctx.project.as_deref(),
            &ctx.finding_tag,
            include_findings,
            20,
        )
        .map_err(|e| format!("Failed to read Taskwarrior context: {e}"))?;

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

    fn tool_list_todos(&self, args: &Value) -> Result<Value, String> {
        let status = opt_string(args, "status")?.unwrap_or("pending");
        let tag = opt_string(args, "tag")?;
        let limit = opt_limit(args, DEFAULT_LIST_LIMIT)?;

        if !matches!(status, "pending" | "completed" | "all") {
            return Err(format!(
                "Invalid status `{status}`: expected \"pending\", \"completed\", or \"all\""
            ));
        }

        let ctx = self.resolve_tool_context(args)?;
        let mut tasks = self
            .tw
            .export_tasks(ctx.project.as_deref(), Some(status), tag)
            .map_err(|e| format!("Failed to list todos: {e}"))?;

        // Exclude logged findings from TODO lists unless caller explicitly filtered by `finding_tag`.
        let explicitly_asked_for_findings = tag.is_some_and(|t| t == ctx.finding_tag);
        if !explicitly_asked_for_findings {
            tasks.retain(|t| !t.tags.iter().any(|tg| tg == &ctx.finding_tag));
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

    fn tool_search_findings(&self, args: &Value) -> Result<Value, String> {
        let all_projects = opt_bool(args, "all_projects")?.unwrap_or(false);
        let limit = opt_limit(args, DEFAULT_LIST_LIMIT)?;
        let query = opt_string(args, "query")?
            .map(|q| q.trim().to_ascii_lowercase())
            .filter(|q| !q.is_empty());

        let ctx = self.resolve_tool_context(args)?;
        let scope_project = if all_projects {
            None
        } else {
            ctx.project.as_deref()
        };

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

    fn tool_add_todo(&self, args: &Value) -> Result<Value, String> {
        let description = req_non_empty_string(args, "description")?;
        let explicit_project = opt_string(args, "project")?;
        let ctx = self.resolve_tool_context(args)?;

        let due = match opt_string(args, "due")? {
            Some(raw) if !raw.trim().is_empty() => Some(
                normalize_due(raw, &self.config.behavior.default_due_time)
                    .map_err(|e| e.to_string())?,
            ),
            _ => None,
        };
        let wait = match opt_string(args, "wait")? {
            Some(raw) if !raw.trim().is_empty() => {
                Some(normalize_due(raw, DEFAULT_WAIT_TIME).map_err(|e| e.to_string())?)
            }
            _ => None,
        };

        let priority = match opt_string(args, "priority")? {
            Some(raw) if !raw.trim().is_empty() => Some(
                Priority::parse_loose(raw)
                    .ok_or_else(|| format!("Invalid priority `{raw}`: expected H, M, or L"))?,
            ),
            _ => None,
        };

        let tags = opt_valid_tags(args, "tags")?;

        let item = StructuredItem {
            kind: ItemKind::Todo,
            description: description.to_string(),
            target: None,
            project: explicit_project.map(ToString::to_string),
            due,
            wait,
            priority,
            tags,
        };

        let opts = CommitOptions {
            default_project: ctx.project.clone(),
            default_tags: ctx.default_tags.clone(),
            default_due_time: self.config.behavior.default_due_time.clone(),
            finding_tag: ctx.finding_tag.clone(),
            raw_transcript: None,
            source_annotation: None,
            git_ref: None,
            extra_tag: None,
        };

        let batch = self
            .tw
            .commit_batch_with_source(&[item], &opts, &self.state_dir, Some("mcp"))
            .map_err(|e| format!("Failed to add todo: {e}"))?;
        let synced = sync_markdown_if_configured(&ctx, &self.tw).ok().flatten();

        Ok(json!({
            "item": batch.items.first(),
            "synced_markdown": synced.as_deref().map(Path::display).map(|d| d.to_string())
        }))
    }

    fn tool_log_finding(&self, args: &Value) -> Result<Value, String> {
        let description = req_non_empty_string(args, "description")?;
        let explicit_project = opt_string(args, "project")?;
        let ctx = self.resolve_tool_context(args)?;
        let tags = opt_valid_tags(args, "tags")?;

        let item = StructuredItem {
            kind: ItemKind::Finding,
            description: description.to_string(),
            target: None,
            project: explicit_project.map(ToString::to_string),
            due: None,
            wait: None,
            priority: None,
            tags,
        };

        let opts = CommitOptions {
            default_project: ctx.project.clone(),
            default_tags: ctx.default_tags.clone(),
            default_due_time: self.config.behavior.default_due_time.clone(),
            finding_tag: ctx.finding_tag.clone(),
            raw_transcript: None,
            source_annotation: None,
            git_ref: self
                .config
                .behavior
                .attach_git_context
                .then(|| ctx.git_ref.clone())
                .flatten(),
            extra_tag: None,
        };

        let batch = self
            .tw
            .commit_batch_with_source(&[item], &opts, &self.state_dir, Some("mcp"))
            .map_err(|e| format!("Failed to log finding: {e}"))?;
        let synced = sync_markdown_if_configured(&ctx, &self.tw).ok().flatten();

        Ok(json!({
            "finding_tag": ctx.finding_tag,
            "item": batch.items.first(),
            "synced_markdown": synced.as_deref().map(Path::display).map(|d| d.to_string())
        }))
    }

    fn tool_update_todo(&self, args: &Value) -> Result<Value, String> {
        let id_or_uuid = req_non_empty_string(args, "id_or_uuid")?;
        let ctx = self.resolve_tool_context(args)?;

        let priority = match opt_string(args, "priority")? {
            Some(raw) if raw.trim().is_empty() => Some(None),
            Some(raw) => Some(Some(Priority::parse_loose(raw).ok_or_else(|| {
                format!("Invalid priority `{raw}`: expected H, M, L, or \"\"")
            })?)),
            None => None,
        };

        let add_tags = opt_valid_tags(args, "add_tags")?;
        let remove_tags = opt_valid_tags(args, "remove_tags")?;

        let update = TaskUpdate {
            description: opt_string(args, "description")?.map(ToString::to_string),
            project: opt_string(args, "project")?.map(ToString::to_string),
            due: opt_string(args, "due")?.map(ToString::to_string),
            wait: opt_string(args, "wait")?.map(ToString::to_string),
            priority,
            add_tags,
            remove_tags,
            annotate: opt_string(args, "annotate")?.map(ToString::to_string),
        };

        let receipt = self
            .tw
            .update_task_receipt(id_or_uuid, &update, &self.config.behavior.default_due_time)
            .map_err(|e| format!("Failed to update todo: {e}"))?;

        let synced = sync_markdown_if_configured(&ctx, &self.tw).ok().flatten();

        Ok(json!({
            "uuid": receipt.uuid,
            "id": receipt.id,
            "description": receipt.description,
            "warning": receipt.warning,
            "updated": receipt.uuid,
            "synced_markdown": synced.as_deref().map(Path::display).map(|d| d.to_string())
        }))
    }

    fn tool_complete_todo(&self, args: &Value) -> Result<Value, String> {
        let id_or_uuid = req_non_empty_string(args, "id_or_uuid")?;
        let ctx = self.resolve_tool_context(args)?;
        let receipt = self
            .tw
            .complete_task_receipt(id_or_uuid)
            .map_err(|e| format!("Failed to complete todo: {e}"))?;

        let synced = sync_markdown_if_configured(&ctx, &self.tw).ok().flatten();

        Ok(json!({
            "uuid": receipt.uuid,
            "id": receipt.id,
            "description": receipt.description,
            "warning": receipt.warning,
            "completed": receipt.uuid,
            "synced_markdown": synced.as_deref().map(Path::display).map(|d| d.to_string())
        }))
    }

    fn tool_start_todo(&self, args: &Value) -> Result<Value, String> {
        let id_or_uuid = req_non_empty_string(args, "id_or_uuid")?;
        let ctx = self.resolve_tool_context(args)?;
        let receipt = self
            .tw
            .start_task(id_or_uuid)
            .map_err(|e| format!("Failed to start todo: {e}"))?;

        let synced = sync_markdown_if_configured(&ctx, &self.tw).ok().flatten();

        Ok(json!({
            "uuid": receipt.uuid,
            "id": receipt.id,
            "description": receipt.description,
            "started": true,
            "synced_markdown": synced.as_deref().map(Path::display).map(|d| d.to_string())
        }))
    }

    fn tool_stop_todo(&self, args: &Value) -> Result<Value, String> {
        let id_or_uuid = req_non_empty_string(args, "id_or_uuid")?;
        let ctx = self.resolve_tool_context(args)?;
        let receipt = self
            .tw
            .stop_task(id_or_uuid)
            .map_err(|e| format!("Failed to stop todo: {e}"))?;

        let synced = sync_markdown_if_configured(&ctx, &self.tw).ok().flatten();

        Ok(json!({
            "uuid": receipt.uuid,
            "id": receipt.id,
            "description": receipt.description,
            "stopped": true,
            "synced_markdown": synced.as_deref().map(Path::display).map(|d| d.to_string())
        }))
    }

    fn tool_snooze_todo(&self, args: &Value) -> Result<Value, String> {
        let id_or_uuid = req_non_empty_string(args, "id_or_uuid")?;
        let raw_wait = req_non_empty_string(args, "wait")?;
        let ctx = self.resolve_tool_context(args)?;
        let norm_wait = normalize_due(raw_wait, DEFAULT_WAIT_TIME).map_err(|e| e.to_string())?;
        let receipt = self
            .tw
            .snooze_task(id_or_uuid, &norm_wait)
            .map_err(|e| format!("Failed to snooze todo: {e}"))?;

        let synced = sync_markdown_if_configured(&ctx, &self.tw).ok().flatten();

        Ok(json!({
            "uuid": receipt.uuid,
            "id": receipt.id,
            "description": receipt.description,
            "wait": norm_wait,
            "synced_markdown": synced.as_deref().map(Path::display).map(|d| d.to_string())
        }))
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

    fn tool_list_meetings(&self, args: &Value) -> Result<Value, String> {
        let all_projects = opt_bool(args, "all_projects")?.unwrap_or(false);
        let limit = opt_limit(args, 20)?;
        let query = opt_string(args, "query")?
            .map(|q| q.trim().to_ascii_lowercase())
            .filter(|q| !q.is_empty());

        let ctx = self.resolve_tool_context(args)?;
        let scope_project = if all_projects {
            None
        } else {
            ctx.project.as_deref()
        };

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

    fn tool_get_meeting(&self, args: &Value) -> Result<Value, String> {
        let id = opt_string(args, "id")?
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("latest");
        let include_transcript = opt_bool(args, "include_transcript")?.unwrap_or(false);
        let all_projects = opt_bool(args, "all_projects")?.unwrap_or(false);

        let ctx = self.resolve_tool_context(args)?;
        let scope_project = if all_projects {
            None
        } else {
            ctx.project.as_deref()
        };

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

fn req_non_empty_string<'a>(args: &'a Value, field: &str) -> Result<&'a str, String> {
    match args.get(field) {
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(s.trim()),
        Some(Value::String(_)) => Err(format!("Field `{field}` cannot be empty")),
        Some(_) => Err(format!("Field `{field}` must be a string")),
        None => Err(format!("Missing required string field `{field}`")),
    }
}

fn opt_string<'a>(args: &'a Value, field: &str) -> Result<Option<&'a str>, String> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(format!("Field `{field}` must be a string")),
    }
}

fn opt_bool(args: &Value, field: &str) -> Result<Option<bool>, String> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("Field `{field}` must be a boolean")),
    }
}

fn opt_limit(args: &Value, default_val: usize) -> Result<usize, String> {
    match args.get("limit") {
        None | Some(Value::Null) => Ok(default_val),
        Some(Value::Number(n)) => {
            let Some(v) = n.as_u64() else {
                return Err("Field `limit` must be a positive integer".to_string());
            };
            if v == 0 {
                return Err("Field `limit` must be >= 1".to_string());
            }
            Ok((v as usize).min(MAX_LIST_LIMIT))
        }
        Some(_) => Err("Field `limit` must be a positive integer".to_string()),
    }
}

fn opt_valid_tags(args: &Value, field: &str) -> Result<Vec<String>, String> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for elem in arr {
                let Some(raw) = elem.as_str() else {
                    return Err(format!("Field `{field}` entries must all be strings"));
                };
                match sanitize_tag(raw) {
                    Some(clean) => out.push(clean),
                    None => {
                        return Err(format!(
                            "Invalid or reserved Taskwarrior tag `{raw}` in `{field}`"
                        ));
                    }
                }
            }
            Ok(out)
        }
        Some(_) => Err(format!("Field `{field}` must be an array of strings")),
    }
}

async fn write_json_line<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    payload: &T,
) -> anyhow::Result<()> {
    let mut bytes = serde_json::to_vec(payload)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

fn resource_definitions() -> Value {
    json!([
        {
            "uri": RESOURCE_CURRENT_URI,
            "name": "Current Project Context",
            "description": "Markdown brief of open TODOs and recent logged findings for the current Git repository.",
            "mimeType": "text/markdown"
        }
    ])
}

fn tool_definitions() -> Value {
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
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500, "description": "Maximum number of TODOs to return (default 50)." }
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
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500, "description": "Maximum number of findings to return (default 50)." }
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
                    "cwd": { "type": "string", "description": "Optional working directory (for refreshing sync_markdown if configured)." }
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
                    "cwd": { "type": "string", "description": "Optional working directory (for refreshing sync_markdown if configured)." }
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
                    "cwd": { "type": "string", "description": "Optional working directory for refreshing sync_markdown." }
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
                    "cwd": { "type": "string", "description": "Optional working directory for refreshing sync_markdown." }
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
                    "cwd": { "type": "string", "description": "Optional working directory for refreshing sync_markdown." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "list_projects_summary",
            "description": "List all Taskwarrior projects with open, active, overdue, waiting, and logged finding counts for cross-project orientation.",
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
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500, "description": "Maximum number of meetings to return (default 20)." }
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
    use crate::context::write_last_repo;
    use std::fs;
    use std::process::Command;
    use tempfile::TempDir;
    use tokio::io::BufReader;

    async fn exchange_raw(server: &McpServer, lines: &[&str]) -> Vec<Value> {
        let input = format!("{}\n", lines.join("\n"));
        let reader = BufReader::new(std::io::Cursor::new(input.into_bytes()));
        let mut output = Vec::<u8>::new();
        server.serve_streams(reader, &mut output).await.unwrap();
        let text = String::from_utf8(output).unwrap();
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect()
    }

    async fn exchange(server: &McpServer, requests: &[Value]) -> Vec<Value> {
        let serialized: Vec<String> = requests
            .iter()
            .map(|r| serde_json::to_string(r).unwrap())
            .collect();
        let refs: Vec<&str> = serialized.iter().map(String::as_str).collect();
        exchange_raw(server, &refs).await
    }

    #[tokio::test]
    async fn mcp_lifecycle_all_11_tools_batch_and_sync_markdown() {
        if Command::new("task").arg("--version").output().is_err() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("mcp-paper");
        let data = tmp.path().join("tw-data");
        let state = tmp.path().join("state");
        let taskrc = tmp.path().join("taskrc");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(&taskrc, format!("data.location={}\n", data.display())).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
        fs::write(
            repo.join(".taskvoice.toml"),
            "project = \"mcp.proj\"\nsync_markdown = \".taskvoice/TASKS.md\"\n",
        )
        .unwrap();

        let tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);
        let server = McpServer::new(Config::default(), state, repo.clone(), None, tw);

        let responses = exchange(
            &server,
            &[
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": { "protocolVersion": "2025-03-26" }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/initialized"
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/list"
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": {
                        "name": "add_todo",
                        "arguments": {
                            "description": "Ablate cosine warmup",
                            "due": "2026-12-15",
                            "priority": "M",
                            "tags": ["exp"]
                        }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "tools/call",
                    "params": {
                        "name": "update_todo",
                        "arguments": {
                            "id_or_uuid": "1",
                            "priority": "H",
                            "add_tags": ["urgent_exp"],
                            "annotate": "Needs 8xH100 run"
                        }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": "tools/call",
                    "params": {
                        "name": "start_todo",
                        "arguments": { "id_or_uuid": "1" }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 6,
                    "method": "tools/call",
                    "params": {
                        "name": "stop_todo",
                        "arguments": { "id_or_uuid": "1" }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 7,
                    "method": "tools/call",
                    "params": {
                        "name": "log_finding",
                        "arguments": {
                            "description": "Cosine warmup already tested at lr=1e-3 and converged cleanly"
                        }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 8,
                    "method": "tools/call",
                    "params": {
                        "name": "list_projects_summary",
                        "arguments": {}
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 9,
                    "method": "tools/call",
                    "params": {
                        "name": "snooze_todo",
                        "arguments": { "id_or_uuid": "1", "wait": "2099-01-01" }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 10,
                    "method": "tools/call",
                    "params": {
                        "name": "get_project_context",
                        "arguments": {}
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 11,
                    "method": "tools/call",
                    "params": {
                        "name": "search_findings",
                        "arguments": { "query": "cosine warmup", "all_projects": true, "limit": 5 }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 12,
                    "method": "resources/read",
                    "params": { "uri": "taskvoice://context/current" }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 13,
                    "method": "tools/call",
                    "params": {
                        "name": "complete_todo",
                        "arguments": { "id_or_uuid": "1" }
                    }
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": 14,
                    "method": "tools/call",
                    "params": {
                        "name": "list_todos",
                        "arguments": { "status": "completed" }
                    }
                }),
            ],
        )
        .await;

        assert_eq!(responses.len(), 14);
        assert_eq!(responses[0]["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(
            responses[1]["result"]["tools"].as_array().unwrap().len(),
            13
        );
        assert_eq!(responses[2]["result"]["structuredContent"]["item"]["id"], 1);
        assert_eq!(responses[3]["result"]["isError"], false);
        assert_eq!(responses[4]["result"]["structuredContent"]["started"], true);
        assert_eq!(responses[5]["result"]["structuredContent"]["stopped"], true);

        // Project summary reflects 1 open task in `mcp.proj`.
        let summary = &responses[7]["result"]["structuredContent"];
        assert_eq!(summary["count"], 1);
        assert_eq!(summary["projects"][0]["project"], "mcp.proj");
        assert_eq!(summary["projects"][0]["open"], 1);

        // After snooze to 2099, `get_project_context` hides waiting task from ready todos!
        assert_eq!(
            responses[8]["result"]["structuredContent"]["wait"],
            "2099-01-01T09:00:00"
        );
        assert_eq!(responses[9]["result"]["structuredContent"]["todo_count"], 0);

        assert_eq!(responses[10]["result"]["structuredContent"]["count"], 1);
        let resource_md = responses[11]["result"]["contents"][0]["text"]
            .as_str()
            .unwrap();
        assert!(resource_md.contains("# Taskvoice Context (mcp.proj)"));
        assert!(
            responses[12]["result"]["structuredContent"]["uuid"]
                .as_str()
                .unwrap()
                .len()
                >= 32
        );

        // `list_todos(status: "completed")` excludes `+finding` entries so only the completed TODO returns!
        assert_eq!(responses[13]["result"]["structuredContent"]["count"], 1);
        assert_eq!(
            responses[13]["result"]["structuredContent"]["todos"][0]["status"],
            "completed"
        );

        let mirror = fs::read_to_string(repo.join(".taskvoice/TASKS.md")).unwrap();
        assert!(mirror.contains("_No open TODOs._"));
        assert!(mirror.contains("Cosine warmup already tested"));
    }

    #[tokio::test]
    async fn mcp_error_paths_jsonrpc_batch_and_last_repo_fallback() {
        if Command::new("task").arg("--version").output().is_err() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("active-repo");
        let outside = tmp.path().join("home-dir");
        let data = tmp.path().join("tw-data");
        let state = tmp.path().join("state");
        let taskrc = tmp.path().join("taskrc");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(&taskrc, format!("data.location={}\n", data.display())).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
        write_last_repo(&state, &repo, Some("active-repo"));

        // Server launched from non-git `$HOME` still resolves `active-repo` via `last_repo`.
        let tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);
        let server = McpServer::new(Config::default(), state, outside, None, tw);

        let batch_line = serde_json::to_string(&json!([
            {"jsonrpc":"2.0","id":10,"method":"ping"},
            {"jsonrpc":"2.0","method":"notifications/initialized"},
            {"jsonrpc":"2.0","id":11,"method":"ping"}
        ]))
        .unwrap();

        let raw_responses = exchange_raw(
            &server,
            &[
                "{not-json",
                "{\"jsonrpc\":\"2.0\",\"id\":1}",
                "[]",
                &serde_json::to_string(&json!({"jsonrpc":"2.0","id":1,"method":"bogus/method"}))
                    .unwrap(),
                &serde_json::to_string(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"nope"}}))
                    .unwrap(),
                &serde_json::to_string(&json!({"jsonrpc":"2.0","id":3,"method":"resources/read","params":{"uri":"taskvoice://unknown"}}))
                    .unwrap(),
                &serde_json::to_string(&json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"list_todos","arguments":{"status":"invalid"}}}))
                    .unwrap(),
                &serde_json::to_string(&json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"add_todo","arguments":{"description":""}}}))
                    .unwrap(),
                &serde_json::to_string(&json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"add_todo","arguments":{"description":"bad tags","tags":"not-an-array"}}}))
                    .unwrap(),
                &serde_json::to_string(&json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"update_todo","arguments":{"id_or_uuid":"1"}}}))
                    .unwrap(),
                &serde_json::to_string(&json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"get_project_context","arguments":{}}}))
                    .unwrap(),
                &batch_line,
            ],
        )
        .await;

        assert_eq!(raw_responses[0]["error"]["code"], -32700); // malformed JSON
        assert_eq!(raw_responses[1]["error"]["code"], -32600); // missing method
        assert_eq!(raw_responses[2]["error"]["code"], -32600); // empty batch
        assert_eq!(raw_responses[3]["error"]["code"], -32601); // unknown method
        assert_eq!(raw_responses[4]["error"]["code"], -32602); // unknown tool
        assert_eq!(raw_responses[5]["error"]["code"], -32002); // MCP Resource Not Found
        assert_eq!(raw_responses[6]["result"]["isError"], true); // invalid status
        assert_eq!(raw_responses[7]["result"]["isError"], true); // empty description
        assert_eq!(raw_responses[8]["result"]["isError"], true); // wrong type for tags
        assert_eq!(raw_responses[9]["result"]["isError"], true); // no-op update
        assert_eq!(
            raw_responses[10]["result"]["structuredContent"]["project"],
            "active-repo"
        );
        // Batch response contains exactly 2 objects (notification omitted).
        let batch_arr = raw_responses[11].as_array().unwrap();
        assert_eq!(batch_arr.len(), 2);
        assert_eq!(batch_arr[0]["id"], 10);
        assert_eq!(batch_arr[1]["id"], 11);
    }

    #[tokio::test]
    async fn mcp_strict_jsonrpc_premutation_validation_and_meeting_scoping() {
        if Command::new("task").arg("--version").output().is_err() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let data = tmp.path().join("tw-data");
        let state = tmp.path().join("state");
        let taskrc = tmp.path().join("taskrc");
        let cwd = tmp.path().join("neutral");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        fs::write(&taskrc, format!("data.location={}\n", data.display())).unwrap();

        // Seed meetings in two separate projects to test `get_meeting` project isolation.
        let now = chrono::Utc::now();
        for (id, proj, title) in [
            ("20261206-100000-aaa111", "alpha", "Alpha Secret Sync"),
            ("20261206-110000-bbb222", "beta", "Beta Secret Sync"),
        ] {
            let rec = crate::meeting::MeetingRecord {
                id: id.into(),
                created_at: now,
                updated_at: now,
                title: title.into(),
                project: Some(proj.into()),
                attendees: vec![],
                duration_secs: Some(60.0),
                source: "transcript".into(),
                status: crate::meeting::MeetingStatus::Summarized,
                bookmarks: vec![],
                chunks: vec![],
                transcript: format!("transcript for {proj}"),
                analysis: None,
                markdown_path: None,
                committed_task_count: 0,
                committed_uuids: vec![],
                warning: None,
                keep_audio: Some(false),
                source_cwd: None,
                source_meetings_dir: None,
                instructions: None,
            };
            crate::meeting::save_meeting_session(&state, &rec).unwrap();
        }

        let tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);
        let server = McpServer::new(
            Config::default(),
            state,
            cwd,
            Some("alpha".into()),
            tw.clone(),
        );

        let responses = exchange(
            &server,
            &[
                // Missing `jsonrpc` -> -32600
                json!({"id": 1, "method": "ping"}),
                // `id: null` -> -32600
                json!({"jsonrpc": "2.0", "id": null, "method": "ping"}),
                // Scalar `params` -> -32600
                json!({"jsonrpc": "2.0", "id": 2, "method": "ping", "params": "invalid"}),
                // Add task in `default_project = alpha`
                json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"add_todo","arguments":{"description":"Guard mutation test"}}}),
                // Invalid `cwd` type on `complete_todo` MUST fail BEFORE completing task #1!
                json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"complete_todo","arguments":{"id_or_uuid":"1","cwd":123}}}),
                // Scoped `get_meeting("latest")` resolves alpha, NOT beta!
                json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"get_meeting","arguments":{"id":"latest"}}}),
                // Cross-project `get_meeting` on beta ID MUST fail without `all_projects: true`!
                json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"get_meeting","arguments":{"id":"20261206-110000-bbb222"}}}),
                // With `all_projects: true`, beta meeting is accessible.
                json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"get_meeting","arguments":{"id":"20261206-110000-bbb222","all_projects":true}}}),
            ],
        )
        .await;

        assert_eq!(responses[0]["error"]["code"], -32600);
        assert_eq!(responses[1]["error"]["code"], -32600);
        assert_eq!(responses[2]["error"]["code"], -32600);
        assert_eq!(responses[3]["result"]["isError"], false);
        assert_eq!(responses[4]["result"]["isError"], true);
        // Verify task #1 is STILL pending (pre-mutation validation prevented silent side-effect!).
        let pending = tw
            .export_tasks(Some("alpha"), Some("pending"), None)
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].description, "Guard mutation test");

        assert_eq!(
            responses[5]["result"]["structuredContent"]["title"],
            "Alpha Secret Sync"
        );
        assert_eq!(responses[6]["result"]["isError"], true);
        assert_eq!(
            responses[7]["result"]["structuredContent"]["title"],
            "Beta Secret Sync"
        );
    }
}
