mod support;

use std::fs;

use serde_json::{Value, json};
use support::{IsolatedEnv, mcp_calls, task_installed};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn unresolved_repository_does_not_export_other_projects() {
    if !task_installed() {
        return;
    }
    let server = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200).set_body_json(json!({
        "choices":[{"message":{"content":r#"{"items":[{"kind":"todo","description":"Example"}]}"#}}]
    }))).mount(&server).await;
    let mut env = IsolatedEnv::new(&server.uri(), &server.uri());
    env.task(&["add", "project:other", "Other_project_task"]);
    env.task(&["1", "annotate", "Other_project_annotation"]);
    let repo = env.repo.with_file_name("+++");
    fs::rename(&env.repo, &repo).unwrap();
    env.repo = repo;
    fs::write(
        env.repo.join(".taskvoice.toml"),
        "sync_markdown = 'TASKS.md'\n",
    )
    .unwrap();
    let result = env.cmd().args(["add", "Local item"]).output().unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(
        !env.repo.join("TASKS.md").exists(),
        "unexpected mirror in an unresolved repository"
    );
    let result = env.cmd().args(["context"]).output().unwrap();
    assert!(!result.status.success());
    assert!(!String::from_utf8_lossy(&result.stdout).contains("Other_project_"));
    let all = env.cmd().args(["context", "--all"]).output().unwrap();
    assert!(all.status.success());
    assert!(String::from_utf8_lossy(&all.stdout).contains("Other_project_task"));
    let capture = env
        .cmd()
        .args(["text", "--yes", "Example"])
        .output()
        .unwrap();
    assert!(capture.status.success(), "{capture:?}");
    let calls = server.received_requests().await.unwrap();
    assert_eq!(calls.len(), 1);
    assert!(!String::from_utf8_lossy(&calls[0].body).contains("Other_project_"));
    let tasks = env.export();
    assert_eq!(tasks.len(), 3);
    assert_eq!(
        tasks
            .iter()
            .find(|t| t["description"] == "Example")
            .unwrap()["project"],
        Value::Null
    );
}

#[test]
fn no_project_overrides_native_default() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let rc = fs::read_to_string(&env.taskrc).unwrap();
    fs::write(&env.taskrc, format!("{rc}default.project=work\n")).unwrap();
    for cmd in [
        ["--no-project", "add", "New task"],
        ["--no-project", "note", "New finding"],
    ] {
        let out = env.cmd().args(cmd).arg("--json").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(result["items"][0]["project"].is_null());
    }
    let tasks = env.export();
    assert_eq!(tasks.len(), 2);
    assert!(tasks.iter().all(|t| t["project"].is_null()), "{tasks:?}");
}

/// A second repository whose `.taskvoice.toml` names project `other`.
fn other_repo(env: &IsolatedEnv) -> std::path::PathBuf {
    let other = env.repo.with_file_name("other-repo");
    fs::create_dir_all(&other).unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&other)
            .status()
            .unwrap()
            .success()
    );
    fs::write(other.join(".taskvoice.toml"), "project = \"other\"\n").unwrap();
    other
}

fn seed_two_projects(env: &IsolatedEnv) {
    let task = |n: u32, text: &str, project: &str, status: &str, tags: &[&str]| {
        json!({
            "uuid": format!("00000000-0000-4000-8000-{n:012}"), "status": status,
            "description": text, "project": project, "tags": tags,
            "entry": "20261201T100000Z", "end": "20261201T110000Z",
        })
    };
    let mut open_own = task(1, "Own task", "paper.ablation", "pending", &[]);
    open_own.as_object_mut().unwrap().remove("end");
    let mut open_other = task(2, "Other task", "other", "pending", &[]);
    open_other.as_object_mut().unwrap().remove("end");
    env.import_tasks(&[
        open_own,
        open_other,
        task(
            3,
            "Own finding",
            "paper.ablation",
            "completed",
            &["finding"],
        ),
        task(4, "Other finding", "other", "completed", &["finding"]),
    ]);
}

const OTHER_UUID: &str = "00000000-0000-4000-8000-000000000002";
const OWN_UUID: &str = "00000000-0000-4000-8000-000000000001";

#[test]
fn a_locked_server_refuses_every_way_out_of_its_project() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    seed_two_projects(&env);
    let other = other_repo(&env);
    let before = env.export();
    let mut command = env.cmd();
    command.args(["mcp", "--lock-project", "paper.ablation"]);
    let other_dir = other.to_str().unwrap();
    let results = mcp_calls(
        command,
        "2025-11-25",
        &[
            ("list_todos", json!({})),
            ("list_todos", json!({"project": "other"})),
            ("list_todos", json!({"cwd": other_dir})),
            ("search_findings", json!({"all_projects": true})),
            ("search_findings", json!({})),
            ("complete_todo", json!({"id_or_uuid": OTHER_UUID})),
            (
                "complete_todo",
                json!({"id_or_uuid": OTHER_UUID, "any_project": true}),
            ),
            (
                "update_todo",
                json!({"id_or_uuid": OWN_UUID, "project": "other"}),
            ),
            (
                "update_todo",
                json!({"id_or_uuid": OWN_UUID, "project": ""}),
            ),
            ("add_todo", json!({"description": "Global", "project": ""})),
            (
                "add_todo",
                json!({"description": "Elsewhere", "project": "other"}),
            ),
            (
                "log_finding",
                json!({"description": "Elsewhere", "cwd": other_dir}),
            ),
            ("list_meetings", json!({"all_projects": true})),
            ("get_meeting", json!({"all_projects": true})),
            ("list_projects_summary", json!({})),
            ("get_project_context", json!({})),
        ],
    );
    let refused: Vec<usize> = results
        .iter()
        .enumerate()
        .filter(|(_, (_, is_error))| *is_error)
        .map(|(i, _)| i)
        .collect();
    let expected: Vec<usize> = (1..=13).filter(|&i| i != 4).collect();
    assert_eq!(refused, expected, "{results:#?}");
    for &i in &expected {
        let text = results[i].0.as_str().unwrap_or_default();
        assert!(
            text.contains("locked") || text.contains("lock-project"),
            "{i}: {text}"
        );
    }
    let listed = &results[0].0;
    assert_eq!(listed["total_count"], 1);
    assert_eq!(listed["scope"]["source"], "locked_project");
    assert_eq!(listed["scope"]["project"], "paper.ablation");
    assert_eq!(results[4].0["findings"][0]["description"], "Own finding");
    assert_eq!(results[4].0["total_count"], 1);
    let projects = &results[14].0["projects"];
    assert_eq!(projects.as_array().unwrap().len(), 1, "{projects}");
    assert_eq!(projects[0]["project"], "paper.ablation");
    assert_eq!(results[15].0["todo_count"], 1);
    // Nothing changed in Taskwarrior.
    assert_eq!(env.export(), before);
    assert!(!env.state_dir.join("history.jsonl").exists());

    // `-p` outside the lock is a startup error.
    let out = env
        .cmd()
        .args(["-p", "other", "mcp", "--lock-project", "paper.ablation"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("--lock-project"));
}

#[test]
fn a_read_only_server_lists_but_never_writes() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    seed_two_projects(&env);
    let before = env.export();
    let mut command = env.cmd();
    command.args(["mcp", "--read-only"]);
    let results = mcp_calls(
        command,
        "2025-11-25",
        &[
            ("list_todos", json!({})),
            ("add_todo", json!({"description": "Should not exist"})),
            ("complete_todo", json!({"id_or_uuid": OWN_UUID})),
            ("log_finding", json!({"description": "Should not exist"})),
        ],
    );
    assert!(!results[0].1);
    for (payload, is_error) in &results[1..] {
        assert!(is_error, "{payload}");
        assert!(payload.as_str().unwrap().contains("read-only"), "{payload}");
    }
    assert_eq!(env.export(), before);
    assert!(!env.state_dir.join("history.jsonl").exists());

    // Only the reading tools are listed, and the instructions say why.
    use std::io::Write;
    let mut child = env
        .cmd()
        .args(["mcp", "--read-only"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-11-25","capabilities":{{}}}}}}"#).unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list"}}"#).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    let lines: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let instructions = lines[0]["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("read-only"), "{instructions}");
    assert!(!instructions.contains("complete_todo"), "{instructions}");
    let tools = lines[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 6, "{tools:?}");
    assert!(
        tools
            .iter()
            .all(|t| t["annotations"]["readOnlyHint"] == true)
    );
}

#[test]
fn the_client_project_folder_is_used_when_a_call_names_none() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let neutral = env.repo.with_file_name("neutral");
    fs::create_dir_all(&neutral).unwrap();
    let mut command = env.cmd();
    command
        .current_dir(&neutral)
        .env("CLAUDE_PROJECT_DIR", &env.repo)
        .arg("mcp");
    let results = mcp_calls(
        command,
        "2025-06-18",
        &[("add_todo", json!({"description": "Agent task"}))],
    );
    let (added, is_error) = &results[0];
    assert!(!is_error, "{added}");
    assert_eq!(added["item"]["project"], "paper.ablation");
    assert_eq!(added["scope"]["source"], "client_project_dir");
    assert!(
        added["scope"]["reason"]
            .as_str()
            .unwrap()
            .contains("CLAUDE_PROJECT_DIR")
    );
    assert_eq!(env.export()[0]["project"], "paper.ablation");
}
