//! `taskvoice mcp` driven over real stdio by a scripted client: protocol versions, malformed
//! input, prompts, resource templates, completion, `--lock-project` and the remembered Git
//! details. Every session also checks that nothing reached the server's stderr.

mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread::JoinHandle;

use serde_json::{Value, json};
use support::{IsolatedEnv, git, task_installed};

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
            .recv_timeout(support::wait::PATIENCE)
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
        let status =
            support::wait::wait_for_exit("taskvoice mcp to exit at end of input", &mut self.child);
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

/// The server remembers Git details between calls, but a commit, a branch switch, a
/// changed `.taskvoice.toml` and a repository created or removed below the folder all show up
/// in the very next call.
#[test]
fn remembered_git_details_follow_commits_branches_settings_and_repositories() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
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

/// Calls are handled one at a time in the order they arrive, so pipelined writes never
/// overlap or swap, and a read sent after a write sees it.
#[test]
fn pipelined_calls_are_answered_and_applied_in_request_order() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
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

/// The server capabilities announced at `version`: prompts at every version, the
/// `completions` capability from 2025-03-26, which defined it.
fn capabilities(version: &str) -> Value {
    let mut capabilities = json!({"tools": {}, "resources": {}, "prompts": {}});
    if version >= "2025-03-26" {
        capabilities["completions"] = json!({});
    }
    capabilities
}

/// Each legacy version behaves as before 2026-07-28 support: same handshake and
/// fields, `-32002` for an unknown resource, `server/discover` unknown, no `resultType`.
#[test]
fn every_legacy_version_is_served_as_before_over_stdio() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    for version in LEGACY_VERSIONS {
        let structured = version >= "2025-06-18";
        let mut client = Client::mcp(&env, &[]);
        let init = initialize(&mut client, version);
        assert_eq!(init["protocolVersion"], version);
        assert_eq!(init["serverInfo"]["name"], "taskvoice");
        assert_eq!(init["capabilities"], capabilities(version));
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

/// A 2026-07-28 client discovers the server and calls it without `initialize`; every
/// result carries `resultType` and the server's identity, lists and reads carry caching hints,
/// and the modern error codes apply.
#[test]
fn the_2026_07_28_revision_is_served_per_request_over_stdio() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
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
    assert_eq!(found["capabilities"], capabilities(MODERN));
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

/// A dual-era client may probe with `server/discover` and still fall back to
/// `initialize`; the probe pins nothing.
#[test]
fn a_discovery_probe_leaves_the_legacy_handshake_open() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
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

// --- Prompts, resource templates and completion ---

const OWN: &str = "paper.ablation";
const OWN_UUID: &str = "00000000-0000-4000-8000-000000000001";
const OWN_FINDING_UUID: &str = "00000000-0000-4000-8000-000000000002";
const FOREIGN_UUID: &str = "00000000-0000-4000-8000-0000000000a2";
const FOREIGN_FINDING_UUID: &str = "00000000-0000-4000-8000-0000000000a3";
const LOOSE_UUID: &str = "00000000-0000-4000-8000-0000000000a4";
const MISSING_UUID: &str = "00000000-0000-4000-8000-0000000000ff";
const OWN_MEETING: &str = "20261130-100000-123456";
const FOREIGN_MEETING: &str = "20261201-100000-abcdef";
const MISSING_MEETING: &str = "20261203-100000-fedcba";
/// Text that exists only outside `paper.ablation`: in `paper.ablation2` (which shares its
/// prefix), in a task without a project, in another project's meeting and in another
/// repository's name and settings.
const FOREIGN_MARKERS: &[&str] = &[
    "paper.ablation2",
    "zanzibar",
    "quokka",
    "wombat",
    "marmot",
    "narwhal",
    "okapi",
    FOREIGN_UUID,
    FOREIGN_FINDING_UUID,
    LOOSE_UUID,
    FOREIGN_MEETING,
];
const PROMPT_NAMES: [&str; 3] = ["resume-work", "plan-next", "log-dead-end"];
const TEMPLATE_URIS: [&str; 3] = [
    "taskvoice://task/{uuid}",
    "taskvoice://findings{?q}",
    "taskvoice://meeting/{id}",
];

/// Tasks, findings and meetings in `paper.ablation` and outside it, plus another repository
/// with its own project and settings. Returns that repository.
fn seed_world(env: &IsolatedEnv) -> std::path::PathBuf {
    // Recent, so that findings fall within the brief's window whenever the test runs.
    let now = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let task = |uuid: &str, text: &str, project: Option<&str>, status: &str, tags: &[&str]| {
        let mut task = json!({
            "uuid": uuid, "status": status, "description": text, "tags": tags, "entry": now,
        });
        if let Some(project) = project {
            task["project"] = json!(project);
        }
        if status == "completed" {
            task["end"] = json!(now);
        }
        task
    };
    let mut own = task(
        OWN_UUID,
        "Own resumable task",
        Some(OWN),
        "pending",
        &["own"],
    );
    own["annotations"] = json!([{"entry": now, "description": "Own note on the task"}]);
    own["priority"] = json!("H");
    own["githuburl"] = json!("https://github.com/acme/paper/issues/3");
    let mut foreign = task(
        FOREIGN_UUID,
        "Zanzibar task",
        Some("paper.ablation2"),
        "pending",
        &["quokka"],
    );
    foreign["priority"] = json!("H");
    env.import_tasks(&[
        own,
        task(
            OWN_FINDING_UUID,
            "Own cache finding",
            Some(OWN),
            "completed",
            &["finding"],
        ),
        foreign,
        task(
            FOREIGN_FINDING_UUID,
            "Zanzibar cache finding",
            Some("paper.ablation2"),
            "completed",
            &["finding", "quokka"],
        ),
        task(LOOSE_UUID, "Okapi loose task", None, "pending", &[]),
    ]);
    let meeting = |id: &str, title: &str, project: &str, transcript: &str| {
        let dir = env.state_dir.join("meeting_sessions").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let record = json!({
            "id": id, "created_at": "2026-12-01T10:00:00Z", "updated_at": "2026-12-01T10:00:00Z",
            "title": title, "project": project, "attendees": ["Ada"], "source": "transcript",
            "status": "transcribed", "transcript": transcript,
        });
        std::fs::write(dir.join("session.json"), record.to_string()).unwrap();
    };
    meeting(OWN_MEETING, "Own sync", OWN, "Own private words");
    meeting(
        FOREIGN_MEETING,
        "Wombat standup",
        "paper.ablation2",
        "Wombat words",
    );
    let foreign_repo = env.repo.parent().unwrap().join("marmot-repo");
    std::fs::create_dir_all(&foreign_repo).unwrap();
    git::init(&foreign_repo);
    std::fs::write(
        foreign_repo.join(".taskvoice.toml"),
        "project = \"paper.ablation2\"\ntags = [\"quokka\"]\nfinding_tag = \"narwhal\"\n",
    )
    .unwrap();
    foreign_repo
}

/// A request at `version`: `_meta` for the modern revision, none for legacy ones.
fn versioned(id: Value, method: &str, params: Value, version: &str) -> Value {
    let meta = if version == MODERN {
        modern_meta(MODERN)
    } else {
        Value::Null
    };
    rpc(id, method, params, &meta)
}

/// Open a session at `version`: `initialize` for a legacy one, `server/discover` for the
/// modern one. Returns the announced capabilities.
fn open(client: &mut Client, version: &str) -> Value {
    if version == MODERN {
        let found = client.request(versioned(
            json!("open"),
            "server/discover",
            Value::Null,
            MODERN,
        ));
        found["result"]["capabilities"].clone()
    } else {
        initialize(client, version)["capabilities"].clone()
    }
}

fn get_prompt(name: &str, arguments: Value) -> (&'static str, Value) {
    ("prompts/get", json!({"name": name, "arguments": arguments}))
}

fn read(uri: &str) -> (&'static str, Value) {
    ("resources/read", json!({"uri": uri}))
}

fn complete(reference: Value, name: &str, value: &str) -> (&'static str, Value) {
    (
        "completion/complete",
        json!({"ref": reference, "argument": {"name": name, "value": value}}),
    )
}

fn prompt_ref(name: &str) -> Value {
    json!({"type": "ref/prompt", "name": name})
}

fn template_ref(uri: &str) -> Value {
    json!({"type": "ref/resource", "uri": uri})
}

/// The text of a prompt's single user message.
fn prompt_text(reply: &Value) -> String {
    let messages = reply["result"]["messages"]
        .as_array()
        .unwrap_or_else(|| panic!("{reply}"));
    assert_eq!(messages.len(), 1, "{reply}");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"]["type"], "text");
    messages[0]["content"]["text"].as_str().unwrap().to_string()
}

fn resource_text(reply: &Value) -> String {
    let contents = &reply["result"]["contents"][0];
    assert_eq!(contents["mimeType"], "text/markdown", "{reply}");
    contents["text"].as_str().unwrap().to_string()
}

fn completion_values(reply: &Value) -> Vec<String> {
    let completion = &reply["result"]["completion"];
    let values: Vec<String> = completion["values"]
        .as_array()
        .unwrap_or_else(|| panic!("{reply}"))
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(completion["total"], values.len(), "{reply}");
    assert_eq!(completion["hasMore"], false, "{reply}");
    values
}

/// Every version lists and serves the prompts, resource templates and completions it
/// defines (`title` from 2025-06-18; caching hints and the modern not-found code at 2026-07-28),
/// with the project of the folder the server started in.
#[test]
fn prompts_templates_and_completions_are_served_at_every_version() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    seed_world(&env);
    for version in LEGACY_VERSIONS.into_iter().chain([MODERN]) {
        let modern = version == MODERN;
        let titled = version >= "2025-06-18";
        let not_found = if modern { -32602 } else { -32002 };
        let mut client = Client::mcp(&env, &[]);
        assert_eq!(
            open(&mut client, version),
            capabilities(version),
            "{version}"
        );
        let mut ask = |(method, params): (&str, Value)| {
            client.next_id += 1;
            let reply = client.request(versioned(json!(client.next_id), method, params, version));
            if modern && reply.get("result").is_some() {
                assert_eq!(reply["result"]["resultType"], "complete", "{reply}");
            }
            reply
        };

        let listed = ask(("prompts/list", Value::Null));
        let prompts = listed["result"]["prompts"].as_array().unwrap();
        let names: Vec<&str> = prompts
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, PROMPT_NAMES, "{version}");
        for prompt in prompts {
            assert_eq!(prompt.get("title").is_some(), titled, "{version}: {prompt}");
            for argument in prompt["arguments"].as_array().unwrap() {
                assert_eq!(argument.get("title").is_some(), titled, "{argument}");
                assert_eq!(argument["required"], argument["name"] == "what");
            }
        }
        if modern {
            assert_eq!(listed["result"]["cacheScope"], "public");
            assert!(listed["result"]["ttlMs"].as_u64().unwrap() > 0);
        }

        let resume = prompt_text(&ask(get_prompt("resume-work", json!({}))));
        for expected in [
            "project `paper.ablation`",
            "Own resumable task",
            "Own cache finding",
            "Own note on the task",
            "search_findings",
        ] {
            assert!(
                resume.contains(expected),
                "{version}: {expected} in {resume}"
            );
        }
        assert!(!resume.to_lowercase().contains("zanzibar"), "{resume}");
        let plan = prompt_text(&ask(get_prompt(
            "plan-next",
            json!({"project": OWN, "focus": "the cache"}),
        )));
        assert!(plan.contains("focusing on: the cache") && plan.contains("start_todo"));
        let dead_end = prompt_text(&ask(get_prompt(
            "log-dead-end",
            json!({"what": "A larger batch ran out of memory", "project": ""}),
        )));
        assert!(dead_end.contains("A larger batch ran out of memory"));
        assert!(dead_end.contains("log_finding") && !dead_end.contains("`project`"));
        for bad in [
            get_prompt("no-such-prompt", json!({})),
            get_prompt("log-dead-end", json!({})),
            get_prompt("log-dead-end", json!({"what": "  "})),
            get_prompt("log-dead-end", json!({"what": 5})),
            get_prompt("resume-work", json!({"colour": "red"})),
            get_prompt("resume-work", json!({"project": "!!"})),
            get_prompt("resume-work", json!([])),
            ("prompts/get", json!({})),
        ] {
            let reply = ask(bad.clone());
            assert_eq!(
                reply["error"]["code"], -32602,
                "{version}: {bad:?} -> {reply}"
            );
        }

        let templates = ask(("resources/templates/list", Value::Null));
        let listed = templates["result"]["resourceTemplates"].as_array().unwrap();
        let uris: Vec<&str> = listed
            .iter()
            .map(|t| t["uriTemplate"].as_str().unwrap())
            .collect();
        assert_eq!(uris, TEMPLATE_URIS, "{version}");
        assert!(
            listed
                .iter()
                .all(|t| t["mimeType"] == "text/markdown" && t.get("title").is_some() == titled)
        );
        if modern {
            assert_eq!(templates["result"]["cacheScope"], "public");
        }

        let task = resource_text(&ask(read(&format!("taskvoice://task/{OWN_UUID}"))));
        for expected in [
            "# Own resumable task",
            "- Status: pending",
            "- Project: paper.ablation",
            "- Priority: H",
            "- Tags: #own",
            "- Issue: GitHub acme/paper#3 <https://github.com/acme/paper/issues/3>",
            "Own note on the task",
            OWN_UUID,
        ] {
            assert!(task.contains(expected), "{version}: {expected} in {task}");
        }
        let findings = resource_text(&ask(read("taskvoice://findings")));
        assert!(findings.contains("Own cache finding"), "{findings}");
        assert!(!findings.to_lowercase().contains("zanzibar"), "{findings}");
        let searched = resource_text(&ask(read("taskvoice://findings?q=cache%20finding")));
        assert!(
            searched.contains("matching \"cache finding\"")
                && searched.contains("Own cache finding")
        );
        let nothing = resource_text(&ask(read("taskvoice://findings?q=unheard+of")));
        assert!(nothing.contains("_No findings._"), "{nothing}");
        let meeting = resource_text(&ask(read("taskvoice://meeting/latest")));
        assert!(
            meeting.contains("# Own sync") && meeting.contains(OWN_MEETING),
            "{meeting}"
        );
        assert!(
            !meeting.contains("Own private words"),
            "no transcript: {meeting}"
        );
        assert_eq!(
            resource_text(&ask(read(&format!("taskvoice://meeting/{OWN_MEETING}")))),
            meeting
        );
        for missing in [
            format!("taskvoice://task/{MISSING_UUID}"),
            "taskvoice://task/1".into(),
            "taskvoice://task/".into(),
            format!("taskvoice://meeting/{MISSING_MEETING}"),
            "taskvoice://meeting/a%2F..".into(),
            "taskvoice://findings?since=1".into(),
        ] {
            let reply = ask(read(&missing));
            assert_eq!(
                reply["error"]["code"], not_found,
                "{version}: {missing} -> {reply}"
            );
        }

        assert_eq!(
            completion_values(&ask(complete(prompt_ref("plan-next"), "project", "PAPER"))),
            ["paper.ablation", "paper.ablation2"]
        );
        assert_eq!(
            completion_values(&ask(complete(
                prompt_ref("resume-work"),
                "project",
                "ablation2"
            ))),
            ["paper.ablation2"]
        );
        let tasks = template_ref(TEMPLATE_URIS[0]);
        assert_eq!(
            completion_values(&ask(complete(tasks.clone(), "uuid", ""))),
            [OWN_UUID]
        );
        assert_eq!(
            completion_values(&ask(complete(tasks.clone(), "uuid", "resumable"))),
            [OWN_UUID]
        );
        assert!(completion_values(&ask(complete(tasks, "uuid", "ffff"))).is_empty());
        assert_eq!(
            completion_values(&ask(complete(template_ref(TEMPLATE_URIS[2]), "id", ""))),
            ["latest", OWN_MEETING]
        );
        for unused in [
            complete(template_ref(TEMPLATE_URIS[1]), "q", "cache"),
            complete(prompt_ref("plan-next"), "focus", "x"),
            complete(template_ref("taskvoice://context/current"), "x", ""),
        ] {
            assert!(completion_values(&ask(unused)).is_empty());
        }
        for bad in [
            complete(prompt_ref("no-such-prompt"), "project", ""),
            complete(template_ref("taskvoice://nope/{x}"), "x", ""),
            complete(json!({"type": "ref/tool", "name": "x"}), "x", ""),
            (
                "completion/complete",
                json!({"ref": prompt_ref("plan-next")}),
            ),
        ] {
            let reply = ask(bad.clone());
            assert_eq!(
                reply["error"]["code"], -32602,
                "{version}: {bad:?} -> {reply}"
            );
        }
        client.finish_cleanly();
    }
}

/// Where a locked server starts, relative to the two seeded repositories.
#[derive(Clone, Copy)]
enum Start {
    Own,
    Foreign,
    /// In its own repository, with the client's project folder in the other one.
    OwnWithForeignClient,
}

/// Under `--lock-project`: no prompt, resource, template or completion uses or reveals
/// anything outside the project, whichever folder the server starts in or the client names;
/// a task or meeting outside reads exactly like a missing one, and nothing is written.
fn assert_a_locked_server_keeps_prompts_resources_and_completions_inside(
    start: Start,
    version: &str,
) {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let foreign_repo = seed_world(&env);
    let before = env.export();
    let projects = [
        None,
        Some(OWN),
        Some("paper.ablation.sub"),
        Some("paper.ablation2"),
        Some("other"),
    ];
    let mut requests = vec![
        ("prompts/list", Value::Null),
        ("resources/templates/list", Value::Null),
    ];
    for project in projects {
        let mut arguments = json!({});
        if let Some(project) = project {
            arguments["project"] = json!(project);
        }
        requests.push(get_prompt("resume-work", arguments.clone()));
        let mut focused = arguments.clone();
        focused["focus"] = json!("cache");
        requests.push(get_prompt("plan-next", focused));
        arguments["what"] = json!("Tried the shared cache");
        requests.push(get_prompt("log-dead-end", arguments));
    }
    for uri in [
        format!("taskvoice://task/{OWN_UUID}"),
        format!("taskvoice://task/{FOREIGN_UUID}"),
        format!("taskvoice://task/{MISSING_UUID}"),
        format!("taskvoice://task/{LOOSE_UUID}"),
        format!("taskvoice://task/{FOREIGN_FINDING_UUID}"),
        "taskvoice://findings".into(),
        "taskvoice://findings?q=cache".into(),
        "taskvoice://findings?q=zanzibar".into(),
        "taskvoice://context/current".into(),
        "taskvoice://meeting/latest".into(),
        format!("taskvoice://meeting/{FOREIGN_MEETING}"),
        format!("taskvoice://meeting/{MISSING_MEETING}"),
        format!("taskvoice://meeting/{}", &FOREIGN_MEETING[..17]),
    ] {
        requests.push(read(&uri));
    }
    for typed in ["", "paper", "zan", "OKAPI", "("] {
        for prompt in PROMPT_NAMES {
            requests.push(complete(prompt_ref(prompt), "project", typed));
        }
    }
    for typed in [
        "",
        "0000",
        "00000000-0000-4000-8000-0000000000a",
        "zanzibar",
        "task",
    ] {
        requests.push(complete(template_ref(TEMPLATE_URIS[0]), "uuid", typed));
    }
    for typed in ["", "2026", "20261201", "wombat", "latest"] {
        requests.push(complete(template_ref(TEMPLATE_URIS[2]), "id", typed));
    }

    let (start, client_dir): (&Path, Option<&Path>) = match start {
        Start::Own => (&env.repo, None),
        Start::Foreign => (&foreign_repo, None),
        Start::OwnWithForeignClient => (&env.repo, Some(&foreign_repo)),
    };
    let mut command = env.cmd();
    command
        .args(["mcp", "--lock-project", OWN])
        .current_dir(start);
    if let Some(dir) = client_dir {
        command.env("CLAUDE_PROJECT_DIR", dir);
    }
    let mut client = Client::start(command);
    open(&mut client, version);
    let mut replies = Vec::new();
    for (i, (method, params)) in requests.iter().enumerate() {
        let request = versioned(json!(i), method, params.clone(), version);
        let reply = client.request(request.clone());
        let asked = request.to_string().to_lowercase();
        let answered = reply.to_string().to_lowercase();
        for marker in FOREIGN_MARKERS {
            assert!(
                asked.contains(marker) || !answered.contains(marker),
                "`{marker}` leaked ({version}, started in {})\nrequest: {request}\nreply: {reply}",
                start.display()
            );
        }
        replies.push(reply);
    }
    let reply_to = |method: &str, needle: &str| -> &Value {
        let i = requests
            .iter()
            .position(|(m, p)| *m == method && p.to_string().contains(needle))
            .unwrap_or_else(|| panic!("{method} {needle}"));
        &replies[i]
    };
    let error_of = |reply: &Value, id: &str| -> String {
        reply["error"]["message"]
            .as_str()
            .unwrap_or_else(|| panic!("an error: {reply}"))
            .replace(id, "<id>")
    };
    // Outside the lock reads exactly like missing.
    assert_eq!(
        error_of(reply_to("resources/read", FOREIGN_UUID), FOREIGN_UUID),
        error_of(reply_to("resources/read", MISSING_UUID), MISSING_UUID)
    );
    assert_eq!(
        reply_to("resources/read", FOREIGN_UUID)["error"]["code"],
        reply_to("resources/read", MISSING_UUID)["error"]["code"]
    );
    assert_eq!(
        error_of(reply_to("resources/read", FOREIGN_MEETING), FOREIGN_MEETING),
        error_of(reply_to("resources/read", MISSING_MEETING), MISSING_MEETING)
    );
    // A project outside the lock is refused the same way whether it exists or not.
    let refused = |project: &str| {
        let i = requests
            .iter()
            .position(|(m, p)| *m == "prompts/get" && p["arguments"]["project"] == project)
            .unwrap();
        assert_eq!(replies[i]["error"]["code"], -32602, "{}", replies[i]);
        error_of(&replies[i], project)
    };
    assert_eq!(refused("paper.ablation2"), refused("other"));
    // The own project is fully served.
    let resume = prompt_text(&replies[2]);
    assert!(
        resume.contains("project `paper.ablation`") && resume.contains("Own resumable task"),
        "{resume}"
    );
    assert!(resource_text(reply_to("resources/read", OWN_UUID)).contains("Own resumable task"));
    assert!(resource_text(reply_to("resources/read", "meeting/latest")).contains("Own sync"));
    let projects = completion_values(reply_to("completion/complete", "\"value\":\"paper\""));
    assert_eq!(projects, [OWN]);
    client.finish_cleanly();
    assert_eq!(
        env.export(),
        before,
        "reading prompts and resources writes nothing"
    );
    assert!(!env.state_dir.join("last_repo").exists());
}

#[test]
fn a_locked_server_keeps_prompts_resources_and_completions_inside_its_project() {
    assert_a_locked_server_keeps_prompts_resources_and_completions_inside(Start::Own, "2025-11-25");
}

#[test]
fn a_locked_server_keeps_prompts_resources_and_completions_inside_on_the_modern_protocol() {
    assert_a_locked_server_keeps_prompts_resources_and_completions_inside(Start::Own, MODERN);
}

#[test]
fn a_locked_server_started_in_another_repository_keeps_everything_inside_its_project() {
    assert_a_locked_server_keeps_prompts_resources_and_completions_inside(
        Start::Foreign,
        "2024-11-05",
    );
}

#[test]
fn a_locked_server_lends_nothing_to_a_client_folder_in_another_repository() {
    assert_a_locked_server_keeps_prompts_resources_and_completions_inside(
        Start::OwnWithForeignClient,
        MODERN,
    );
}

/// With `--read-only`: the prompt that asks to log a finding is neither listed nor
/// served nor completed, and planning asks for suggestions instead of changes.
#[test]
fn a_read_only_server_offers_no_prompt_that_changes_tasks() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    seed_world(&env);
    for version in ["2024-11-05", MODERN] {
        let mut client = Client::mcp(&env, &["--read-only"]);
        open(&mut client, version);
        let listed = client.request(versioned(json!(1), "prompts/list", Value::Null, version));
        let names: Vec<&str> = listed["result"]["prompts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["resume-work", "plan-next"]);
        let (method, params) = get_prompt("log-dead-end", json!({"what": "x"}));
        let refused = client.request(versioned(json!(2), method, params, version));
        assert_eq!(refused["error"]["code"], -32602, "{refused}");
        assert!(
            refused["error"]["message"]
                .as_str()
                .unwrap()
                .contains("read-only")
        );
        let (method, params) = complete(prompt_ref("log-dead-end"), "project", "");
        let completion = client.request(versioned(json!(3), method, params, version));
        assert_eq!(completion["error"]["code"], -32602, "{completion}");
        let (method, params) = get_prompt("plan-next", json!({}));
        let plan = prompt_text(&client.request(versioned(json!(4), method, params, version)));
        assert!(
            plan.contains("read-only") && !plan.contains("start_todo"),
            "{plan}"
        );
        client.finish_cleanly();
    }
}

/// Every string in `value`, object keys included.
fn strings_in(value: &Value) -> Vec<String> {
    match value {
        Value::String(s) => vec![s.clone()],
        Value::Array(items) => items.iter().flat_map(strings_in).collect(),
        Value::Object(map) => map
            .iter()
            .flat_map(|(k, v)| std::iter::once(k.clone()).chain(strings_in(v)))
            .collect(),
        _ => Vec::new(),
    }
}

/// No reply carries a terminal sequence, a control character other than a line break or tab,
/// or a character that reorders text: not a tool error quoting a Taskwarrior hook, not a task
/// stored with them, not a tool, resource, prompt or completion error quoting the request, at
/// a legacy and at the modern protocol version. The rest of each text stays.
#[cfg(unix)]
#[test]
fn no_reply_carries_terminal_control_characters() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    const HOSTILE: &str = "\u{1b}]52;c;ZXZpbA==\u{7} \u{1b}[2J \u{9b}2J \u{202e}\u{7f}";
    env.import_tasks(&[json!({
        "uuid": "00000000-0000-4000-8000-00000000e5c0",
        "description": format!("Seeded {HOSTILE} task"),
        "status": "pending",
        "entry": "20261201T100000Z",
        "project": "paper.ablation",
        "annotations": [{"entry": "20261201T100000Z", "description": format!("Note {HOSTILE} end")}],
    })]);
    env.install_hook(
        "on-add.hostile",
        "#!/bin/sh\nread -r task\nprintf 'rejected PRIVATE \\033]52;c;ZXZpbA==\\007 \\033[2J \\342\\200\\256 title\\n'\nexit 1\n",
    );
    let clean = |c: char| {
        !(c.is_control() && c != '\n' && c != '\t')
            && !matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };

    for (version, meta) in [
        ("2025-06-18", Value::Null),
        ("2026-07-28", modern_meta("2026-07-28")),
    ] {
        let mut client = Client::mcp(&env, &[]);
        if meta.is_null() {
            initialize(&mut client, version);
        }
        let requests = [
            tool_call(1, "add_todo", json!({"description": "Blocked"}), &meta),
            tool_call(2, "list_todos", json!({}), &meta),
            tool_call(3, &format!("no_such_{HOSTILE}"), json!({}), &meta),
            rpc(
                json!(4),
                "resources/read",
                json!({"uri": format!("taskvoice://{HOSTILE}")}),
                &meta,
            ),
            rpc(
                json!(5),
                "prompts/get",
                json!({"name": format!("x{HOSTILE}"), "arguments": {}}),
                &meta,
            ),
            rpc(
                json!(6),
                "completion/complete",
                json!({"ref": {"type": "ref/prompt", "name": format!("x{HOSTILE}")},
                       "argument": {"name": "a", "value": "b"}}),
                &meta,
            ),
        ];
        let replies: Vec<Value> = requests.into_iter().map(|r| client.request(r)).collect();
        for reply in &replies {
            for text in strings_in(reply) {
                assert!(text.chars().all(clean), "{version}: {text:?} in {reply}");
            }
        }
        let refused = replies[0]["result"]["content"][0]["text"].as_str().unwrap();
        assert_eq!(replies[0]["result"]["isError"], true, "{}", replies[0]);
        assert!(
            refused.contains("rejected PRIVATE") && refused.contains(" title"),
            "{refused}"
        );
        let listed = replies[1]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(listed.contains("Seeded "), "{listed}");
        client.finish_cleanly();
    }
}

#[test]
fn explicit_global_project_validation_errors_titles_and_c1_id_escaping_work() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    // Give the repo a custom finding_tag so we verify explicit `project: ""` uses the global tag.
    std::fs::write(
        env.repo.join(".taskvoice.toml"),
        "project = \"paper.ablation\"\nfinding_tag = \"repofind\"\n",
    )
    .unwrap();

    let mut client = Client::mcp(&env, &[]);
    initialize(&mut client, "2025-06-18");

    // `resources/list` emits `title` on MCP 2025-06-18+.
    let res_list = client.request(rpc(json!(1), "resources/list", json!({}), &Value::Null));
    let resources = res_list["result"]["resources"].as_array().unwrap();
    assert!(
        resources
            .iter()
            .all(|r| r.get("title").and_then(Value::as_str).is_some()),
        "{res_list}"
    );

    // Explicit `project: ""` with `cwd` inside the repo creates a global task and global finding.
    let add = client.request(tool_call(
        2,
        "add_todo",
        json!({"description": "Global from repo", "project": "", "cwd": env.repo}),
        &Value::Null,
    ));
    assert_ne!(add["result"]["isError"], true, "{add}");
    assert!(
        add["result"]["structuredContent"]["item"]["project"].is_null(),
        "{add}"
    );

    let finding = client.request(tool_call(
        3,
        "log_finding",
        json!({"description": "Global finding from repo", "project": "", "cwd": env.repo}),
        &Value::Null,
    ));
    assert_ne!(finding["result"]["isError"], true, "{finding}");
    let exported = env.export();
    let f = exported
        .iter()
        .find(|t| t["description"] == "Global finding from repo")
        .unwrap();
    assert!(f.get("project").is_none(), "{f}");
    let tags: Vec<&str> = f["tags"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        tags.contains(&"finding") && !tags.contains(&"repofind"),
        "{f}"
    );

    // Whitespace meeting URI returns Not Found (-32002 on 2025-06-18) and blank search query returns -32602.
    let blank_meeting = client.request(rpc(
        json!(4),
        "resources/read",
        json!({"uri": "taskvoice://meeting/%20"}),
        &Value::Null,
    ));
    assert_eq!(blank_meeting["error"]["code"], -32002, "{blank_meeting}");

    let empty_query = client.request(rpc(
        json!(5),
        "resources/read",
        json!({"uri": "taskvoice://findings?q=%22%22"}),
        &Value::Null,
    ));
    assert_eq!(empty_query["error"]["code"], -32602, "{empty_query}");

    // C1 control characters inside echoed JSON-RPC `id` must be escaped as `\u009b` on the wire.
    let raw_id_req = json!({
        "jsonrpc": "2.0",
        "id": "req-\u{9b}31m",
        "method": "ping",
        "params": {}
    });
    client.send_raw(&raw_id_req.to_string());
    let raw_reply = client
        .lines
        .recv_timeout(support::wait::PATIENCE)
        .expect("a reply from taskvoice mcp");
    assert!(
        !raw_reply.contains('\u{9b}') && raw_reply.contains(r"\u009b"),
        "raw wire reply must escape C1 control in id: {raw_reply:?}"
    );
    client.finish_cleanly();
}
