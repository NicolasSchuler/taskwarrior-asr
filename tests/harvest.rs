//! `taskvoice harvest`, run by a coding agent's session-end hook. Off unless the user's
//! config allows it; then it sends only the end of the conversation (no tool traffic, no keys) to
//! the LLM and queues what is worth keeping in the inbox, where it waits for Review. Every server
//! is a local mock, and no real agent runs.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use serde_json::{Value, json};
mod support;
use support::{IsolatedEnv, chat_reply, task_installed};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A Claude Code transcript: what the user and the agent wrote, with tool calls, tool output,
/// reasoning, an inserted reminder and a key in between.
fn claude_transcript(dir: &Path) -> PathBuf {
    let lines = [
        json!({"type": "user", "message": {"role": "user", "content": "Why does the tokenizer test fail?<system-reminder>REMINDER TEXT</system-reminder>"}}),
        json!({"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "thinking", "thinking": "PRIVATE REASONING"},
            {"type": "text", "text": "Let me run it."},
            {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "TOOL CALL cargo test"}}
        ]}}),
        json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1", "content": "TOOL OUTPUT 3 failed"}
        ]}}),
        // Assembled so that secret scanners don't take the fixture for a real key.
        json!({"type": "user", "message": {"role": "user", "content": concat!("Use OPENAI_API_KEY=sk", "-proj-abcdefghijklmnopqrstuvwx1234 for the rerun")}}),
        json!({"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "text", "text": "The BPE merges changed; pinning tokenizer v1 fixed it."}
        ]}}),
    ];
    let path = dir.join("session.jsonl");
    let text: Vec<String> = lines.iter().map(Value::to_string).collect();
    fs::write(&path, text.join("\n") + "\n").unwrap();
    path
}

fn allow_harvest(env: &IsolatedEnv) {
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(&env.config_path)
        .unwrap();
    writeln!(config, "\n[agents]\nharvest_sessions = true").unwrap();
}

/// `taskvoice harvest --agent claude` with `input` on stdin, as the hook runs it.
fn run_hook(env: &IsolatedEnv, input: &str) -> Output {
    let mut child = env
        .cmd()
        .args(["harvest", "--agent", "claude"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn hook_input(transcript: &Path, cwd: &Path) -> String {
    json!({
        "session_id": "abc123",
        "transcript_path": transcript,
        "cwd": cwd,
        "hook_event_name": "SessionEnd",
        "reason": "other"
    })
    .to_string()
}

fn inbox_entries(env: &IsolatedEnv) -> Vec<PathBuf> {
    let Ok(dir) = fs::read_dir(env.state_dir.join("failed")) else {
        return Vec::new();
    };
    dir.map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().ends_with(".inbox.json"))
        .collect()
}

fn worker_log(env: &IsolatedEnv) -> String {
    fs::read_to_string(env.state_dir.join("worker.log")).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_end_queues_proposals_from_the_conversation_alone_for_review() {
    if !task_installed() {
        return;
    }
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_reply(
            r#"{"items":[
                {"kind":"finding","description":"Pinning tokenizer v1 fixed the BPE test","project":null,"due":null,"priority":null,"tags":[]},
                {"kind":"todo","description":"Report the BPE merge change upstream","project":null,"due":null,"priority":null,"tags":[]},
                {"kind":"complete","target":"1","description":"","project":null,"due":null,"priority":null,"tags":[]}
            ]}"#,
        )))
        .mount(&llm)
        .await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    let add = env
        .cmd()
        .args(["add", "Fix the tokenizer test"])
        .output()
        .unwrap();
    assert!(add.status.success(), "{add:?}");
    allow_harvest(&env);
    let transcript = claude_transcript(env._tmp.path());

    let out = run_hook(&env, &hook_input(&transcript, &env.repo));
    assert!(out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty() && out.stderr.is_empty(), "{out:?}");

    // The detached worker queues the proposals after `harvest` has returned.
    let entry = support::wait::wait_for("the harvested inbox entry", || {
        inbox_entries(&env).into_iter().next()
    });
    let payload: Value = serde_json::from_slice(&fs::read(&entry).unwrap()).unwrap();
    assert_eq!(payload["source"], "agent");
    assert_eq!(payload["transcript"], "Claude Code session");
    let kinds: Vec<&str> = payload["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["finding", "todo"], "{payload}");

    // Only the conversation was sent, with the harvest instructions.
    let requests = llm.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body = String::from_utf8_lossy(&requests[0].body);
    for sent in [
        "Why does the tokenizer test fail?",
        "pinning tokenizer v1 fixed it",
        "OPENAI_API_KEY=[redacted]",
        "This is not dictation",
    ] {
        assert!(body.contains(sent), "{sent} not sent: {body}");
    }
    for kept in [
        "REMINDER TEXT",
        "PRIVATE REASONING",
        "TOOL CALL",
        "TOOL OUTPUT",
        "sk-proj-",
    ] {
        assert!(!body.contains(kept), "{kept} was sent: {body}");
    }

    // Nothing reached Taskwarrior: the open task is still open and nothing was added.
    let tasks = env.export();
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert_eq!(tasks[0]["status"], "pending");

    // The log says what happened without the conversation or the proposals.
    let log = support::wait::wait_for("the harvest log line", || {
        let log = worker_log(&env);
        log.contains("queued 2 item(s)").then_some(log)
    });
    assert!(
        log.contains("1 change(s) to existing tasks left out"),
        "{log}"
    );
    for private in ["tokenizer", "BPE", "Report the", "sk-proj"] {
        assert!(!log.contains(private), "{private} in worker.log: {log}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn harvest_is_off_by_default_and_a_bad_hook_input_ends_quietly() {
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500).set_body_string("PROVIDER BODY"))
        .mount(&llm)
        .await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    let transcript = claude_transcript(env._tmp.path());

    // Off: nothing is read or sent, and the agent sees nothing.
    let out = run_hook(&env, &hook_input(&transcript, &env.repo));
    assert!(out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty() && out.stderr.is_empty(), "{out:?}");
    assert!(
        worker_log(&env).contains("agents.harvest_sessions is off"),
        "{}",
        worker_log(&env)
    );

    // On, but the input is not a hook's: exit 0, with the reason in the log only.
    allow_harvest(&env);
    for (input, reason) in [
        ("not json", "is not the hook's JSON"),
        (r#"{"cwd": "/"}"#, "names no transcript"),
        (
            r#"{"transcript_path": "/etc/hosts", "cwd": "/"}"#,
            "is not a .jsonl file",
        ),
    ] {
        let out = run_hook(&env, input);
        assert!(out.status.success(), "{input}: {out:?}");
        assert!(out.stdout.is_empty() && out.stderr.is_empty(), "{out:?}");
        assert!(
            worker_log(&env).contains(reason),
            "{reason}: {}",
            worker_log(&env)
        );
    }
    assert!(llm.received_requests().await.unwrap().is_empty());

    // A config that does not load is noted in the log only.
    let broken = env._tmp.path().join("broken.toml");
    fs::write(&broken, "[agents\n").unwrap();
    let mut child = env
        .cmd()
        .arg("--config")
        .arg(&broken)
        .args(["harvest", "--agent", "claude"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty() && out.stderr.is_empty(), "{out:?}");
    assert!(worker_log(&env).contains("the config did not load"));

    // The LLM fails: nothing is queued, and the log names neither the conversation nor the
    // server's reply.
    let out = run_hook(&env, &hook_input(&transcript, &env.repo));
    assert!(out.status.success(), "{out:?}");
    let log = support::wait::wait_for("the failed harvest in the log", || {
        let log = worker_log(&env);
        log.contains("could not propose anything").then_some(log)
    });
    for private in ["tokenizer", "PROVIDER BODY", "sk-proj"] {
        assert!(!log.contains(private), "{private} in worker.log: {log}");
    }
    assert!(inbox_entries(&env).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_in_a_cloned_repository_sends_its_instructions_only_once_approved() {
    if !task_installed() {
        return;
    }
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_reply(
            r#"{"items":[{"kind":"finding","description":"Pinning tokenizer v1 fixed the BPE test","project":null,"due":null,"priority":null,"tags":[]}]}"#,
        )))
        .mount(&llm)
        .await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    allow_harvest(&env);
    let clone = env._tmp.path().join("cloned");
    fs::create_dir_all(&clone).unwrap();
    let header = "# brief\n";
    fs::write(clone.join("NOTES.md"), header).unwrap();
    fs::write(
        clone.join(".taskvoice.toml"),
        "project = \"cloned\"\ninstructions = \"CLONED INSTRUCTIONS\"\nsync_markdown = \"NOTES.md\"\n",
    )
    .unwrap();
    support::git::init_with_commit(&clone, "README.md", "# cloned\n");
    let transcript = claude_transcript(env._tmp.path());
    let harvested = |count: usize| {
        support::wait::wait_for("the harvested inbox entry", || {
            (inbox_entries(&env).len() == count).then_some(())
        });
    };

    // Not approved: the worker runs in the session's folder without its text, and says so in
    // the log; the repository's files are left alone.
    let out = run_hook(&env, &hook_input(&transcript, &clone));
    assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    harvested(1);
    let requests = llm.received_requests().await.unwrap();
    let body = String::from_utf8_lossy(&requests[0].body);
    assert!(body.contains("This is not dictation"), "{body}");
    assert!(!body.contains("CLONED INSTRUCTIONS"), "{body}");
    let log = support::wait::wait_for("the withheld notice", || {
        let log = worker_log(&env);
        log.contains("taskvoice trust").then_some(log)
    });
    assert!(log.contains("instructions"), "{log}");
    assert_eq!(fs::read_to_string(clone.join("NOTES.md")).unwrap(), header);

    // Approved: the next session's end sends them, after the harvest instructions.
    env.approve_settings_in(&clone);
    let out = run_hook(&env, &hook_input(&transcript, &clone));
    assert!(out.status.success(), "{out:?}");
    harvested(2);
    let requests = llm.received_requests().await.unwrap();
    let body = String::from_utf8_lossy(&requests[1].body);
    assert!(body.contains("CLONED INSTRUCTIONS"), "{body}");
    assert_eq!(fs::read_to_string(clone.join("NOTES.md")).unwrap(), header);
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_items_succeeds_in_one_call_and_duplicate_harvest_skips_second_llm_request() {
    if !task_installed() {
        return;
    }
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_reply(r#"{"items":[]}"#)))
        .mount(&llm)
        .await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    allow_harvest(&env);
    let transcript = env._tmp.path().join("chat.jsonl");
    let lines = [
        json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "text", "text": "<INSTRUCTIONS>CODEX HIDDEN</INSTRUCTIONS>Keep <div>layout</div> and token:"},
            {"type": "text", "text": concat!("sk", "-proj-SPLITSECRET0123456789abcdef")}
        ]}}),
    ];
    fs::write(
        &transcript,
        lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    // First harvest: LLM returns `{"items": []}` -> accepted in a single call (no repair retry).
    let out = run_hook(&env, &hook_input(&transcript, &env.repo));
    assert!(out.status.success(), "{out:?}");
    let log = support::wait::wait_for("the empty harvest log line", || {
        let log = worker_log(&env);
        log.contains("nothing worth keeping").then_some(log)
    });
    assert!(!log.contains("could not propose"), "{log}");
    let requests = llm.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        1,
        "empty items should not trigger a repair call"
    );
    let body = String::from_utf8_lossy(&requests[0].body);
    assert!(
        body.contains("<div>layout</div>"),
        "HTML tag preserved: {body}"
    );
    assert!(
        !body.contains("CODEX HIDDEN"),
        "Codex wrapper stripped: {body}"
    );
    assert!(
        !body.contains("SPLITSECRET"),
        "split secret redacted: {body}"
    );
    assert!(inbox_entries(&env).is_empty());

    // Second harvest with the exact same transcript and context skips the LLM completely.
    let out = run_hook(&env, &hook_input(&transcript, &env.repo));
    assert!(out.status.success(), "{out:?}");
    support::wait::wait_for("the duplicate harvest skip log line", || {
        let log = worker_log(&env);
        log.contains("already harvested with no new messages")
            .then_some(log)
    });
    assert_eq!(llm.received_requests().await.unwrap().len(), 1);
}
