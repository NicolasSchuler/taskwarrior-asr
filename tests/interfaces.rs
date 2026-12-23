//! CLI and stdio contracts using only the disposable state directory and Taskwarrior store.
mod support;

use std::fs;

use chrono::{Days, Utc};
use serde_json::{Value, json};
use support::{IsolatedEnv, task_installed};

fn json_result(env: &IsolatedEnv, args: &[&str]) -> Value {
    let out = env.cmd().args(args).arg("--json").output().unwrap();
    assert!(out.status.success(), "{args:?} {out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn status_cooldown_is_scoped_to_the_whole_project_name() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let prefix = "long".repeat(16);
    for project in [
        None,
        Some("global"),
        Some("lab-alpha"),
        Some("lab.alpha"),
        Some("lab_alpha"),
        Some("Lab_alpha"),
        Some(&format!("{prefix}1")),
        Some(&format!("{prefix}2")),
    ] {
        let mut command = env.cmd();
        command.args(["status", "--json", "--cooldown", "1h"]);
        if let Some(name) = project {
            command.args(["--project", name]);
        } else {
            command.arg("--no-project");
        }
        let first = command.output().unwrap();
        assert!(
            first.status.success() && !first.stdout.is_empty(),
            "{project:?} {first:?}"
        );
        let second = command.output().unwrap();
        assert!(
            second.status.success() && second.stdout.is_empty(),
            "{project:?} {second:?}"
        );
    }
}

#[test]
fn scoped_lists_agree_on_waiting_tasks_and_rank_by_age_or_urgency() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let row = |n: u32, text: &str, project: &str, modified: &str| {
        json!({
            "uuid": format!("00000000-0000-4000-8000-{n:012}"), "status":"pending",
            "description": text, "project":project, "entry":"20190101T000000Z", "modified":modified,
        })
    };
    let project = "paper.ablation";
    let mut tasks = [
        row(1, "Overdue", project, "20210301T000000Z"),
        row(2, "Oldest", "paper.ablation.sub", "20200201T000000Z"),
        row(3, "Running", project, "20200101T000000Z"),
        row(4, "Deferred", project, "20200101T000000Z"),
        row(5, "Sibling", "paper.ablation-other", "20210101T000000Z"),
    ];
    tasks[0]["due"] = json!("20210101T000000Z");
    tasks[2]["start"] = json!("20200101T000000Z");
    tasks[3]["status"] = json!("waiting");
    tasks[3]["wait"] = json!("20990101T000000Z");
    env.import_tasks(&tasks);
    let triage = json_result(&env, &["triage"]);
    assert_eq!(triage["count"], 2, "{triage}");
    assert_eq!(triage["tasks"][0]["description"], "Oldest");
    assert_eq!(triage["tasks"][1]["description"], "Overdue");
    assert_eq!(json_result(&env, &["triage", "--all"])["count"], 3);
    assert_eq!(
        json_result(&env, &["triage", "--stale-days", "50000"])["count"],
        0
    );
    let status = json_result(&env, &["status"]);
    assert_eq!(status["ready"], 3);
    assert_eq!(status["waiting"], 1);
    assert_eq!(status["stale"], 2);
    let today = json_result(&env, &["today"]);
    assert_eq!(today["ready"][0]["description"], "Running");
    assert_eq!(today["ready"][1]["description"], "Overdue");
    assert_eq!(today["ready"][2]["description"], "Oldest");
}

#[test]
fn invalid_numeric_targets_do_not_fall_back_to_description_search() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let created = json_result(&env, &["add", "Investigate 0 and 18446744073709551616"]);
    for query in ["0", "#0", "18446744073709551616"] {
        let out = env.cmd().args(["done", query, "--first"]).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{query}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("invalid task identifier"));
    }
    assert_eq!(env.export()[0]["status"], "pending");
    let uuid = created["items"][0]["uuid"].as_str().unwrap();
    let completed = json_result(&env, &["done", uuid]);
    assert_eq!(completed["undo_available"], true);
    let task = &env.export()[0];
    assert_eq!(task["status"], "completed");
    assert!(task.get("annotations").is_none());
}

/// A key-up with nothing recording succeeds and does nothing; `--start` and `--stop`
/// together are a usage error. (A `--start` here would open the microphone, so it is tested
/// against a stand-in worker in the unit tests.)
#[test]
fn toggle_stop_without_a_recording_does_nothing() {
    let env = IsolatedEnv::new("unused", "unused");
    let out = env.cmd().args(["toggle", "--stop"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "taskvoice toggle: not recording"
    );
    let json = json_result(&env, &["toggle", "--stop"]);
    assert_eq!(json["action"], "not_recording");
    assert_eq!(json["pid"], Value::Null);
    assert!(!env.state_dir.join("capture.pid").exists());
    let both = env
        .cmd()
        .args(["toggle", "--start", "--stop"])
        .output()
        .unwrap();
    assert_eq!(both.status.code(), Some(2), "{both:?}");
}

/// `status` reports the hotkey recording a live worker published in `capture.lock`,
/// and nothing once the record is cleared or its process is gone.
#[test]
fn status_reports_the_hotkey_recording_in_progress() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    assert_eq!(
        json_result(&env, &["status"])["recording"],
        json!({ "active": false })
    );
    let lock = env.state_dir.join("capture.lock");
    let record = |pid: u32| {
        json!({
            "pid": pid,
            "started_at": "2026-12-01T09:30:00Z",
            "project": "paper.ablation",
            "cwd": env.repo,
            "mic_open": true,
        })
    };
    // This test's own process stands in for a live worker.
    fs::write(&lock, record(std::process::id()).to_string()).unwrap();
    let recording = json_result(&env, &["status"])["recording"].clone();
    assert_eq!(recording["active"], true);
    assert_eq!(recording["project"], "paper.ablation");
    assert_eq!(recording["mic_open"], true);
    assert!(
        recording["since"]
            .as_str()
            .unwrap()
            .starts_with("2026-12-01T09:30:00")
    );
    let oneline = env.cmd().args(["status", "--oneline"]).output().unwrap();
    assert!(
        String::from_utf8_lossy(&oneline.stdout).contains("● recording"),
        "{oneline:?}"
    );
    let text = env.cmd().arg("status").output().unwrap();
    assert!(
        String::from_utf8_lossy(&text.stdout).contains("recording for paper.ablation since"),
        "{text:?}"
    );
    // A worker that died without clearing its record is not recording; the file stays as it was.
    fs::write(&lock, record(u32::MAX >> 2).to_string()).unwrap();
    assert_eq!(
        json_result(&env, &["status"])["recording"],
        json!({ "active": false })
    );
    assert!(lock.exists());
    fs::write(&lock, "").unwrap();
    assert_eq!(
        json_result(&env, &["status"])["recording"],
        json!({ "active": false })
    );
}

/// The notification `--overlay` sends on an error says the command failed, never which
/// task came close or what was asked: both are in the terminal.
#[cfg(unix)]
#[test]
fn an_overlay_error_notification_quotes_neither_the_task_nor_the_query() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    json_result(&env, &["add", "Rerun the ablation sweep for Marta"]);
    let notifier = env.notifier_stub();
    let out = notifier
        .attach(&mut env.cmd())
        .args(["--overlay", "done", "ablation", "zebrafish"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Marta") && stderr.contains("zebrafish"),
        "{stderr}"
    );
    let shown = notifier.wait_for(1);
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert!(shown[0].contains("taskvoice"), "{shown:?}");
    for private in ["Marta", "ablation", "zebrafish"] {
        assert!(!shown[0].contains(private), "{private}: {shown:?}");
    }
    assert_eq!(env.export()[0]["status"], "pending");
}

#[test]
fn undo_preview_explains_conflicts_without_changing_the_task_or_history() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let batch = json_result(&env, &["add", "Task edited outside Taskvoice"]);
    assert!(batch["items"][0].get("undo").is_none());
    let uuid = batch["items"][0]["uuid"].as_str().unwrap();
    let ready = json_result(&env, &["undo", "--dry-run"]);
    assert_eq!(ready["reversals"][0]["status"], "ready");
    env.task(&[uuid, "modify", "priority:H"]);
    let preview = json_result(&env, &["undo", "--dry-run"]);
    assert_eq!(preview["batch"]["batch_id"], batch["batch_id"]);
    assert_eq!(preview["batch"]["undo_available"], false);
    assert!(preview["batch"]["items"][0].get("undo").is_none());
    assert_eq!(preview["reversals"][0]["status"], "conflict");
    assert!(
        preview["reversals"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("conflict")
    );
    let text = env.cmd().args(["undo", "--dry-run"]).output().unwrap();
    assert!(text.status.success());
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(
        text.contains("would revert 0 of 1 change") && text.contains("conflict"),
        "{text}"
    );
    assert_eq!(env.export()[0]["priority"], "H");
}

#[test]
#[cfg(unix)]
fn an_unreadable_receipt_does_not_repeat_or_lose_the_applied_change() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::process::Stdio;

    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let (reader, writer) = UnixStream::pair().unwrap();
    drop(reader);
    let out = env
        .cmd()
        .args(["add", "Only once"])
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("change applied") && error.contains("Do not repeat"),
        "{error}"
    );
    assert_eq!(env.export().len(), 1);
    let preview = json_result(&env, &["undo", "--dry-run"]);
    assert_eq!(preview["batch"]["items"][0]["description"], "Only once");
}

#[test]
fn unavailable_history_does_not_prompt_undo_or_replay_an_applied_write() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    fs::create_dir(env.state_dir.join("history.jsonl")).unwrap();
    let batch = json_result(&env, &["add", "Test unavailable undo"]);
    assert_eq!(batch["undo_available"], false);
    assert!(
        batch["items"][0]["warning"]
            .as_str()
            .unwrap()
            .contains("history")
    );
    let human = env
        .cmd()
        .args(["note", "This was saved once"])
        .output()
        .unwrap();
    assert!(human.status.success(), "{human:?}");
    let receipt = String::from_utf8(human.stdout).unwrap();
    assert!(
        receipt.contains("history") && !receipt.contains("taskvoice undo"),
        "{receipt}"
    );
    assert_eq!(env.export().len(), 2);
}

#[test]
fn unresolved_repository_requires_deliberate_choice_to_cross_projects() {
    if !task_installed() {
        return;
    }
    let mut env = IsolatedEnv::new("unused", "unused");
    env.task(&["add", "project:other", "Other_project_task"]);
    let repo = env.repo.with_file_name("+++");
    fs::rename(&env.repo, &repo).unwrap();
    env.repo = repo;
    fs::write(env.repo.join(".taskvoice.toml"), "").unwrap();
    for args in [
        &["today"][..],
        &["triage"],
        &["status"],
        &["digest"],
        &["findings"],
        &["done", "1"],
        &["done", "Other_project_task", "--first"],
    ] {
        let out = env.cmd().args(args).arg("--json").output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
    }
    assert_eq!(env.export()[0]["status"], "pending");
    assert_eq!(
        json_result(&env, &["today", "--all"])["ready"][0]["project"],
        "other"
    );
    assert_eq!(json_result(&env, &["status", "-p", "other"])["ready"], 1);
    json_result(&env, &["done", "--all", "Other_project_task"]);
    assert_eq!(env.export()[0]["status"], "completed");
}

#[test]
fn perf_uses_one_window_for_counts_records_and_chart() {
    let env = IsolatedEnv::new("unused", "unused");
    let now = Utc::now();
    let mut records = String::new();
    for (days_ago, latency) in [(12, 900), (6, 100), (5, 200), (2, 300), (10, 800)] {
        let record = json!({
            "ts": now - Days::new(days_ago),
            "cmd": "voice",
            "outcome": "ok",
            "ms": {},
            "total_machine_ms": latency,
        });
        records.push_str(&format!("{record}\n"));
    }
    fs::write(env.state_dir.join("perf.jsonl"), records).unwrap();
    for (since, last, expected) in [
        ("7", "2", vec![300, 200]),
        ("7", "0", vec![300, 200, 100]),
        ("1", "5", vec![]),
        ("0", "0", vec![]),
    ] {
        let args = ["perf", "--since", since, "--last", last];
        let out = env.cmd().args(args).arg("--json").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["summary"]["runs"], expected.len());
        let totals: Vec<_> = report["records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["total_machine_ms"].as_u64().unwrap())
            .collect();
        assert_eq!(totals, expected);

        let out = env.cmd().args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        let chart = text
            .lines()
            .find_map(|s| s.trim().strip_prefix("recent trend: "))
            .unwrap_or("");
        assert_eq!(chart.chars().count(), expected.len(), "{text}");
        if !expected.is_empty() {
            assert!(chart.ends_with('█'), "{text}");
        }
    }
}

/// One `taskvoice mcp` session in the repository; see [`support::mcp_calls`].
fn mcp_calls(env: &IsolatedEnv, version: &str, calls: &[(&str, Value)]) -> Vec<(Value, bool)> {
    let mut command = env.cmd();
    command.arg("mcp");
    support::mcp_calls(command, version, calls)
}

fn descriptions(list: &Value) -> Vec<String> {
    let mut out: Vec<String> = list
        .as_array()
        .unwrap_or_else(|| panic!("not a list: {list}"))
        .iter()
        .map(|t| t["description"].as_str().unwrap().to_string())
        .collect();
    out.sort();
    out
}

fn seed_findings(env: &IsolatedEnv) {
    let finding = |n: u32, text: &str, tags: &[&str], end: &str, git: &str| {
        let mut tags: Vec<&str> = tags.to_vec();
        tags.push("finding");
        json!({
            "uuid": format!("00000000-0000-4000-8000-{n:012}"), "status": "completed",
            "description": text, "project": "paper.ablation", "tags": tags,
            "entry": end, "end": end,
            "annotations": [{"entry": end, "description": format!("git: {git}")}],
        })
    };
    env.import_tasks(&[
        finding(
            1,
            "LR 0.1 diverges on the small split",
            &["opt"],
            "20261201T120000Z",
            "main@aaaaaaa",
        ),
        finding(
            2,
            "LRU cache thrashes under load",
            &[],
            "20261202T120000Z",
            "main@bbbbbbb",
        ),
        finding(
            3,
            "Tokenizer drops emoji",
            &["data"],
            "20261203T120000Z",
            "feature/tok@ccccccc",
        ),
        finding(
            4,
            "Port kernel to C++ 20 was slower",
            &["perf"],
            "20261204T120000Z",
            "main@ddddddd",
        ),
        finding(
            5,
            "AdamW lr=1e-2 diverged, lr=1e-3 converged",
            &["opt"],
            "20261205T120000Z",
            "main@eeeeeee",
        ),
        finding(
            6,
            "Running with --flag hides the warning",
            &[],
            "20261206T120000Z",
            "feature/tok@fffffff",
        ),
    ]);
}

#[test]
fn findings_search_is_exact_and_identical_in_the_cli_and_mcp() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    seed_findings(&env);
    let cases: [(&[&str], &str, &[&str]); 6] = [
        // `LR` stands alone in "lr=1e-2" but is part of "LRU".
        (
            &["LR"],
            "LR",
            &[
                "AdamW lr=1e-2 diverged, lr=1e-3 converged",
                "LR 0.1 diverges on the small split",
            ],
        ),
        (&["C++"], "C++", &["Port kernel to C++ 20 was slower"]),
        (
            &["lr=1e-2"],
            "lr=1e-2",
            &["AdamW lr=1e-2 diverged, lr=1e-3 converged"],
        ),
        (
            &["--", "--flag"],
            "--flag",
            &["Running with --flag hides the warning"],
        ),
        // `paper` is only in the project name: every term must be found, in any field.
        (
            &["tokenizer", "paper"],
            "tokenizer paper",
            &["Tokenizer drops emoji"],
        ),
        (&["tokenizer", "missing"], "tokenizer missing", &[]),
    ];
    let calls: Vec<(&str, Value)> = cases
        .iter()
        .map(|(_, query, _)| ("search_findings", json!({"query": query})))
        .collect();
    let mcp = mcp_calls(&env, "2025-06-18", &calls);
    for ((cli_args, query, expected), (payload, is_error)) in cases.iter().zip(&mcp) {
        // `--json` goes first: after `--` it would be a search word.
        let out = env
            .cmd()
            .args(["--json", "findings"])
            .args(*cli_args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{query}: {out:?}");
        let cli: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(descriptions(&cli), *expected, "CLI {query}");
        assert!(!is_error, "{payload}");
        assert_eq!(descriptions(&payload["findings"]), *expected, "MCP {query}");
    }

    // A query with no words is refused instead of listing everything.
    let out = env.cmd().args(["findings", "", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(out.stdout.is_empty());
    let mcp = mcp_calls(
        &env,
        "2025-06-18",
        &[("search_findings", json!({"query": "  "}))],
    );
    assert!(mcp[0].1, "{:?}", mcp[0]);
}

#[test]
fn explicitly_global_items_get_no_repository_tags_from_the_cli_or_mcp() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    json_result(&env, &["add", "--global", "CLI global task"]);
    json_result(&env, &["note", "--global", "CLI global finding"]);
    let mcp = mcp_calls(
        &env,
        "2025-06-18",
        &[
            (
                "add_todo",
                json!({"description": "MCP global task", "project": ""}),
            ),
            (
                "log_finding",
                json!({"description": "MCP global finding", "project": ""}),
            ),
            ("add_todo", json!({"description": "MCP repo task"})),
        ],
    );
    assert!(mcp.iter().all(|(_, is_error)| !is_error), "{mcp:?}");
    let tasks = env.export();
    let by_name = |name: &str| {
        tasks
            .iter()
            .find(|t| t["description"] == name)
            .unwrap_or_else(|| panic!("{name} missing: {tasks:?}"))
            .clone()
    };
    for global in ["CLI global task", "MCP global task"] {
        let task = by_name(global);
        assert!(task["project"].is_null(), "{task}");
        assert!(task.get("tags").is_none(), "{task}");
    }
    for global in ["CLI global finding", "MCP global finding"] {
        let task = by_name(global);
        assert!(task["project"].is_null(), "{task}");
        assert_eq!(task["tags"], json!(["finding"]), "{task}");
        assert!(
            task.get("annotations").is_none(),
            "no repository git ref: {task}"
        );
    }
    let repo_task = by_name("MCP repo task");
    assert_eq!(repo_task["project"], "paper.ablation");
    assert_eq!(repo_task["tags"], json!(["research"]));
}

/// Every surface builds `CommitOptions` through a named constructor, so the command
/// line, the MCP server and captures cannot drift apart again. Test code may build literals.
#[test]
fn commit_options_are_built_only_by_named_constructors() {
    fn visit(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    visit(&src, &mut files);
    let allowed = ["domain.rs", "capture_commit.rs"];
    let mut offenders = Vec::new();
    for file in files {
        let name = file.file_name().unwrap().to_string_lossy().to_string();
        if name == "tests.rs" || allowed.contains(&name.as_str()) {
            continue;
        }
        let text = fs::read_to_string(&file).unwrap();
        // Unit tests sit in a trailing `#[cfg(test)]` module.
        let production = text.split("#[cfg(test)]\nmod tests").next().unwrap();
        for (n, line) in production.lines().enumerate() {
            let Some(at) = line.find("CommitOptions {") else {
                continue;
            };
            let before = line[..at].trim_end().trim_end_matches('&').trim_end();
            let declaration = ["struct", "for", "impl", "->"]
                .iter()
                .any(|word| before.ends_with(word));
            if !declaration {
                offenders.push(format!("{}:{}: {}", file.display(), n + 1, line.trim()));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "build CommitOptions with a constructor from capture_commit.rs:\n{}",
        offenders.join("\n")
    );
}

/// A Markdown brief that cannot be written is reported, not hidden behind `null`.
#[test]
fn mcp_reports_a_markdown_brief_it_could_not_update() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let mirror = env.repo.join(".taskvoice/TASKS.md");
    fs::create_dir_all(mirror.parent().unwrap()).unwrap();
    fs::write(&mirror, "# My own notes\n").unwrap();
    let results = mcp_calls(
        &env,
        "2025-06-18",
        &[
            ("add_todo", json!({"description": "Saved anyway"})),
            ("complete_todo", json!({"id_or_uuid": 1})),
        ],
    );
    for (payload, is_error) in &results {
        assert!(!is_error, "{payload}");
        assert!(payload["synced_markdown"].is_null(), "{payload}");
        let warning = payload["sync_warning"].as_str().unwrap_or_default();
        assert!(
            warning.contains("could not be updated") && warning.contains("non-taskvoice"),
            "{payload}"
        );
    }
    assert_eq!(fs::read_to_string(&mirror).unwrap(), "# My own notes\n");
    assert_eq!(env.export()[0]["status"], "completed");

    // With the file gone, the brief is written and no warning is returned.
    fs::remove_file(&mirror).unwrap();
    let results = mcp_calls(
        &env,
        "2025-06-18",
        &[("add_todo", json!({"description": "Next"}))],
    );
    assert!(
        results[0].0.get("sync_warning").is_none(),
        "{:?}",
        results[0]
    );
    assert!(results[0].0["synced_markdown"].as_str().is_some());
    assert!(
        fs::read_to_string(&mirror)
            .unwrap()
            .starts_with("# taskvoice context (")
    );
}

/// The project context stays small however many tasks are open.
#[test]
fn mcp_project_context_is_capped_and_compact() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let tasks: Vec<Value> = (0..134)
        .map(|i| {
            json!({
                "uuid": format!("00000000-0000-4000-8000-{i:012}"), "status": "pending",
                "description": format!("Synthetic task number {i} for measuring the brief"),
                "project": "paper.ablation", "entry": "20261201T100000Z", "tags": ["x"],
            })
        })
        .collect();
    env.import_tasks(&tasks);
    use std::io::Write;
    let mut child = env
        .cmd()
        .arg("mcp")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-11-25","capabilities":{{}}}}}}"#).unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"get_project_context","arguments":{{}}}}}}"#).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    let line = String::from_utf8(out.stdout).unwrap();
    let response = line.lines().nth(1).unwrap();
    // 0.1.1 answered with 108 KB here (Markdown, pretty and compact JSON of all 134 tasks).
    assert!(response.len() < 20_000, "{} bytes", response.len());
    let result: Value = serde_json::from_str(response).unwrap();
    let context = &result["result"]["structuredContent"];
    assert_eq!(context["todo_count"], 134);
    assert_eq!(context["todos"].as_array().unwrap().len(), 30);
    assert_eq!(context["has_more_todos"], true);
    assert!(context.get("markdown").is_none());
}

/// The issue links bugwarrior stores reach `context` (Markdown and JSON) and MCP
/// results as checked links; an address that is not plain `http(s)` never does.
#[test]
fn bugwarrior_issue_links_reach_context_and_mcp_and_unsafe_addresses_do_not() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    env.import_tasks(&[
        json!({
            "uuid": "00000000-0000-4000-8000-000000000001", "status": "pending",
            "description": "Fix the tokenizer crash", "project": "paper.ablation",
            "entry": "20261201T100000Z",
            "githuburl": "https://github.com/acme/tokenizer/issues/12",
            "jiraid": "PROJ-7", "jiraurl": "https://acme.atlassian.net/browse/PROJ-7",
        }),
        json!({
            "uuid": "00000000-0000-4000-8000-000000000002", "status": "pending",
            "description": "Unsafe link", "project": "paper.ablation",
            "entry": "20261201T100000Z", "githuburl": "javascript:alert(1)",
        }),
    ]);
    let expected = json!([
        {"tracker": "GitHub", "id": "acme/tokenizer#12",
         "url": "https://github.com/acme/tokenizer/issues/12"},
        {"tracker": "Jira", "id": "PROJ-7", "url": "https://acme.atlassian.net/browse/PROJ-7"},
    ]);
    let links_of = |todos: &Value, description: &str| {
        todos
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["description"] == description)
            .unwrap()
            .get("links")
            .cloned()
    };

    let out = env
        .cmd()
        .args(["context", "--format", "json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(!stdout.contains("javascript"), "{stdout}");
    let brief: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        links_of(&brief["todos"], "Fix the tokenizer crash"),
        Some(expected.clone())
    );
    assert_eq!(links_of(&brief["todos"], "Unsafe link"), None);

    let out = env.cmd().arg("context").output().unwrap();
    let markdown = String::from_utf8(out.stdout).unwrap();
    assert!(
        markdown.contains(
            "  - ↗ GitHub acme/tokenizer#12 <https://github.com/acme/tokenizer/issues/12>"
        ),
        "{markdown}"
    );
    assert!(markdown.contains("  - ↗ Jira PROJ-7 <https://acme.atlassian.net/browse/PROJ-7>"));
    assert!(!markdown.contains("javascript"));

    let results = mcp_calls(&env, "2025-06-18", &[("list_todos", json!({}))]);
    let (listed, is_error) = &results[0];
    assert!(!is_error, "{listed}");
    assert_eq!(
        links_of(&listed["todos"], "Fix the tokenizer crash"),
        Some(expected)
    );
    assert!(!listed.to_string().contains("javascript"));
    // The links were only read: the tasks still carry them unchanged.
    let tasks = env.export();
    assert!(
        tasks
            .iter()
            .any(|t| t["githuburl"] == "javascript:alert(1)")
    );
}

/// `standup` lists what was done and found since the day asked for, today's active,
/// overdue and due tasks, and the tasks waiting on open ones (in another project too), as
/// Markdown and JSON, without any model.
#[test]
fn standup_reports_done_findings_today_and_blocked() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let now = Utc::now();
    let tw = |at: chrono::DateTime<Utc>| at.format("%Y%m%dT%H%M%SZ").to_string();
    let ago = |days: u64| tw(now.checked_sub_days(Days::new(days)).unwrap());
    let local_today = chrono::Local::now();
    let late_today = local_today
        .date_naive()
        .and_hms_opt(23, 59, 59)
        .unwrap()
        .and_local_timezone(chrono::Local)
        .earliest()
        .unwrap()
        .with_timezone(&Utc);
    let uuid = |n: u32| format!("00000000-0000-4000-8000-{n:012}");
    let task = |n: u32, description: &str, status: &str| {
        json!({
            "uuid": uuid(n), "description": description, "status": status,
            "project": "paper.ablation", "entry": ago(20),
        })
    };
    let mut shipped = task(1, "Shipped the tokenizer fix", "completed");
    shipped["end"] = json!(ago(2));
    let mut finding = task(2, "lr 1e-2 diverged on fp16", "completed");
    finding["end"] = json!(ago(1));
    finding["tags"] = json!(["finding"]);
    finding["annotations"] = json!([{"entry": ago(1), "description": "git: main@abc1234"}]);
    let mut old = task(3, "Old work", "completed");
    old["end"] = json!(ago(10));
    let mut active = task(4, "Rerun the baseline", "pending");
    active["start"] = json!(ago(0));
    let mut overdue = task(5, "Send the reviews", "pending");
    overdue["due"] = json!(ago(2));
    let mut due = task(6, "Book the room", "pending");
    due["due"] = json!(tw(late_today));
    let blocker = task(7, "Write the related-work section", "pending");
    let mut blocked = task(8, "Email the co-authors", "pending");
    blocked["depends"] = json!([uuid(7)]);
    let mut elsewhere = task(9, "Other team's review", "pending");
    elsewhere["project"] = json!("other");
    let mut blocked_elsewhere = task(10, "Merge the review", "pending");
    blocked_elsewhere["depends"] = json!([uuid(9)]);
    let mut done_blocker = task(11, "Finished prerequisite", "completed");
    done_blocker["end"] = json!(ago(30));
    let mut unblocked = task(12, "Free to go", "pending");
    unblocked["depends"] = json!([uuid(11)]);
    env.import_tasks(&[
        shipped,
        finding,
        old,
        active,
        overdue,
        due,
        blocker,
        blocked,
        elsewhere,
        blocked_elsewhere,
        done_blocker,
        unblocked,
    ]);

    let report = json_result(&env, &["standup", "--since", "3d"]);
    let names = |key: &str| descriptions(&report[key]);
    assert_eq!(report["since_reason"], "asked");
    assert_eq!(names("done"), ["Shipped the tokenizer fix"]);
    assert_eq!(names("findings"), ["lr 1e-2 diverged on fp16"]);
    assert_eq!(names("active"), ["Rerun the baseline"]);
    assert_eq!(names("overdue"), ["Send the reviews"]);
    if *local_today.format("%H:%M").to_string() < *"23:59" {
        assert_eq!(names("due_today"), ["Book the room"]);
    }
    let blocked: Vec<(String, String)> = report["blocked"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| {
            (
                b["task"]["description"].as_str().unwrap().to_owned(),
                b["waiting_on"][0]["description"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            )
        })
        .collect();
    assert_eq!(
        blocked,
        [
            (
                "Email the co-authors".into(),
                "Write the related-work section".into()
            ),
            ("Merge the review".into(), "Other team's review".into()),
        ]
    );

    let out = env
        .cmd()
        .args(["standup", "--since", "3d"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let markdown = String::from_utf8(out.stdout).unwrap();
    for expected in [
        "# Stand-up — paper.ablation (since ",
        " done · 1 finding · ",
        "## Done\n\n- `",
        "Shipped the tokenizer fix",
        "## Findings (+finding)",
        "lr 1e-2 diverged on fp16 (`git: main@abc1234`)",
        "Rerun the baseline · active",
        "- ▶ #",
        "Send the reviews · overdue since ",
        "Email the co-authors · waiting on #",
        "Merge the review · waiting on #",
    ] {
        assert!(markdown.contains(expected), "{expected:?} in {markdown}");
    }
    assert!(!markdown.contains("Old work") && !markdown.contains("Free to go"));

    // Without --since the report starts at the last working day or the last day with work.
    let report = json_result(&env, &["standup"]);
    let reason = report["since_reason"].as_str().unwrap();
    assert!(
        ["last_working_day", "last_active_day"].contains(&reason),
        "{report}"
    );
    let bad = env
        .cmd()
        .args(["standup", "--since", "soon"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2), "{bad:?}");
}

/// Taskwarrior exports a completed task with its old number until its next report, when an open
/// task gets it: the reports that list completed tasks never show it.
#[test]
fn standup_gives_no_number_to_a_completed_task() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    env.task(&["add", "project:paper.ablation", "Email the co-authors"]);
    env.task(&["add", "project:paper.ablation", "start:now", "Rerun it"]);
    env.task(&["1", "done"]);
    let old_number = |status: &str| {
        let out = env.task(&["rc.gc=0", &format!("status:{status}"), "export"]);
        serde_json::from_slice::<Value>(&out.stdout).unwrap()[0]["id"].clone()
    };
    assert_eq!(old_number("completed"), 1, "the number is still there");

    let out = env.cmd().args(["standup", "--since", "1d"]).output();
    let markdown = String::from_utf8(out.unwrap().stdout).unwrap();
    assert!(markdown.contains("` Email the co-authors\n"), "{markdown}");
    assert!(markdown.contains("- ▶ #2 Rerun it"), "{markdown}");
    let report = json_result(&env, &["standup", "--since", "1d"]);
    assert_eq!(report["done"][0]["id"], 0, "{report}");
    assert_eq!(report["active"][0]["id"], 2, "{report}");
}

// --- 1d CLI: findings filters and done matching ---

fn findings_json(env: &IsolatedEnv, args: &[&str]) -> Vec<String> {
    let out = env
        .cmd()
        .args(["--json", "findings"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    descriptions(&serde_json::from_slice(&out.stdout).unwrap())
}

#[test]
fn findings_narrow_by_tags_dates_and_branch() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    seed_findings(&env);
    let lr_opt = [
        "AdamW lr=1e-2 diverged, lr=1e-3 converged",
        "LR 0.1 diverges on the small split",
    ];
    assert_eq!(findings_json(&env, &["-t", "opt"]), lr_opt);
    assert_eq!(findings_json(&env, &["-t", "OPT", "lr"]), lr_opt);
    assert!(findings_json(&env, &["-t", "opt", "-t", "perf"]).is_empty());
    assert_eq!(
        findings_json(&env, &["--since", "2026-12-03", "--until", "2026-12-04"]),
        ["Port kernel to C++ 20 was slower", "Tokenizer drops emoji"]
    );
    assert_eq!(
        findings_json(&env, &["--branch=feature/tok"]),
        [
            "Running with --flag hides the warning",
            "Tokenizer drops emoji"
        ]
    );
    assert_eq!(
        findings_json(&env, &["--branch=feature/tok", "--since", "2026-12-04"]),
        ["Running with --flag hides the warning"]
    );

    // A bare `--branch` means the branch the repository is on now.
    support::git::run(&env.repo, &["checkout", "-q", "-b", "topic/bare-branch"]);
    json_result(&env, &["note", "Logged on the topic branch"]);
    assert_eq!(
        findings_json(&env, &["--branch"]),
        ["Logged on the topic branch"]
    );

    for bad in [
        &["--since", "tomorrow"][..],
        &["--until", "2026-13-01"],
        &["--since", "2026-12-05", "--until", "2026-12-01"],
    ] {
        let out = env.cmd().arg("findings").args(bad).output().unwrap();
        assert!(!out.status.success(), "{bad:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{bad:?}");
    }
}

#[test]
fn findings_table_without_colour_has_no_escape_sequences() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    seed_findings(&env);
    let out = env.cmd().args(["findings", "-v", "lr"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let table = String::from_utf8(out.stdout).unwrap();
    assert!(
        table.contains("LR 0.1 diverges on the small split"),
        "{table}"
    );
    assert!(table.contains("git: main@aaaaaaa"), "{table}");
    assert!(!table.contains('\x1b'), "{table:?}");
}

fn history_lines(env: &IsolatedEnv) -> usize {
    fs::read_to_string(env.state_dir.join("history.jsonl"))
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

#[test]
fn done_never_completes_a_weak_match_without_asking() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let manuscript = json_result(&env, &["add", "Send manuscript", "--due", "2099-01-02"]);
    let id = manuscript["items"][0]["id"].as_u64().unwrap().to_string();
    let batches = history_lines(&env);

    // `--yes`, `--first` and a missing terminal all mean "do not ask", never "guess".
    for args in [
        &["done", "send", "invoice", "--yes"][..],
        &["done", "send", "invoice", "--first"],
        &["done", "send", "invoice"],
    ] {
        let out = env.cmd().args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        for expected in [
            "Send manuscript",
            "invoice",
            "paper.ablation",
            "Jan 02 2099",
        ] {
            assert!(stderr.contains(expected), "{args:?}: {stderr}");
        }
        assert!(stderr.contains(&format!("taskvoice done {id}")), "{stderr}");
    }

    let out = env
        .cmd()
        .args(["--json", "done", "send", "invoice"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["completed"], false);
    assert_eq!(report["reason"], "weak_match");
    assert_eq!(report["query"], "send invoice");
    let candidate = &report["candidates"][0];
    assert_eq!(candidate["description"], "Send manuscript");
    assert_eq!(candidate["id"].to_string(), id);
    assert_eq!(candidate["project"], "paper.ablation");
    assert!(candidate["due"].as_str().unwrap().starts_with("2099-01-02"));
    assert_eq!(candidate["matched"], json!(["send"]));
    assert_eq!(candidate["missing"], json!(["invoice"]));
    assert_eq!(report["candidates"].as_array().unwrap().len(), 1);

    assert_eq!(env.export()[0]["status"], "pending");
    assert_eq!(history_lines(&env), batches, "nothing was recorded");

    // Every distinctive word found: completed without asking, the weak candidate untouched.
    json_result(&env, &["add", "Send the invoice to ACME"]);
    let done = json_result(&env, &["done", "send", "invoice", "--yes"]);
    assert_eq!(done["items"][0]["description"], "Send the invoice to ACME");
    let tasks = env.export();
    let status =
        |name: &str| tasks.iter().find(|t| t["description"] == name).unwrap()["status"].clone();
    assert_eq!(status("Send the invoice to ACME"), "completed");
    assert_eq!(status("Send manuscript"), "pending");

    // An explicit ID still acts directly.
    json_result(&env, &["done", &id]);
    assert_eq!(
        env.export()
            .iter()
            .find(|t| t["description"] == "Send manuscript")
            .unwrap()["status"],
        "completed"
    );
}

/// A queued capture is never saved without Review: `--yes` and a missing terminal are refused and
/// leave it; `--drop` needs a name or a confirmation; `status` counts what waits.
#[test]
fn the_inbox_opens_only_in_review_and_drops_only_what_is_named() {
    let env = IsolatedEnv::new("unused", "unused");
    let queue = env.state_dir.join("failed");
    std::fs::create_dir_all(&queue).unwrap();
    let entry = queue.join("20261222-093000-000-aaaaaa.inbox.json");
    std::fs::write(
        &entry,
        r#"{"v": 1, "source": "hotkey", "transcript": "email the reviewers",
        "items": [{"kind": "todo", "description": "Email the reviewers"}]}"#,
    )
    .unwrap();

    for args in [&["--yes", "inbox"][..], &["inbox"], &["inbox", "20261222"]] {
        let out = env.cmd().args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("Review"), "{args:?}: {stderr}");
        assert!(entry.exists());
    }
    let status = env.cmd().args(["status"]).output().unwrap();
    let status = String::from_utf8_lossy(&status.stdout);
    assert!(
        status.contains("1 capture waits in the inbox — run `taskvoice inbox`"),
        "{status}"
    );
    // Retry never sees an inbox capture.
    let retry = env
        .cmd()
        .args(["retry", "--list", "--json"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&retry.stdout).trim(), "[]");

    let unnamed = env
        .cmd()
        .args(["--json", "inbox", "--drop"])
        .output()
        .unwrap();
    assert_eq!(unnamed.status.code(), Some(1), "{unnamed:?}");
    assert!(entry.exists());
    let dropped = env
        .cmd()
        .args(["--json", "inbox", "20261222-0930", "--drop"])
        .output()
        .unwrap();
    assert!(dropped.status.success(), "{dropped:?}");
    assert!(!entry.exists());
    let listed = env.cmd().args(["inbox", "--list"]).output().unwrap();
    let listed = String::from_utf8_lossy(&listed.stdout);
    assert!(listed.starts_with("The inbox is empty.\n"), "{listed}");
    assert!(
        listed.contains("`taskvoice today`"),
        "a next step: {listed}"
    );
}

/// `note --ref` and MCP `log_finding.refs` save `ref: PATH:LINE@COMMIT` notes that
/// plain Taskwarrior shows as they are; a reference out of the repository, to nothing, or
/// carrying escape sequences is refused before anything is written.
#[test]
fn findings_carry_checked_code_references_from_the_cli_and_mcp() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    fs::create_dir_all(env.repo.join("src/llm")).unwrap();
    fs::write(env.repo.join("src/llm/client.rs"), "fn call() {}\n").unwrap();
    fs::write(
        env._tmp.path().join("outside.txt"),
        "not in the repository\n",
    )
    .unwrap();
    std::os::unix::fs::symlink(env._tmp.path().join("outside.txt"), env.repo.join("escape"))
        .unwrap();
    let head = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "--short", "HEAD"])
            .current_dir(&env.repo)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let head = head.trim();
    let notes_of = |description: &str| -> Vec<String> {
        env.export()
            .into_iter()
            .find(|task| task["description"] == description)
            .unwrap_or_else(|| panic!("{description} was not saved"))["annotations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|note| note["description"].as_str().unwrap().to_owned())
            .collect()
    };

    // From a subfolder: `client.rs` is found there, `README.md` from the repository root.
    let out = env
        .cmd()
        .current_dir(env.repo.join("src/llm"))
        .args([
            "note",
            "Retries hide the rate limit",
            "--ref",
            "client.rs:1-3",
            "--ref",
            "README.md",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        notes_of("Retries hide the rate limit"),
        [
            format!("git: main@{head}"),
            format!("ref: src/llm/client.rs:1-3@{head}"),
            format!("ref: README.md@{head}"),
        ]
    );
    let shown = env.task(&["rc.color=off", "information"]);
    assert!(
        String::from_utf8_lossy(&shown.stdout)
            .contains(&format!("ref: src/llm/client.rs:1-3@{head}")),
        "{shown:?}"
    );

    let cwd = env.repo.join("src").to_str().unwrap().to_owned();
    let results = mcp_calls(
        &env,
        "2025-11-25",
        &[
            (
                "log_finding",
                json!({"description": "The client keeps one connection", "cwd": cwd, "refs": ["llm/client.rs:1"]}),
            ),
            (
                "log_finding",
                json!({"description": "Refused by its reference", "cwd": cwd, "refs": ["../../outside.txt"]}),
            ),
        ],
    );
    assert!(!results[0].1, "{:?}", results[0]);
    assert_eq!(
        notes_of("The client keeps one connection"),
        [
            format!("git: main@{head}"),
            format!("ref: src/llm/client.rs:1@{head}"),
        ]
    );
    assert!(results[1].1, "{:?}", results[1]);
    assert!(
        results[1].0.to_string().contains("outside the repository"),
        "{:?}",
        results[1]
    );

    // A clean name for a file whose own name hides a direction override.
    fs::write(
        env.repo.join("src/llm/client\u{202e}sr.rs"),
        "fn hidden() {}\n",
    )
    .unwrap();
    std::os::unix::fs::symlink(
        env.repo.join("src/llm/client\u{202e}sr.rs"),
        env.repo.join("clean-name"),
    )
    .unwrap();
    let before = env.export().len();
    for (bad, message) in [
        ("clean-name", "control or invisible"),
        ("../outside.txt", "outside the repository"),
        ("escape", "outside the repository"),
        ("src/gone.rs", "names nothing that exists"),
        ("src/llm/client.rs:0", "line numbers"),
        ("src/llm:3", "names a folder"),
        ("src/llm/client.rs\u{1b}[2J", "control or invisible"),
    ] {
        let out = env
            .cmd()
            .args(["note", "Refused by its reference", "--ref", bad])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{bad:?}: {out:?}");
        assert!(stderr.contains(message), "{bad:?}: {stderr}");
        assert!(
            !stderr.contains('\u{1b}') && !stderr.contains('\u{202e}'),
            "{bad:?}: {stderr}"
        );
    }
    assert_eq!(env.export().len(), before, "nothing refused was saved");
}

/// `pause` keeps a private note per project with the task you were on; `resume` shows it
/// with that task's settled number and what changed since, and `--clear` deletes it.
#[test]
fn pause_and_resume_bring_back_the_note_the_task_and_what_changed() {
    use std::io::Write;
    use std::process::Stdio;
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    // Two tasks from before the pause, the second one started: once the first is done, the
    // started one's number changes.
    let before = (Utc::now() - chrono::Duration::hours(2))
        .format("%Y%m%dT%H%M%SZ")
        .to_string();
    let seed = json!([
        {"uuid": "6f1d2a40-0000-4000-8000-000000000002", "status": "pending",
         "description": "Fix the tokenizer test", "project": "paper.ablation",
         "entry": before, "modified": before},
        {"uuid": "6f1d2a40-0000-4000-8000-000000000001", "status": "pending",
         "description": "Compare the tokenizer outputs", "project": "paper.ablation",
         "entry": before, "modified": before, "start": before},
    ]);
    let mut import = std::process::Command::new("task")
        .env("TASKRC", &env.taskrc)
        .env("TASKDATA", &env.taskdata)
        .args(["rc.verbose=nothing", "import"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    import
        .stdin
        .take()
        .unwrap()
        .write_all(seed.to_string().as_bytes())
        .unwrap();
    assert!(import.wait().unwrap().success());

    let mut pause = env
        .cmd()
        .args(["pause", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    pause
        .stdin
        .take()
        .unwrap()
        .write_all(b"The baseline passed.\nNext: compare the two tokenizer outputs.\n")
        .unwrap();
    let out = pause.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let paused: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(paused["paused"]["project"], "paper.ablation");
    assert_eq!(
        paused["paused"]["note"],
        "The baseline passed.\nNext: compare the two tokenizer outputs."
    );
    assert_eq!(
        paused["paused"]["active"][0]["description"],
        "Compare the tokenizer outputs"
    );
    assert_eq!(paused["paused"]["branch"], "main");

    // The note is private; let an hour pass on its clock, then change things.
    let files: Vec<_> = fs::read_dir(env.state_dir.join("paused"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1);
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&files[0]).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let mut record: Value = serde_json::from_slice(&fs::read(&files[0]).unwrap()).unwrap();
    record["paused_at"] = json!((Utc::now() - chrono::Duration::hours(1)).to_rfc3339());
    fs::write(&files[0], serde_json::to_vec_pretty(&record).unwrap()).unwrap();
    env.task(&["6f1d2a40-0000-4000-8000-000000000002", "done"]);
    for args in [
        &["add", "Write the related work"][..],
        &["note", "Batch 64 diverged on fp16"],
    ] {
        assert!(env.cmd().args(args).output().unwrap().status.success());
    }
    support::git::run(
        &env.repo,
        &["commit", "-q", "--allow-empty", "-m", "Compare outputs"],
    );

    let resumed = json_result(&env, &["resume"]);
    assert_eq!(
        resumed["pause"]["note"],
        "The baseline passed.\nNext: compare the two tokenizer outputs."
    );
    let task = &resumed["tasks"][0];
    assert_eq!(task["description"], "Compare the tokenizer outputs");
    assert_eq!(task["started"], true);
    // The number `task list` shows now that the other task is done.
    let listed = env.task(&[
        "rc.report.list.columns=id,description",
        "rc.report.list.labels=ID,Description",
        "list",
    ]);
    let listed = String::from_utf8_lossy(&listed.stdout);
    let id = task["id"].as_u64().unwrap();
    assert!(
        listed
            .lines()
            .any(|line| line.trim_start().starts_with(&format!("{id} Compare"))),
        "{id} in {listed}"
    );
    let names = |key: &str| -> Vec<String> {
        resumed["since"][key]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["description"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(names("completed"), ["Fix the tokenizer test"]);
    assert_eq!(names("added"), ["Write the related work"]);
    assert_eq!(names("findings"), ["Batch 64 diverged on fp16"]);
    assert_eq!(resumed["since"]["other_changes"], 0);
    assert_eq!(resumed["since"]["commits"], 1);
    assert_eq!(resumed["cleared"], false);

    let text = env.cmd().args(["resume", "--clear"]).output().unwrap();
    assert!(text.status.success(), "{text:?}");
    let text = String::from_utf8_lossy(&text.stdout);
    for expected in [
        "Paused 1 h ago in paper.ablation · main@",
        "  The baseline passed.",
        &format!("#{id} Compare the tokenizer outputs · still started"),
        "1 completed: Fix the tokenizer test",
        "1 commit since",
        "The pause note is deleted.",
    ] {
        assert!(text.contains(expected), "{expected:?} in {text}");
    }
    assert_eq!(json_result(&env, &["resume"])["pause"], Value::Null);

    // A note belongs to a project.
    let global = env
        .cmd()
        .args(["--no-project", "pause", "Somewhere else"])
        .output()
        .unwrap();
    assert!(!global.status.success());
    assert!(String::from_utf8_lossy(&global.stderr).contains("belongs to a project"));
    // Nothing logs the note.
    for log in ["perf.jsonl", "worker.log"] {
        let text = fs::read_to_string(env.state_dir.join(log)).unwrap_or_default();
        assert!(!text.contains("baseline passed"), "{log}");
    }
}

/// Whether a file outside the repository exists cannot be learned from a code reference: an
/// absolute path, a path leaving through `..` and a link in the repository that leads out are
/// all refused with the same message, whether or not they name something, also by an agent on
/// a server locked to the project.
#[cfg(unix)]
#[test]
fn a_code_reference_outside_the_repository_reveals_nothing_about_it() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let outside = env._tmp.path().join("outside.txt");
    let absent = env._tmp.path().join("absent.txt");
    fs::write(&outside, "not in the repository\n").unwrap();
    for (link, target) in [
        ("there", outside.clone()),
        ("nowhere", absent.clone()),
        ("up", "../outside.txt".into()),
        ("upmissing", "../absent.txt".into()),
    ] {
        std::os::unix::fs::symlink(target, env.repo.join(link)).unwrap();
    }
    let pairs = [
        (outside.display().to_string(), absent.display().to_string()),
        ("../outside.txt".to_owned(), "../absent.txt".to_owned()),
        (
            "src/../../outside.txt".to_owned(),
            "src/../../absent.txt".to_owned(),
        ),
        ("there".to_owned(), "nowhere".to_owned()),
        ("up".to_owned(), "upmissing".to_owned()),
    ];
    let cwd = env.repo.to_str().unwrap().to_owned();
    let calls: Vec<(&str, Value)> = pairs
        .iter()
        .flat_map(|(exists, missing)| [exists, missing])
        .map(|reference| {
            (
                "log_finding",
                json!({"description": "Refused", "cwd": cwd, "refs": [reference]}),
            )
        })
        .collect();
    let mut command = env.cmd();
    command.args(["mcp", "--lock-project", "paper.ablation"]);
    let results = support::mcp_calls(command, "2025-11-25", &calls);
    for (pair, answers) in pairs.iter().zip(results.chunks(2)) {
        let [(exists, true), (missing, true)] = answers else {
            panic!("{pair:?}: {answers:?}");
        };
        let exists = exists.to_string().replace(&pair.0, "REF");
        let missing = missing.to_string().replace(&pair.1, "REF");
        assert_eq!(exists, missing, "{pair:?}");
        assert!(exists.contains("outside the repository"), "{exists}");
    }
    assert!(env.export().is_empty());
}

/// Characters that reorder text on screen (and line separators) are not stored with a new task.
/// A task stored with them before is still found by its words, completed and undone without a
/// change to its text; the Markdown brief leaves them out, and JSON output escapes C1 controls
/// as `\u00XX` instead of writing them for a terminal to act on.
#[test]
fn reordering_characters_are_not_stored_and_old_tasks_with_them_still_work() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let run = |args: &[&str]| {
        let out = env.cmd().arg("--no-notify").args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        (
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    };
    run(&[
        "add",
        "Pay \u{202e}llib eht\u{202c} today\u{2028}please \u{2764}\u{fe0f}",
    ]);
    let stored: Vec<Value> = env
        .export()
        .into_iter()
        .map(|t| t["description"].clone())
        .collect();
    assert_eq!(
        stored,
        [json!("Pay llib eht today please \u{2764}\u{fe0f}")]
    );

    let old = "Renew \u{202e}tropssap\u{202c} \u{9b}31m soon";
    let uuid = "00000000-0000-4000-8000-0000000b1d10";
    env.import_tasks(&[json!({
        "uuid": uuid, "description": old, "status": "pending",
        "entry": "20261201T100000Z", "project": "paper.ablation",
    })]);
    let (brief, _) = run(&["context"]);
    assert!(brief.contains("Renew tropssap soon"), "{brief}");
    assert!(!brief.contains('\u{202e}'), "{brief}");
    let (json, _) = run(&["context", "--format", "json"]);
    assert!(
        !json.contains('\u{9b}') && json.contains(r"\u009b"),
        "{json}"
    );
    assert!(
        serde_json::from_str::<Value>(&json)
            .unwrap()
            .to_string()
            .contains(old)
    );

    let row = |env: &IsolatedEnv| {
        env.export()
            .into_iter()
            .find(|t| t["uuid"] == uuid)
            .unwrap()
    };
    run(&["--yes", "done", "renew", "tropssap"]);
    assert_eq!(row(&env)["status"], "completed");
    let (_, stderr) = run(&["--yes", "undo"]);
    assert!(!stderr.contains('⚠'), "{stderr}");
    let restored = row(&env);
    assert_eq!(restored["status"], "pending", "{restored}");
    assert_eq!(restored["description"], old);
}

#[test]
fn context_repo_only_and_limit_cli_guards_and_empty_inbox_json_behave_cleanly() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    for i in 1..=5 {
        env.task(&["add", "project:paper.ablation", &format!("Task {i}")]);
    }

    // Outside a Git repo, `context --repo-only` prints nothing and exits 0.
    let outside = env._tmp.path().join("plain-dir");
    fs::create_dir_all(&outside).unwrap();
    let out = env
        .cmd()
        .current_dir(&outside)
        .args(["context", "--repo-only"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");

    // Inside a repo, `--limit 2` caps open tasks in both Markdown and JSON.
    let out = env
        .cmd()
        .args(["context", "--repo-only", "--limit", "2", "--format", "json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["todos"].as_array().unwrap().len(), 2, "{doc}");
    assert_eq!(doc["todo_count"], 5, "{doc}");

    // Flag conflict checks: `spellings add --global -p`, `mcp --no-project --lock-project`,
    // and free-text suggestion skips `-p` value instead of misreading it as a command.
    for args in [
        &["spellings", "add", "LoRA", "--global", "-p", "paper"][..],
        &["mcp", "--no-project", "--lock-project", "paper"],
    ] {
        let out = env.cmd().args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
    }
    let out = env
        .cmd()
        .args(["-p", "send", "send", "the", "draft"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("send the draft"), "{stderr}");

    // Empty inbox drop in `--json` mode emits valid JSON instead of an empty stdout.
    let out = env
        .cmd()
        .args(["inbox", "--drop", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let dropped: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(dropped, json!({"dropped": null}));

    // `meeting share --help` surfaces `--yes` and `--project`.
    let help = env
        .cmd()
        .args(["meeting", "share", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    let help_text = String::from_utf8(help.stdout).unwrap();
    assert!(
        help_text.contains("--yes") && help_text.contains("--project"),
        "{help_text}"
    );
}
