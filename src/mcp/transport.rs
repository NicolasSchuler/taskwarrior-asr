//! Stdio, bounded framing, JSON-RPC envelopes and MCP method dispatch.
//! Only this layer writes protocol output. Tool errors stay in ordinary MCP results.

use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

use super::{McpServer, arguments::tool_definitions};

/// MCP protocol versions this server speaks. A client asking for another one gets the first.
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-03-26", "2024-11-05"];
const RESOURCE_CURRENT_URI: &str = "taskvoice://context/current";

// JSON-RPC 2.0 error codes, plus the MCP code for an unknown resource.
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;
const RESOURCE_NOT_FOUND: i64 = -32002;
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

        match self.current_context_markdown() {
            Ok(md) => JsonRpcResponse::ok(
                id,
                json!({
                    "contents": [{
                        "uri": RESOURCE_CURRENT_URI,
                        "mimeType": "text/markdown",
                        "text": md
                    }]
                }),
            ),
            Err(e) => {
                JsonRpcResponse::err(id, INTERNAL_ERROR, format!("Failed to read context: {e}"))
            }
        }
    }

    pub(super) fn handle_tool_call(&self, id: Value, params: &Value) -> JsonRpcResponse {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return JsonRpcResponse::err(id, INVALID_PARAMS, "Missing required field `name`");
        };
        let args = match params.get("arguments") {
            None => json!({}),
            Some(v @ Value::Object(_)) => v.clone(),
            Some(_) => {
                return JsonRpcResponse::err(
                    id,
                    INVALID_PARAMS,
                    "`arguments` must be a JSON object",
                );
            }
        };

        let Some(result) = self.call_tool(name, args) else {
            return JsonRpcResponse::err(id, INVALID_PARAMS, format!("Unknown tool: {name}"));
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
