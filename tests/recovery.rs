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
    use taskvoice::audio::encode_mono_wav_i16;
    use taskvoice::toggle::{FailedCaptureMeta, save_failed_audio_with_meta};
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
    use taskvoice::capture_commit::{CaptureOrigin, commit_capture};
    use taskvoice::taskwarrior::{CommitOptions, StructuredItem, TaskwarriorClient};
    use taskvoice::toggle::{list_failed_captures, read_failed_items};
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
    };
    let items: Vec<StructuredItem> = serde_json::from_str(
        r#"[{"kind":"todo","description":"landed"},{"kind":"todo","description":"pending"}]"#,
    )
    .unwrap();
    let failure = commit_capture(
        &client,
        &env.state_dir,
        &items,
        &CommitOptions::default(),
        "text",
        &origin,
        Some("do not replay both"),
    )
    .unwrap_err();
    assert!(failure.uncertain, "{failure}");
    assert_eq!(env.export().len(), 1);
    let captures = list_failed_captures(&env.state_dir);
    assert_eq!(captures.len(), 1);
    assert_eq!(read_failed_items(captures[0].path()).unwrap(), items[1..]);
    let evidence = fs::read_dir(env.state_dir.join("failed"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|ext| ext == "uncertain"))
        .unwrap();
    assert_eq!(read_failed_items(&evidence).unwrap(), items[..1]);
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
    use taskvoice::toggle::{FailedCaptureMeta, save_failed_items_with_meta};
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
    use std::{
        os::unix::fs::PermissionsExt,
        process::Stdio,
        time::{Duration, Instant},
    };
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
    if [ "$arg" = add ]; then
        task "$@" || exit 1
        touch "$TASKVOICE_STATE_DIR/added"
        n=0
        while [ ! -f "$TASKVOICE_STATE_DIR/release" ] && [ "$n" -lt 100 ]; do
            n=$((n+1))
            sleep 0.05
        done
        exit 0
    fi
done
exec task "$@"
"#,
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
    let deadline = Instant::now() + Duration::from_secs(8);
    while !dir.join("added").exists() && Instant::now() < deadline {
        assert!(
            child.try_wait().unwrap().is_none(),
            "no write acknowledgement"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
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
