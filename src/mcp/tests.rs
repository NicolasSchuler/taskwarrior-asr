use super::tools::{self, TOOLS};
use super::transport::ProtocolVersion;
use super::transport::{MAX_REQUEST_LINE_BYTES, RequestLine, read_request_line_blocking};
use super::*;
use crate::context::{TrustDecision, decide, repo_trust, write_last_repo};
use std::fs;
use std::process::Command;
use tempfile::TempDir;
use tokio::io::BufReader;

impl McpServer {
    fn invoke(&self, name: &str, args: Value) -> Result<Value, String> {
        self.call_tool(tools::find(name).expect("known tool name"), args)
    }
}

/// Approve `repo`'s `.taskvoice.toml` as `taskvoice trust` would, so its `sync_markdown` is used.
fn approve_repository_settings(repo: &std::path::Path, state: &std::path::Path) {
    let trust = repo_trust(repo, state).unwrap().unwrap();
    decide(state, &trust, TrustDecision::Approved).unwrap();
}

/// `tools/list` entries as the newest protocol version sees them.
fn tool_definitions() -> Value {
    json!(
        TOOLS
            .iter()
            .map(|t| t.definition(ProtocolVersion::SUPPORTED[0]))
            .collect::<Vec<_>>()
    )
}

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
    crate::taskwarrior::write_isolated_taskrc(&taskrc, &data, "");
    crate::test_git::init(&repo);
    fs::write(
        repo.join(".taskvoice.toml"),
        "project = \"mcp.proj\"\nsync_markdown = \".taskvoice/TASKS.md\"\n",
    )
    .unwrap();
    approve_repository_settings(&repo, &state);

    let tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);
    let server = McpServer::new(Config::default(), state, repo.clone(), None, tw);

    let responses = exchange(
        &server,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-06-18" }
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
    assert_eq!(responses[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(
        responses[1]["result"]["tools"].as_array().unwrap().len(),
        13
    );
    assert_eq!(responses[2]["result"]["structuredContent"]["item"]["id"], 1);
    assert!(
        responses[2]["result"]["structuredContent"]["item"]
            .get("undo")
            .is_none()
    );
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
    assert!(resource_md.contains("# taskvoice context (mcp.proj)"));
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
    assert!(mirror.contains("_No open tasks._"));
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
    crate::taskwarrior::write_isolated_taskrc(&taskrc, &data, "");
    crate::test_git::init(&repo);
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
    crate::taskwarrior::write_isolated_taskrc(&taskrc, &data, "");

    // Seed meetings in two separate projects to test `get_meeting` project isolation.
    let now = chrono::Utc::now();
    for (id, proj, title) in [
        ("20261206-100000-aaa111", "alpha", "Alpha Secret Sync"),
        ("20261206-110000-bbb222", "beta", "Beta Secret Sync"),
    ] {
        let rec = crate::meeting::store::MeetingRecord {
            id: id.into(),
            created_at: now,
            updated_at: now,
            title: title.into(),
            project: Some(proj.into()),
            attendees: vec![],
            duration_secs: Some(60.0),
            source: "transcript".into(),
            status: crate::meeting::store::MeetingStatus::Summarized,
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
            saved_tasks: Vec::new(),
            progress: Default::default(),
        };
        crate::meeting::store::save_meeting_session(&state, &rec).unwrap();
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
    crate::taskwarrior::write_isolated_taskrc(&taskrc, &data, "");
    let tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);
    McpServer::new(
        Config::default(),
        tmp.path().join("state"),
        cwd,
        default_project.map(ToString::to_string),
        tw,
    )
}

#[test]
fn every_tool_rejects_misspelled_fields_before_execution() {
    let tmp = TempDir::new().unwrap();
    let server = isolated_server(&tmp, None);
    for definition in tool_definitions().as_array().unwrap() {
        let name = &definition["name"];
        let schema = &definition["inputSchema"];
        assert_eq!(schema["additionalProperties"], false);
        let mut args = json!({"cwdd": "."});
        if let Some(fields) = schema["required"].as_array() {
            for field in fields {
                let key = field.as_str().unwrap();
                args[key] = json!(match key {
                    "description" => "Should never be applied",
                    "id_or_uuid" => "1",
                    "wait" => "2099-01-01",
                    _ => panic!("missing test value for {key}"),
                });
            }
        }
        let params = json!({"name": name, "arguments": args});
        let result = server.handle_tool_call(json!(1), &params).result.unwrap();
        assert_eq!(result["isError"], true, "{name}: {result}");
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("cwdd"),
            "{name}: {result}"
        );
    }
    assert!(!server.state_dir.join("history.jsonl").exists());
}

#[tokio::test]
async fn missing_cwd_and_unresolved_repositories_cannot_expose_other_projects() {
    if !crate::taskwarrior::task_available_for_tests("mcp_scope") {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let mut server = isolated_server(&tmp, None);
    let foreign = add_in_project(&server, "Other project task", "other");
    let repo = tmp.path().join("+++");
    fs::create_dir(&repo).unwrap();
    crate::test_git::init(&repo);
    server.default_cwd = repo;

    for (name, args) in [
        ("list_todos", json!({"cwd": tmp.path().join("missing")})),
        ("list_meetings", json!({"cwd": tmp.path().join("taskrc")})),
        ("get_project_context", json!({"cwd": ""})),
        ("list_todos", json!({"project": "+++"})),
        (
            "add_todo",
            json!({"description": "Never created", "cwd": tmp.path().join("missing")}),
        ),
        (
            "complete_todo",
            json!({"id_or_uuid": foreign.uuid, "cwd": tmp.path().join("missing"), "any_project": true}),
        ),
        ("get_project_context", json!({})),
        ("list_todos", json!({})),
        ("search_findings", json!({})),
        ("list_meetings", json!({})),
        ("complete_todo", json!({"id_or_uuid": foreign.uuid})),
    ] {
        let params = json!({"name": name, "arguments": args});
        let result = server.handle_tool_call(json!(1), &params).result.unwrap();
        assert_eq!(result["isError"], true, "{name}: {result}");
        assert!(!result.to_string().contains("Other project task"));
    }
    let responses = exchange(&server, &[
        json!({"jsonrpc":"2.0","id":1,"method":"resources/read","params":{"uri":"taskvoice://context/current"}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_todos","arguments":{"project":"other"}}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_meetings","arguments":{"all_projects":true}}}),
    ]).await;
    assert!(responses[0].get("error").is_some());
    assert!(!responses[0].to_string().contains("Other project task"));
    assert_eq!(responses[1]["result"]["structuredContent"]["count"], 1);
    assert_eq!(responses[2]["result"]["isError"], false);
    let pending = server.tw.export_tasks(None, Some("pending"), None).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].uuid, foreign.uuid);
}

fn add_in_project(server: &McpServer, description: &str, project: &str) -> TwTask {
    let added = server
        .invoke(
            "add_todo",
            json!({
                "description": description,
                "project": project,
                "due": "2026-12-15",
                "priority": "M",
                "tags": ["exp"]
            }),
        )
        .unwrap();
    let uuid = added["item"]["uuid"].as_str().unwrap();
    server.tw.fetch_task(uuid).unwrap().unwrap()
}

#[test]
fn omitted_update_fields_preserve_values_and_explicit_empty_strings_clear_them() {
    if !crate::taskwarrior::task_available_for_tests("mcp_clear_fields") {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let server = isolated_server(&tmp, Some("alpha"));
    let original = add_in_project(&server, "Edit fields", "alpha");
    let key = &original.uuid;
    server
        .invoke(
            "update_todo",
            json!({
                "id_or_uuid": key,
                "wait": "2099-01-01",
            }),
        )
        .unwrap();
    let updated = server.tw.fetch_task(key).unwrap().unwrap();
    assert_eq!(updated.priority, original.priority);
    assert_eq!(updated.due, original.due);
    assert_eq!(updated.project, original.project);
    assert!(updated.wait.is_some());
    server
        .invoke(
            "update_todo",
            json!({
                "id_or_uuid": key,
                "wait": "",
                "due": "",
                "priority": "",
                "project": "",
            }),
        )
        .unwrap();
    let cleared = server.tw.fetch_task(key).unwrap().unwrap();
    assert_eq!(cleared.priority, None);
    assert_eq!(cleared.due, None);
    assert_eq!(cleared.wait, None);
    assert_eq!(cleared.project, None);

    // A blank value clears too, and an update that only clears is still a change.
    server
        .invoke(
            "update_todo",
            json!({
                "id_or_uuid": key,
                "any_project": true,
                "project": "alpha",
                "due": "2099-01-02",
                "wait": "2099-01-01",
            }),
        )
        .unwrap();
    let set = server.tw.fetch_task(key).unwrap().unwrap();
    assert!(set.due.is_some() && set.wait.is_some() && set.project.is_some());
    server
        .invoke(
            "update_todo",
            json!({ "id_or_uuid": key, "wait": " ", "due": "  ", "project": " " }),
        )
        .unwrap();
    let cleared = server.tw.fetch_task(key).unwrap().unwrap();
    assert_eq!(cleared.due, None);
    assert_eq!(cleared.wait, None);
    assert_eq!(cleared.project, None);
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
    let earlier_batch = crate::history::peek_last_undo_batch(&server.state_dir)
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
        let result = server.handle_tool_call(json!(1), &json!({ "name": tool, "arguments": args }));
        let result = result.result.unwrap();
        assert_eq!(result["isError"], false, "{tool}: {result}");
        assert_eq!(result["structuredContent"]["undo_available"], true);
        if tool == "complete_todo" {
            let completed = server.tw.fetch_task(&target.uuid).unwrap().unwrap();
            assert!(completed.annotations.is_empty());
        }

        let peeked = crate::history::peek_last_undo_batch(&server.state_dir)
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

        let top = crate::history::peek_last_undo_batch(&server.state_dir)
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
        .invoke("stop_todo", json!({ "id_or_uuid": target.uuid }))
        .unwrap();
    assert_eq!(result["stopped"], true);
    let peeked = crate::history::peek_last_undo_batch(&server.state_dir)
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
    let top = crate::history::peek_last_undo_batch(&server.state_dir)
        .unwrap()
        .unwrap()
        .batch;
    assert_eq!(top.batch_id, earlier_batch.batch_id);

    // Completing an active task and undoing it restarts the task.
    server
        .invoke("complete_todo", json!({ "id_or_uuid": target.uuid }))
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
            text.contains("Beta task") && text.contains("`beta`") && text.contains("any_project"),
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
    let moved = scoped.invoke(
        "update_todo",
        json!({
            "id_or_uuid": in_scope.uuid,
            "project": "gamma"
        }),
    );
    assert!(moved.is_ok(), "{moved:?}");
    scoped
        .tw
        .undo_last_batch(&scoped.state_dir)
        .unwrap()
        .unwrap();
    assert!(
        scoped
            .invoke(
                "update_todo",
                json!({ "id_or_uuid": foreign.uuid, "project": "alpha" })
            )
            .is_err()
    );

    // Explicit opt-in, in-scope and subproject targets succeed.
    let resp = scoped
        .invoke(
            "complete_todo",
            json!({ "id_or_uuid": foreign_id, "any_project": true }),
        )
        .unwrap();
    assert_eq!(resp["completed"], foreign.uuid.as_str());
    assert_eq!(
        scoped.tw.fetch_task(&foreign.uuid).unwrap().unwrap().status,
        "completed"
    );
    scoped
        .invoke("complete_todo", json!({ "id_or_uuid": in_scope.uuid }))
        .unwrap();
    scoped
        .invoke("start_todo", json!({ "id_or_uuid": sub_scope.uuid }))
        .unwrap();
    assert!(
        scoped
            .invoke(
                "complete_todo",
                json!({ "id_or_uuid": "1", "any_project": "yes" })
            )
            .is_err()
    );

    // Undeclared `project` argument on mutation tools is rejected so it cannot bypass confinement.
    let other_beta = add_in_project(&scoped, "Beta protected", "beta");
    for (tool_name, bad_args) in [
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
        let res = scoped.invoke(tool_name, bad_args);
        let err = res.expect_err(&format!("{tool_name} must reject undeclared project"));
        assert!(
            err.contains("unknown field `project`"),
            "{tool_name}: {err}"
        );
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
        .invoke(
            "complete_todo",
            json!({ "id_or_uuid": other.id.unwrap().to_string() }),
        )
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

#[test]
fn mcp_explicit_cwd_overrides_default_project_and_explicit_global_skips_last_repo() {
    if !crate::taskwarrior::task_available_for_tests(
        "mcp_explicit_cwd_overrides_default_project_and_explicit_global_skips_last_repo",
    ) {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let repo_beta = tmp.path().join("beta");
    let home_dir = tmp.path().join("home");
    fs::create_dir_all(&repo_beta).unwrap();
    fs::create_dir_all(&home_dir).unwrap();
    crate::test_git::init(&repo_beta);
    fs::write(
        repo_beta.join(".taskvoice.toml"),
        "project = \"beta\"\ntags = [\"repo_only\"]\nsync_markdown = \"TASKS.md\"\n",
    )
    .unwrap();

    // Server pinned with `-p alpha` and default_cwd outside any repo.
    let mut server = isolated_server(&tmp, Some("alpha"));
    approve_repository_settings(&repo_beta, &server.state_dir);
    server.default_cwd = home_dir.clone();
    crate::context::write_last_repo(&server.state_dir, &repo_beta, Some("beta"));

    // Calling `add_todo` and `complete_todo` with explicit `cwd: repo_beta` must target `beta`.
    let added = server
        .invoke(
            "add_todo",
            json!({"description": "Beta task", "cwd": repo_beta}),
        )
        .unwrap();
    assert_eq!(added["item"]["project"], "beta");
    let uuid = added["item"]["uuid"].as_str().unwrap().to_string();

    let completed = server
        .invoke(
            "complete_todo",
            json!({"id_or_uuid": uuid, "cwd": repo_beta}),
        )
        .unwrap();
    assert_eq!(completed["completed"], uuid);

    // Explicitly global item outside a repo must not pull `last_repo`'s tags or mirror.
    let _ = fs::remove_file(repo_beta.join("TASKS.md"));
    let global = server
        .invoke(
            "add_todo",
            json!({"description": "Personal task", "project": ""}),
        )
        .unwrap();
    assert!(global["item"]["project"].is_null());
    assert_eq!(global["item"]["tags"], json!([]));
    assert!(global["synced_markdown"].is_null());
    assert!(!repo_beta.join("TASKS.md").exists());

    // Deleted tasks must not appear in `list_todos(status: "all")`.
    let global_uuid = global["item"]["uuid"].as_str().unwrap();
    server.tw.delete_task(global_uuid).unwrap();
    let listed = server
        .invoke("list_todos", json!({"cwd": home_dir, "status": "all"}))
        .unwrap();
    let listed_uuids: Vec<&str> = listed["todos"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["uuid"].as_str())
        .collect();
    assert!(!listed_uuids.contains(&global_uuid));
}

/// A value for each published property name, valid for its schema. A new property must be
/// added here, so the published schema and the decoder cannot drift apart (ARCH-22).
fn sample_values(property: &str, schema: &Value) -> Vec<Value> {
    if let Some(values) = schema["enum"].as_array() {
        return values.clone();
    }
    match property {
        "id_or_uuid" => vec![json!("1"), json!(1), json!("a1b2c3d4")],
        "due" | "wait" => vec![json!("2099-01-01"), json!("tomorrow"), json!("+2w")],
        "since" | "until" => vec![json!("2026-12-01"), json!("7"), json!("yesterday")],
        "limit" | "findings_limit" => vec![json!(1), json!(MAX_LIST_LIMIT_FOR_TESTS)],
        "tags" | "add_tags" | "remove_tags" => vec![json!(["exp", "lr"])],
        "refs" => vec![json!([]), json!(["src/main.rs:42", "src/x.rs:40-52"])],
        "cwd" => vec![json!(".")],
        "query" => vec![json!("LR \"small split\"")],
        "description" | "project" | "tag" | "branch" | "annotate" | "id" => {
            vec![json!("paper")]
        }
        "include_findings" | "all_projects" | "any_project" | "include_transcript" => {
            vec![json!(true), json!(false)]
        }
        other => panic!("no sample value for published property `{other}`"),
    }
}

const MAX_LIST_LIMIT_FOR_TESTS: usize = 500;

#[test]
fn every_published_property_and_value_decodes() {
    for tool in TOOLS {
        let schema = (tool.input_schema)();
        assert_eq!(schema["type"], "object", "{}", tool.name);
        assert_eq!(schema["additionalProperties"], false, "{}", tool.name);
        let properties = schema["properties"].as_object().unwrap();
        let mut base = json!({});
        for field in schema["required"].as_array().into_iter().flatten() {
            let key = field.as_str().unwrap();
            assert!(properties.contains_key(key), "{}: {key}", tool.name);
            base[key] = sample_values(key, &properties[key])[0].clone();
        }
        assert!((tool.check)(base.clone()).is_ok(), "{}: {base}", tool.name);
        for (key, property) in properties {
            assert!(
                property["description"]
                    .as_str()
                    .is_some_and(|d| !d.is_empty()),
                "{}: `{key}` needs a description",
                tool.name
            );
            for value in sample_values(key, property) {
                let mut args = base.clone();
                args[key] = value.clone();
                let decoded = (tool.check)(args.clone());
                assert!(decoded.is_ok(), "{}: {args} -> {decoded:?}", tool.name);
            }
        }
        let output = (tool.output_schema)();
        assert_eq!(output["type"], "object", "{}", tool.name);
    }
}

#[test]
fn the_tool_table_drives_names_hints_and_the_client_allowlist() {
    let mut names: Vec<&str> = TOOLS.iter().map(|t| t.name).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), TOOLS.len(), "tool names must be unique");
    for tool in TOOLS {
        assert!(
            tool.name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "{}",
            tool.name
        );
        assert!(!tool.title.is_empty() && !tool.title.contains("todo"));
        assert!(
            !tool.description.contains("TODO") && !tool.description.contains("Safely"),
            "{}: {}",
            tool.name,
            tool.description
        );
        if tool.auto_approve {
            assert!(!tool.writes(), "{} cannot be auto-approved", tool.name);
        }
    }
    // The Antigravity allowlist printed by `taskvoice install agy` lists exactly the tools the
    // table marks as safe to approve without asking.
    let approved: Vec<&str> = auto_approved_tool_names().collect();
    let snippet = crate::install::agy_allowlist_snippet(&approved);
    let listed: Vec<&str> = snippet
        .split("mcp(taskvoice/")
        .skip(1)
        .map(|rest| rest.split(')').next().unwrap())
        .collect();
    assert_eq!(listed, approved);
}

async fn initialize(server: &McpServer, version: &str, extra: &[Value]) -> Vec<Value> {
    let mut requests = vec![
        json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":version,"capabilities":{}}}),
        json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_projects_summary","arguments":{}}}),
    ];
    requests.extend_from_slice(extra);
    exchange(server, &requests).await
}

#[tokio::test]
async fn each_protocol_version_gets_only_the_fields_it_defines() {
    if !crate::taskwarrior::task_available_for_tests("protocol_versions") {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let server = isolated_server(&tmp, Some("alpha"));
    for (requested, negotiated, annotations, structured) in [
        ("2024-11-05", "2024-11-05", false, false),
        ("2025-03-26", "2025-03-26", true, false),
        ("2025-06-18", "2025-06-18", true, true),
        ("2025-11-25", "2025-11-25", true, true),
        ("2099-01-01", "2025-11-25", true, true),
    ] {
        let responses = initialize(&server, requested, &[]).await;
        let init = &responses[0]["result"];
        assert_eq!(init["protocolVersion"], negotiated);
        let instructions = init["instructions"].as_str().unwrap();
        assert!(instructions.contains("`cwd`") && instructions.contains("undo"));

        let tools = responses[1]["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), TOOLS.len());
        for tool in tools {
            assert_eq!(
                tool.get("annotations").is_some(),
                annotations,
                "{requested}"
            );
            assert_eq!(
                tool.get("outputSchema").is_some(),
                structured,
                "{requested}"
            );
            assert_eq!(tool.get("title").is_some(), structured, "{requested}");
        }
        let complete = tools.iter().find(|t| t["name"] == "complete_todo").unwrap();
        let read = tools
            .iter()
            .find(|t| t["name"] == "search_findings")
            .unwrap();
        if annotations {
            assert_eq!(complete["annotations"]["readOnlyHint"], false);
            assert_eq!(complete["annotations"]["idempotentHint"], true);
            assert_eq!(read["annotations"]["readOnlyHint"], true);
            assert_eq!(read["annotations"]["title"], "Search findings");
        }

        let call = &responses[2]["result"];
        assert_eq!(
            call.get("structuredContent").is_some(),
            structured,
            "{requested}"
        );
        let text = call["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains('\n'), "compact JSON: {text}");
        let payload: Value = serde_json::from_str(text).unwrap();
        assert_eq!(payload["count"], 0);
    }
}

/// Just enough JSON Schema to check results against the published `outputSchema`s.
fn conforms(value: &Value, schema: &Value, path: &str) -> Result<(), String> {
    if let Some(kind) = schema.get("type") {
        let kinds: Vec<&str> = match kind {
            Value::String(k) => vec![k.as_str()],
            Value::Array(ks) => ks.iter().filter_map(Value::as_str).collect(),
            _ => vec![],
        };
        let ok = kinds.iter().any(|k| match *k {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "integer" => value.is_i64() || value.is_u64(),
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            _ => false,
        });
        if !ok {
            return Err(format!("{path}: {value} is not {kinds:?}"));
        }
    }
    if let Some(min) = schema.get("minimum").and_then(Value::as_i64)
        && value.as_i64().is_some_and(|v| v < min)
    {
        return Err(format!("{path}: {value} < {min}"));
    }
    for field in schema["required"].as_array().into_iter().flatten() {
        let key = field.as_str().unwrap();
        if value.get(key).is_none() {
            return Err(format!("{path}: missing `{key}`"));
        }
    }
    if let (Some(props), Some(object)) = (schema["properties"].as_object(), value.as_object()) {
        for (key, sub) in props {
            if let Some(v) = object.get(key) {
                conforms(v, sub, &format!("{path}.{key}"))?;
            }
        }
    }
    if let (Some(items), Some(array)) = (schema.get("items"), value.as_array()) {
        for (i, v) in array.iter().enumerate() {
            conforms(v, items, &format!("{path}[{i}]"))?;
        }
    }
    Ok(())
}

#[test]
fn every_structured_result_conforms_to_its_output_schema() {
    if !crate::taskwarrior::task_available_for_tests("output_schemas") {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let server = isolated_server(&tmp, Some("alpha"));
    let todo = add_in_project(&server, "Tune LR warmup", "alpha");
    let calls = [
        ("get_project_context", json!({})),
        ("list_todos", json!({"query": "LR"})),
        (
            "log_finding",
            json!({"description": "LR 0.1 diverges", "tags": ["opt"]}),
        ),
        (
            "search_findings",
            json!({"query": "LR", "tags": ["opt"], "since": "7"}),
        ),
        ("search_findings", json!({"all_projects": true})),
        (
            "add_todo",
            json!({"description": "Second", "priority": "l", "wait": "2020-01-01"}),
        ),
        (
            "update_todo",
            json!({"id_or_uuid": todo.uuid, "annotate": "note"}),
        ),
        ("start_todo", json!({"id_or_uuid": todo.uuid})),
        ("stop_todo", json!({"id_or_uuid": todo.uuid})),
        (
            "snooze_todo",
            json!({"id_or_uuid": todo.uuid, "wait": "2020-01-01"}),
        ),
        ("complete_todo", json!({"id_or_uuid": todo.uuid})),
        ("list_projects_summary", json!({})),
        ("list_meetings", json!({})),
    ];
    for (name, args) in calls {
        let result = server
            .invoke(name, args.clone())
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let schema = (tools::find(name).unwrap().output_schema)();
        conforms(&result, &schema, name).unwrap_or_else(|e| panic!("{e}\n{result}"));
    }
}

#[test]
fn agents_get_capped_context_searches_and_friendly_arguments() {
    if !crate::taskwarrior::task_available_for_tests("capped_context") {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let server = isolated_server(&tmp, Some("alpha"));
    let tasks: Vec<Value> = (0..40)
        .map(|i| {
            json!({
                "uuid": format!("00000000-0000-4000-8000-{i:012}"), "status": "pending",
                "description": format!("Synthetic task {i}"), "project": "alpha",
                "entry": "20261201T100000Z",
            })
        })
        .collect();
    let file = tmp.path().join("seed.json");
    fs::write(&file, serde_json::to_vec(&tasks).unwrap()).unwrap();
    assert!(
        Command::new("task")
            .env("TASKRC", tmp.path().join("taskrc"))
            .env("TASKDATA", tmp.path().join("tw-data"))
            .args(["rc.verbose=nothing", "import", file.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );

    // PERF-2: a capped list with a total count and a "more" marker, without a Markdown copy.
    let context = server.invoke("get_project_context", json!({})).unwrap();
    assert_eq!(context["todo_count"], 40);
    assert_eq!(context["todos"].as_array().unwrap().len(), 30);
    assert_eq!(context["has_more_todos"], true);
    assert_eq!(context["has_more_findings"], false);
    assert!(context.get("markdown").is_none());
    let small = server
        .invoke("get_project_context", json!({"limit": 5}))
        .unwrap();
    assert_eq!(small["todos"].as_array().unwrap().len(), 5);
    let all = server
        .invoke("get_project_context", json!({"limit": 500}))
        .unwrap();
    assert_eq!(all["has_more_todos"], false);
    let resource = server.current_context_markdown().unwrap();
    assert!(resource.contains("## Open tasks (40)"), "{resource}");
    assert!(resource.contains("_10 more open tasks not shown._"));

    // FEAT-9: text search over open tasks with the findings search rules.
    let found = server
        .invoke("list_todos", json!({"query": "task 7"}))
        .unwrap();
    assert_eq!(found["total_count"], 1, "{found}");
    assert_eq!(found["todos"][0]["description"], "Synthetic task 7");
    let page = server.invoke("list_todos", json!({"limit": 10})).unwrap();
    assert_eq!(
        (page["count"].clone(), page["has_more"].clone()),
        (json!(10), json!(true))
    );
    assert!(server.invoke("list_todos", json!({"query": " "})).is_err());

    // DX-14: integer IDs, any-case priorities, CLI date forms and a warning for a past wait.
    let id = found["todos"][0]["id"].as_u64().unwrap();
    let updated = server
        .invoke(
            "update_todo",
            json!({"id_or_uuid": id, "priority": "h", "due": "tomorrow"}),
        )
        .unwrap();
    assert!(updated.get("wait_warning").is_none());
    let task = server
        .tw
        .fetch_task("00000000-0000-4000-8000-000000000007")
        .unwrap()
        .unwrap();
    assert_eq!(task.priority.as_deref(), Some("H"));
    assert!(task.due.is_some());
    let snoozed = server
        .invoke(
            "snooze_todo",
            json!({"id_or_uuid": id, "wait": "2020-01-02"}),
        )
        .unwrap();
    assert!(
        snoozed["wait_warning"]
            .as_str()
            .is_some_and(|w| w.contains("in the past")),
        "{snoozed}"
    );
    let future = server
        .invoke("snooze_todo", json!({"id_or_uuid": id, "wait": "+2w"}))
        .unwrap();
    assert!(future.get("wait_warning").is_none(), "{future}");
}

#[tokio::test]
async fn client_project_folder_and_roots_pick_the_project_and_say_why() {
    if !crate::taskwarrior::task_available_for_tests("client_project_folder") {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let make_repo = |name: &str, project: &str| {
        let repo = tmp.path().join(name);
        fs::create_dir_all(&repo).unwrap();
        crate::test_git::init(&repo);
        fs::write(
            repo.join(".taskvoice.toml"),
            format!("project = \"{project}\"\n"),
        )
        .unwrap();
        repo
    };
    let env_repo = make_repo("from-env", "envproj");
    let root_repo = make_repo("from-root", "rootproj");

    // CLAUDE_PROJECT_DIR comes first.
    let server = isolated_server(&tmp, None)
        .with_options(McpOptions {
            client_project_dir: Some(env_repo.clone()),
            ..McpOptions::default()
        })
        .unwrap();
    let added = server
        .invoke("add_todo", json!({"description": "From the client folder"}))
        .unwrap();
    assert_eq!(added["item"]["project"], "envproj");
    assert_eq!(added["scope"]["source"], "client_project_dir");
    assert!(
        added["scope"]["reason"]
            .as_str()
            .unwrap()
            .contains("CLAUDE_PROJECT_DIR")
    );
    // An explicit `cwd` still wins.
    let explicit = server
        .invoke("list_todos", json!({"cwd": root_repo.to_str().unwrap()}))
        .unwrap();
    assert_eq!(explicit["scope"]["source"], "cwd_argument");
    assert_eq!(explicit["project"], "rootproj");

    // Without it, the first root the client lists is used once the client has answered.
    let server = isolated_server(&tmp, None);
    let root_uri = format!("file://{}", root_repo.to_str().unwrap().replace(' ', "%20"));
    let responses = exchange(
        &server,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{"roots":{"listChanged":true}}}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":"taskvoice-roots-1","result":{"roots":[{"uri": root_uri, "name":"root"}]}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_todos","arguments":{}}}),
        ],
    )
    .await;
    assert_eq!(responses.len(), 3, "{responses:?}");
    assert_eq!(responses[1]["method"], "roots/list");
    assert_eq!(responses[1]["id"], "taskvoice-roots-1");
    let listed = &responses[2]["result"]["structuredContent"];
    assert_eq!(listed["project"], "rootproj", "{listed}");
    assert_eq!(listed["scope"]["source"], "client_root");

    // A locked server follows roots that change during the session, but a root outside the
    // lock lends it nothing: not its project, settings or path.
    let server = isolated_server(&tmp, None)
        .with_options(McpOptions {
            lock_project: Some("envproj".into()),
            ..McpOptions::default()
        })
        .unwrap();
    let env_uri = format!("file://{}", env_repo.to_str().unwrap().replace(' ', "%20"));
    let call = |id: u64| json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"list_todos","arguments":{}}});
    let responses = exchange(
        &server,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{"roots":{"listChanged":true}}}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":"taskvoice-roots-1","result":{"roots":[{"uri": env_uri}]}}),
            call(2),
            json!({"jsonrpc":"2.0","method":"notifications/roots/list_changed"}),
            json!({"jsonrpc":"2.0","id":"taskvoice-roots-2","result":{"roots":[{"uri": root_uri}]}}),
            call(3),
        ],
    )
    .await;
    let results: Vec<&Value> = responses
        .iter()
        .filter(|r| r["id"] == 2 || r["id"] == 3)
        .map(|r| &r["result"]["structuredContent"])
        .collect();
    assert_eq!(results.len(), 2, "{responses:?}");
    assert_eq!(results[0]["scope"]["source"], "locked_project");
    assert!(
        results[0]["scope"]["directory"]
            .as_str()
            .is_some_and(|d| d.ends_with("from-env")),
        "{}",
        results[0]
    );
    assert_eq!(results[1]["project"], "envproj", "{}", results[1]);
    assert_eq!(results[1]["scope"]["directory"], Value::Null);
    let text = results[1].to_string();
    assert!(
        !text.contains("rootproj") && !text.contains("from-root"),
        "{text}"
    );

    // Without roots support nothing is requested, and the start directory applies.
    let server = isolated_server(&tmp, None);
    let responses = initialize(
        &server,
        "2025-11-25",
        &[json!({"jsonrpc":"2.0","method":"notifications/initialized"})],
    )
    .await;
    assert!(
        responses.iter().all(|r| r.get("method").is_none()),
        "{responses:?}"
    );
}

#[test]
fn file_uris_decode_to_paths() {
    use super::transport::file_uri_to_path;
    assert_eq!(
        file_uri_to_path("file:///Users/me/My%20Repo"),
        Some(std::path::PathBuf::from("/Users/me/My Repo"))
    );
    assert_eq!(
        file_uri_to_path("file://localhost/tmp/x"),
        Some(std::path::PathBuf::from("/tmp/x"))
    );
    assert_eq!(file_uri_to_path("https://example.com/x"), None);
    assert_eq!(file_uri_to_path("file://server/share"), None);
}
