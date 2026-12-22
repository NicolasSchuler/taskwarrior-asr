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

/// FEAT-14: a key-up with nothing recording succeeds and does nothing; `--start` and `--stop`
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

/// FEAT-19: `status` reports the hotkey recording a live worker published in `capture.lock`,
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

/// CQ-11: the notification `--overlay` sends on an error says the command failed, never which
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

/// ARCH-7: every surface builds `CommitOptions` through a named constructor, so the command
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

/// CQ-10: a Markdown brief that cannot be written is reported, not hidden behind `null`.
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

/// PERF-2: the project context stays small however many tasks are open.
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
        for expected in ["Send manuscript", "invoice", "paper.ablation", "2099-01-02"] {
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

/// P3: the inbox never writes without Review: `--yes` and a missing terminal are refused and
/// leave the capture; `--drop` needs a name or a confirmation; `status` counts what waits.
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
    assert_eq!(
        String::from_utf8_lossy(&listed.stdout).trim(),
        "The inbox is empty."
    );
}
