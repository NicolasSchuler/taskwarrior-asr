//! Reprocessing and mutation tests with disposable meeting state and local providers.
mod support;
use support::*;

use std::fs;
use std::process::Output;

use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn json_result(output: Output) -> Value {
    assert!(
        output.status.success(),
        "error: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn meeting_environment(llm: &MockServer) -> IsolatedEnv {
    let env = IsolatedEnv::new("http://127.0.0.1:9/v1", &format!("{}/v1", llm.uri()));
    fs::write(env.repo.join("notes.txt"), "Schedule the next meeting.").unwrap();
    env
}

async fn return_todo(llm: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"content": json!({
                "title": "Design discussion",
                "summary": "We will meet next week.",
                "items": [{"kind": "todo", "description": "Schedule the next meeting"}]
            }).to_string()}}]
        })))
        .mount(llm)
        .await;
}

#[tokio::test]
async fn global_meeting_stays_global_when_reprocessed_inside_a_repo() {
    if !task_installed() {
        return;
    }
    let llm = MockServer::start().await;
    return_todo(&llm).await;
    let env = meeting_environment(&llm);
    let first = json_result(
        env.cmd()
            .args([
                "meeting",
                "--transcript",
                "notes.txt",
                "--no-project",
                "--no-tasks",
                "--json",
            ])
            .output()
            .unwrap(),
    );
    assert!(first["meeting"]["project"].is_null());
    let reprocessed = json_result(
        env.cmd()
            .args(["meeting", "reprocess", "latest", "--all", "--yes", "--json"])
            .output()
            .unwrap(),
    );
    assert!(
        reprocessed["committed_batch"]["items"][0]["project"].is_null(),
        "{reprocessed}"
    );
    let tasks = env.export();
    assert_eq!(tasks.len(), 1);
    assert!(tasks[0]["project"].is_null(), "{tasks:?}");
    assert!(!env.repo.join(".taskvoice/TASKS.md").exists());
    let override_result = json_result(
        env.cmd()
            .args([
                "meeting",
                "reprocess",
                "latest",
                "--all",
                "-p",
                "other",
                "--yes",
                "--recommit",
                "--json",
            ])
            .output()
            .unwrap(),
    );
    assert_eq!(
        override_result["committed_batch"]["items"][0]["project"],
        "other"
    );
    let global_override = json_result(
        env.cmd()
            .args([
                "meeting",
                "reprocess",
                "latest",
                "--no-project",
                "--yes",
                "--recommit",
                "--json",
            ])
            .output()
            .unwrap(),
    );
    assert!(
        global_override["committed_batch"]["items"][0]["project"].is_null(),
        "{global_override}"
    );
}

#[tokio::test]
async fn a_failed_summary_is_never_logged_as_a_finding_or_allowed_to_block_recovery() {
    if !task_installed() {
        return;
    }
    let llm = MockServer::start().await;
    let env = meeting_environment(&llm);
    // An unmounted local endpoint returns HTTP 404. Unattended, a meeting without a summary
    // fails (decision D3) but keeps its session for `meeting reprocess`.
    let failed = env
        .cmd()
        .args([
            "meeting",
            "--transcript",
            "notes.txt",
            "--yes",
            "--log-summary",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    let first: Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert!(first["committed_batch"].is_null(), "{first}");
    assert_eq!(first["meeting"]["status"], "llm_fallback");
    assert_eq!(first["error"]["stage"], "llm", "{first}");
    assert_eq!(
        first["error"]["retry_command"],
        format!(
            "taskvoice meeting reprocess {}",
            first["meeting"]["id"].as_str().unwrap()
        ),
        "{first}"
    );
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("hint: check `llm.base_url`"),
        "{failed:?}"
    );
    assert!(env.export().is_empty());
    return_todo(&llm).await;
    let second = json_result(
        env.cmd()
            .args([
                "meeting",
                "reprocess",
                "latest",
                "--yes",
                "--log-summary",
                "--json",
            ])
            .output()
            .unwrap(),
    );
    assert_eq!(second["meeting"]["committed_task_count"], 2);
    assert_eq!(env.export().len(), 2);
}

#[cfg(unix)]
#[tokio::test]
async fn a_successful_write_that_cannot_be_read_back_still_prevents_automatic_recommit() {
    use std::os::unix::fs::PermissionsExt;
    let llm = MockServer::start().await;
    return_todo(&llm).await;
    let env = meeting_environment(&llm);
    let substitute = env.repo.join("task");
    fs::write(
        &substitute,
        r#"#!/bin/sh
for arg do
    case "$arg" in
      import) cat >/dev/null; echo import >> calls; exit 0 ;;
      export) echo '[]'; exit 0 ;;
    esac
done
exit 0
"#,
    )
    .unwrap();
    fs::set_permissions(&substitute, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", env.repo.display(), std::env::var("PATH").unwrap());
    let first = json_result(
        env.cmd()
            .env("PATH", &path)
            .args(["meeting", "--transcript", "notes.txt", "--yes", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(first["meeting"]["committed_task_count"], 1);
    assert!(first["committed_batch"]["items"][0].get("undo").is_none());
    assert_eq!(first["committed_batch"]["undo_available"], false);
    // Taskvoice chooses the UUID of an imported task, so it is known even
    // when Taskwarrior's answer names nothing and the read-back finds nothing.
    assert_eq!(
        first["meeting"]["committed_uuids"].as_array().map(Vec::len),
        Some(1),
        "{first}"
    );
    let second = json_result(
        env.cmd()
            .env("PATH", path)
            .args(["meeting", "reprocess", "latest", "--yes", "--json"])
            .output()
            .unwrap(),
    );
    assert!(second["committed_batch"].is_null(), "{second}");
    assert_eq!(
        fs::read_to_string(env.repo.join("calls")).unwrap(),
        "import\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_running_reprocess_excludes_a_second_write_and_deletion() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let llm = MockServer::start().await;
    return_todo(&llm).await;
    let env = meeting_environment(&llm);
    // Pause inside the external write so the other commands cannot win a timing race.
    let substitute = env.repo.join("task");
    fs::write(
        &substitute,
        r#"#!/bin/sh
for arg do
    case "$arg" in
      import)
        cat >/dev/null
        echo import >> calls
        i=0
        while [ ! -f release ] && [ "$i" -lt 200 ]; do
          sleep .05
          i=$((i + 1))
        done
        exit 0 ;;
      export) echo '[]'; exit 0 ;;
    esac
done
exit 0
"#,
    )
    .unwrap();
    fs::set_permissions(&substitute, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", env.repo.display(), std::env::var("PATH").unwrap());
    let run = |args: &[&str]| env.cmd().env("PATH", &path).args(args).output().unwrap();
    let initial = json_result(run(&[
        "meeting",
        "--transcript",
        "notes.txt",
        "--no-tasks",
        "--json",
    ]));
    let id = initial["meeting"]["id"].as_str().unwrap();
    let args = ["meeting", "reprocess", id, "--json", "--yes"];
    let owner = env
        .cmd()
        .env("PATH", &path)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    while !env.repo.join("calls").exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let during = taskvoice::testing::load_meeting_session(&env.state_dir, id).unwrap();
    let competing = run(&args);
    let deleting = run(&["meeting", "delete", id, "--yes", "--delete-markdown"]);
    fs::write(env.repo.join("release"), "").unwrap();
    let result = json_result(owner.wait_with_output().unwrap());
    assert!(
        during.progress.commit_pending,
        "write started without a durable marker"
    );
    for output in [competing, deleting] {
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("busy"), "{error}");
    }
    assert_eq!(result["meeting"]["committed_task_count"], 1);
    assert_eq!(result["meeting"]["progress"]["commit_pending"], false);
    assert_eq!(
        fs::read_to_string(env.repo.join("calls")).unwrap(),
        "import\n"
    );
    assert!(during.markdown_path.unwrap().is_file());
}

#[cfg(unix)]
#[tokio::test]
async fn a_workspace_failure_is_visible_without_exporting_task_stderr() {
    use std::os::unix::fs::PermissionsExt;
    let llm = MockServer::start().await;
    return_todo(&llm).await;
    let env = meeting_environment(&llm);
    let substitute = env.repo.join("task");
    fs::write(
        &substitute,
        "#!/bin/sh\necho 'sensitive stderr' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&substitute, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", env.repo.display(), std::env::var("PATH").unwrap());
    let capture = json_result(
        env.cmd()
            .env("PATH", path)
            .args([
                "meeting",
                "--transcript",
                "notes.txt",
                "--no-tasks",
                "--json",
            ])
            .output()
            .unwrap(),
    );
    let note = fs::read_to_string(capture["markdown_path"].as_str().unwrap()).unwrap();
    assert!(
        capture["meeting"]["warning"]
            .as_str()
            .unwrap()
            .contains("Taskwarrior")
    );
    assert!(note.contains("Taskwarrior workspace"));
    assert!(!note.contains("sensitive stderr"));
    assert!(!capture.to_string().contains("sensitive stderr"));
}

#[tokio::test]
async fn a_meeting_whose_note_cannot_be_written_keeps_its_summary_and_writes_no_task() {
    if !task_installed() {
        return;
    }
    let llm = MockServer::start().await;
    return_todo(&llm).await;
    let env = meeting_environment(&llm);
    // The note's directory would have to be inside a regular file.
    let out = env
        .cmd()
        .args([
            "meeting",
            "--transcript",
            "notes.txt",
            "--output",
            "notes.txt/meeting.md",
            "--yes",
            "--json",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("saved without updating its note. No tasks were written"),
        "{stderr}"
    );
    assert!(env.export().is_empty());
    // The session kept the summary and says why the note is missing; nothing is pending.
    let shown = json_result(
        env.cmd()
            .args(["meeting", "show", "latest", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(shown["title"], "Design discussion", "{shown}");
    assert!(
        shown["warning"]
            .as_str()
            .is_some_and(|w| w.contains("meeting note could not be updated")),
        "{shown}"
    );
    assert_eq!(shown["progress"]["commit_pending"], false, "{shown}");
}

/// `session.json` and `meta.json` exactly as taskvoice 0.1.1 wrote them for a transcript (paths
/// shortened), and a file meeting whose `meta.json` is gone.
const PLANNING_011: &str = r#"{"id":"20261222-165920-bdf6fa","created_at":"2026-12-22T16:59:20.937792Z","updated_at":"2026-12-22T16:59:21.120577Z","title":"Planning","project":"paper","attendees":["Ana","Ben"],"source":"transcript","status":"llm_fallback","progress":{"revision":2,"analysis":"fallback","commit_pending":false,"pending_retry":false,"note_repository":null,"explicit_note":false,"recording_warning":null},"bookmarks":[],"chunks":[],"transcript":"Ana: we keep chunks at two minutes.\nBen: I will send the draft.","analysis":{"title":"Planning","summary":"Raw transcript preserved (13 words); LLM summarization was unavailable.","key_decisions":[],"discussion_topics":[],"open_questions":[],"items":[]},"markdown_path":"/tmp/meetings/2026-12-22_planning.md","committed_task_count":0,"committed_uuids":[],"warning":null,"keep_audio":false,"source_cwd":"/tmp/paper","source_meetings_dir":"/tmp/meetings"}"#;
const PLANNING_META_011: &str = r#"{"id":"20261222-165920-bdf6fa","created_at":"2026-12-22T16:59:20.937792Z","title":"Planning","project":"paper","attendees":["Ana","Ben"],"duration_secs":null,"status":"llm_fallback","word_count":13,"decision_count":0,"extracted_item_count":0,"committed_task_count":0,"markdown_path":"/tmp/meetings/2026-12-22_planning.md"}"#;
const CALL_011: &str = r#"{"id":"20261222-165921-8fb7f7","created_at":"2026-12-22T16:59:21.230414Z","updated_at":"2026-12-22T16:59:22.092179Z","title":"Call","project":"paper","attendees":[],"duration_secs":300.0,"source":"file","status":"llm_fallback","progress":{"revision":7,"analysis":"fallback","commit_pending":false,"pending_retry":false,"note_repository":null,"explicit_note":false,"recording_warning":null},"bookmarks":[],"chunks":[{"index":0,"start_secs":0.0,"end_secs":128.9,"audio_filename":"chunk_0000.wav","status":"transcribed","transcript":"Words of chunk_0000.wav end."},{"index":1,"start_secs":128.9,"end_secs":300.0,"audio_filename":"chunk_0001.wav","status":"transcribed","transcript":"Words of chunk_0001.wav end."}],"transcript":"[00:00 \u2013 02:09] Words of chunk_0000.wav end.\n\n[02:09 \u2013 05:00] Words of chunk_0001.wav end.","analysis":{"title":"Call","summary":"Raw transcript preserved.","key_decisions":["Keep it"],"discussion_topics":[],"open_questions":[],"items":[]},"markdown_path":null,"committed_task_count":0,"committed_uuids":[],"warning":null,"keep_audio":true,"source_cwd":"/tmp/paper","source_meetings_dir":"/tmp/meetings"}"#;

#[test]
fn meetings_saved_by_0_1_1_list_and_show_and_a_damaged_one_is_named() {
    let env = IsolatedEnv::new("http://127.0.0.1:9/v1", "http://127.0.0.1:9/v1");
    let sessions = env.state_dir.join("meeting_sessions");
    let write = |id: &str, file: &str, text: &str| {
        fs::create_dir_all(sessions.join(id)).unwrap();
        fs::write(sessions.join(id).join(file), text).unwrap();
    };
    let (planning, call, damaged) = (
        "20261222-165920-bdf6fa",
        "20261222-165921-8fb7f7",
        "20261222-170000-0dead0",
    );
    write(planning, "session.json", PLANNING_011);
    write(planning, "meta.json", PLANNING_META_011);
    write(call, "session.json", CALL_011);
    write(
        damaged,
        "session.json",
        r#"{"id":"20261222-170000-0dead0","cre"#,
    );

    let out = env
        .cmd()
        .args(["meeting", "list", "--all", "--json"])
        .output()
        .unwrap();
    let err = stderr(&out);
    let listed = json_result(out);
    let rows = listed.as_array().unwrap();
    let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids, [call, planning], "{listed}");
    assert_eq!(rows[0]["word_count"], 14, "{listed}");
    assert_eq!(rows[0]["decision_count"], 1, "{listed}");
    assert_eq!(rows[0]["duration_secs"], 300.0, "{listed}");
    assert_eq!(rows[1]["word_count"], 13, "{listed}");
    assert_eq!(rows[1]["attendees"], json!(["Ana", "Ben"]), "{listed}");
    assert!(
        err.contains(&format!(
            "1 meeting could not be read (missing or damaged session.json) and is not listed: {damaged}"
        )),
        "{err}"
    );
    // A limit stops at the newest readable meetings and still names the damaged one.
    let out = env
        .cmd()
        .args(["meeting", "list", "--all", "--json", "-n", "1"])
        .output()
        .unwrap();
    let err = stderr(&out);
    assert_eq!(json_result(out)[0]["id"], call);
    assert!(err.contains(damaged), "{err}");

    for (id, title) in [(planning, "Planning"), (call, "Call")] {
        let out = env
            .cmd()
            .args(["meeting", "show", id, "--all"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        assert!(
            String::from_utf8_lossy(&out.stdout).contains(title),
            "{out:?}"
        );
    }
    let out = env
        .cmd()
        .args(["meeting", "show", "latest", "--all", "--json"])
        .output()
        .unwrap();
    assert_eq!(json_result(out)["id"], call);
    for target in [damaged, "20261222-1700"] {
        let out = env
            .cmd()
            .args(["meeting", "show", target, "--all"])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{target}");
        let err = stderr(&out);
        assert!(err.contains("could not be read"), "{target}: {err}");
        assert!(err.contains(damaged), "{target}: {err}");
    }
}
