//! The stdio MCP server (`taskvoice mcp`): JSON-RPC 2.0 over newline-delimited stdin/stdout,
//! exposing Taskwarrior todos, findings and meeting sessions to coding agents as tools and one
//! resource (`taskvoice://context/current`).
//!
//! Tool arguments are untyped JSON objects checked field by field (`req_*` / `opt_*` helpers);
//! the `inputSchema` in `tool_definitions` is the published contract and must match what the
//! handlers accept. A tool that fails returns a normal result with `isError: true`; JSON-RPC
//! errors are for malformed requests, unknown methods, tools or resources, and a failed resource
//! read.
//!
//! Invariants: stdout carries only JSON-RPC responses, one per line (nothing else may print to
//! it while the server runs); every Taskwarrior read and write goes through the server's
//! [`TaskwarriorClient`], and writes go through the recorded commit path so `taskvoice undo` can
//! revert them; mutation tools refuse tasks outside the resolved project unless `any_project` is
//! set. The server never records audio or calls ASR or the LLM.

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
    CommitOptions, CommittedItem, DEFAULT_WAIT_TIME, DirectChange, ItemKind, Priority,
    StructuredItem, TaskUpdate, TaskwarriorClient, TwTask, normalize_due, project_matches_scope,
    sanitize_tag, short_id,
};

/// MCP protocol versions this server speaks. A client asking for another one gets the first.
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-03-26", "2024-11-05"];
const RESOURCE_CURRENT_URI: &str = "taskvoice://context/current";
/// `limit` of `list_todos` and `search_findings` when the caller passes none.
const DEFAULT_LIST_LIMIT: usize = 50;
/// Largest `limit` honoured by any list tool; larger values are clamped. Matches the `maximum`
/// in the tool schemas.
const MAX_LIST_LIMIT: usize = 500;
/// `limit` of `list_meetings` when the caller passes none.
const DEFAULT_MEETING_LIST_LIMIT: usize = 20;
/// Most recent findings included in the project brief (resource and `get_project_context`).
const BRIEF_FINDINGS_LIMIT: usize = 20;

// JSON-RPC 2.0 error codes, plus the MCP code for an unknown resource.
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;
const RESOURCE_NOT_FOUND: i64 = -32002;
/// Longest accepted request line. Real MCP requests are a few KiB; anything longer is answered
/// with a parse error and skipped instead of being buffered without bound.
const MAX_REQUEST_LINE_BYTES: usize = 1024 * 1024;

/// One newline-delimited message read from the client, before UTF-8 decoding.
#[derive(Debug)]
enum RequestLine {
    Bytes(Vec<u8>),
    /// The line exceeded `MAX_REQUEST_LINE_BYTES`; its bytes were discarded.
    TooLong,
}

/// Append the bytes of `chunk` up to and including the first newline to `line` (dropping them
/// once the line is over the cap). Returns `(bytes consumed, line complete)`.
fn take_line_chunk(chunk: &[u8], line: &mut Vec<u8>, too_long: &mut bool) -> (usize, bool) {
    let (used, complete) = match chunk.iter().position(|&b| b == b'\n') {
        Some(pos) => (pos + 1, true),
        None => (chunk.len(), false),
    };
    if !*too_long {
        if line.len() + used > MAX_REQUEST_LINE_BYTES {
            *too_long = true;
            line.clear();
        } else {
            line.extend_from_slice(&chunk[..used]);
        }
    }
    (used, complete)
}

/// Read one bounded line from a blocking reader (`None` at EOF).
fn read_request_line_blocking<R: std::io::BufRead>(
    reader: &mut R,
) -> std::io::Result<Option<RequestLine>> {
    let mut line = Vec::new();
    let mut too_long = false;
    let mut read_any = false;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        read_any = true;
        let (used, complete) = take_line_chunk(chunk, &mut line, &mut too_long);
        reader.consume(used);
        if complete {
            break;
        }
    }
    Ok(read_any.then(|| finish_request_line(line, too_long)))
}

/// Read one bounded line from an async reader (`None` at EOF).
async fn read_request_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<RequestLine>> {
    let mut line = Vec::new();
    let mut too_long = false;
    let mut read_any = false;
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            break;
        }
        read_any = true;
        let (used, complete) = take_line_chunk(chunk, &mut line, &mut too_long);
        reader.consume(used);
        if complete {
            break;
        }
    }
    Ok(read_any.then(|| finish_request_line(line, too_long)))
}

fn finish_request_line(line: Vec<u8>, too_long: bool) -> RequestLine {
    if too_long {
        RequestLine::TooLong
    } else {
        RequestLine::Bytes(line)
    }
}

/// A JSON-RPC 2.0 response line: exactly one of `result` and `error` is set.
#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    /// The request's `id`, or `null` when the request could not be read far enough to know it.
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

/// The `error` member of a JSON-RPC response.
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
    /// State directory holding the undo journal and meeting sessions.
    pub state_dir: PathBuf,
    /// Directory the server was started in; used to resolve context when a call passes no `cwd`.
    pub default_cwd: PathBuf,
    /// Project from `-p` at startup; applies when a call passes no `project`.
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
        let (tx, mut rx) = tokio::sync::mpsc::channel::<std::io::Result<RequestLine>>(32);
        // Read stdin on a plain OS thread rather than `tokio::io::stdin()`, whose read runs as a
        // `spawn_blocking` task that Tokio runtime shutdown waits for, so SIGTERM would hang
        // while stdin stays open. The thread is never joined; it ends with the process.
        std::thread::spawn(move || {
            let stdin = std::io::stdin();
            let mut reader = std::io::BufReader::new(stdin.lock());
            loop {
                match read_request_line_blocking(&mut reader) {
                    Ok(None) => break,
                    Ok(Some(line)) => {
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
            self.handle_request_line(line, &mut stdout).await?;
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
                    res = read_request_line(&mut reader) => res?,
                }
            } else {
                read_request_line(&mut reader).await?
            };
            let Some(line) = next else {
                break;
            };
            self.handle_request_line(line, &mut writer).await?;
        }
        Ok(())
    }

    /// Decode one raw request line and handle it. An oversized or non-UTF-8 line gets a JSON-RPC
    /// parse error and the server keeps serving.
    async fn handle_request_line<W: AsyncWrite + Unpin>(
        &self,
        line: RequestLine,
        writer: &mut W,
    ) -> anyhow::Result<()> {
        let message = match line {
            RequestLine::TooLong => format!(
                "Parse error: message longer than {MAX_REQUEST_LINE_BYTES} bytes was discarded"
            ),
            RequestLine::Bytes(bytes) => match String::from_utf8(bytes) {
                Ok(text) => return self.handle_line(&text, writer).await,
                Err(e) => format!(
                    "Parse error: message is not valid UTF-8 ({})",
                    e.utf8_error()
                ),
            },
        };
        let resp = JsonRpcResponse::err(Value::Null, PARSE_ERROR, message);
        write_json_line(writer, &resp).await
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
                let resp =
                    JsonRpcResponse::err(Value::Null, PARSE_ERROR, format!("Parse error: {e}"));
                write_json_line(writer, &resp).await?;
                return Ok(());
            }
        };

        match raw {
            Value::Array(batch) => {
                if batch.is_empty() {
                    let resp = JsonRpcResponse::err(
                        Value::Null,
                        INVALID_REQUEST,
                        "Invalid Request: empty batch",
                    );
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
                INVALID_REQUEST,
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
                    INVALID_REQUEST,
                    "Invalid Request: `id` must be a non-null string or number",
                ));
            }
        };

        // Require `"jsonrpc": "2.0"` per JSON-RPC 2.0 spec.
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Some(JsonRpcResponse::err(
                id.unwrap_or(Value::Null),
                INVALID_REQUEST,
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
                INVALID_REQUEST,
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
                    INVALID_REQUEST,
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
            other => {
                JsonRpcResponse::err(id, METHOD_NOT_FOUND, format!("Method not found: {other}"))
            }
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
            return JsonRpcResponse::err(id, INVALID_PARAMS, "Missing required field `uri`");
        }
        if uri != RESOURCE_CURRENT_URI {
            return JsonRpcResponse::err(
                id,
                RESOURCE_NOT_FOUND,
                format!("Resource not found: {uri}"),
            );
        }

        let ctx = resolve_context(
            &self.config,
            &self.default_cwd,
            &self.state_dir,
            self.default_project.as_deref(),
            self.default_project.is_none(),
            false,
        );
        match build_project_brief(
            &self.tw,
            ctx.project.as_deref(),
            &ctx.finding_tag,
            true,
            BRIEF_FINDINGS_LIMIT,
        ) {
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
            Err(e) => {
                JsonRpcResponse::err(id, INTERNAL_ERROR, format!("Failed to read context: {e}"))
            }
        }
    }

    fn handle_tool_call(&self, id: Value, params: &Value) -> JsonRpcResponse {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return JsonRpcResponse::err(id, INVALID_PARAMS, "Missing required field `name`");
        };
        let args = match params.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(v @ Value::Object(_)) => v.clone(),
            Some(_) => {
                return JsonRpcResponse::err(
                    id,
                    INVALID_PARAMS,
                    "`arguments` must be a JSON object",
                );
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
            other => {
                return JsonRpcResponse::err(id, INVALID_PARAMS, format!("Unknown tool: {other}"));
            }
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
            BRIEF_FINDINGS_LIMIT,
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
        req_non_empty_string(args, "id_or_uuid")?;
        // In this tool `project` is the task's new project, not the scope to resolve.
        let mut scope_args = args.clone();
        if let Some(obj) = scope_args.as_object_mut() {
            obj.remove("project");
        }
        let ctx = self.resolve_tool_context(&scope_args)?;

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
        if update.is_empty() {
            return Err("Failed to update todo: no update fields supplied".to_string());
        }

        let task = self.confined_target(args, &ctx, "update todo")?;
        let item = self
            .record_change(
                &task,
                &DirectChange::Update(update),
                &ctx,
                "mcp update_todo",
            )
            .map_err(|e| format!("Failed to update todo: {e}"))?;

        let synced = sync_markdown_if_configured(&ctx, &self.tw).ok().flatten();

        Ok(json!({
            "uuid": task.uuid,
            "id": item.id,
            "description": item.description,
            "warning": item.warning,
            "updated": task.uuid,
            "synced_markdown": synced.as_deref().map(Path::display).map(|d| d.to_string())
        }))
    }

    fn tool_complete_todo(&self, args: &Value) -> Result<Value, String> {
        reject_undeclared_project(args, "complete_todo")?;
        req_non_empty_string(args, "id_or_uuid")?;
        let ctx = self.resolve_tool_context(args)?;
        let task = self.confined_target(args, &ctx, "complete todo")?;
        let item = self
            .commit_task_action(ItemKind::Complete, &task, &ctx, "mcp complete_todo")
            .map_err(|e| format!("Failed to complete todo: {e}"))?;

        let synced = sync_markdown_if_configured(&ctx, &self.tw).ok().flatten();

        Ok(json!({
            "uuid": task.uuid,
            "id": item.id,
            "description": item.description,
            "warning": item.warning,
            "completed": task.uuid,
            "synced_markdown": synced.as_deref().map(Path::display).map(|d| d.to_string())
        }))
    }

    fn tool_start_todo(&self, args: &Value) -> Result<Value, String> {
        reject_undeclared_project(args, "start_todo")?;
        req_non_empty_string(args, "id_or_uuid")?;
        let ctx = self.resolve_tool_context(args)?;
        let task = self.confined_target(args, &ctx, "start todo")?;
        let item = self
            .commit_task_action(ItemKind::Start, &task, &ctx, "mcp start_todo")
            .map_err(|e| format!("Failed to start todo: {e}"))?;

        let synced = sync_markdown_if_configured(&ctx, &self.tw).ok().flatten();

        Ok(json!({
            "uuid": task.uuid,
            "id": item.id,
            "description": item.description,
            "warning": item.warning,
            "started": true,
            "synced_markdown": synced.as_deref().map(Path::display).map(|d| d.to_string())
        }))
    }

    fn tool_stop_todo(&self, args: &Value) -> Result<Value, String> {
        reject_undeclared_project(args, "stop_todo")?;
        req_non_empty_string(args, "id_or_uuid")?;
        let ctx = self.resolve_tool_context(args)?;
        let task = self.confined_target(args, &ctx, "stop todo")?;
        let item = self
            .commit_task_action(ItemKind::Stop, &task, &ctx, "mcp stop_todo")
            .map_err(|e| format!("Failed to stop todo: {e}"))?;

        let synced = sync_markdown_if_configured(&ctx, &self.tw).ok().flatten();

        Ok(json!({
            "uuid": task.uuid,
            "id": item.id,
            "description": item.description,
            "warning": item.warning,
            "stopped": true,
            "synced_markdown": synced.as_deref().map(Path::display).map(|d| d.to_string())
        }))
    }

    fn tool_snooze_todo(&self, args: &Value) -> Result<Value, String> {
        reject_undeclared_project(args, "snooze_todo")?;
        req_non_empty_string(args, "id_or_uuid")?;
        let raw_wait = req_non_empty_string(args, "wait")?;
        let ctx = self.resolve_tool_context(args)?;
        let norm_wait = normalize_due(raw_wait, DEFAULT_WAIT_TIME).map_err(|e| e.to_string())?;
        let task = self.confined_target(args, &ctx, "snooze todo")?;
        let change = DirectChange::Snooze {
            wait: norm_wait.clone(),
        };
        let item = self
            .record_change(&task, &change, &ctx, "mcp snooze_todo")
            .map_err(|e| format!("Failed to snooze todo: {e}"))?;

        let synced = sync_markdown_if_configured(&ctx, &self.tw).ok().flatten();

        Ok(json!({
            "uuid": task.uuid,
            "id": item.id,
            "description": item.description,
            "warning": item.warning,
            "wait": norm_wait,
            "synced_markdown": synced.as_deref().map(Path::display).map(|d| d.to_string())
        }))
    }

    /// Look up the task a mutation tool targets (`id_or_uuid`). When the resolved context has a
    /// project, a task outside it (and its subprojects) is refused unless the caller passes
    /// `any_project: true`, so a stale working-set ID from another repository cannot change it.
    fn confined_target(
        &self,
        args: &Value,
        ctx: &ResolvedContext,
        action: &str,
    ) -> Result<TwTask, String> {
        let id_or_uuid = req_non_empty_string(args, "id_or_uuid")?;
        let any_project = opt_bool(args, "any_project")?.unwrap_or(false);
        let task = self
            .tw
            .fetch_task(id_or_uuid)
            .map_err(|e| format!("Failed to {action}: {e}"))?
            .ok_or_else(|| format!("Failed to {action}: task `{id_or_uuid}` not found"))?;
        if let Some(scope) = ctx.project.as_deref()
            && !any_project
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
        Ok(task)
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
    ) -> Result<CommittedItem, String> {
        let item = StructuredItem {
            kind,
            description: String::new(),
            target: Some(task.uuid.clone()),
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: Vec::new(),
        };
        let batch = self
            .tw
            .commit_batch_with_source(
                &[item],
                &self.mutation_options(ctx),
                &self.state_dir,
                Some(source),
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
    ) -> Result<CommittedItem, String> {
        let batch = self
            .tw
            .apply_recorded_change(
                &task.uuid,
                change,
                &self.mutation_options(ctx),
                &self.state_dir,
                source,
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

    fn tool_list_meetings(&self, args: &Value) -> Result<Value, String> {
        let all_projects = opt_bool(args, "all_projects")?.unwrap_or(false);
        let limit = opt_limit(args, DEFAULT_MEETING_LIST_LIMIT)?;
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

fn reject_undeclared_project(args: &Value, tool: &str) -> Result<(), String> {
    if args.as_object().is_some_and(|m| m.contains_key("project")) {
        return Err(format!(
            "`{tool}` does not accept `project`; pass `cwd` to select the repo scope or `any_project: true` to change a task outside the active project"
        ));
    }
    Ok(())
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
    async fn mcp_lifecycle_every_tool_batch_and_sync_markdown() {
        if !crate::taskwarrior::task_available_for_tests(
            "mcp_lifecycle_every_tool_batch_and_sync_markdown",
        ) {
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

        // After a snooze to 2099, `get_project_context` hides the waiting task from ready todos.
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

        // `list_todos(status: "completed")` excludes `+finding` entries, so only the completed todo returns.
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
        if !crate::taskwarrior::task_available_for_tests(
            "mcp_error_paths_jsonrpc_batch_and_last_repo_fallback",
        ) {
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
        if !crate::taskwarrior::task_available_for_tests(
            "mcp_strict_jsonrpc_premutation_validation_and_meeting_scoping",
        ) {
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
                // An invalid `cwd` type on `complete_todo` fails before task #1 is completed.
                json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"complete_todo","arguments":{"id_or_uuid":"1","cwd":123}}}),
                // Scoped `get_meeting("latest")` resolves alpha, not beta.
                json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"get_meeting","arguments":{"id":"latest"}}}),
                // Cross-project `get_meeting` on beta's ID fails without `all_projects: true`.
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

    /// Server over a fresh isolated Taskwarrior store, launched from a non-Git directory with
    /// `default_project` as its scope (`None` = global).
    fn isolated_server(tmp: &TempDir, default_project: Option<&str>) -> McpServer {
        let data = tmp.path().join("tw-data");
        let taskrc = tmp.path().join("taskrc");
        let cwd = tmp.path().join("neutral");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        fs::write(&taskrc, format!("data.location={}\n", data.display())).unwrap();
        let tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);
        McpServer::new(
            Config::default(),
            tmp.path().join("state"),
            cwd,
            default_project.map(ToString::to_string),
            tw,
        )
    }

    fn add_in_project(server: &McpServer, description: &str, project: &str) -> TwTask {
        let added = server
            .tool_add_todo(&json!({
                "description": description,
                "project": project,
                "due": "2026-12-15",
                "priority": "M",
                "tags": ["exp"]
            }))
            .unwrap();
        let uuid = added["item"]["uuid"].as_str().unwrap();
        server.tw.fetch_task(uuid).unwrap().unwrap()
    }

    #[test]
    fn mcp_mutations_are_recorded_and_undo_reverts_exactly_them() {
        if !crate::taskwarrior::task_available_for_tests(
            "mcp_mutations_are_recorded_and_undo_reverts_exactly_them",
        ) {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let server = isolated_server(&tmp, Some("alpha"));
        let target = add_in_project(&server, "Ablate warmup", "alpha");
        // The earlier unrelated batch: a second `add_todo`, recorded as `mcp`.
        let earlier = add_in_project(&server, "Earlier capture", "alpha");
        let earlier_batch = crate::taskwarrior::peek_last_undo_batch(&server.state_dir)
            .unwrap()
            .unwrap()
            .batch;
        assert_eq!(
            earlier_batch.items[0].uuid.as_deref(),
            Some(earlier.uuid.as_str())
        );

        let id = target.id.unwrap().to_string();
        let calls: Vec<(&str, Value)> = vec![
            (
                "update_todo",
                json!({
                    "id_or_uuid": id,
                    "description": "Ablate cosine warmup",
                    "priority": "",
                    "wait": "2099-01-01",
                    "add_tags": ["urgent"],
                    "remove_tags": ["exp"],
                    "annotate": "Needs 8xH100"
                }),
            ),
            ("complete_todo", json!({ "id_or_uuid": id })),
            ("start_todo", json!({ "id_or_uuid": id })),
            (
                "snooze_todo",
                json!({ "id_or_uuid": id, "wait": "2099-02-01" }),
            ),
        ];
        for (tool, args) in calls {
            let result =
                server.handle_tool_call(json!(1), &json!({ "name": tool, "arguments": args }));
            let result = result.result.unwrap();
            assert_eq!(result["isError"], false, "{tool}: {result}");

            let peeked = crate::taskwarrior::peek_last_undo_batch(&server.state_dir)
                .unwrap()
                .unwrap()
                .batch;
            assert_eq!(
                peeked.source.as_deref(),
                Some(format!("mcp {tool}").as_str())
            );
            assert_eq!(peeked.items[0].uuid.as_deref(), Some(target.uuid.as_str()));

            server
                .tw
                .undo_last_batch(&server.state_dir)
                .unwrap()
                .unwrap();
            let restored = server.tw.fetch_task(&target.uuid).unwrap().unwrap();
            assert_eq!(restored.status, "pending", "{tool}");
            assert_eq!(restored.description, target.description, "{tool}");
            assert_eq!(restored.priority, target.priority, "{tool}");
            assert_eq!(restored.tags, target.tags, "{tool}");
            assert_eq!(restored.due, target.due, "{tool}");
            assert_eq!(restored.wait, target.wait, "{tool}");
            assert_eq!(restored.start, target.start, "{tool}");
            assert!(
                restored.annotations.is_empty(),
                "{tool}: {:?}",
                restored.annotations
            );

            let top = crate::taskwarrior::peek_last_undo_batch(&server.state_dir)
                .unwrap()
                .unwrap()
                .batch;
            assert_eq!(
                top.batch_id, earlier_batch.batch_id,
                "{tool} undo touched the earlier batch"
            );
        }

        // stop_todo on an active task: undo makes it active again.
        server.tw.start_task(&target.uuid).unwrap();
        let result = server
            .tool_stop_todo(&json!({ "id_or_uuid": target.uuid }))
            .unwrap();
        assert_eq!(result["stopped"], true);
        let peeked = crate::taskwarrior::peek_last_undo_batch(&server.state_dir)
            .unwrap()
            .unwrap()
            .batch;
        assert_eq!(peeked.source.as_deref(), Some("mcp stop_todo"));
        assert_eq!(peeked.items[0].uuid.as_deref(), Some(target.uuid.as_str()));
        server
            .tw
            .undo_last_batch(&server.state_dir)
            .unwrap()
            .unwrap();
        assert!(
            server
                .tw
                .fetch_task(&target.uuid)
                .unwrap()
                .unwrap()
                .is_active()
        );
        let top = crate::taskwarrior::peek_last_undo_batch(&server.state_dir)
            .unwrap()
            .unwrap()
            .batch;
        assert_eq!(top.batch_id, earlier_batch.batch_id);

        // Completing an active task and undoing it restarts the task.
        server
            .tool_complete_todo(&json!({ "id_or_uuid": target.uuid }))
            .unwrap();
        server
            .tw
            .undo_last_batch(&server.state_dir)
            .unwrap()
            .unwrap();
        let restored = server.tw.fetch_task(&target.uuid).unwrap().unwrap();
        assert_eq!(restored.status, "pending");
        assert!(restored.is_active());

        let earlier_now = server.tw.fetch_task(&earlier.uuid).unwrap().unwrap();
        assert_eq!(earlier_now.status, "pending");
    }

    #[test]
    fn mcp_mutations_are_confined_to_the_resolved_project() {
        if !crate::taskwarrior::task_available_for_tests(
            "mcp_mutations_are_confined_to_the_resolved_project",
        ) {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let scoped = isolated_server(&tmp, Some("alpha"));
        let in_scope = add_in_project(&scoped, "Alpha task", "alpha");
        let sub_scope = add_in_project(&scoped, "Alpha subproject task", "alpha.sub");
        let foreign = add_in_project(&scoped, "Beta task", "beta");
        let foreign_id = foreign.id.unwrap().to_string();

        for tool in [
            "complete_todo",
            "start_todo",
            "stop_todo",
            "update_todo",
            "snooze_todo",
        ] {
            let mut args = json!({ "id_or_uuid": foreign_id });
            match tool {
                "update_todo" => args["priority"] = json!("H"),
                "snooze_todo" => args["wait"] = json!("2099-01-01"),
                _ => {}
            }
            let resp = scoped
                .handle_tool_call(json!(1), &json!({ "name": tool, "arguments": args }))
                .result
                .unwrap();
            assert_eq!(resp["isError"], true, "{tool} crossed into another project");
            let text = resp["content"][0]["text"].as_str().unwrap();
            assert!(
                text.contains("Beta task")
                    && text.contains("`beta`")
                    && text.contains("any_project"),
                "{tool}: {text}"
            );
        }
        let untouched = scoped.tw.fetch_task(&foreign.uuid).unwrap().unwrap();
        assert_eq!(untouched.status, "pending");
        assert_eq!(untouched.priority.as_deref(), Some("M"));
        assert_eq!(untouched.wait, None);
        assert!(!untouched.is_active());

        // `update_todo`'s `project` argument is the new project, not the scope: moving an
        // in-scope task elsewhere is allowed, moving a foreign task in is not.
        let moved = scoped.tool_update_todo(&json!({
            "id_or_uuid": in_scope.uuid,
            "project": "gamma"
        }));
        assert!(moved.is_ok(), "{moved:?}");
        scoped
            .tw
            .undo_last_batch(&scoped.state_dir)
            .unwrap()
            .unwrap();
        assert!(
            scoped
                .tool_update_todo(&json!({ "id_or_uuid": foreign.uuid, "project": "alpha" }))
                .is_err()
        );

        // Explicit opt-in, in-scope and subproject targets succeed.
        let resp = scoped
            .tool_complete_todo(&json!({ "id_or_uuid": foreign_id, "any_project": true }))
            .unwrap();
        assert_eq!(resp["completed"], foreign.uuid.as_str());
        assert_eq!(
            scoped.tw.fetch_task(&foreign.uuid).unwrap().unwrap().status,
            "completed"
        );
        scoped
            .tool_complete_todo(&json!({ "id_or_uuid": in_scope.uuid }))
            .unwrap();
        scoped
            .tool_start_todo(&json!({ "id_or_uuid": sub_scope.uuid }))
            .unwrap();
        assert!(
            scoped
                .tool_complete_todo(&json!({ "id_or_uuid": "1", "any_project": "yes" }))
                .is_err()
        );

        // Undeclared `project` argument on mutation tools is rejected so it cannot bypass confinement.
        let other_beta = add_in_project(&scoped, "Beta protected", "beta");
        for (tool_name, mut bad_args) in [
            (
                "complete_todo",
                json!({ "id_or_uuid": other_beta.uuid, "project": "beta" }),
            ),
            (
                "start_todo",
                json!({ "id_or_uuid": other_beta.uuid, "project": "beta" }),
            ),
            (
                "stop_todo",
                json!({ "id_or_uuid": other_beta.uuid, "project": "beta" }),
            ),
            (
                "snooze_todo",
                json!({ "id_or_uuid": other_beta.uuid, "wait": "2099-01-01", "project": "beta" }),
            ),
        ] {
            let res = match tool_name {
                "complete_todo" => scoped.tool_complete_todo(&bad_args),
                "start_todo" => scoped.tool_start_todo(&bad_args),
                "stop_todo" => scoped.tool_stop_todo(&bad_args),
                "snooze_todo" => scoped.tool_snooze_todo(&bad_args),
                _ => unreachable!(),
            };
            let err = res.expect_err(&format!("{tool_name} must reject undeclared project"));
            assert!(
                err.contains("does not accept `project`"),
                "{tool_name}: {err}"
            );
            // Even without `project`, `bad_args` must not have modified the task.
            bad_args.as_object_mut().unwrap().remove("project");
        }
        assert_eq!(
            scoped
                .tw
                .fetch_task(&other_beta.uuid)
                .unwrap()
                .unwrap()
                .status,
            "pending"
        );

        // Global scope (no project resolved) confines nothing.
        let global_tmp = TempDir::new().unwrap();
        let global = isolated_server(&global_tmp, None);
        let other = add_in_project(&global, "Beta elsewhere", "beta");
        let resp = global
            .tool_complete_todo(&json!({ "id_or_uuid": other.id.unwrap().to_string() }))
            .unwrap();
        assert_eq!(resp["completed"], other.uuid.as_str());
    }

    /// Feed raw bytes to the in-process stream harness.
    async fn exchange_bytes(server: &McpServer, input: Vec<u8>) -> Vec<Value> {
        let reader = BufReader::new(std::io::Cursor::new(input));
        let mut output = Vec::<u8>::new();
        server.serve_streams(reader, &mut output).await.unwrap();
        String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn invalid_utf8_and_oversized_lines_get_parse_errors_and_serving_continues() {
        let tmp = TempDir::new().unwrap();
        let server = isolated_server(&tmp, None);
        let ping = |id: u64| format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"ping\"}}\n");

        let mut input = b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"ping\xff\"}\n".to_vec();
        input.extend_from_slice(ping(1).as_bytes());
        input.extend(std::iter::repeat_n(b' ', MAX_REQUEST_LINE_BYTES + 10));
        input.extend_from_slice(b"\n");
        input.extend_from_slice(ping(2).as_bytes());

        let responses = exchange_bytes(&server, input).await;
        assert_eq!(responses.len(), 4, "{responses:?}");
        assert_eq!(responses[0]["error"]["code"], -32700);
        assert!(
            responses[0]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("UTF-8")
        );
        assert_eq!(responses[1]["id"], 1);
        assert_eq!(responses[1]["result"], json!({}));
        assert_eq!(responses[2]["error"]["code"], -32700);
        assert_eq!(responses[3]["id"], 2);
        assert_eq!(responses[3]["result"], json!({}));
    }

    #[test]
    fn blocking_stdin_reader_caps_lines_and_keeps_reading() {
        let mut input = vec![b'x'; MAX_REQUEST_LINE_BYTES + 1];
        input.extend_from_slice(b"\nping\ntail");
        let mut reader = std::io::BufReader::with_capacity(4096, std::io::Cursor::new(input));
        assert!(matches!(
            read_request_line_blocking(&mut reader).unwrap(),
            Some(RequestLine::TooLong)
        ));
        match read_request_line_blocking(&mut reader).unwrap() {
            Some(RequestLine::Bytes(b)) => assert_eq!(b, b"ping\n"),
            other => panic!("unexpected {other:?}"),
        }
        match read_request_line_blocking(&mut reader).unwrap() {
            Some(RequestLine::Bytes(b)) => assert_eq!(b, b"tail"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(read_request_line_blocking(&mut reader).unwrap().is_none());
    }

    #[test]
    fn list_projects_summary_description_matches_returned_counts() {
        let defs = tool_definitions();
        let summary_tool = defs
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "list_projects_summary")
            .expect("list_projects_summary tool definition");
        let desc = summary_tool["description"].as_str().unwrap();
        for field in ["open", "active", "overdue", "waiting", "stale"] {
            assert!(
                desc.contains(field),
                "list_projects_summary description should mention `{field}`: {desc}"
            );
        }
        assert!(
            !desc.contains("finding"),
            "list_projects_summary description must not promise finding counts it does not return: {desc}"
        );
    }
}
