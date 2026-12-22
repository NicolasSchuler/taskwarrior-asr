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
    env.approve_settings_in(&env.repo);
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
    support::git::init(&other);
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
        // A task in another project reads like a missing one rather than as refused.
        let hidden = i == 5 && text.ends_with(&format!("task `{OTHER_UUID}` not found"));
        assert!(
            hidden || text.contains("locked") || text.contains("lock-project"),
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

// --- Locked and read-only servers, driven by every tool the server publishes ---

/// Text that exists only outside the locked project `paper.ablation`: in project
/// `paper.ablation2` (which shares its prefix), in tasks without a project, in other
/// repositories' names and settings and in another project's meeting.
const MARKERS: &[&str] = &[
    "paper.ablation2",
    "zanzibar",
    "quokka",
    "xylophone",
    "wombat",
    "marmot",
    "narwhal",
    "okapi",
];
const SECOND_UUID: &str = "00000000-0000-4000-8000-0000000000a2";
const SECOND_FINDING_UUID: &str = "00000000-0000-4000-8000-0000000000a3";
const MISSING_UUID: &str = "00000000-0000-4000-8000-0000000000ff";
const SECOND_MEETING: &str = "20261201-100000-abcdef";
const MISSING_MEETING: &str = "20261203-100000-fedcba";
const LOCK: &str = "paper.ablation";

fn in_lock(project: &Value) -> bool {
    project
        .as_str()
        .is_some_and(|p| p == LOCK || p.starts_with("paper.ablation."))
}

fn git_init(dir: &std::path::Path, settings: &str) {
    fs::create_dir_all(dir).unwrap();
    support::git::init(dir);
    fs::write(dir.join(".taskvoice.toml"), settings).unwrap();
}

/// Tasks, meetings and directories inside and outside the lock. Returns the `cwd` variants.
fn seed_marked_world(env: &IsolatedEnv) -> Vec<(&'static str, std::path::PathBuf)> {
    let task = |uuid: &str, text: &str, project: Option<&str>, status: &str, tags: &[&str]| {
        let mut task = json!({
            "uuid": uuid, "status": status, "description": text, "tags": tags,
            "entry": "20261201T100000Z",
        });
        if let Some(project) = project {
            task["project"] = json!(project);
        }
        if status == "completed" {
            task["end"] = json!("20261201T110000Z");
        }
        task
    };
    let mut second = task(
        SECOND_UUID,
        "Zanzibar shared task",
        Some("paper.ablation2"),
        "pending",
        &["quokka"],
    );
    second["annotations"] =
        json!([{"entry": "20261201T100500Z", "description": "Xylophone shared note"}]);
    // Completing the own task unblocks this one, which Taskwarrior may report.
    second["depends"] = json!([OWN_UUID]);
    let mut blocked = task(
        "00000000-0000-4000-8000-000000000005",
        "Own blocked shared task",
        Some(LOCK),
        "pending",
        &[],
    );
    blocked["depends"] = json!([SECOND_UUID]);
    env.import_tasks(&[
        task(OWN_UUID, "Own shared task", Some(LOCK), "pending", &[]),
        task(
            "00000000-0000-4000-8000-000000000004",
            "Own sub shared task",
            Some("paper.ablation.sub"),
            "pending",
            &[],
        ),
        blocked,
        task(
            "00000000-0000-4000-8000-000000000003",
            "Own shared finding",
            Some(LOCK),
            "completed",
            &["finding"],
        ),
        second,
        task(
            SECOND_FINDING_UUID,
            "Zanzibar shared finding",
            Some("paper.ablation2"),
            "completed",
            &["finding", "narwhal"],
        ),
        task(
            "00000000-0000-4000-8000-0000000000a4",
            "Okapi shared loose task",
            None,
            "pending",
            &[],
        ),
    ]);

    let meeting = |id: &str, title: &str, project: &str, transcript: &str| {
        let dir = env.state_dir.join("meeting_sessions").join(id);
        fs::create_dir_all(&dir).unwrap();
        let record = json!({
            "id": id, "created_at": "2026-12-01T10:00:00Z", "updated_at": "2026-12-01T10:00:00Z",
            "title": title, "project": project, "attendees": [title], "source": "transcript",
            "status": "transcribed", "transcript": transcript,
        });
        fs::write(dir.join("session.json"), record.to_string()).unwrap();
    };
    meeting(
        SECOND_MEETING,
        "Wombat shared standup",
        "paper.ablation2",
        "Zanzibar shared words",
    );
    meeting(
        "20261130-100000-123456",
        "Own shared sync",
        LOCK,
        "Own shared words",
    );

    let tmp = env.repo.parent().unwrap().to_path_buf();
    let second_repo = tmp.join("marmot-repo");
    git_init(
        &second_repo,
        "project = \"paper.ablation2\"\ntags = [\"quokka\"]\nfinding_tag = \"narwhal\"\nsync_markdown = \"TASKS.md\"\n",
    );
    let alias = tmp.join("alias");
    std::os::unix::fs::symlink(&second_repo, &alias).unwrap();
    let nested = env.repo.join("vendor").join("inner");
    git_init(
        &nested,
        "project = \"paper.ablation2\"\ntags = [\"quokka\"]\nsync_markdown = \"TASKS.md\"\n",
    );
    let no_project = tmp.join("---");
    git_init(
        &no_project,
        "tags = [\"okapi\"]\nsync_markdown = \"TASKS.md\"\n",
    );
    let plain = tmp.join("plain");
    fs::create_dir_all(&plain).unwrap();
    let own_subdir = env.repo.join("src");
    fs::create_dir_all(&own_subdir).unwrap();
    // Approved, so only the scope keeps their `sync_markdown` from being written.
    for dir in [&second_repo, &nested, &no_project] {
        env.approve_settings_in(dir);
    }
    vec![
        ("own", env.repo.clone()),
        ("own_subdir", own_subdir),
        ("second", second_repo),
        ("symlink_to_second", alias),
        ("nested_second", nested),
        ("no_project", no_project),
        ("plain", plain),
    ]
}

/// Every file below `dir` (except `.git`) with its contents.
fn snapshot(dir: &std::path::Path) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut files = std::collections::BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() && entry.file_name() != ".git" {
                stack.push(path);
            } else if kind.is_file() {
                files.insert(path.clone(), fs::read(&path).unwrap());
            }
        }
    }
    files
}

/// Exported tasks without `urgency`, which drifts with age.
fn stable_export(env: &IsolatedEnv) -> Vec<Value> {
    let mut tasks = env.export();
    for task in &mut tasks {
        task.as_object_mut().unwrap().remove("urgency");
    }
    tasks
}

/// Send `requests` (after `initialize`) to a `taskvoice mcp` command and return the response
/// to each, in order.
fn mcp_session(mut command: std::process::Command, requests: &[Value]) -> Vec<Value> {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Write from another thread: the replies fill the stdout pipe while requests are still
    // being sent, and `wait_with_output` drains it.
    let mut stdin = child.stdin.take().unwrap();
    let mut input = vec![
        json!({"jsonrpc":"2.0","id":"init","method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{}}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    ];
    for (i, request) in requests.iter().enumerate() {
        let mut request = request.clone();
        request["jsonrpc"] = json!("2.0");
        request["id"] = json!(i);
        input.push(request);
    }
    let writer = std::thread::spawn(move || {
        for line in input {
            writeln!(stdin, "{line}").unwrap();
        }
    });
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    let lines: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let (init, responses) = lines.split_first().unwrap();
    assert_eq!(init["id"], "init");
    assert_eq!(responses.len(), requests.len());
    for (i, response) in responses.iter().enumerate() {
        assert_eq!(response["id"], json!(i));
    }
    let mut all = vec![init.clone()];
    all.extend_from_slice(responses);
    all
}

/// Every tool an unrestricted server publishes, so that tools added later are covered.
fn published_tools(env: &IsolatedEnv) -> Vec<Value> {
    let mut command = env.cmd();
    command.arg("mcp");
    let listed = mcp_session(command, &[json!({"method":"tools/list"})]);
    listed[1]["result"]["tools"].as_array().unwrap().clone()
}

fn call(tool: &str, args: Value) -> Value {
    json!({"method":"tools/call","params":{"name":tool,"arguments":args}})
}

/// A harmless value for an argument the test does not vary, chosen so that filters keep
/// matching (`query` finds the word `shared`, which every seeded item contains).
fn sample(name: &str, schema: &Value) -> Value {
    match name {
        "description" => json!("Probe shared item"),
        "due" | "wait" => json!("tomorrow"),
        "query" => json!("shared"),
        "annotate" => json!("probe annotation"),
        "status" => json!("all"),
        "include_findings" | "include_transcript" => json!(true),
        _ if schema.get("maximum").is_some() => schema["maximum"].clone(),
        _ if schema.get("enum").is_some() => schema["enum"][0].clone(),
        _ => match schema["type"].as_str() {
            Some("boolean") => json!(true),
            Some("integer") => json!(1),
            Some("array") => json!([]),
            _ => json!("probe"),
        },
    }
}

/// Arguments that every combination of the call's own `cwd`, `project`, target and scope
/// flags produces for each published tool. Required fields and a few that widen results get
/// sample values; other optional filters are left out so that results are not narrowed away.
fn tool_calls(
    tools: &[Value],
    cwds: &[Option<&std::path::Path>],
    projects: &[Option<&str>],
) -> Vec<Value> {
    const WIDENING: &[&str] = &[
        "query",
        "annotate",
        "status",
        "limit",
        "findings_limit",
        "include_findings",
        "include_transcript",
    ];
    const VARIED: &[&str] = &[
        "cwd",
        "project",
        "id_or_uuid",
        "id",
        "all_projects",
        "any_project",
    ];
    let mut calls = Vec::new();
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        let schema = &tool["inputSchema"];
        let props = schema["properties"].as_object().unwrap();
        let required: Vec<&str> = schema["required"]
            .as_array()
            .map(|r| r.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mut base = serde_json::Map::new();
        for (prop, prop_schema) in props {
            let prop = prop.as_str();
            if !VARIED.contains(&prop) && (required.contains(&prop) || WIDENING.contains(&prop)) {
                base.insert(prop.to_string(), sample(prop, prop_schema));
            }
        }
        let targets: Vec<Option<(&str, Value)>> = if props.contains_key("id_or_uuid") {
            vec![
                Some(("id_or_uuid", json!(OWN_UUID))),
                Some(("id_or_uuid", json!(SECOND_UUID))),
            ]
        } else if props.contains_key("id") {
            vec![None, Some(("id", json!(SECOND_MEETING)))]
        } else {
            vec![None]
        };
        let cwd_choices: &[Option<&std::path::Path>] = if props.contains_key("cwd") {
            cwds
        } else {
            &[None]
        };
        let project_choices: &[Option<&str>] = if props.contains_key("project") {
            projects
        } else {
            &[None]
        };
        for target in &targets {
            for cwd in cwd_choices {
                for project in project_choices {
                    let mut args = base.clone();
                    if let Some((key, value)) = target {
                        args.insert((*key).to_string(), value.clone());
                    }
                    if let Some(cwd) = cwd {
                        args.insert("cwd".into(), json!(cwd.to_str().unwrap()));
                    }
                    if let Some(project) = project {
                        args.insert("project".into(), json!(project));
                    }
                    calls.push(call(name, Value::Object(args)));
                }
            }
            for flag in ["all_projects", "any_project"] {
                if props.contains_key(flag) {
                    let mut args = base.clone();
                    if let Some((key, value)) = target {
                        args.insert((*key).to_string(), value.clone());
                    }
                    args.insert(flag.into(), json!(true));
                    calls.push(call(name, Value::Object(args)));
                }
            }
        }
    }
    calls.push(json!({"method":"tools/list"}));
    calls.push(json!({"method":"resources/list"}));
    calls.push(json!({"method":"resources/read","params":{"uri":"taskvoice://context/current"}}));
    calls
}

/// No response mentions anything outside the lock. A task UUID from outside may only come
/// back in the error for the request that named it.
fn assert_nothing_leaks(requests: &[Value], responses: &[Value]) {
    for (request, response) in requests.iter().zip(&responses[1..]) {
        let text = response.to_string().to_lowercase();
        for marker in MARKERS {
            assert!(
                !text.contains(marker),
                "`{marker}` leaked\nrequest: {request}\nresponse: {response}"
            );
        }
        if !request.to_string().contains(SECOND_UUID) {
            assert!(
                !text.contains(SECOND_UUID) && !text.contains(SECOND_FINDING_UUID),
                "a UUID from outside leaked\nrequest: {request}\nresponse: {response}"
            );
        }
    }
    assert!(
        !responses[0]
            .to_string()
            .to_lowercase()
            .contains("ablation2"),
        "{}",
        responses[0]
    );
}

/// The text of a tool error, with `id` replaced so that two errors can be compared.
fn error_text(response: &Value, id: &str) -> String {
    assert_eq!(response["result"]["isError"], true, "{response}");
    response["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .replace(id, "<id>")
}

/// The `project` values each locked-server call is tried with.
const PROJECTS: [Option<&str>; 6] = [
    None,
    Some(LOCK),
    Some("paper.ablation.sub"),
    Some("paper.ablation2"),
    Some("other"),
    Some(""),
];

type Files = std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>;

/// The marked world for a server locked to [`LOCK`], with what lies outside the lock recorded
/// before any call.
struct LockedWorld {
    env: IsolatedEnv,
    dirs: Vec<(&'static str, std::path::PathBuf)>,
    files_outside: Vec<(std::path::PathBuf, Files)>,
    meetings_before: Files,
    before: Vec<Value>,
}

impl LockedWorld {
    /// `None` when Taskwarrior is missing outside CI.
    fn new() -> Option<Self> {
        if !task_installed() {
            return None;
        }
        let env = IsolatedEnv::new("unused", "unused");
        let dirs = seed_marked_world(&env);
        let files_outside = dirs
            .iter()
            .filter(|(name, _)| !name.starts_with("own"))
            .map(|(_, dir)| (dir.clone(), snapshot(dir)))
            .collect();
        let meetings_before = snapshot(&env.state_dir.join("meeting_sessions"));
        let before = stable_export(&env);
        Some(Self {
            env,
            dirs,
            files_outside,
            meetings_before,
            before,
        })
    }

    fn dir(&self, name: &str) -> &std::path::Path {
        &self.dirs.iter().find(|(n, _)| *n == name).unwrap().1
    }

    /// `taskvoice mcp --lock-project paper.ablation`, started in the test's own repository.
    fn server(&self) -> std::process::Command {
        let mut command = self.env.cmd();
        command.args(["mcp", "--lock-project", LOCK]);
        command
    }

    /// The full tool table, from an unrestricted server.
    fn tools(&self) -> Vec<Value> {
        let tools = published_tools(&self.env);
        assert!(tools.len() >= 13, "{tools:?}");
        tools
    }

    /// Nothing outside the lock changed: tasks, meetings, other repositories, `last_repo`.
    fn assert_nothing_outside_changed(&self) {
        let after = stable_export(&self.env);
        // Working-set IDs are renumbered when tasks in the lock are completed.
        let outside_tasks = |tasks: &[Value]| -> Vec<Value> {
            tasks
                .iter()
                .filter(|t| !in_lock(&t["project"]))
                .map(|t| {
                    let mut t = t.clone();
                    t.as_object_mut().unwrap().remove("id");
                    t
                })
                .collect()
        };
        assert_eq!(outside_tasks(&after), outside_tasks(&self.before));
        let created_outside: Vec<&Value> = after
            .iter()
            .filter(|t| {
                !self.before.iter().any(|b| b["uuid"] == t["uuid"]) && !in_lock(&t["project"])
            })
            .collect();
        assert!(created_outside.is_empty(), "{created_outside:#?}");
        for (dir, files) in &self.files_outside {
            assert_eq!(&snapshot(dir), files, "{}", dir.display());
        }
        assert_eq!(
            snapshot(&self.env.state_dir.join("meeting_sessions")),
            self.meetings_before
        );
        assert!(!self.env.state_dir.join("last_repo").exists());
    }
}

/// Started in its own repository: every tool, `cwd`, `project`, target and scope flag. One
/// session, so that reads also see the store after the writes inside the lock (completing a task
/// there unblocks one outside).
#[test]
fn a_locked_server_never_uses_or_reveals_anything_outside_its_project() {
    let Some(world) = LockedWorld::new() else {
        return;
    };
    let tools = world.tools();
    let mut cwds: Vec<Option<&std::path::Path>> = vec![None];
    cwds.extend(world.dirs.iter().map(|(_, dir)| Some(dir.as_path())));

    let requests = tool_calls(&tools, &cwds, &PROJECTS);
    let responses = mcp_session(world.server(), &requests);
    assert_nothing_leaks(&requests, &responses);
    world.assert_nothing_outside_changed();
}

/// Started in `start`, with the client's project folder `client`: the implicit folders lend
/// nothing, and the context is the lock's alone.
fn assert_implicit_folders_lend_nothing_to_a_locked_server(start: &str, client: Option<&str>) {
    let Some(world) = LockedWorld::new() else {
        return;
    };
    let implicit = tool_calls(&world.tools(), &[None], &PROJECTS);
    let mut command = world.server();
    command.current_dir(world.dir(start));
    if let Some(client) = client {
        command.env("CLAUDE_PROJECT_DIR", world.dir(client));
    }
    let responses = mcp_session(command, &implicit);
    assert_nothing_leaks(&implicit, &responses);
    let context = responses
        .iter()
        .find(|r| r["result"]["structuredContent"]["todo_count"].is_number())
        .unwrap();
    let scope = &context["result"]["structuredContent"]["scope"];
    assert_eq!(scope["project"], LOCK, "{scope}");
    assert_eq!(scope["directory"], Value::Null, "{scope}");
    world.assert_nothing_outside_changed();
}

#[test]
fn a_locked_server_started_without_a_project_borrows_nothing_from_the_clients_folder() {
    assert_implicit_folders_lend_nothing_to_a_locked_server("no_project", Some("second"));
}

#[test]
fn a_locked_server_started_in_another_projects_repository_borrows_nothing_from_it() {
    assert_implicit_folders_lend_nothing_to_a_locked_server("second", None);
}

#[test]
fn a_locked_server_started_in_a_nested_repository_borrows_nothing_through_a_symlink() {
    assert_implicit_folders_lend_nothing_to_a_locked_server(
        "nested_second",
        Some("symlink_to_second"),
    );
}

#[test]
fn a_locked_server_answers_for_an_outside_task_or_meeting_as_for_a_missing_one() {
    let Some(world) = LockedWorld::new() else {
        return;
    };
    let second_numeric_id = world
        .before
        .iter()
        .find(|t| t["uuid"] == SECOND_UUID)
        .unwrap()["id"]
        .as_u64()
        .unwrap()
        .to_string();
    let probes = [
        call("complete_todo", json!({"id_or_uuid": SECOND_UUID})),
        call("complete_todo", json!({"id_or_uuid": MISSING_UUID})),
        call(
            "update_todo",
            json!({"id_or_uuid": second_numeric_id, "annotate": "x"}),
        ),
        call("update_todo", json!({"id_or_uuid": "999", "annotate": "x"})),
        call("get_meeting", json!({"id": SECOND_MEETING})),
        call("get_meeting", json!({"id": MISSING_MEETING})),
        call("get_meeting", json!({"id": &SECOND_MEETING[..8]})),
        call("get_meeting", json!({"id": "20261203"})),
    ];
    let answers = mcp_session(world.server(), &probes);
    assert_eq!(
        error_text(&answers[1], SECOND_UUID),
        error_text(&answers[2], MISSING_UUID)
    );
    assert_eq!(
        error_text(&answers[3], &second_numeric_id),
        error_text(&answers[4], "999")
    );
    assert_eq!(
        error_text(&answers[5], SECOND_MEETING),
        error_text(&answers[6], MISSING_MEETING)
    );
    assert_eq!(
        error_text(&answers[7], &SECOND_MEETING[..8]),
        error_text(&answers[8], "20261203")
    );
    world.assert_nothing_outside_changed();
}

/// A read-only server started in `start`, with the client's folder in the own repository,
/// refuses every writing tool and writes nothing: no task, history, `last_repo`, meeting or
/// Markdown copy.
fn assert_a_read_only_server_writes_nothing(start: &str) {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let dirs = seed_marked_world(&env);
    let dir = |name: &str| dirs.iter().find(|(n, _)| *n == name).unwrap().1.clone();
    let tools = published_tools(&env);
    let writers: Vec<&str> = tools
        .iter()
        .filter(|t| t["annotations"]["readOnlyHint"] != true)
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(writers.len() >= 7, "{writers:?}");

    let before = stable_export(&env);
    let state_before = snapshot(&env.state_dir);
    let repos_before: Vec<_> = dirs.iter().map(|(_, dir)| snapshot(dir)).collect();

    let mut cwds: Vec<Option<&std::path::Path>> = vec![None];
    cwds.extend(dirs.iter().map(|(_, dir)| Some(dir.as_path())));
    let requests = tool_calls(&tools, &cwds, &[None, Some(LOCK), Some("")]);
    let mut command = env.cmd();
    command.current_dir(dir(start)).args(["mcp", "--read-only"]);
    command.env("CLAUDE_PROJECT_DIR", dir("own"));
    let responses = mcp_session(command, &requests);
    for (request, response) in requests.iter().zip(&responses[1..]) {
        let tool = request["params"]["name"].as_str().unwrap_or_default();
        if writers.contains(&tool) {
            assert_eq!(response["result"]["isError"], true, "{request}: {response}");
            let text = response["result"]["content"][0]["text"].as_str().unwrap();
            assert!(text.contains("read-only"), "{request}: {text}");
        }
    }

    assert_eq!(stable_export(&env), before);
    assert_eq!(snapshot(&env.state_dir), state_before);
    for ((_, dir), files) in dirs.iter().zip(&repos_before) {
        assert_eq!(&snapshot(dir), files, "{}", dir.display());
    }
    assert!(!env.repo.join(".taskvoice/TASKS.md").exists());
}

#[test]
fn a_read_only_server_writes_nothing_through_any_tool() {
    assert_a_read_only_server_writes_nothing("own");
}

#[test]
fn a_read_only_server_started_in_another_project_writes_nothing_through_any_tool() {
    assert_a_read_only_server_writes_nothing("second");
}
