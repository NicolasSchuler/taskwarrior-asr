mod support;

use std::fs;

use serde_json::{Value, json};
use support::{IsolatedEnv, task_installed};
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
