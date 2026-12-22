//! `taskvoice mcp` driven over real stdio by a scripted client: protocol versions, malformed
//! input, prompts, resource templates, completion, `--lock-project` and the remembered Git
//! details. Every session also checks that nothing reached the server's stderr.

mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::{Value, json};
use support::{IsolatedEnv, git, task_installed};

const REPLY_TIMEOUT: Duration = Duration::from_secs(20);

/// A `taskvoice mcp` child with line-based access to its stdout.
struct Client {
    next_id: u64,
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    stderr: Option<JoinHandle<String>>,
}

impl Client {
    fn start(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn taskvoice mcp");
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut stderr = child.stderr.take().unwrap();
        let stderr = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });
        Self {
            next_id: 1000,
            stdin: child.stdin.take(),
            child,
            lines,
            stderr: Some(stderr),
        }
    }

    fn mcp(env: &IsolatedEnv, flags: &[&str]) -> Self {
        let mut command = env.cmd();
        command.arg("mcp").args(flags);
        Self::start(command)
    }

    fn send_raw(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    fn send(&mut self, message: &Value) {
        self.send_raw(&message.to_string());
    }

    /// The next line of output, parsed.
    fn recv(&self) -> Value {
        let line = self
            .lines
            .recv_timeout(REPLY_TIMEOUT)
            .expect("a reply from taskvoice mcp");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line}"))
    }

    /// Send a request and return its reply (which must carry the same `id`).
    fn request(&mut self, message: Value) -> Value {
        self.send(&message);
        let reply = self.recv();
        assert_eq!(reply["id"], message["id"], "{reply}");
        reply
    }

    /// A legacy `tools/call` (numbered automatically) and its successful payload.
    fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.next_id += 1;
        payload(&self.request(tool_call(self.next_id, name, arguments, &Value::Null)))
    }

    /// Close stdin, wait for the server to exit, and return its status, any further output
    /// lines and its stderr.
    fn finish(mut self) -> (ExitStatus, Vec<String>, String) {
        drop(self.stdin.take());
        let status = wait_with_timeout(&mut self.child);
        let rest: Vec<String> = self.lines.try_iter().collect();
        let stderr = self.stderr.take().unwrap().join().unwrap();
        (status, rest, stderr)
    }

    /// Like [`Self::finish`], asserting a clean exit, no further output and an empty stderr.
    fn finish_cleanly(self) {
        let (status, rest, stderr) = self.finish();
        assert!(status.success(), "{status:?}");
        assert!(rest.is_empty(), "unexpected output: {rest:?}");
        assert!(stderr.is_empty(), "stderr must stay empty: {stderr}");
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_with_timeout(child: &mut Child) -> ExitStatus {
    let deadline = std::time::Instant::now() + REPLY_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "taskvoice mcp did not exit at end of input"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A legacy `initialize` at `version`, plus `notifications/initialized`.
fn initialize(client: &mut Client, version: &str) -> Value {
    let reply = client.request(json!({
        "jsonrpc": "2.0", "id": "init", "method": "initialize",
        "params": {"protocolVersion": version, "capabilities": {}, "clientInfo": {"name": "script", "version": "0"}},
    }));
    client.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    reply["result"].clone()
}

/// A `tools/call` request; `meta` is the modern `_meta`, or `Value::Null` for legacy.
fn tool_call(id: u64, name: &str, arguments: Value, meta: &Value) -> Value {
    let mut params = json!({"name": name, "arguments": arguments});
    if !meta.is_null() {
        params["_meta"] = meta.clone();
    }
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params})
}

/// The payload of a successful tool result.
fn payload(reply: &Value) -> Value {
    let result = &reply["result"];
    assert_eq!(result["isError"], false, "{reply}");
    result.get("structuredContent").cloned().unwrap_or_else(|| {
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    })
}

fn annotations_of(env: &IsolatedEnv, description: &str) -> Vec<String> {
    env.export()
        .into_iter()
        .find(|t| t["description"] == description)
        .unwrap_or_else(|| panic!("no task `{description}`"))["annotations"]
        .as_array()
        .map(|notes| {
            notes
                .iter()
                .map(|n| n["description"].as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn head_sha(repo: &Path) -> String {
    let out = git::command(repo)
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// PERF-16: the server remembers Git details between calls, but a commit, a branch switch, a
/// changed `.taskvoice.toml` and a repository created or removed below the folder all show up
/// in the very next call.
#[test]
fn remembered_git_details_follow_commits_branches_settings_and_repositories() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("http://127.0.0.1:9/v1", "http://127.0.0.1:9/v1");
    let cwd = env.repo.to_str().unwrap().to_string();
    // A `git` stand-in that counts the server's calls before running the real one.
    let shims = env._tmp.path().join("shims");
    let git_log = env._tmp.path().join("git-calls");
    std::fs::create_dir_all(&shims).unwrap();
    let real_git = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    std::fs::write(
        shims.join("git"),
        format!(
            "#!/bin/sh\necho git >> \"$SHIM_LOG\"\nexec {} \"$@\"\n",
            real_git.trim()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(shims.join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = env.cmd();
    let path = format!("{}:{}", shims.display(), std::env::var("PATH").unwrap());
    command
        .arg("mcp")
        .env("PATH", path)
        .env("SHIM_LOG", &git_log);
    let mut client = Client::start(command);
    initialize(&mut client, "2025-11-25");
    let git_calls = || {
        std::fs::read_to_string(&git_log)
            .unwrap_or_default()
            .lines()
            .count()
    };
    let log = |client: &mut Client, text: &str| {
        client.call("log_finding", json!({"description": text, "cwd": cwd}));
    };
    let first_sha = head_sha(&env.repo);
    log(&mut client, "Finding on the first commit");
    let after_first = git_calls();
    assert!(after_first > 0, "the first call asks git");
    log(&mut client, "Finding again on the first commit");
    assert_eq!(
        git_calls(),
        after_first,
        "an unchanged repository is not asked again"
    );
    git::run(
        &env.repo,
        &["commit", "-q", "--allow-empty", "-m", "second"],
    );
    let second_sha = head_sha(&env.repo);
    log(&mut client, "Finding on the second commit");
    git::run(&env.repo, &["checkout", "-q", "-b", "ablation-2"]);
    log(&mut client, "Finding on a new branch");

    for (finding, reference) in [
        ("Finding on the first commit", format!("main@{first_sha}")),
        (
            "Finding again on the first commit",
            format!("main@{first_sha}"),
        ),
        ("Finding on the second commit", format!("main@{second_sha}")),
        (
            "Finding on a new branch",
            format!("ablation-2@{second_sha}"),
        ),
    ] {
        let notes = annotations_of(&env, finding);
        assert!(
            notes.contains(&format!("git: {reference}")),
            "{finding}: {notes:?}"
        );
    }

    // `.taskvoice.toml` is read on every call.
    let listed = client.call("list_todos", json!({"cwd": cwd}));
    assert_eq!(listed["project"], "paper.ablation");
    std::fs::write(
        env.repo.join(".taskvoice.toml"),
        "project = \"paper.renamed\"\n",
    )
    .unwrap();
    let listed = client.call("list_todos", json!({"cwd": cwd}));
    assert_eq!(listed["project"], "paper.renamed");

    // A repository created inside the folder takes over its subfolders, and leaving it again
    // returns them to the outer repository.
    let sub = env.repo.join("vendor").join("lib");
    std::fs::create_dir_all(&sub).unwrap();
    let sub_cwd = sub.to_str().unwrap();
    assert_eq!(
        client.call("list_todos", json!({"cwd": sub_cwd}))["project"],
        "paper.renamed"
    );
    git::init(&env.repo.join("vendor"));
    assert_eq!(
        client.call("list_todos", json!({"cwd": sub_cwd}))["project"],
        "vendor"
    );
    std::fs::remove_dir_all(env.repo.join("vendor").join(".git")).unwrap();
    assert_eq!(
        client.call("list_todos", json!({"cwd": sub_cwd}))["project"],
        "paper.renamed"
    );
    client.finish_cleanly();
}

/// PERF-16: calls are handled one at a time in the order they arrive, so pipelined writes never
/// overlap or swap, and a read sent after a write sees it.
#[test]
fn pipelined_calls_are_answered_and_applied_in_request_order() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("http://127.0.0.1:9/v1", "http://127.0.0.1:9/v1");
    let mut client = Client::mcp(&env, &[]);
    initialize(&mut client, "2025-11-25");
    let calls = [
        tool_call(1, "list_todos", json!({"query": "pipelined"}), &Value::Null),
        tool_call(
            2,
            "add_todo",
            json!({"description": "Pipelined first"}),
            &Value::Null,
        ),
        tool_call(3, "list_todos", json!({"query": "pipelined"}), &Value::Null),
        tool_call(
            4,
            "add_todo",
            json!({"description": "Pipelined second"}),
            &Value::Null,
        ),
        tool_call(
            5,
            "add_todo",
            json!({"description": "Pipelined third"}),
            &Value::Null,
        ),
        tool_call(6, "complete_todo", json!({"id_or_uuid": 1}), &Value::Null),
        tool_call(7, "list_todos", json!({"query": "pipelined"}), &Value::Null),
    ];
    let batch: Vec<String> = calls.iter().map(Value::to_string).collect();
    client.send_raw(&batch.join("\n"));
    let replies: Vec<Value> = calls.iter().map(|_| client.recv()).collect();
    let ids: Vec<&Value> = replies.iter().map(|r| &r["id"]).collect();
    assert_eq!(ids, [1, 2, 3, 4, 5, 6, 7], "replies in request order");
    assert_eq!(payload(&replies[0])["count"], 0);
    assert_eq!(payload(&replies[2])["count"], 1);
    assert_eq!(
        payload(&replies[5])["completed"],
        payload(&replies[1])["item"]["uuid"]
    );
    let last = payload(&replies[6]);
    let open: Vec<&Value> = last["todos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| &t["description"])
        .collect();
    assert_eq!(
        open,
        ["Pipelined second", "Pipelined third"]
            .map(Value::from)
            .iter()
            .collect::<Vec<_>>()
    );
    client.finish_cleanly();

    // The undo journal records the writes in the same order.
    let journal = std::fs::read_to_string(env.state_dir.join("history.jsonl")).unwrap();
    let order: Vec<usize> = ["Pipelined first", "Pipelined second", "Pipelined third"]
        .iter()
        .map(|d| {
            journal
                .find(d)
                .unwrap_or_else(|| panic!("{d} in the journal"))
        })
        .collect();
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
}

const LEGACY_VERSIONS: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const MODERN: &str = "2026-07-28";

/// The `_meta` a 2026-07-28 client sends with every request.
fn modern_meta(version: &str) -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": version,
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": {"name": "script", "version": "0"},
    })
}

/// A request; `meta` (unless null) goes into `params._meta`.
fn rpc(id: Value, method: &str, params: Value, meta: &Value) -> Value {
    let mut params = if params.is_null() { json!({}) } else { params };
    if !meta.is_null() {
        params["_meta"] = meta.clone();
    }
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

/// Malformed input, unknown methods, cancellation and a ping, in that order. A notification
/// gets no reply, so the ping's reply must be the next line.
fn check_robustness(client: &mut Client, meta: &Value) {
    client.send_raw("{\"jsonrpc\": \"2.0\", \"id\": 70, \"method\": ");
    let parse = client.recv();
    assert_eq!(parse["error"]["code"], -32700, "{parse}");
    assert_eq!(parse["id"], Value::Null);
    client.send_raw("[]");
    assert_eq!(client.recv()["error"]["code"], -32600);
    let unknown = client.request(rpc(json!(71), "no/such/method", Value::Null, meta));
    assert_eq!(unknown["error"]["code"], -32601, "{unknown}");
    let bad_id = client.request(json!({"jsonrpc": "2.0", "id": null, "method": "tools/list"}));
    assert_eq!(bad_id["error"]["code"], -32600);

    // A call and its cancellation sent together: calls are answered in order, so the call has
    // finished when the cancellation arrives, which is then ignored (2026-07-28 cancellation:
    // "Servers MAY ignore cancellation notifications if ... Processing has already completed").
    let call = rpc(
        json!(72),
        "tools/call",
        json!({"name": "list_todos", "arguments": {}}),
        meta,
    );
    client.send_raw(&format!(
        "{call}\n{}\n{}",
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 72, "reason": "user"}}),
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": "never-sent"}}),
    ));
    assert_eq!(client.recv()["id"], 72);
    let list = client.request(rpc(json!(73), "tools/list", Value::Null, meta));
    assert!(list["result"]["tools"].is_array(), "{list}");
}

/// FEAT-7: each legacy version behaves as before 2026-07-28 support: same handshake and
/// fields, `-32002` for an unknown resource, `server/discover` unknown, no `resultType`.
#[test]
fn every_legacy_version_is_served_as_before_over_stdio() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("http://127.0.0.1:9/v1", "http://127.0.0.1:9/v1");
    for version in LEGACY_VERSIONS {
        let structured = version >= "2025-06-18";
        let mut client = Client::mcp(&env, &[]);
        let init = initialize(&mut client, version);
        assert_eq!(init["protocolVersion"], version);
        assert_eq!(init["serverInfo"]["name"], "taskvoice");
        assert_eq!(init["capabilities"], json!({"tools": {}, "resources": {}}));
        assert!(init.get("resultType").is_none());

        let tools = client.request(rpc(json!(1), "tools/list", Value::Null, &Value::Null));
        let tools = &tools["result"];
        assert_eq!(tools["tools"].as_array().unwrap().len(), 13);
        assert!(tools.get("resultType").is_none() && tools.get("ttlMs").is_none());
        assert_eq!(tools["tools"][0].get("outputSchema").is_some(), structured);

        let called = client.request(tool_call(2, "list_todos", json!({}), &Value::Null));
        assert_eq!(
            called["result"].get("structuredContent").is_some(),
            structured
        );
        assert!(called["result"].get("resultType").is_none(), "{called}");
        assert_eq!(payload(&called)["count"], 0);

        let missing = client.request(rpc(
            json!(3),
            "resources/read",
            json!({"uri": "taskvoice://nope"}),
            &Value::Null,
        ));
        assert_eq!(missing["error"]["code"], -32002, "{missing}");
        let read = client.request(rpc(
            json!(4),
            "resources/read",
            json!({"uri": "taskvoice://context/current"}),
            &Value::Null,
        ));
        assert_eq!(read["result"]["contents"][0]["mimeType"], "text/markdown");
        assert!(read["result"].get("ttlMs").is_none());

        // A modern request on a legacy connection is served the legacy way.
        let discover = client.request(rpc(
            json!(5),
            "server/discover",
            Value::Null,
            &modern_meta(MODERN),
        ));
        assert_eq!(discover["error"]["code"], -32601, "{discover}");
        let ping = client.request(rpc(json!(6), "ping", Value::Null, &modern_meta(MODERN)));
        assert_eq!(ping["result"], json!({}));

        check_robustness(&mut client, &Value::Null);
        // End of input: the server exits cleanly and says nothing more.
        client.finish_cleanly();
    }
}

/// FEAT-7: a 2026-07-28 client discovers the server and calls it without `initialize`; every
/// result carries `resultType` and the server's identity, lists and reads carry caching hints,
/// and the modern error codes apply.
#[test]
fn the_2026_07_28_revision_is_served_per_request_over_stdio() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("http://127.0.0.1:9/v1", "http://127.0.0.1:9/v1");
    let meta = modern_meta(MODERN);
    let mut client = Client::mcp(&env, &[]);

    let unsupported = client.request(rpc(
        json!("d0"),
        "server/discover",
        Value::Null,
        &modern_meta("2099-01-01"),
    ));
    assert_eq!(unsupported["error"]["code"], -32022, "{unsupported}");
    assert_eq!(
        unsupported["error"]["data"],
        json!({"supported": [MODERN], "requested": "2099-01-01"})
    );
    let legacy_claim = client.request(rpc(
        json!("d1"),
        "tools/list",
        Value::Null,
        &modern_meta("2025-11-25"),
    ));
    assert_eq!(legacy_claim["error"]["data"]["supported"], json!([MODERN]));

    let discover = client.request(rpc(json!("d2"), "server/discover", Value::Null, &meta));
    let found = &discover["result"];
    assert_eq!(found["resultType"], "complete", "{discover}");
    assert_eq!(found["supportedVersions"], json!([MODERN]));
    assert_eq!(found["capabilities"], json!({"tools": {}, "resources": {}}));
    assert!(found["instructions"].as_str().unwrap().contains("`cwd`"));
    assert_eq!(
        found["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "taskvoice"
    );
    assert!(found["ttlMs"].as_u64().unwrap() > 0);
    assert_eq!(found["cacheScope"], "public");

    let tools = client.request(rpc(json!(1), "tools/list", Value::Null, &meta));
    let tools = &tools["result"];
    assert_eq!(tools["resultType"], "complete");
    assert_eq!(tools["cacheScope"], "public");
    let list = tools["tools"].as_array().unwrap();
    assert_eq!(list.len(), 13);
    assert!(
        list.iter()
            .all(|t| t["outputSchema"].is_object() && t["title"].is_string())
    );

    let added = client.request(tool_call(
        2,
        "add_todo",
        json!({"description": "Modern task"}),
        &meta,
    ));
    assert_eq!(added["result"]["resultType"], "complete", "{added}");
    assert_eq!(
        added["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "taskvoice"
    );
    assert!(added["result"].get("ttlMs").is_none());
    assert_eq!(payload(&added)["item"]["description"], "Modern task");
    let failed = client.request(tool_call(3, "add_todo", json!({"description": ""}), &meta));
    assert_eq!(failed["result"]["isError"], true);
    assert_eq!(failed["result"]["resultType"], "complete");
    let unknown_tool = client.request(tool_call(4, "delete_everything", json!({}), &meta));
    assert_eq!(unknown_tool["error"]["code"], -32602);

    let read = client.request(rpc(
        json!(5),
        "resources/read",
        json!({"uri": "taskvoice://context/current"}),
        &meta,
    ));
    let read = &read["result"];
    assert!(
        read["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Modern task")
    );
    assert_eq!(
        (read["ttlMs"].clone(), read["cacheScope"].clone()),
        (json!(0), json!("private"))
    );
    let missing = client.request(rpc(
        json!(6),
        "resources/read",
        json!({"uri": "taskvoice://nope"}),
        &meta,
    ));
    assert_eq!(missing["error"]["code"], -32602, "{missing}");
    assert_eq!(missing["error"]["data"]["uri"], "taskvoice://nope");
    let listed = client.request(rpc(json!(7), "resources/list", Value::Null, &meta));
    assert_eq!(
        listed["result"]["resources"][0]["uri"],
        "taskvoice://context/current"
    );
    assert!(listed["result"]["ttlMs"].is_u64());

    // Removed in 2026-07-28, or needing the envelope.
    for method in ["ping", "logging/setLevel", "initialize"] {
        let gone = client.request(rpc(json!(method), method, Value::Null, &meta));
        assert_eq!(gone["error"]["code"], -32601, "{method}: {gone}");
    }
    let bare = client.request(rpc(json!(8), "tools/list", Value::Null, &Value::Null));
    assert_eq!(bare["error"]["code"], -32602, "{bare}");
    let handshake = client.request(json!({"jsonrpc": "2.0", "id": 9, "method": "initialize", "params": {"protocolVersion": "2025-11-25", "capabilities": {"roots": {}}}}));
    assert_eq!(handshake["error"]["code"], -32022, "{handshake}");
    assert_eq!(handshake["error"]["data"]["requested"], "2025-11-25");
    let no_capabilities = json!({"io.modelcontextprotocol/protocolVersion": MODERN});
    let malformed = client.request(rpc(json!(10), "tools/list", Value::Null, &no_capabilities));
    assert_eq!(malformed["error"]["code"], -32602);
    // Legacy notifications ask nothing of a modern client: no `roots/list` is ever sent.
    client.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    client.send(&json!({"jsonrpc": "2.0", "method": "notifications/roots/list_changed"}));

    check_robustness(&mut client, &meta);
    client.finish_cleanly();
}

/// FEAT-7: a dual-era client may probe with `server/discover` and still fall back to
/// `initialize`; the probe pins nothing.
#[test]
fn a_discovery_probe_leaves_the_legacy_handshake_open() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("http://127.0.0.1:9/v1", "http://127.0.0.1:9/v1");
    let mut client = Client::mcp(&env, &[]);
    let probe = client.request(rpc(
        json!(1),
        "server/discover",
        Value::Null,
        &modern_meta(MODERN),
    ));
    assert_eq!(probe["result"]["supportedVersions"], json!([MODERN]));
    let init = initialize(&mut client, "2025-06-18");
    assert_eq!(init["protocolVersion"], "2025-06-18");
    let called = client.request(tool_call(2, "list_todos", json!({}), &Value::Null));
    assert!(called["result"].get("resultType").is_none());
    assert!(called["result"]["structuredContent"].is_object());
    client.finish_cleanly();

    // `initialize` asking for the modern revision still negotiates the newest legacy one.
    let mut client = Client::mcp(&env, &[]);
    assert_eq!(
        initialize(&mut client, MODERN)["protocolVersion"],
        "2025-11-25"
    );
    client.finish_cleanly();
}
