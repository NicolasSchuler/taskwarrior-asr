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
