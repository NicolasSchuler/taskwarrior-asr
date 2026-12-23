#![cfg(unix)]
mod support;

use std::fs;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use support::{IsolatedEnv, task_installed};

/// The harness never reads the developer's Git configuration: run the suite under a
/// deliberately broken signing setup (`GIT_CONFIG_GLOBAL`, `GIT_CONFIG_COUNT`) and it still passes.
#[test]
fn harness_git_commits_are_unsigned_with_the_test_identity() {
    let env = IsolatedEnv::new("unused", "unused");
    let log = support::git::command(&env.repo)
        .args(["log", "-1", "--format=%an <%ae> %G?"])
        .output()
        .unwrap();
    let (name, email) = support::git::TEST_IDENTITY;
    assert_eq!(
        String::from_utf8_lossy(&log.stdout).trim(),
        format!("{name} <{email}> N"),
        "{log:?}"
    );
    let sign = support::git::command(&env.repo)
        .args(["config", "--get", "commit.gpgsign"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&sign.stdout).trim(), "false");
    let origins = support::git::command(&env.repo)
        .args(["config", "--list", "--show-scope"])
        .output()
        .unwrap();
    let origins = String::from_utf8_lossy(&origins.stdout);
    assert!(
        origins
            .lines()
            .all(|line| line.starts_with("local") || line.starts_with("command")),
        "only repository and harness settings may apply: {origins}"
    );
}

#[test]
fn broken_receipt_pipe_does_not_repeat_a_successful_retry() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let queue = env.state_dir.join("failed");
    fs::create_dir_all(&queue).unwrap();
    // Legacy items file without metadata.
    let input = queue.join("sample.items.json");
    fs::write(
        &input,
        r#"{"items":[{"kind":"todo","description":"only once","tags":[]}]}"#,
    )
    .unwrap();
    let (reader, writer) = UnixStream::pair().unwrap();
    drop(reader);
    let out = env
        .cmd()
        .args(["retry", "--yes", "--json"])
        .stdout(OwnedFd::from(writer))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("Do not repeat"),
        "{out:?}"
    );
    assert!(
        fs::read_to_string(env.repo.join(".taskvoice/TASKS.md"))
            .unwrap()
            .contains("only once")
    );
    assert!(!input.exists());
    assert_eq!(env.export().len(), 1);
    let again = env
        .cmd()
        .args(["retry", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(again.status.success(), "{again:?}");
    let result: serde_json::Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(result, serde_json::json!({"retried":null}));
    assert_eq!(env.export().len(), 1);
}

#[test]
fn interrupted_retry_is_excluded_and_reported() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let queue = env.state_dir.join("failed");
    fs::create_dir_all(&queue).unwrap();
    let input = queue.join("sample.items.json.committing");
    fs::write(
        &input,
        r#"{"items":[{"kind":"todo","description":"possibly committed"}]}"#,
    )
    .unwrap();
    let out = env
        .cmd()
        .args(["retry", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("sample.items.json.committing"));
    assert!(input.exists());
    assert!(env.export().is_empty());
}

#[tokio::test]
async fn reasoning_without_an_answer_keeps_a_saved_question() {
    use serde_json::json;
    use taskvoice::testing::encode_mono_wav_i16;
    use taskvoice::testing::{FailedCaptureMeta, save_failed_audio_with_meta};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
    if !task_installed() {
        return;
    }
    let provider = MockServer::start().await;
    for (endpoint, body) in [
        (
            "/v1/audio/transcriptions",
            json!({"text":"Is the paper done?"}),
        ),
        (
            "/v1/chat/completions",
            json!({"choices":[{"message":{"content":"<think>private thoughts</think>","reasoning_content":"private thoughts"}}]}),
        ),
    ] {
        Mock::given(path(endpoint))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&provider)
            .await;
    }
    let url = format!("{}/v1", provider.uri());
    let env = IsolatedEnv::new(&url, &url);
    let meta = FailedCaptureMeta {
        project: Some("paper.ablation".into()),
        cwd: env.repo.clone(),
        stage: "ask_asr".into(),
        created_at: chrono::Utc::now(),
        instructions: None,
        meeting_id: None,
        source_annotation: None,
        clipboard: None,
        captured_at: None,
        kind: Default::default(),
    };
    let wav = encode_mono_wav_i16(&[0.1; 1600], 16_000).unwrap();
    let saved = save_failed_audio_with_meta(&env.state_dir, &wav, Some(&meta)).unwrap();
    let out = env.cmd().args(["retry", "--json"]).output().unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("private thoughts"));
    assert_eq!(fs::read(saved).unwrap(), wav);
    assert!(env.export().is_empty());
}

#[test]
fn damaged_saved_metadata_cannot_silently_change_capture_scope() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let queue = env.state_dir.join("failed");
    fs::create_dir_all(&queue).unwrap();
    let saved = queue.join("sample.items.json");
    fs::write(
        &saved,
        r#"{"items":[{"kind":"todo","description":"wrong project","tags":[]}]}"#,
    )
    .unwrap();
    fs::write(
        queue.join("sample.items.json.meta.json"),
        r#"{"private data""#,
    )
    .unwrap();
    let out = env
        .cmd()
        .args(["retry", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("metadata"), "{error}");
    assert!(!error.contains("private data"));
    assert!(saved.exists());
    assert!(env.export().is_empty());
}

#[test]
fn timed_out_task_write_only_queues_the_unattempted_suffix() {
    use std::{os::unix::fs::PermissionsExt, time::Duration};
    use taskvoice::testing::TaskwarriorClient;
    use taskvoice::testing::{CaptureOrigin, commit_capture};
    use taskvoice::testing::{CommitOptions, StructuredItem};
    use taskvoice::testing::{list_failed_captures, read_failed_items};
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let script = env._tmp.path().join("slow-task");
    fs::write(&script, "#!/bin/sh\ntask \"$@\" || exit 1\nexec sleep 12\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let mut client = TaskwarriorClient::with_isolated_store(script, &env.taskrc, &env.taskdata);
    client.timeout = Duration::from_secs(2);
    let origin = CaptureOrigin {
        project: None,
        cwd: env.repo.clone(),
        instructions: None,
        meeting_id: None,
        captured_at: chrono::Local::now().fixed_offset(),
    };
    let items: Vec<StructuredItem> = serde_json::from_str(
        r#"[{"kind":"todo","description":"landed"},{"kind":"todo","description":"pending"}]"#,
    )
    .unwrap();
    let failure = commit_capture(
        &client,
        &env.state_dir,
        &items,
        &CommitOptions {
            default_project: Some("paper".into()),
            ..CommitOptions::default()
        },
        "text",
        &origin,
        Some("do not replay both"),
    )
    .unwrap_err();
    assert!(failure.uncertain(), "{failure}");
    assert_eq!(env.export().len(), 1);
    let captures = list_failed_captures(&env.state_dir);
    assert_eq!(captures.len(), 1);
    assert_eq!(read_failed_items(captures[0].path()).unwrap(), items[1..]);
    let evidence = fs::read_dir(env.state_dir.join("failed"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|ext| ext == "uncertain"))
        .unwrap();
    // A person compares this file with Taskwarrior later, so it names the project.
    let mut landed = items[0].clone();
    landed.project = Some("paper".into());
    assert_eq!(read_failed_items(&evidence).unwrap(), [landed]);
    let out = env
        .cmd()
        .args(["retry", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains(".uncertain"));
    assert_eq!(env.export().len(), 2);
    assert!(list_failed_captures(&env.state_dir).is_empty());
    assert!(evidence.exists());
}

#[test]
fn an_orphaned_meeting_retry_can_be_dropped_but_cannot_write() {
    use taskvoice::testing::{FailedCaptureMeta, save_failed_items_with_meta};
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let meta = FailedCaptureMeta {
        project: Some("paper.ablation".into()),
        cwd: env.repo.clone(),
        stage: "commit_partial".into(),
        created_at: chrono::Utc::now(),
        instructions: None,
        meeting_id: Some("missing".into()),
        source_annotation: None,
        clipboard: None,
        captured_at: None,
        kind: Default::default(),
    };
    let item = serde_json::from_str(r#"{"kind":"todo","description":"orphan"}"#).unwrap();
    let path = save_failed_items_with_meta(&env.state_dir, &[item], Some(&meta)).unwrap();
    let out = env
        .cmd()
        .args(["retry", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(path.exists());
    assert!(env.export().is_empty());
    let out = env
        .cmd()
        .args(["retry", "--drop", "--json"])
        .arg(path.file_name().unwrap())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!path.exists());
    assert!(!env.state_dir.join("meeting_sessions/missing").exists());
}

#[test]
fn killing_retry_after_a_native_add_cannot_duplicate_it() {
    use std::{os::unix::fs::PermissionsExt, process::Stdio};
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let dir = &env.state_dir;
    let queue = dir.join("failed");
    fs::create_dir_all(&queue).unwrap();
    fs::write(
        queue.join("killed.items.json"),
        r#"{"items":[{"kind":"todo","description":"only once after a crash"}]}"#,
    )
    .unwrap();

    // The test only kills its own Taskvoice child, after the real task binary
    // has exited successfully and before the wrapper acknowledges the write.
    let script = dir.join("wait-for-receipt");
    fs::write(
        &script,
        r#"#!/bin/sh
for arg in "$@"; do
    if [ "$arg" = import ]; then
        task "$@" || exit 1
        touch "$TASKVOICE_STATE_DIR/added"
        n=0
        while [ ! -f "$TASKVOICE_STATE_DIR/release" ] && [ "$n" -lt 1200 ]; do
            n=$((n+1))
            sleep 0.05
        done
        exit 0
    fi
done
exec task "$@"
"#
        // taskvoice passes none of its own variables to `task`.
        .replace("$TASKVOICE_STATE_DIR", &dir.display().to_string()),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let mut child = env
        .cmd()
        .args(["retry", "--yes", "--json"])
        .env("TASKVOICE_TASK_BIN", &script)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    support::wait::wait_until("the native add", || {
        assert!(
            child.try_wait().unwrap().is_none(),
            "no write acknowledgement"
        );
        dir.join("added").exists()
    });
    child.kill().unwrap();
    child.wait().unwrap();
    fs::write(dir.join("release"), b"").unwrap();
    assert!(dir.join("added").exists());
    let out = env
        .cmd()
        .args(["retry", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("killed.items.json.committing"));
    assert_eq!(env.export().len(), 1);
}

// ---------------------------------------------------------------------------------------------
// A commit that fails partway prints what was saved, says what was not and where it went.
// ---------------------------------------------------------------------------------------------

const TWO_TODOS: &str = r#"{"items":[
    {"kind":"todo","description":"First committed task","tags":[]},
    {"kind":"todo","description":"Second remaining task","tags":[]}
]}"#;

async fn llm_replying(content: &str) -> wiremock::MockServer {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/chat/completions"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(support::chat_reply(content)),
        )
        .mount(&server)
        .await;
    server
}

fn descriptions(env: &IsolatedEnv) -> Vec<String> {
    let mut all: Vec<String> = env
        .export()
        .iter()
        .map(|t| t["description"].as_str().unwrap().to_string())
        .collect();
    all.sort();
    all
}

/// Taskwarrior refuses the second item and explains why on stdout only (as some of its own
/// refusals do): the receipt lists the first, the error gives Taskwarrior's words and the retry
/// path.
#[cfg(unix)]
#[tokio::test]
async fn partial_text_commit_prints_the_receipt_of_what_was_saved_then_the_error() {
    if !task_installed() {
        return;
    }
    let llm = llm_replying(TWO_TODOS).await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    let task = env.task_rejecting(
        "Second remaining task",
        "Task 2 'Second remaining task' is locked by policy.",
        support::RejectOn::Stdout,
    );
    let out = env
        .cmd()
        .env("TASKVOICE_TASK_BIN", &task)
        .args(["text", "first and second", "--yes"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stdout.contains("✓ #1"),
        "receipt for the saved item: {stdout}"
    );
    assert!(stdout.contains("First committed task"), "{stdout}");
    assert!(!stdout.contains("Second remaining task"), "{stdout}");
    assert!(
        stderr.contains("Task 2 'Second remaining task' is locked by policy."),
        "Taskwarrior's reason must be shown: {stderr}"
    );
    let saved = env.failed_captures();
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert!(stderr.contains(&saved[0].display().to_string()), "{stderr}");
    assert!(stderr.contains("taskvoice retry"), "{stderr}");
    assert_eq!(descriptions(&env), ["First committed task"]);
}

fn assert_failure_document(
    doc: &serde_json::Value,
    saved: &str,
    not_saved: &str,
    reason: &str,
    env: &IsolatedEnv,
) -> std::path::PathBuf {
    assert_eq!(doc["items"].as_array().unwrap().len(), 1, "{doc}");
    assert_eq!(doc["items"][0]["description"], saved, "{doc}");
    assert!(doc["batch_id"].is_string(), "{doc}");
    let error = &doc["error"];
    assert_eq!(error["stage"], "commit_partial", "{doc}");
    assert!(error["reason"].as_str().unwrap().contains(reason), "{doc}");
    assert_eq!(error["not_committed"].as_array().unwrap().len(), 1, "{doc}");
    assert_eq!(error["not_committed"][0]["description"], not_saved, "{doc}");
    assert_eq!(error["uncertain"], serde_json::json!([]), "{doc}");
    let path = std::path::PathBuf::from(error["saved_for_retry"].as_str().unwrap());
    assert!(path.exists(), "{doc}");
    assert_eq!(env.failed_captures(), std::slice::from_ref(&path));
    let name = path.file_name().unwrap().to_str().unwrap();
    assert_eq!(
        error["retry_command"],
        format!("taskvoice retry {name}"),
        "{doc}"
    );
    path
}

#[cfg(unix)]
#[tokio::test]
async fn partial_text_commit_with_json_prints_one_document_and_exits_non_zero() {
    if !task_installed() {
        return;
    }
    let llm = llm_replying(TWO_TODOS).await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    let task = env.task_rejecting(
        "Second remaining task",
        "simulated rejection",
        support::RejectOn::Stderr,
    );
    let out = env
        .cmd()
        .env("TASKVOICE_TASK_BIN", &task)
        .args(["text", "first and second", "--yes", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let doc: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("stdout is exactly one JSON document");
    assert_failure_document(
        &doc,
        "First committed task",
        "Second remaining task",
        "simulated rejection",
        &env,
    );
    // The saved part can be undone like any receipt.
    assert_eq!(doc["undo_available"], true, "{doc}");
}

#[cfg(unix)]
#[tokio::test]
async fn partial_file_capture_with_json_prints_one_document() {
    if !task_installed() {
        return;
    }
    let llm = llm_replying(TWO_TODOS).await;
    let asr = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/audio/transcriptions"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"text": "first and second"})),
        )
        .mount(&asr)
        .await;
    let env = IsolatedEnv::new(&format!("{}/v1", asr.uri()), &format!("{}/v1", llm.uri()));
    let wav = env.repo.join("memo.wav");
    fs::write(
        &wav,
        taskvoice::testing::encode_mono_wav_i16(&[0.2_f32; 16_000], 16_000).unwrap(),
    )
    .unwrap();
    let task = env.task_rejecting(
        "Second remaining task",
        "simulated rejection",
        support::RejectOn::Stderr,
    );
    let out = env
        .cmd()
        .env("TASKVOICE_TASK_BIN", &task)
        .args(["--file", wav.to_str().unwrap(), "--yes", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_failure_document(
        &doc,
        "First committed task",
        "Second remaining task",
        "simulated rejection",
        &env,
    );
}

#[cfg(unix)]
#[test]
fn partial_retry_with_json_prints_one_document_and_queues_only_the_rest() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let queue = env.state_dir.join("failed");
    fs::create_dir_all(&queue).unwrap();
    let original = queue.join("20261221-101500-000-abcdef.items.json");
    fs::write(&original, TWO_TODOS).unwrap();
    let task = env.task_rejecting(
        "Second remaining task",
        "simulated rejection",
        support::RejectOn::Stderr,
    );
    let out = env
        .cmd()
        .env("TASKVOICE_TASK_BIN", &task)
        .args(["retry", "--yes", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let saved = assert_failure_document(
        &doc,
        "First committed task",
        "Second remaining task",
        "simulated rejection",
        &env,
    );
    assert!(!original.exists());
    assert_ne!(saved, original);
}

#[cfg(unix)]
#[tokio::test]
async fn partial_meeting_commit_with_json_prints_the_meeting_and_the_failure() {
    if !task_installed() {
        return;
    }
    let analysis = serde_json::json!({
        "title": "Kernel Sync",
        "summary": "Planned the kernel benchmarks.",
        "items": [
            {"kind": "todo", "description": "First committed task"},
            {"kind": "todo", "description": "Second remaining task"}
        ]
    });
    let llm = llm_replying(&analysis.to_string()).await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    let transcript = env.repo.join("sync.txt");
    fs::write(&transcript, "We will do the first and the second thing.").unwrap();
    let task = env.task_rejecting(
        "Second remaining task",
        "simulated rejection",
        support::RejectOn::Stderr,
    );
    let out = env
        .cmd()
        .env("TASKVOICE_TASK_BIN", &task)
        .args(["meeting", "--transcript", transcript.to_str().unwrap()])
        .args(["--yes", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["meeting"]["title"], "Kernel Sync", "{doc}");
    assert!(doc["markdown_path"].is_string(), "{doc}");
    assert_failure_document(
        &doc["committed_batch"]
            .as_object()
            .map(|batch| {
                let mut merged = serde_json::Value::Object(batch.clone());
                merged["error"] = doc["error"].clone();
                merged
            })
            .expect("committed_batch holds the saved part"),
        "First committed task",
        "Second remaining task",
        "simulated rejection",
        &env,
    );
}

// ---------------------------------------------------------------------------------------------
// An unattended capture never turns raw words into a task with exit 0
// when the model cannot structure them.
// ---------------------------------------------------------------------------------------------

/// The single saved capture, its text and its metadata.
fn only_saved_transcript(env: &IsolatedEnv) -> (std::path::PathBuf, String, serde_json::Value) {
    let saved = env.failed_captures();
    assert_eq!(saved.len(), 1, "{saved:?}");
    let path = saved[0].clone();
    assert!(path.to_string_lossy().ends_with(".txt"), "{path:?}");
    let text = fs::read_to_string(&path).unwrap();
    let meta = env.failed_meta(&path);
    (path, text, meta)
}

#[test]
fn yes_text_with_an_unreachable_model_keeps_the_words_for_retry_and_fails() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let out = env
        .cmd()
        .args(["text", "Email reviewers by Friday", "--yes"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(out.stdout.is_empty(), "{out:?}");
    assert!(env.export().is_empty(), "nothing may be committed");
    let (path, text, meta) = only_saved_transcript(&env);
    assert_eq!(text, "Email reviewers by Friday");
    assert_eq!(meta["stage"], "llm");
    assert_eq!(meta["project"], "paper.ablation");
    assert!(stderr.contains(&path.display().to_string()), "{stderr}");
    assert!(stderr.contains("taskvoice retry"), "{stderr}");
    assert!(stderr.contains("--allow-fallback"), "{stderr}");
    assert!(
        stderr.contains("hint: Start the language model on this computer."),
        "the connection hint must stay: {stderr}"
    );
}

#[test]
fn yes_json_with_an_unreachable_model_prints_a_failure_document() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let out = env
        .cmd()
        .args(["text", "Email reviewers by Friday", "--yes", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["items"], serde_json::json!([]), "{doc}");
    assert!(doc["batch_id"].is_null(), "{doc}");
    assert_eq!(doc["error"]["stage"], "llm", "{doc}");
    assert!(
        doc["error"]["reason"]
            .as_str()
            .unwrap()
            .contains("could not connect"),
        "{doc}"
    );
    let (path, _, _) = only_saved_transcript(&env);
    assert_eq!(doc["error"]["saved_for_retry"], path.to_str().unwrap());
    assert!(env.export().is_empty());
}

#[tokio::test]
async fn yes_text_with_a_rejected_key_or_unusable_output_keeps_the_words_and_says_why() {
    if !task_installed() {
        return;
    }
    // 401: the API key hint.
    let rejecting = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(401))
        .mount(&rejecting)
        .await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", rejecting.uri()),
    );
    let out = env
        .cmd()
        .args(["text", "Email reviewers by Friday", "--yes"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("hint: Check the API key"), "{stderr}");
    assert!(env.export().is_empty());
    assert_eq!(only_saved_transcript(&env).2["stage"], "llm");

    // The model answers, but its output is still unusable after the repair request.
    let babbling = llm_replying("I would be happy to help with that!").await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", babbling.uri()),
    );
    let out = env
        .cmd()
        .args(["text", "Email reviewers by Friday", "--yes"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("could not be used"), "{stderr}");
    assert!(stderr.contains("taskvoice retry"), "{stderr}");
    assert_eq!(babbling.received_requests().await.unwrap().len(), 2);
    assert!(env.export().is_empty());
    assert_eq!(only_saved_transcript(&env).2["stage"], "llm");
}

#[test]
fn allow_fallback_keeps_the_old_raw_text_task() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let out = env
        .cmd()
        .args(["text", "Email reviewers by Friday", "--yes", "--json"])
        .arg("--allow-fallback")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["items"][0]["description"], "Email reviewers by Friday");
    assert!(
        doc["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("could not connect")),
        "{doc}"
    );
    assert_eq!(env.export().len(), 1);
    assert!(env.failed_captures().is_empty());

    // Plain output: the receipt badge says the words were saved as they were.
    let out = env
        .cmd()
        .args(["text", "Book the train", "--yes", "--allow-fallback"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("saved word for word"), "{stdout}");
    assert!(!stdout.contains("fallback"), "{stdout}");
}

#[test]
fn allow_fallback_is_refused_where_no_model_structures_anything() {
    let env = IsolatedEnv::new("unused", "unused");
    let out = env
        .cmd()
        .args(["add", "Book the train", "--allow-fallback"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("`--allow-fallback` has no effect on `add`"),
        "{out:?}"
    );
}

#[tokio::test]
async fn yes_file_capture_with_an_unreachable_model_keeps_the_transcript() {
    if !task_installed() {
        return;
    }
    let asr = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/audio/transcriptions"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"text": "Email reviewers by Friday"})),
        )
        .mount(&asr)
        .await;
    let env = IsolatedEnv::new(
        &format!("{}/v1", asr.uri()),
        &support::net::unreachable_url(),
    );
    let wav = env.repo.join("memo.wav");
    fs::write(
        &wav,
        taskvoice::testing::encode_mono_wav_i16(&[0.2_f32; 16_000], 16_000).unwrap(),
    )
    .unwrap();
    let out = env
        .cmd()
        .args(["--file", wav.to_str().unwrap(), "--yes"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(env.export().is_empty());
    let (_, text, meta) = only_saved_transcript(&env);
    assert_eq!(text, "Email reviewers by Friday");
    assert_eq!(meta["stage"], "llm");
    // P4a: a retry resolves "by Friday" from when the file was captured.
    assert!(meta["captured_at"].is_string(), "{meta}");
    assert!(wav.exists(), "the user's own file is untouched");
}

#[tokio::test]
async fn retrying_with_the_model_still_down_keeps_the_capture_then_succeeds_later() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let first = env
        .cmd()
        .args(["text", "Email reviewers by Friday", "--yes"])
        .output()
        .unwrap();
    assert_eq!(first.status.code(), Some(1), "{first:?}");
    let (saved, _, _) = only_saved_transcript(&env);

    let again = env.cmd().args(["retry", "--yes"]).output().unwrap();
    assert_eq!(again.status.code(), Some(1), "{again:?}");
    assert_eq!(env.failed_captures(), std::slice::from_ref(&saved));
    assert!(env.export().is_empty());

    // Once the model answers, `retry` commits the structured item and empties the queue.
    let llm = llm_replying(
        r#"{"items":[{"kind":"todo","description":"Email the reviewers","due":"2026-12-25"}]}"#,
    )
    .await;
    let out = env
        .cmd()
        .env("TASKVOICE_LLM_BASE_URL", format!("{}/v1", llm.uri()))
        .args(["retry", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(env.failed_captures().is_empty());
    assert_eq!(descriptions(&env), ["Email the reviewers"]);
}

#[test]
fn yes_meeting_with_an_unreachable_model_saves_the_notes_and_fails() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let transcript = env.repo.join("sync.txt");
    fs::write(&transcript, "We agreed to benchmark the kernel by Friday.").unwrap();
    let out = env
        .cmd()
        .args(["meeting", "--transcript", transcript.to_str().unwrap()])
        .args(["--yes"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("taskvoice meeting reprocess"), "{stderr}");
    assert!(
        stderr.contains("hint: Start the language model on this computer."),
        "{stderr}"
    );
    assert!(env.export().is_empty());
    let list = env
        .cmd()
        .args(["meeting", "list", "--json"])
        .output()
        .unwrap();
    let meetings: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(meetings.as_array().unwrap().len(), 1, "the session is kept");

    let out = env
        .cmd()
        .args(["meeting", "--transcript", transcript.to_str().unwrap()])
        .args(["--yes", "--allow-fallback"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

// ---------------------------------------------------------------------------------------------
// P4a: relative dates in a retried capture are resolved from when it was captured.
// ---------------------------------------------------------------------------------------------

/// Save `words` as `failed/<name>` with this raw `.meta.json` (`None`: no sidecar, as very old
/// captures have).
fn save_raw_capture(
    env: &IsolatedEnv,
    name: &str,
    words: &str,
    meta: Option<serde_json::Value>,
) -> std::path::PathBuf {
    let dir = env.state_dir.join("failed");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, words).unwrap();
    if let Some(meta) = meta {
        fs::write(
            dir.join(format!("{name}.meta.json")),
            serde_json::to_vec_pretty(&meta).unwrap(),
        )
        .unwrap();
    }
    path
}

/// The workspace JSON in the user message of every structuring request `llm` received.
async fn prompted_workspaces(llm: &wiremock::MockServer) -> Vec<serde_json::Value> {
    llm.received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let user = body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["role"] == "user")
                .unwrap()["content"]
                .as_str()
                .unwrap()
                .to_string();
            let json = user
                .strip_prefix("Workspace data (JSON):\n")
                .unwrap()
                .split('\n')
                .next()
                .unwrap();
            serde_json::from_str(json).unwrap()
        })
        .collect()
}

fn assert_clock(workspace: &serde_json::Value, today: &str, weekday: &str, local_time: &str) {
    assert_eq!(workspace["today"], today, "{workspace}");
    assert_eq!(workspace["weekday"], weekday, "{workspace}");
    assert_eq!(workspace["local_time"], local_time, "{workspace}");
    let first_day = workspace["calendar_14d"][0].as_str().unwrap();
    assert!(first_day.ends_with(today), "{workspace}");
}

fn meta_json(env: &IsolatedEnv, created_at: &str, captured_at: Option<&str>) -> serde_json::Value {
    let mut meta = serde_json::json!({
        "project": "paper.ablation",
        "cwd": env.repo,
        "stage": "commit",
        "created_at": created_at,
    });
    if let Some(captured_at) = captured_at {
        meta["captured_at"] = serde_json::json!(captured_at);
    }
    meta
}

/// Captured late on the Saturday before Europe's switch to summer time and retried days later:
/// "tomorrow" is that Sunday, and its default due time is in summer time.
#[tokio::test]
async fn retry_resolves_relative_dates_from_the_capture_time_across_a_dst_change() {
    if !task_installed() {
        return;
    }
    let llm = llm_replying(
        r#"{"items":[{"kind":"todo","description":"Submit the camera-ready","due":"2026-03-29"}]}"#,
    )
    .await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    let saved = save_raw_capture(
        &env,
        "20260330-100000-000-a1b2c3.txt",
        "Submit the camera-ready tomorrow",
        Some(meta_json(
            &env,
            "2026-03-30T10:00:00Z",
            Some("2026-03-28T23:30:00+01:00"),
        )),
    );
    let out = env
        .cmd()
        .env("TZ", "Europe/Berlin")
        .args(["retry", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!saved.exists());
    let workspaces = prompted_workspaces(&llm).await;
    assert_clock(&workspaces[0], "2026-03-28", "Saturday", "23:30");
    let tasks = env.export();
    assert_eq!(tasks.len(), 1);
    // 23:59:59 on Sunday in summer time (UTC+2).
    assert_eq!(tasks[0]["due"], "20260329T215959Z", "{tasks:?}");
}

/// Retried after travelling: the date the speaker saw when the capture was made, not the
/// date of that instant where the retry runs, and not the retry's own date.
#[tokio::test]
async fn retry_keeps_the_speakers_date_after_a_time_zone_change() {
    if !task_installed() {
        return;
    }
    let llm = llm_replying(TWO_TODOS).await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    save_raw_capture(
        &env,
        "20261102-233000-000-a1b2c3.txt",
        "First and second",
        Some(meta_json(
            &env,
            "2026-11-02T23:30:00Z",
            Some("2026-11-03T00:30:00+01:00"),
        )),
    );
    let out = env
        .cmd()
        .env("TZ", "America/New_York")
        .args(["retry", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_clock(
        &prompted_workspaces(&llm).await[0],
        "2026-11-03",
        "Tuesday",
        "00:30",
    );

    // A wall-clock time that does not exist where the retry runs (skipped by the switch to
    // summer time) falls back to the same instant.
    save_raw_capture(
        &env,
        "20260329-023000-000-d4e5f6.txt",
        "First and second",
        Some(meta_json(
            &env,
            "2026-03-29T02:30:00Z",
            Some("2026-03-29T02:30:00+00:00"),
        )),
    );
    let out = env
        .cmd()
        .env("TZ", "Europe/Berlin")
        .args(["retry", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_clock(
        &prompted_workspaces(&llm).await[1],
        "2026-03-29",
        "Sunday",
        "04:30",
    );
}

/// Captures saved by earlier versions have no capture time: `created_at` from the metadata,
/// then the time stamp in the file name, then the file's modification time.
#[tokio::test]
async fn retry_of_an_older_capture_falls_back_to_metadata_then_file_name_then_file_time() {
    if !task_installed() {
        return;
    }
    let llm = llm_replying(TWO_TODOS).await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    save_raw_capture(
        &env,
        "20261221-120000-000-a1b2c3.txt",
        "First and second",
        Some(meta_json(&env, "2026-12-20T09:15:00Z", None)),
    );
    save_raw_capture(
        &env,
        "20261219-081500-000-d4e5f6.txt",
        "First and second",
        None,
    );
    let odd = save_raw_capture(&env, "legacy.txt", "First and second", None);
    let mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_797_577_200); // 2026-12-18T07:00:00Z
    fs::File::options()
        .write(true)
        .open(&odd)
        .unwrap()
        .set_modified(mtime)
        .unwrap();

    for name in ["20261221-120000", "20261219-081500", "legacy.txt"] {
        let out = env
            .cmd()
            .env("TZ", "UTC")
            .args(["retry", name, "--yes", "--json"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{name}: {out:?}");
    }
    let workspaces = prompted_workspaces(&llm).await;
    assert_clock(&workspaces[0], "2026-12-20", "Sunday", "09:15");
    assert_clock(&workspaces[1], "2026-12-19", "Saturday", "08:15");
    assert_clock(&workspaces[2], "2026-12-18", "Friday", "07:00");
}

/// New captures save their capture time, and a capture saved again after a failed retry keeps
/// the original one.
#[cfg(unix)]
#[tokio::test]
async fn a_capture_keeps_its_capture_time_when_saved_again() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let before = chrono::Utc::now();
    let out = env
        .cmd()
        .args(["text", "Email reviewers by Friday", "--yes"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let (path, _, meta) = only_saved_transcript(&env);
    let captured = chrono::DateTime::parse_from_rfc3339(meta["captured_at"].as_str().unwrap())
        .unwrap_or_else(|err| panic!("{err}: {meta}"));
    assert!(captured >= before - chrono::Duration::seconds(1), "{meta}");
    assert!(captured <= chrono::Utc::now(), "{meta}");
    fs::remove_file(&path).unwrap();
    fs::remove_file(format!("{}.meta.json", path.display())).unwrap();

    let llm = llm_replying(TWO_TODOS).await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    save_raw_capture(
        &env,
        "20261102-233000-000-a1b2c3.txt",
        "First and second",
        Some(meta_json(
            &env,
            "2026-11-02T23:30:00Z",
            Some("2026-11-03T00:30:00+01:00"),
        )),
    );
    let task = env.task_rejecting(
        "Second remaining task",
        "simulated rejection",
        support::RejectOn::Stderr,
    );
    let out = env
        .cmd()
        .env("TASKVOICE_TASK_BIN", &task)
        .args(["retry", "--yes", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let saved = env.failed_captures();
    assert_eq!(saved.len(), 1, "{saved:?}");
    let meta = env.failed_meta(&saved[0]);
    assert_eq!(meta["stage"], "commit_partial", "{meta}");
    assert_eq!(meta["captured_at"], "2026-11-03T00:30:00+01:00", "{meta}");
}

/// `--yes` saves what is usable and names what is not. Nothing usable is a failure that says why
/// and keeps the words.
#[tokio::test]
async fn yes_text_saves_the_usable_items_and_names_the_rest() {
    if !task_installed() {
        return;
    }
    let llm = llm_replying(
        r#"{"items":[
            {"kind":"todo","description":"Book the room"},
            {"kind":"done","target":"99","description":"close the ticket"}
        ]}"#,
    )
    .await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    let run = |args: &[&str]| {
        let out = env
            .cmd()
            .args(["text", "words", "--yes"])
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        (out, stderr)
    };
    let (out, stderr) = run(&[]);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("Left out: “close the ticket”: no open task matches."),
        "{stderr}"
    );
    assert_eq!(descriptions(&env), ["Book the room"]);
    let (out, _) = run(&["--json"]);
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        doc["warnings"].to_string().contains("no open task matches"),
        "{doc}"
    );

    let deleting = llm_replying(
        r#"{"items":[{"kind":"delete","target":null,"description":"delete the room task"}]}"#,
    )
    .await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", deleting.uri()),
    );
    let out = env
        .cmd()
        .args(["text", "delete the room task", "--yes"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let stderr = stderr.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        stderr.contains("taskvoice does not delete by voice. Press x in `taskvoice today`."),
        "{stderr}"
    );
    assert!(env.export().is_empty());
    assert_eq!(only_saved_transcript(&env).1, "delete the room task");
}
