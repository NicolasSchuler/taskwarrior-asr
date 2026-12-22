//! `--dry-run` on `text`, `record --file` and `retry`: the proposals are printed, checked and with
//! the tasks they change looked up, and nothing is written. Each test compares the Taskwarrior
//! tasks and every file in the state directory and repository before and after, and logs the
//! `task` calls to show that none of them writes.
#![cfg(unix)]
mod support;

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use support::{IsolatedEnv, chat_reply, task_installed};
use taskvoice::testing::encode_mono_wav_i16;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A `task` stand-in for `TASKVOICE_TASK_BIN` that logs each call's arguments to `native-calls`
/// (outside the state directory) and runs the real `task`.
fn logging_task(env: &IsolatedEnv) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let dir = env._tmp.path().join("logging-task-bin");
    fs::create_dir_all(&dir).unwrap();
    let log = env._tmp.path().join("native-calls");
    let task = dir.join("task");
    fs::write(
        &task,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nexec task \"$@\"\n",
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&task, fs::Permissions::from_mode(0o755)).unwrap();
    (task, log)
}

/// Every file under `root` with its contents, by path relative to `root`.
fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let relative = path.strip_prefix(root).unwrap().to_path_buf();
                out.insert(relative, fs::read(&path).unwrap_or_default());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// What a dry run must leave as it was: the tasks, and every file in the state directory
/// (`history.jsonl`, `failed/`, `processing/`, `last_repo`, `perf.jsonl`, …) and the repository
/// (the Markdown mirror). `retry.lock`, the empty file `retry` locks, is left out.
#[derive(Debug, PartialEq)]
struct Written {
    tasks: Vec<(String, String, String, String)>,
    state: BTreeMap<PathBuf, Vec<u8>>,
    repo: BTreeMap<PathBuf, Vec<u8>>,
}

fn written(env: &IsolatedEnv) -> Written {
    let mut tasks: Vec<_> = env
        .export()
        .iter()
        .map(|task| {
            let field = |name: &str| task[name].as_str().unwrap_or_default().to_string();
            (
                field("uuid"),
                field("status"),
                field("description"),
                field("modified"),
            )
        })
        .collect();
    tasks.sort();
    let mut state = files(&env.state_dir);
    state.remove(Path::new("retry.lock"));
    let mut repo = files(&env.repo);
    repo.retain(|path, _| !path.starts_with(".git"));
    Written { tasks, state, repo }
}

/// The `task` calls logged so far, each checked to be a read.
fn reads_only(log: &Path) -> Vec<String> {
    let calls: Vec<String> = fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(ToString::to_string)
        .collect();
    for call in &calls {
        // `export` and the `_` helper commands (`_projects`, …) only read.
        assert!(
            call.split_whitespace()
                .any(|word| word == "export" || word.starts_with('_')),
            "a dry run ran a `task` call that is not a read: {call}"
        );
    }
    calls
}

fn text(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The open task #1 a proposal can change.
fn add_open_task(env: &IsolatedEnv) -> String {
    let added = env.task(&["add", "Fix the tokenizer test", "project:paper.ablation"]);
    assert!(added.status.success(), "{added:?}");
    env.export()[0]["uuid"].as_str().unwrap().to_string()
}

const PROPOSAL: &str = r#"{"items":[
    {"kind":"todo","description":"Send the draft","due":"2026-12-24","priority":"H","tags":["writing"]},
    {"kind":"complete","description":"","target":"1"}
]}"#;

async fn llm_proposing(items: &str) -> MockServer {
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_reply(items)))
        .mount(&llm)
        .await;
    llm
}

/// The JSON preview: both items, the new task's checked date and command, and the open task the
/// second item completes, by ID and UUID.
fn assert_preview_json(stdout: &str, uuid: &str) {
    let doc: Value = serde_json::from_str(stdout).unwrap_or_else(|_| panic!("{stdout}"));
    assert_eq!(doc["dry_run"], true, "{doc}");
    assert_eq!(doc["project"], "paper.ablation", "{doc}");
    let items = doc["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{doc}");
    assert_eq!(items[0]["kind"], "todo");
    assert_eq!(items[0]["due"], "2026-12-24T23:59:59");
    assert_eq!(items[0]["task"], Value::Null);
    let add = items[0]["commands"][0].as_str().unwrap();
    assert!(
        add.starts_with("task add project:paper.ablation due:2026-12-24T23:59:59 priority:H")
            && add.ends_with("-- 'Send the draft'"),
        "{add}"
    );
    assert_eq!(items[1]["kind"], "complete");
    assert_eq!(
        items[1]["task"],
        json!({"id": 1, "uuid": uuid, "description": "Fix the tokenizer test"})
    );
    assert_eq!(items[1]["commands"], json!([format!("task {uuid} done")]));
}

#[tokio::test]
async fn text_dry_run_prints_the_checked_proposals_and_writes_nothing() {
    if !task_installed() {
        return;
    }
    let llm = llm_proposing(PROPOSAL).await;
    let env = IsolatedEnv::new("unused", &format!("{}/v1", llm.uri()));
    let uuid = add_open_task(&env);
    let (task, log) = logging_task(&env);
    let before = written(&env);

    // `--json` needs no terminal and no `--yes`.
    let out = env
        .cmd()
        .args([
            "text",
            "--dry-run",
            "--json",
            "Send the draft by Thursday, tokenizer test done",
        ])
        .env("TASKVOICE_TASK_BIN", &task)
        .output()
        .unwrap();
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert_preview_json(&stdout, &uuid);
    assert!(!stderr.contains("Cancelled"), "{stderr}");

    // As text, and `--yes` changes nothing: a dry run never commits.
    let out = env
        .cmd()
        .args([
            "text",
            "--dry-run",
            "--yes",
            "Send the draft by Thursday, tokenizer test done",
        ])
        .env("TASKVOICE_TASK_BIN", &task)
        .output()
        .unwrap();
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert!(
        stdout.starts_with(
            "Dry run, nothing was written. Proposed 2 items:\n  1. TODO  Send the draft"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains("\n     $ task add project:paper.ablation"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\n  2. DONE  #1 Fix the tokenizer test\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("\n     $ task {uuid} done\n")),
        "{stdout}"
    );
    assert!(
        stdout.ends_with(
            "A commit would save 2 items. The transcript is attached to each new task.\n"
        ),
        "{stdout}"
    );
    assert!(!stderr.contains("Cancelled"), "{stderr}");

    assert_eq!(written(&env), before);
    // Each run reads the workspace once (open tasks, project and tag names), and writes nothing.
    assert_eq!(reads_only(&log).len(), 2 * 3, "{:?}", reads_only(&log));
}

#[tokio::test]
async fn record_file_dry_run_previews_the_transcribed_proposals_and_writes_nothing() {
    if !task_installed() {
        return;
    }
    let asr = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"text": "Send the draft by Thursday, tokenizer test done"})),
        )
        .mount(&asr)
        .await;
    let llm = llm_proposing(PROPOSAL).await;
    let env = IsolatedEnv::new(&format!("{}/v1", asr.uri()), &format!("{}/v1", llm.uri()));
    let uuid = add_open_task(&env);
    let clip = env._tmp.path().join("clip.wav");
    fs::write(&clip, encode_mono_wav_i16(&[0.0; 1600], 16_000).unwrap()).unwrap();
    let (task, log) = logging_task(&env);
    let before = written(&env);

    for args in [
        &[
            "record",
            "--file",
            clip.to_str().unwrap(),
            "--dry-run",
            "--json",
        ][..],
        &[
            "--file",
            clip.to_str().unwrap(),
            "record",
            "--dry-run",
            "--json",
        ],
    ] {
        let out = env
            .cmd()
            .args(args)
            .env("TASKVOICE_TASK_BIN", &task)
            .output()
            .unwrap();
        let (stdout, stderr) = text(&out);
        assert!(out.status.success(), "{args:?}\n{stdout}\n{stderr}");
        assert_preview_json(&stdout, &uuid);
    }
    assert_eq!(written(&env), before);
    reads_only(&log);

    // Without a file a dry run would have to open the microphone: a usage error, before anything.
    let out = env.cmd().args(["record", "--dry-run"]).output().unwrap();
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(2), "{stdout}\n{stderr}");
    assert!(
        stderr.contains("`record --dry-run` needs `--file"),
        "{stderr}"
    );
    assert!(stdout.is_empty());
}

#[test]
fn retry_dry_run_previews_a_saved_capture_and_keeps_it_and_interrupted_ones_queued() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let uuid = add_open_task(&env);
    let failed = env.state_dir.join("failed");
    fs::create_dir_all(&failed).unwrap();
    let saved = failed.join("20261221-101500-000-abcdef.items.json");
    fs::write(&saved, PROPOSAL).unwrap();
    // A capture whose process died: a real retry would move it into `failed/` first.
    let orphan = env
        .state_dir
        .join("processing")
        .join("20261210-101500-000-abc123");
    fs::create_dir_all(&orphan).unwrap();
    fs::write(orphan.join("owner.lock"), "").unwrap();
    fs::write(
        orphan.join("meta.json"),
        serde_json::to_vec(&json!({
            "project": "paper.ablation",
            "cwd": env.repo,
            "stage": "processing",
            "created_at": "2026-12-10T10:15:00Z",
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(orphan.join("audio.wav"), b"RIFForphan").unwrap();
    let (task, log) = logging_task(&env);
    let before = written(&env);

    let out = env
        .cmd()
        .args(["retry", "--dry-run", "--json"])
        .env("TASKVOICE_TASK_BIN", &task)
        .output()
        .unwrap();
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert_preview_json(&stdout, &uuid);

    let out = env
        .cmd()
        .args(["retry", "--dry-run"])
        .env("TASKVOICE_TASK_BIN", &task)
        .output()
        .unwrap();
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert!(
        stdout.starts_with("Dry run, nothing was written. Proposed 2 items:"),
        "{stdout}"
    );
    // A saved batch has no transcript to attach.
    assert!(
        stdout.ends_with("\nA commit would save 2 items.\n"),
        "{stdout}"
    );
    for unsaid in ["Kept saved capture", "Cancelled", "Recovered interrupted"] {
        assert!(!stderr.contains(unsaid), "{stderr}");
    }

    assert_eq!(written(&env), before);
    reads_only(&log);

    // A target that is not an open task fails as a commit would, and the capture stays.
    let stale = failed.join("20261222-101500-000-fedcba.items.json");
    fs::write(
        &stale,
        r#"{"items":[{"kind":"complete","description":"","target":"99"}]}"#,
    )
    .unwrap();
    let out = env
        .cmd()
        .args(["retry", "20261222", "--dry-run"])
        .output()
        .unwrap();
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(stderr.contains("target 99 is not an open task"), "{stderr}");
    assert!(stale.exists() && saved.exists());

    // A spoken question proposes no items: refused, and it stays queued.
    let question = failed.join("20261223-101500-000-aaaaaa.wav");
    fs::write(&question, b"RIFFquestion").unwrap();
    fs::write(
        failed.join("20261223-101500-000-aaaaaa.wav.meta.json"),
        serde_json::to_vec(&json!({
            "project": "paper.ablation",
            "cwd": env.repo,
            "stage": "ask_asr",
            "created_at": "2026-12-23T10:15:00Z",
            "kind": "question",
        }))
        .unwrap(),
    )
    .unwrap();
    let out = env
        .cmd()
        .args(["retry", "20261223", "--dry-run"])
        .output()
        .unwrap();
    let (stdout, stderr) = text(&out);
    assert_eq!(out.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(
        stderr.contains("is a spoken question, which proposes none; run `taskvoice retry 20261223-101500-000-aaaaaa.wav` to ask it"),
        "{stderr}"
    );
    assert!(question.exists());

    // Listing or dropping previews nothing.
    for flag in ["--list", "--drop"] {
        let out = env
            .cmd()
            .args(["retry", flag, "--dry-run"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{flag} {out:?}");
    }
    assert!(orphan.join("audio.wav").exists());
}

/// A dry run shows the clipboard note each new task would get; the model never sees
/// it; and `--clipboard` is refused where Review cannot show it or nothing can be read.
#[tokio::test]
async fn the_clipboard_note_is_previewed_and_refused_where_review_cannot_show_it() {
    if !task_installed() {
        return;
    }
    let llm = llm_proposing(PROPOSAL).await;
    let env = IsolatedEnv::new("unused", &format!("{}/v1", llm.uri()));
    add_open_task(&env);
    let paste = env.clipboard_command("spec at https://example.org/s7\r\n");
    let before = written(&env);

    let out = env
        .cmd()
        .env("TASKVOICE_CLIPBOARD_COMMAND", &paste)
        .args([
            "text",
            "--clipboard",
            "--dry-run",
            "--json",
            "send the draft",
        ])
        .output()
        .unwrap();
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    let doc: Value = serde_json::from_str(&stdout).unwrap();
    let commands = |at: usize| doc["items"][at]["commands"].to_string();
    assert!(
        commands(0).contains("clipboard: spec at https://example.org/s7"),
        "{doc}"
    );
    assert!(!commands(1).contains("clipboard"), "{doc}");
    let asked = llm.received_requests().await.unwrap();
    assert_eq!(asked.len(), 1);
    assert!(!String::from_utf8_lossy(&asked[0].body).contains("example.org/s7"));

    // `--yes` skips Review, which must show the clipboard first; other commands do not attach it.
    for args in [
        &["text", "--clipboard", "--yes", "send the draft"][..],
        &["--clipboard", "today"],
    ] {
        let out = env
            .cmd()
            .env("TASKVOICE_CLIPBOARD_COMMAND", &paste)
            .args(args)
            .output()
            .unwrap();
        let (stdout, stderr) = text(&out);
        assert_eq!(out.status.code(), Some(2), "{args:?}\n{stdout}\n{stderr}");
        assert!(stderr.contains("`--clipboard`"), "{stderr}");
    }

    // A clipboard that cannot be read, or holds no text, stops the capture before the model.
    let empty = env.clipboard_command(" \n\t");
    for (program, error) in [
        (None, "`false` could not read the clipboard"),
        (Some(&empty), "the clipboard holds no text"),
    ] {
        let mut cmd = env.cmd();
        if let Some(program) = program {
            cmd.env("TASKVOICE_CLIPBOARD_COMMAND", program);
        }
        let out = cmd
            .args(["text", "--clipboard", "--dry-run", "send the draft"])
            .output()
            .unwrap();
        let (stdout, stderr) = text(&out);
        assert_eq!(out.status.code(), Some(1), "{stdout}\n{stderr}");
        assert!(stderr.contains(error), "{stderr}");
    }
    assert_eq!(llm.received_requests().await.unwrap().len(), 1);
    assert_eq!(written(&env), before);
}

#[tokio::test]
async fn dry_run_provider_failures_exit_nonzero_without_writing_any_state_files() {
    if !task_installed() {
        return;
    }
    let asr = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500).set_body_string("asr broken"))
        .mount(&asr)
        .await;
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500).set_body_string("llm broken"))
        .mount(&llm)
        .await;
    let env = IsolatedEnv::new(&format!("{}/v1", asr.uri()), &format!("{}/v1", llm.uri()));
    let clip = env._tmp.path().join("clip.wav");
    fs::write(&clip, encode_mono_wav_i16(&[0.0; 1600], 16_000).unwrap()).unwrap();
    let before = written(&env);

    for args in [
        &["text", "--dry-run", "send the draft"][..],
        &["text", "--dry-run", "--json", "send the draft"],
        &["record", "--file", clip.to_str().unwrap(), "--dry-run"],
        &[
            "record",
            "--file",
            clip.to_str().unwrap(),
            "--dry-run",
            "--json",
        ],
    ] {
        let out = env.cmd().args(args).output().unwrap();
        let (stdout, stderr) = text(&out);
        assert_eq!(out.status.code(), Some(1), "{args:?}\n{stdout}\n{stderr}");
        assert!(
            !stderr.contains("asr broken") && !stderr.contains("llm broken"),
            "{stderr}"
        );
    }
    assert_eq!(written(&env), before);
    assert!(env.failed_captures().is_empty());
    assert!(!env.state_dir.join("perf.jsonl").exists());
}
