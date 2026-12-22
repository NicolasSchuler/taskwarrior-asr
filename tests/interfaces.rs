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
