//! Stdio, bounded framing, JSON-RPC envelopes and MCP method dispatch, per era (see
//! `protocol`). Only this layer writes protocol output. Tool errors stay in ordinary MCP results.

use std::path::PathBuf;

use serde::Serialize;
use serde_json::{Value, json};
#[cfg(test)]
use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use super::McpServer;
pub(super) use super::protocol::ProtocolVersion;
use super::protocol::{Caching, Era, INVALID_PARAMS, Route, RpcError, decorate_modern, route};
use super::resources::{resource_definitions, template_definitions};
use super::tools::{self, TOOLS};

/// Prefix of the IDs of requests this server sends to the client (`roots/list`).
const SERVER_REQUEST_PREFIX: &str = "taskvoice-roots-";

/// What this connection has negotiated and learned from the client.
#[derive(Debug, Default)]
pub(super) struct Session {
    /// Legacy or modern, decided by the first request other than `server/discover`.
    pub era: Era,
    /// `None` until `initialize`; calls before it are answered as for the newest version.
    pub protocol: Option<ProtocolVersion>,
    /// The client declared the `roots` capability.
    client_roots: bool,
    /// Directories from the client's last `roots/list` answer, in its order.
    pub roots: Vec<PathBuf>,
    /// ID of the `roots/list` request still waiting for an answer.
    pending_roots: Option<String>,
    sent_requests: u64,
    /// Requests to the client, written after the current message is answered.
    outbox: Vec<Value>,
}

impl Session {
    pub(super) fn protocol(&self) -> ProtocolVersion {
        self.protocol.unwrap_or(ProtocolVersion::SUPPORTED[0])
    }

    fn request_roots(&mut self) {
        if !self.client_roots {
            return;
        }
        self.sent_requests += 1;
        let id = format!("{SERVER_REQUEST_PREFIX}{}", self.sent_requests);
        self.outbox
            .push(json!({ "jsonrpc": "2.0", "id": id, "method": "roots/list" }));
        self.pending_roots = Some(id);
    }

    fn receive(&mut self, id: &Value, result: Option<&Value>) {
        if id.as_str().is_none() || self.pending_roots.as_deref() != id.as_str() {
            return;
        }
        self.pending_roots = None;
        // A client error or a malformed answer leaves the roots unknown.
        self.roots = result
            .and_then(|r| r.get("roots"))
            .and_then(Value::as_array)
            .map(|roots| {
                roots
                    .iter()
                    .filter_map(|root| root.get("uri").and_then(Value::as_str))
                    .filter_map(file_uri_to_path)
                    .collect()
            })
            .unwrap_or_default();
    }
}

/// The local path of a `file://` URI (percent-decoded), or `None` for other URIs.
pub(super) fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path.starts_with('/') {
        return None;
    }
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = path.get(i + 1..i + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            decoded.push(byte);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    use std::os::unix::ffi::OsStringExt;
    Some(PathBuf::from(std::ffi::OsString::from_vec(decoded)))
}

// JSON-RPC 2.0 error codes.
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
/// Longest accepted request line. Real MCP requests are a few KiB; anything longer is answered
/// with a parse error and skipped instead of being buffered without bound.
pub(super) const MAX_REQUEST_LINE_BYTES: usize = 1024 * 1024;

/// One newline-delimited message read from the client, before UTF-8 decoding.
#[derive(Debug)]
pub(super) enum RequestLine {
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
pub(super) fn read_request_line_blocking<R: std::io::BufRead>(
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
#[cfg(test)]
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
pub(super) struct JsonRpcResponse {
    jsonrpc: &'static str,
    /// The request's `id`, or `null` when the request could not be read far enough to know it.
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) result: Option<Value>,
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

/// Every string in `value`, object keys included, without terminal controls
/// ([`crate::text::without_terminal_controls`]). Every result and error goes through here: they
/// carry Taskwarrior's and its hooks' messages, task text and the request's own words, and a
/// client may show any of them on a terminal.
fn clean_strings(value: &mut Value) {
    match value {
        Value::String(text) => {
            if let Some(clean) = crate::text::without_terminal_controls(text) {
                *text = clean;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(clean_strings),
        Value::Object(map) => {
            if map
                .keys()
                .any(|key| key.chars().any(crate::text::is_terminal_control))
            {
                *map = std::mem::take(map)
                    .into_iter()
                    .map(|(key, mut item)| {
                        clean_strings(&mut item);
                        let key = crate::text::without_terminal_controls(&key).unwrap_or(key);
                        (key, item)
                    })
                    .collect();
            } else {
                map.values_mut().for_each(clean_strings);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

impl JsonRpcResponse {
    /// A result, cleaned by [`clean_strings`]. The request's `id` goes back unchanged.
    fn ok(id: Value, mut result: Value) -> Self {
        clean_strings(&mut result);
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self::from_error(id, RpcError::new(code, message))
    }

    /// An error, its message and data cleaned by [`clean_strings`].
    fn from_error(id: Value, error: RpcError) -> Self {
        let message =
            crate::text::without_terminal_controls(&error.message).unwrap_or(error.message);
        let mut data = error.data;
        data.iter_mut().for_each(clean_strings);
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code: error.code,
                message,
                data,
            }),
        }
    }

    fn from_result(id: Value, result: Result<Value, RpcError>) -> Self {
        match result {
            Ok(result) => Self::ok(id, result),
            Err(error) => Self::from_error(id, error),
        }
    }
}

impl McpServer {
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
    #[cfg(test)]
    pub async fn serve_streams<R, W>(&self, reader: R, writer: W) -> anyhow::Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let (_tx, rx) = tokio::sync::watch::channel(false);
        self.serve_streams_with_shutdown(reader, writer, rx).await
    }

    /// Serve newline-delimited JSON-RPC 2.0 messages until EOF or `shutdown` flips to `true`.
    #[cfg(test)]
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

        let result = self.answer(raw, writer).await;
        let outbox = std::mem::take(&mut self.session().outbox);
        for request in outbox {
            write_json_line(writer, &request).await?;
        }
        result
    }

    async fn answer<W: AsyncWrite + Unpin>(
        &self,
        raw: Value,
        writer: &mut W,
    ) -> anyhow::Result<()> {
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

        // An answer to a request this server sent (`roots/list`) gets no reply.
        if !obj.contains_key("method")
            && let Some(id) = &id
            && (obj.contains_key("result") || obj.contains_key("error"))
        {
            self.session().receive(id, obj.get("result"));
            return None;
        }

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
        let Some(id) = id else {
            if matches!(
                method,
                "notifications/initialized" | "notifications/roots/list_changed"
            ) {
                self.session().request_roots();
            }
            return None;
        };

        let routed = {
            let mut session = self.session();
            let (routed, era) = route(session.era, method, &params);
            session.era = era;
            routed
        };
        Some(match routed {
            Route::Legacy => self.answer_legacy(id, method, &params),
            Route::Modern(version) => {
                JsonRpcResponse::from_result(id, self.answer_modern(method, &params, version))
            }
            Route::Reject(error) => JsonRpcResponse::from_error(id, error),
        })
    }

    /// A request on a legacy connection, answered exactly as before 2026-07-28 support.
    fn answer_legacy(&self, id: Value, method: &str, params: &Value) -> JsonRpcResponse {
        let version = self.session().protocol();
        match method {
            "initialize" => self.handle_initialize(id, params),
            "ping" => JsonRpcResponse::ok(id, json!({})),
            "tools/list" => {
                JsonRpcResponse::ok(id, json!({ "tools": self.tool_definitions(version) }))
            }
            "tools/call" => JsonRpcResponse::from_result(id, self.tool_call(params, version)),
            "resources/list" => {
                JsonRpcResponse::ok(id, json!({ "resources": resource_definitions(version) }))
            }
            "resources/read" => {
                JsonRpcResponse::from_result(id, self.resource_read(params, version))
            }
            "resources/templates/list" => JsonRpcResponse::ok(
                id,
                json!({ "resourceTemplates": template_definitions(version) }),
            ),
            "prompts/list" => {
                JsonRpcResponse::ok(id, json!({ "prompts": self.prompt_definitions(version) }))
            }
            "prompts/get" => JsonRpcResponse::from_result(id, self.prompt_get(params)),
            "completion/complete" => JsonRpcResponse::from_result(id, self.complete(params)),
            other => method_not_found(id, other),
        }
    }

    /// A 2026-07-28 request: stateless, so nothing from a session (negotiated version, roots)
    /// applies. Every result gets `resultType`, the server's identity and caching hints.
    fn answer_modern(
        &self,
        method: &str,
        params: &Value,
        version: ProtocolVersion,
    ) -> Result<Value, RpcError> {
        let (mut result, caching) = match method {
            "server/discover" => (
                json!({
                    "supportedVersions": ProtocolVersion::MODERN.map(ProtocolVersion::as_str),
                    "capabilities": version.capabilities(),
                    "instructions": self.instructions(),
                }),
                // The instructions name a locked project.
                Caching::Static {
                    public: self.options.lock_project.is_none(),
                },
            ),
            "tools/list" => (
                json!({ "tools": self.tool_definitions(version) }),
                Caching::Static { public: true },
            ),
            "tools/call" => (self.tool_call(params, version)?, Caching::None),
            "resources/list" => (
                json!({ "resources": resource_definitions(version) }),
                Caching::Static { public: true },
            ),
            "resources/read" => (self.resource_read(params, version)?, Caching::Fresh),
            "resources/templates/list" => (
                json!({ "resourceTemplates": template_definitions(version) }),
                Caching::Static { public: true },
            ),
            "prompts/list" => (
                json!({ "prompts": self.prompt_definitions(version) }),
                Caching::Static { public: true },
            ),
            "prompts/get" => (self.prompt_get(params)?, Caching::None),
            "completion/complete" => (self.complete(params)?, Caching::None),
            other => {
                return Err(RpcError::new(
                    METHOD_NOT_FOUND,
                    format!("Method not found: {other}"),
                ));
            }
        };
        decorate_modern(&mut result, caching);
        Ok(result)
    }

    fn handle_initialize(&self, id: Value, params: &Value) -> JsonRpcResponse {
        let negotiated =
            ProtocolVersion::negotiate(params.get("protocolVersion").and_then(Value::as_str));
        {
            let mut session = self.session();
            session.protocol = Some(negotiated);
            session.client_roots = params
                .get("capabilities")
                .and_then(|c| c.get("roots"))
                .is_some_and(Value::is_object);
            session.roots.clear();
        }

        JsonRpcResponse::ok(
            id,
            json!({
                "protocolVersion": negotiated.as_str(),
                "capabilities": negotiated.capabilities(),
                "serverInfo": super::protocol::server_info(),
                "instructions": self.instructions(),
            }),
        )
    }

    /// The `tools/list` entries for `version`; `--read-only` lists only readers.
    pub(super) fn tool_definitions(&self, version: ProtocolVersion) -> Vec<Value> {
        TOOLS
            .iter()
            .filter(|tool| !(self.options.read_only && tool.writes()))
            .map(|tool| tool.definition(version))
            .collect()
    }

    /// A `tools/call` answered at the session's version.
    #[cfg(test)]
    pub(super) fn handle_tool_call(&self, id: Value, params: &Value) -> JsonRpcResponse {
        let version = self.session().protocol();
        JsonRpcResponse::from_result(id, self.tool_call(params, version))
    }

    fn tool_call(&self, params: &Value, version: ProtocolVersion) -> Result<Value, RpcError> {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "Missing required field `name`",
            ));
        };
        let args = match params.get("arguments") {
            None => json!({}),
            Some(v @ Value::Object(_)) => v.clone(),
            Some(_) => {
                return Err(RpcError::new(
                    INVALID_PARAMS,
                    "`arguments` must be a JSON object",
                ));
            }
        };

        let Some(tool) = tools::find(name) else {
            return Err(RpcError::new(
                INVALID_PARAMS,
                format!("Unknown tool: {name}"),
            ));
        };

        Ok(match self.call_tool(tool, args) {
            Ok(mut payload) => {
                // Cleaned before it is copied into the text block, where JSON escapes would hide
                // its controls from `JsonRpcResponse::ok`.
                clean_strings(&mut payload);
                // Compact JSON: the text block is what older clients hand to the model.
                let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into());
                let mut result = json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": false
                });
                if version.has_structured_content() {
                    result["structuredContent"] = payload;
                }
                result
            }
            Err(err_msg) => json!({
                "content": [{ "type": "text", "text": err_msg }],
                "isError": true
            }),
        })
    }
}

fn method_not_found(id: Value, method: &str) -> JsonRpcResponse {
    JsonRpcResponse::err(id, METHOD_NOT_FOUND, format!("Method not found: {method}"))
}

async fn write_json_line<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    payload: &T,
) -> anyhow::Result<()> {
    let mut bytes = crate::text::to_json(payload)?.into_bytes();
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}
