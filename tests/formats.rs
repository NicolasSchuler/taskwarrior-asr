//! Version markers of the durable formats (ARCH-13): what this build writes carries `"v"`, and
//! a record a newer taskvoice wrote is refused with a clear message, never skipped in favour of
//! an older one.
mod support;
use std::fs;
use std::io::Write;

use serde_json::{Value, json};
use support::*;
use taskvoice::testing::{
    CommitOptions, ItemKind, StructuredItem, TaskwarriorClient, history_path, load_perf_records,
};

fn todo(text: &str) -> StructuredItem {
    StructuredItem {
        kind: ItemKind::Todo,
        target: None,
        description: text.into(),
        project: None,
        due: None,
        wait: None,
        priority: None,
        tags: vec![],
    }
}

fn append_line(path: &std::path::Path, line: &str) {
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    writeln!(file, "{line}").unwrap();
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn undo_refuses_a_batch_a_newer_taskvoice_wrote_instead_of_undoing_an_older_one() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let tw = TaskwarriorClient::with_isolated_store("task", &env.taskrc, &env.taskdata);
    tw.commit_batch(
        &[todo("Email the reviewers")],
        &CommitOptions::default(),
        &env.state_dir,
    )
    .unwrap();
    let history = history_path(&env.state_dir);
    let written: Value = serde_json::from_str(
        fs::read_to_string(&history)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(written["v"], 1, "{written}");

    // A newer taskvoice recorded the next batch, with a step this version does not know.
    append_line(
        &history,
        &json!({
            "v": 2,
            "batch_id": "from-a-newer-version",
            "timestamp": "2026-12-22T10:00:00Z",
            "project": null,
            "finding_tag": "finding",
            "items": [{"kind": "todo", "undo": {"steps": [{"op": "set_estimate"}]}}]
        })
        .to_string(),
    );
    let before = fs::read_to_string(&history).unwrap();

    for args in [&["undo", "--dry-run"][..], &["undo", "--json"]] {
        let out = env.cmd().args(args).output().unwrap();
        assert!(!out.status.success(), "{args:?} must refuse");
        let err = stderr(&out);
        assert!(err.contains("written by a newer taskvoice"), "{err}");
        assert!(err.contains("format 2"), "{err}");
        assert!(
            err.contains("hint:") && err.contains("which -a taskvoice"),
            "{err}"
        );
    }
    // Nothing was undone and nothing was dropped from the history.
    assert_eq!(fs::read_to_string(&history).unwrap(), before);
    let tasks = env.export();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["status"], "pending");
}

#[test]
fn undo_still_reads_batches_without_a_version_marker() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let tw = TaskwarriorClient::with_isolated_store("task", &env.taskrc, &env.taskdata);
    tw.commit_batch(
        &[todo("Email the reviewers")],
        &CommitOptions::default(),
        &env.state_dir,
    )
    .unwrap();
    // As taskvoice 0.1.1 wrote it: the same line without `v`.
    let history = history_path(&env.state_dir);
    let mut batch: Value =
        serde_json::from_str(fs::read_to_string(&history).unwrap().trim()).unwrap();
    batch.as_object_mut().unwrap().remove("v");
    fs::write(&history, format!("{batch}\n")).unwrap();

    let out = env.cmd().args(["undo", "--json"]).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(env.export()[0]["status"], "deleted");
}

#[test]
fn retry_refuses_a_capture_a_newer_taskvoice_saved_and_lists_it_as_such() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let failed = env.state_dir.join("failed");
    fs::create_dir_all(&failed).unwrap();
    let older = failed.join("20261201-100000-000-aaaaaa.txt");
    fs::write(&older, "Email the reviewers").unwrap();
    let newer = failed.join("20261222-100000-000-bbbbbb.txt");
    fs::write(&newer, "Book the train").unwrap();
    fs::write(
        failed.join("20261222-100000-000-bbbbbb.txt.meta.json"),
        r#"{"v": 2, "project": null, "cwd": "/tmp", "stage": "commit", "created_at": "2026-12-22T10:00:00Z"}"#,
    )
    .unwrap();

    // The newest capture is the one `retry` means: it is refused, not replaced by the older one.
    let out = env.cmd().args(["retry", "--yes"]).output().unwrap();
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("written by a newer taskvoice"), "{err}");
    assert!(err.contains("which -a taskvoice"), "{err}");
    assert!(newer.exists() && older.exists());

    let out = env.cmd().args(["retry", "--list"]).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let list = String::from_utf8_lossy(&out.stdout);
    assert!(list.contains("saved by a newer taskvoice"), "{list}");

    // A capture kind this version does not know is refused the same way.
    fs::write(
        failed.join("20261222-100000-000-bbbbbb.txt.meta.json"),
        r#"{"project": null, "cwd": "/tmp", "stage": "commit", "created_at": "2026-12-22T10:00:00Z", "kind": "inbox"}"#,
    )
    .unwrap();
    let out = env.cmd().args(["retry", "--yes"]).output().unwrap();
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("capture kind `inbox`"), "{err}");
    assert!(newer.exists());

    // It can still be dropped by name.
    let out = env
        .cmd()
        .args(["retry", "20261222-100000-000-bbbbbb", "--drop", "--yes"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!newer.exists() && older.exists());
}

#[test]
fn meetings_a_newer_taskvoice_saved_are_refused_and_named_in_the_list() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let sessions = env.state_dir.join("meeting_sessions");
    let id = "20261222-100000-abcdef";
    fs::create_dir_all(sessions.join(id)).unwrap();
    fs::write(
        sessions.join(id).join("session.json"),
        r#"{"v": 2, "id": "20261222-100000-abcdef", "renamed": true}"#,
    )
    .unwrap();
    fs::write(
        sessions.join(id).join("meta.json"),
        r#"{"v": 2, "id": "20261222-100000-abcdef"}"#,
    )
    .unwrap();

    for args in [
        &["meeting", "show", "latest", "--all"][..],
        &["meeting", "show", id, "--all"],
        &["meeting", "show", "20261222", "--all"],
    ] {
        let out = env.cmd().args(args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
        let err = stderr(&out);
        assert!(
            err.contains("written by a newer taskvoice"),
            "{args:?}: {err}"
        );
        assert!(err.contains(id), "{err}");
    }
    let out = env
        .cmd()
        .args(["meeting", "list", "--all", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stderr(&out).contains(id), "{}", stderr(&out));
}

#[test]
fn perf_says_how_many_records_a_newer_taskvoice_wrote() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let perf = env.state_dir.join("perf.jsonl");
    let current = r#"{"v":1,"ts":"2026-12-22T10:00:00Z","cmd":"voice","outcome":"ok","ms":{},"total_machine_ms":10}"#;
    let older = r#"{"ts":"2026-12-21T10:00:00Z","cmd":"voice","outcome":"ok","ms":{},"total_machine_ms":12}"#;
    let newer = r#"{"v":2,"ts":"2026-12-22T11:00:00Z","cmd":"inbox","outcome":"ok","ms":{"queue":5},"total_machine_ms":5}"#;
    fs::write(&perf, format!("{older}\n{current}\n{newer}\n")).unwrap();

    assert_eq!(load_perf_records(&env.state_dir).len(), 2);
    let out = env.cmd().args(["perf", "--json"]).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["newer_records_not_included"], 1, "{doc}");
    let out = env.cmd().args(["perf"]).output().unwrap();
    assert!(
        stderr(&out).contains("1 record(s) written by a newer taskvoice"),
        "{}",
        stderr(&out)
    );
}
