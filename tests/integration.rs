//! End-to-end tests of the `taskvoice` binary against a real `task` binary and wiremock ASR/LLM
//! servers.
//!
//! Every test runs in an [`IsolatedEnv`]: a temporary directory holding a Git repository with a
//! `.taskvoice.toml`, a config file, a state directory and a Taskwarrior `taskrc`/data directory,
//! selected through `TASKVOICE_CONFIG`, `TASKVOICE_STATE_DIR`, `TASKRC` and `TASKDATA` with every
//! inherited `TASKVOICE_*` variable removed. No test may touch the user's real Taskwarrior data or
//! taskvoice state, or open the microphone. Tests that need Taskwarrior are skipped when `task` is
//! not installed, except under `CI`, where they fail instead.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use chrono::Utc;
use serde_json::{Value, json};
mod support;
use support::{IsolatedEnv, task_installed};
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

use taskvoice::testing::encode_mono_wav_i16;
use taskvoice::testing::{FailedCaptureMeta, meta_path_for, save_failed_audio_with_meta};

struct BodyBytesContains(Vec<u8>);

impl Match for BodyBytesContains {
    fn matches(&self, request: &Request) -> bool {
        if self.0.is_empty() {
            return true;
        }
        request
            .body
            .windows(self.0.len())
            .any(|window| window == self.0.as_slice())
    }
}

fn write_test_wav(dir: &Path) -> PathBuf {
    let samples = vec![0.0_f32; 1600];
    let wav = encode_mono_wav_i16(&samples, 16_000).unwrap();
    let wav_path = dir.join("clip.wav");
    fs::write(&wav_path, wav).unwrap();
    wav_path
}

#[tokio::test]
async fn end_to_end_file_capture_context_findings_ask_and_undo() {
    if !task_installed() {
        return;
    }

    let asr_server = MockServer::start().await;
    let llm_server = MockServer::start().await;

    // 1. Mock ASR verifying domain vocabulary injection into binary multipart WAV request.
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .and(BodyBytesContains(
            b"Domain vocabulary: Taskwarrior, RoPE, FlashAttention-3".to_vec(),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "text": "Benchmark FlashAttention-3 with RoPE by Friday and note that cosine warmup already worked at lr 1e-3"
        })))
        .mount(&asr_server)
        .await;

    // 2. Mock LLM structuring verifying glossary + repo context injection and mixed todo + finding split.
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("FlashAttention-3"))
        .and(body_string_contains("paper.ablation"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "message": {
                    "content": r#"{"items":[
                        {"kind":"todo","description":"Benchmark FlashAttention-3 with RoPE","project":null,"due":"2026-12-11","priority":"H","tags":["perf"]},
                        {"kind":"finding","description":"Cosine warmup already worked at lr=1e-3","project":null,"due":null,"priority":null,"tags":["opt"]}
                    ]}"#
                }
            }],
            "usage": {"prompt_tokens": 310, "completion_tokens": 68}
        })))
        .up_to_n_times(1)
        .mount(&llm_server)
        .await;

    // 3. Mock LLM conversational Q&A (`taskvoice ask`).
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("Have I already tested cosine warmup"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "message": {
                    "content": "Yes — you logged a finding that **cosine warmup already worked at lr=1e-3** in `paper.ablation`, and `#1` tracks benchmarking FlashAttention-3 with RoPE."
                }
            }],
            "usage": {"prompt_tokens": 210, "completion_tokens": 42}
        })))
        .mount(&llm_server)
        .await;

    let env = IsolatedEnv::new(
        &format!("{}/v1", asr_server.uri()),
        &format!("{}/v1", llm_server.uri()),
    );
    let wav_path = write_test_wav(&env.repo);

    // Run `taskvoice --file clip.wav --yes --json`
    let out = env
        .cmd()
        .args(["--file", wav_path.to_str().unwrap(), "--yes", "--json"])
        .output()
        .expect("run taskvoice --file");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let batch: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(batch["items"].as_array().unwrap().len(), 2);
    assert_eq!(batch["items"][0]["id"], 1);
    assert_eq!(batch["items"][0]["due"], "2026-12-11T23:59:59");
    assert_eq!(
        batch["items"][0]["annotation"],
        "transcript: Benchmark FlashAttention-3 with RoPE by Friday and note that cosine warmup already worked at lr 1e-3"
    );
    assert_eq!(
        batch["items"][1]["annotation"],
        "transcript: Benchmark FlashAttention-3 with RoPE by Friday and note that cosine warmup already worked at lr 1e-3"
    );

    // Verify atomic sync_markdown mirror was written and preserves raw transcript notes.
    let mirror = fs::read_to_string(env.repo.join(".taskvoice/TASKS.md")).unwrap();
    assert!(mirror.contains("# taskvoice context (paper.ablation)"));
    assert!(mirror.contains("Benchmark FlashAttention-3 with RoPE"));
    assert!(mirror.contains("Cosine warmup already worked at lr=1e-3"));
    assert!(mirror.contains("transcript: Benchmark FlashAttention-3 with RoPE by Friday"));

    // Run `taskvoice context --format md` and confirm ANSI-free Markdown output.
    let ctx_out = env
        .cmd()
        .args(["context", "--format", "md"])
        .output()
        .unwrap();
    assert!(ctx_out.status.success());
    let ctx_md = String::from_utf8(ctx_out.stdout).unwrap();
    assert!(!ctx_md.contains('\x1b'));
    assert!(ctx_md.contains("Benchmark FlashAttention-3 with RoPE"));

    // Run `taskvoice notes` (alias for `findings`) with `--json`.
    let notes_out = env.cmd().args(["notes", "--json"]).output().unwrap();
    assert!(notes_out.status.success());
    let notes_json: Value = serde_json::from_slice(&notes_out.stdout).unwrap();
    assert_eq!(notes_json.as_array().unwrap().len(), 1);
    assert_eq!(
        notes_json[0]["description"],
        "Cosine warmup already worked at lr=1e-3"
    );

    // Run `taskvoice ask`
    let ask_out = env
        .cmd()
        .args(["ask", "Have I already tested cosine warmup?", "--json"])
        .output()
        .unwrap();
    assert!(ask_out.status.success());
    let ask_json: Value = serde_json::from_slice(&ask_out.stdout).unwrap();
    assert!(
        ask_json["answer_markdown"]
            .as_str()
            .unwrap()
            .contains("cosine warmup already worked")
    );

    // Run `taskvoice undo --dry-run --json` first and verify nothing was mutated yet.
    let dry_out = env
        .cmd()
        .args(["undo", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(dry_out.status.success());
    let dry_json: Value = serde_json::from_slice(&dry_out.stdout).unwrap();
    assert_eq!(dry_json["dry_run"], true);
    assert_eq!(dry_json["batch"]["source"], "voice");
    assert_eq!(dry_json["batch"]["items"].as_array().unwrap().len(), 2);

    // Run `taskvoice undo --json` and verify both todo & finding were rolled back AND mirror refreshed.
    let undo_out = env.cmd().args(["undo", "--json"]).output().unwrap();
    assert!(undo_out.status.success());
    let mirror_after = fs::read_to_string(env.repo.join(".taskvoice/TASKS.md")).unwrap();
    assert!(mirror_after.contains("_No open tasks._"));
    assert!(!mirror_after.contains("Cosine warmup already worked"));
}

#[test]
fn researcher_cli_workflows_add_note_done_today_status_digest_and_findings() {
    if !task_installed() {
        return;
    }

    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );

    // 1. Zero-LLM direct `add` with relative due date, priority, and tag.
    let add_out = env
        .cmd()
        .args([
            "add",
            "Benchmark FlashAttention-3 kernels",
            "--due",
            "+2d",
            "--priority",
            "H",
            "-t",
            "perf",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        add_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&add_out.stderr)
    );
    let add_json: Value = serde_json::from_slice(&add_out.stdout).unwrap();
    assert_eq!(add_json["source"], "add");
    assert_eq!(add_json["items"][0]["id"], 1);

    // 2. Zero-LLM direct `note` auto-attaches `git: <branch>@<sha>`.
    let note_out = env
        .cmd()
        .args([
            "note",
            "AdamW lr=1e-2 diverged on fp16",
            "-t",
            "opt",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        note_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&note_out.stderr)
    );

    // 3. `findings <query> --tag <tag> -v` filters and shows git provenance annotation.
    let find_out = env
        .cmd()
        .args(["findings", "diverged", "--tag", "opt", "-v"])
        .output()
        .unwrap();
    assert!(find_out.status.success());
    let find_txt = String::from_utf8(find_out.stdout).unwrap();
    assert!(find_txt.contains("AdamW lr=1e-2 diverged on fp16"));
    assert!(
        find_txt.contains("git: "),
        "expected git provenance in: {find_txt}"
    );

    // 4. `today --json` lists the ready open task.
    let today_out = env.cmd().args(["today", "--json"]).output().unwrap();
    assert!(today_out.status.success());
    let today_json: Value = serde_json::from_slice(&today_out.stdout).unwrap();
    assert_eq!(today_json["ready"].as_array().unwrap().len(), 1);
    assert_eq!(today_json["ready"][0]["id"], 1);

    // 5. `status --oneline --cooldown 60m` prints once and suppresses immediate repeat.
    let status1 = env
        .cmd()
        .args(["status", "--oneline", "--cooldown", "60m"])
        .output()
        .unwrap();
    assert!(status1.status.success());
    let s1 = String::from_utf8(status1.stdout).unwrap();
    assert!(
        s1.contains("[paper.ablation]") && s1.contains("1 open"),
        "got: {s1}"
    );

    let status2 = env
        .cmd()
        .args(["status", "--oneline", "--cooldown", "60m"])
        .output()
        .unwrap();
    assert!(status2.status.success());
    assert!(
        String::from_utf8(status2.stdout).unwrap().trim().is_empty(),
        "second status call within cooldown should stay silent"
    );

    // 6. `done <fuzzy query>` completes the task, and `undo` restores it to pending.
    let done_out = env
        .cmd()
        .args(["done", "flashattention", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(
        done_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&done_out.stderr)
    );
    let done_json: Value = serde_json::from_slice(&done_out.stdout).unwrap();
    assert_eq!(done_json["source"], "done");
    assert_eq!(done_json["items"][0]["kind"], "complete");

    // 7. `digest --since 7` emits both the completed task and the git-annotated finding.
    let digest_out = env.cmd().args(["digest", "--since", "7"]).output().unwrap();
    assert!(digest_out.status.success());
    let digest_md = String::from_utf8(digest_out.stdout).unwrap();
    assert!(digest_md.contains("# Digest — paper.ablation (last 7d)"));
    assert!(digest_md.contains("AdamW lr=1e-2 diverged on fp16"));
    assert!(digest_md.contains("Benchmark FlashAttention-3 kernels"));

    // Undoing `done` restores task #1 to pending.
    let undo_done = env.cmd().args(["undo", "--json"]).output().unwrap();
    assert!(undo_done.status.success());
    let today_after = env.cmd().args(["today", "--json"]).output().unwrap();
    let today_after_json: Value = serde_json::from_slice(&today_after.stdout).unwrap();
    assert_eq!(today_after_json["ready"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn non_interactive_plain_refuses_silent_commit_and_timings_records_perf() {
    if !task_installed() {
        return;
    }

    let llm_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "message": {
                    "content": r#"{"items":[{"kind":"todo","description":"Verify latency telemetry","project":null,"due":null,"priority":"M","tags":["perf"]}]}"#
                }
            }],
            "usage": {"prompt_tokens": 180, "completion_tokens": 35}
        })))
        .mount(&llm_server)
        .await;

    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm_server.uri()),
    );

    // Non-TTY `--plain` without `--yes` must refuse to commit unreviewed.
    let refused = env
        .cmd()
        .args(["text", "Verify latency telemetry", "--plain"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        !refused.status.success(),
        "non-interactive commit without --yes should fail"
    );
    let refused_err = String::from_utf8_lossy(&refused.stderr);
    assert!(refused_err.contains("pass --yes"), "stderr: {refused_err}");
    assert!(
        llm_server.received_requests().await.unwrap().is_empty(),
        "refused before the LLM is called"
    );

    // With `--yes --timings`, commits, writes `perf.jsonl`, and prints stage waterfall on stderr.
    let ok = env
        .cmd()
        .args([
            "text",
            "Verify latency telemetry",
            "--plain",
            "--yes",
            "--timings",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let timings_stderr = String::from_utf8_lossy(&ok.stderr);
    assert!(
        timings_stderr.contains("timings:"),
        "expected timings waterfall in stderr: {timings_stderr}"
    );

    let perf_path = env.state_dir.join("perf.jsonl");
    assert!(perf_path.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&perf_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "perf.jsonl should be private 0600");
    }

    let perf_out = env.cmd().args(["perf", "--json"]).output().unwrap();
    assert!(perf_out.status.success());
    let perf_json: Value = serde_json::from_slice(&perf_out.stdout).unwrap();
    assert_eq!(perf_json["summary"]["runs"], 1);
}

#[tokio::test]
async fn retry_list_preserves_on_unconfirmed_and_recovers_with_yes() {
    if !task_installed() {
        return;
    }

    let asr_server = MockServer::start().await;
    let llm_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "text": "Recovered offline task after reconnecting"
        })))
        .mount(&asr_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "message": {
                    "content": r#"{"items":[{"kind":"todo","description":"Recovered offline task after reconnecting","project":null,"due":null,"priority":"M","tags":[]}]}"#
                }
            }]
        })))
        .mount(&llm_server)
        .await;

    let env = IsolatedEnv::new(
        &format!("{}/v1", asr_server.uri()),
        &format!("{}/v1", llm_server.uri()),
    );
    let wav_bytes = encode_mono_wav_i16(&vec![0.0_f32; 800], 16_000).unwrap();
    let meta = FailedCaptureMeta {
        project: Some("paper.ablation".into()),
        cwd: env.repo.clone(),
        stage: "asr".into(),
        created_at: Utc::now(),
        instructions: None,
        meeting_id: None,
        source_annotation: None,
        clipboard: None,
        captured_at: None,
        kind: Default::default(),
    };
    let failed_wav = save_failed_audio_with_meta(&env.state_dir, &wav_bytes, Some(&meta)).unwrap();
    assert!(failed_wav.exists());
    assert!(meta_path_for(&failed_wav).exists());

    // 1. `retry --list --json` displays the saved capture + metadata.
    let list_out = env
        .cmd()
        .args(["retry", "--list", "--json"])
        .output()
        .unwrap();
    assert!(list_out.status.success());
    let list_json: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(list_json.as_array().unwrap().len(), 1);
    assert_eq!(list_json[0]["meta"]["project"], "paper.ablation");

    // 2. `retry` without a terminal and without `--yes` fails and keeps the `.wav`.
    let unconfirmed = env
        .cmd()
        .args(["retry"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!unconfirmed.status.success());
    assert!(
        failed_wav.exists(),
        "failed wav must remain preserved when retry did not commit"
    );

    // 3. Running `retry --yes --json` commits and deletes both `.wav` and `.meta.json`.
    let out = env
        .cmd()
        .args(["retry", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let batch: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(batch["source"], "retry");
    assert_eq!(
        batch["items"][0]["description"],
        "Recovered offline task after reconnecting"
    );
    assert!(!failed_wav.exists(), "retried wav file should be removed");
    assert!(
        !meta_path_for(&failed_wav).exists(),
        "sidecar meta file should be removed"
    );
}

#[test]
fn mcp_stdio_subprocess_emits_pure_jsonrpc_batch_and_full_tool_list() {
    if !task_installed() {
        return;
    }

    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let mut child = env
        .cmd()
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn taskvoice mcp");

    {
        let stdin = child.stdin.as_mut().unwrap();
        let reqs = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"add_todo","arguments":{"description":"Verify MCP subprocess"}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"start_todo","arguments":{"id_or_uuid":"1"}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"list_projects_summary","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":6,"method":"resources/read","params":{"uri":"taskvoice://missing"}}),
            json!([
                {"jsonrpc":"2.0","id":7,"method":"ping"},
                {"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"stop_todo","arguments":{"id_or_uuid":"1"}}}
            ]),
        ];
        for r in reqs {
            writeln!(stdin, "{}", serde_json::to_string(&r).unwrap()).unwrap();
        }
    }

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout_str = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout_str
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    assert_eq!(
        lines.len(),
        7,
        "expected 7 JSON-RPC lines (6 objects + 1 batch array), got: {stdout_str}"
    );

    let tools_resp: Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(tools_resp["result"]["tools"].as_array().unwrap().len(), 13);

    let summary_resp: Value = serde_json::from_str(lines[4]).unwrap();
    assert_eq!(
        summary_resp["result"]["structuredContent"]["projects"][0]["active"],
        1
    );

    let missing_res: Value = serde_json::from_str(lines[5]).unwrap();
    assert_eq!(missing_res["error"]["code"], -32002);

    let batch_resp: Value = serde_json::from_str(lines[6]).unwrap();
    let arr = batch_resp.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[1]["result"]["structuredContent"]["stopped"], true);
}

/// Mock servers and an isolated repository for the meeting command tests: two transcription
/// chunks (the first asked with the vocabulary and attendees, the second with the first's
/// words) and two meeting analyses, one with tasks and one, for the design review, without.
struct MeetingWorld {
    env: IsolatedEnv,
    _asr_server: MockServer,
    _llm_server: MockServer,
}

impl MeetingWorld {
    async fn new() -> Self {
        let asr_server = MockServer::start().await;
        let llm_server = MockServer::start().await;

        // 1. Multi-chunk ASR mocks: chunk 0 and chunk 1 (verifying attendee + vocab + continuity prompt).
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(BodyBytesContains(
                b"Domain vocabulary: Taskwarrior, RoPE, FlashAttention-3, Alice, Bob".to_vec(),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "text": "Alice will benchmark FlashAttention-3 with RoPE by Friday."
            })))
            .up_to_n_times(1)
            .mount(&asr_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(BodyBytesContains(b"benchmark FlashAttention-3".to_vec()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "text": "Bob confirmed cosine warmup converged cleanly at lr 1e-3 and we decided to ship v2."
            })))
            .up_to_n_times(1)
            .mount(&asr_server)
            .await;

        // 2. LLM meeting analysis mock for the chunked WAV meeting.
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("Bob confirmed cosine warmup"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": {
                        "content": r#"{
                            "title": "FlashAttention-3 Sync",
                            "summary": "Aligned on shipping v2 after confirming cosine warmup stability and assigned FlashAttention-3 RoPE benchmarks to Alice.",
                            "key_decisions": ["Ship v2 architecture with cosine warmup"],
                            "discussion_topics": [{"topic": "Benchmarks", "bullets": ["Run FlashAttention-3 + RoPE eval by Friday"]}],
                            "open_questions": ["Confirm cluster reservation for weekend runs"],
                            "items": [
                                {"kind": "todo", "description": "[Alice] Benchmark FlashAttention-3 with RoPE", "project": null, "due": "2026-12-11", "priority": "H", "tags": ["perf"]},
                                {"kind": "finding", "description": "Cosine warmup converged cleanly at lr=1e-3", "project": null, "due": null, "priority": null, "tags": ["opt"]}
                            ]
                        }"#
                    }
                }],
                "usage": {"prompt_tokens": 420, "completion_tokens": 115}
            })))
            .mount(&llm_server)
            .await;

        // 3. LLM meeting analysis mock for the `--transcript` meeting (no tasks).
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("Design review transcript"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": {
                        "content": r#"{
                            "title": "Design Review",
                            "summary": "Reviewed module boundaries and confirmed no immediate follow-up tasks.",
                            "key_decisions": ["Keep storage format backwards-compatible"],
                            "discussion_topics": [],
                            "open_questions": [],
                            "items": []
                        }"#
                    }
                }],
                "usage": {"prompt_tokens": 190, "completion_tokens": 55}
            })))
            .mount(&llm_server)
            .await;

        let env = IsolatedEnv::new(
            &format!("{}/v1", asr_server.uri()),
            &format!("{}/v1", llm_server.uri()),
        );
        // Add repo-local `meetings_dir` to `.taskvoice.toml` so notes write inside the repo cleanly.
        fs::write(
            env.repo.join(".taskvoice.toml"),
            r#"
project = "paper.ablation"
tags = ["research"]
vocabulary = ["RoPE", "FlashAttention-3"]
sync_markdown = ".taskvoice/TASKS.md"
meetings_dir = ".taskvoice/meetings"
"#,
        )
        .unwrap();
        env.approve_settings_in(&env.repo);
        Self {
            env,
            _asr_server: asr_server,
            _llm_server: llm_server,
        }
    }

    /// `taskvoice meeting --file long_meeting.wav --chunk-secs 15 --attendees "Alice, Bob" --yes
    /// --json` on a 34-second recording: its JSON result.
    fn record_chunked_meeting(&self) -> Value {
        let env = &self.env;
        // Generate a 34-second WAV (two 16s tones separated by 2s silence) to verify multi-chunk splitting.
        let sr = 16_000_u32;
        let mut samples = vec![0.0_f32; (sr as usize) * 34];
        for (i, slot) in samples.iter_mut().enumerate() {
            let t = (i as f32) / (sr as f32);
            if !(16.0..18.0).contains(&t) {
                *slot = (std::f32::consts::TAU * 440.0 * t).sin() * 0.4;
            }
        }
        let long_wav = encode_mono_wav_i16(&samples, sr).unwrap();
        let wav_path = env.repo.join("long_meeting.wav");
        fs::write(&wav_path, long_wav).unwrap();

        let out = env
            .cmd()
            .args([
                "meeting",
                "--file",
                wav_path.to_str().unwrap(),
                "--chunk-secs",
                "15",
                "--attendees",
                "Alice, Bob",
                "--yes",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// `taskvoice meeting --transcript design_review.txt --title "Design Review" --no-tasks
    /// --json`: its JSON result.
    fn record_design_review(&self) -> Value {
        let env = &self.env;
        let tx_path = env.repo.join("design_review.txt");
        fs::write(
            &tx_path,
            "Design review transcript: keep storage format backwards-compatible.",
        )
        .unwrap();
        let tx_out = env
            .cmd()
            .args([
                "meeting",
                "--transcript",
                tx_path.to_str().unwrap(),
                "--title",
                "Design Review",
                "--no-tasks",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(
            tx_out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&tx_out.stderr)
        );
        serde_json::from_slice(&tx_out.stdout).unwrap()
    }

    /// `taskvoice meeting list --json`.
    fn list(&self) -> Vec<Value> {
        let list_out = self
            .env
            .cmd()
            .args(["meeting", "list", "--json"])
            .output()
            .unwrap();
        assert!(list_out.status.success());
        let list_json: Value = serde_json::from_slice(&list_out.stdout).unwrap();
        list_json.as_array().unwrap().clone()
    }
}

fn meeting_id(result: &Value) -> String {
    result["meeting"]["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_chunked_meeting_recording_is_transcribed_summarised_committed_and_written_down() {
    if !task_installed() {
        return;
    }
    let world = MeetingWorld::new().await;
    let env = &world.env;
    let res = world.record_chunked_meeting();

    assert_eq!(res["meeting"]["title"], "FlashAttention-3 Sync");
    assert_eq!(res["meeting"]["chunks"].as_array().unwrap().len(), 2);
    assert_eq!(res["committed_batch"]["source"], "meeting");
    assert_eq!(res["committed_batch"]["items"].as_array().unwrap().len(), 2);
    // The annotation carries `meeting: <title> (<file>)` provenance, not the raw transcript.
    let ann = res["committed_batch"]["items"][0]["annotation"]
        .as_str()
        .unwrap();
    assert!(
        ann.starts_with("meeting: FlashAttention-3 Sync ("),
        "unexpected annotation: {ann}"
    );

    let md_path = PathBuf::from(res["markdown_path"].as_str().unwrap());
    assert!(md_path.exists());
    assert!(
        md_path.starts_with(env.repo.canonicalize().unwrap().join(".taskvoice/meetings")),
        "expected repo meetings_dir path, got {}",
        md_path.display()
    );
    let md_body = fs::read_to_string(&md_path).unwrap();
    assert!(md_body.contains("# FlashAttention-3 Sync"));
    assert!(md_body.contains("Ship v2 architecture with cosine warmup"));
    assert!(md_body.contains("[Alice] Benchmark FlashAttention-3 with RoPE"));
    assert!(md_body.contains("## Transcript"));
}

#[tokio::test]
async fn a_meeting_transcript_without_tasks_commits_nothing_and_reads_taskwarrior_three_times() {
    if !task_installed() {
        return;
    }
    let world = MeetingWorld::new().await;
    let tx_res = world.record_design_review();
    assert!(tx_res["committed_batch"].is_null());
    let runs = taskvoice::testing::load_perf_records(&world.env.state_dir);
    assert_eq!(
        runs.last().unwrap().task_calls,
        3,
        "pending, projects and tags"
    );
}

#[tokio::test]
async fn meeting_list_lists_every_meeting() {
    if !task_installed() {
        return;
    }
    let world = MeetingWorld::new().await;
    world.record_chunked_meeting();
    world.record_design_review();
    assert_eq!(world.list().len(), 2);
}

#[tokio::test]
async fn meeting_show_raw_prints_the_whole_transcript_as_clean_markdown() {
    if !task_installed() {
        return;
    }
    let world = MeetingWorld::new().await;
    let meeting_id = meeting_id(&world.record_chunked_meeting());
    let show_out = world
        .env
        .cmd()
        .args(["meeting", "show", &meeting_id, "--transcript", "--raw"])
        .output()
        .unwrap();
    assert!(show_out.status.success());
    let show_text = String::from_utf8(show_out.stdout).unwrap();
    assert!(!show_text.contains('\x1b'));
    assert!(show_text.contains("FlashAttention-3 Sync"));
    assert!(show_text.contains("Bob confirmed cosine warmup"));
}

/// `reprocess` saves its new title, and the MCP server's `list_meetings` and `get_meeting`
/// serve the meeting with it and its whole transcript.
#[tokio::test]
async fn a_reprocessed_meeting_is_served_over_mcp_with_its_new_title() {
    if !task_installed() {
        return;
    }
    let world = MeetingWorld::new().await;
    let env = &world.env;
    let meeting_id = meeting_id(&world.record_chunked_meeting());
    world.record_design_review();

    // `taskvoice meeting reprocess <id> --no-tasks --json` re-runs summarization cleanly.
    let repro_out = env
        .cmd()
        .args([
            "meeting",
            "reprocess",
            &meeting_id,
            "--title",
            "FlashAttention-3 Sync (Updated)",
            "--no-tasks",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        repro_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&repro_out.stderr)
    );
    let repro_json: Value = serde_json::from_slice(&repro_out.stdout).unwrap();
    assert_eq!(
        repro_json["meeting"]["title"],
        "FlashAttention-3 Sync (Updated)"
    );

    // Verify MCP server exposes `list_meetings` and `get_meeting` cleanly over stdio JSON-RPC.
    let mut child = env
        .cmd()
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        let reqs = [
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_meetings","arguments":{"query":"cosine"}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"get_meeting","arguments":{"id": meeting_id, "include_transcript": true}}}),
        ];
        for r in reqs {
            writeln!(stdin, "{}", serde_json::to_string(&r).unwrap()).unwrap();
        }
    }
    let mcp_out = child.wait_with_output().unwrap();
    assert!(mcp_out.status.success());
    let mcp_lines: Vec<Value> = String::from_utf8(mcp_out.stdout)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(mcp_lines[0]["result"]["structuredContent"]["count"], 1);
    assert_eq!(
        mcp_lines[1]["result"]["structuredContent"]["title"],
        "FlashAttention-3 Sync (Updated)"
    );
    assert!(
        mcp_lines[1]["result"]["structuredContent"]["transcript"]
            .as_str()
            .unwrap()
            .contains("Bob confirmed cosine warmup")
    );
}

#[tokio::test]
async fn meeting_delete_without_a_terminal_or_yes_is_refused() {
    if !task_installed() {
        return;
    }
    let world = MeetingWorld::new().await;
    let design_id = meeting_id(&world.record_design_review());
    let del_refused = world
        .env
        .cmd()
        .args([
            "meeting",
            "delete",
            &design_id,
            "--delete-markdown",
            "--json",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        !del_refused.status.success(),
        "non-interactive meeting delete without --yes must fail"
    );
    assert_eq!(world.list().len(), 1);
}

#[tokio::test]
async fn meeting_delete_with_yes_removes_only_that_meeting() {
    if !task_installed() {
        return;
    }
    let world = MeetingWorld::new().await;
    world.record_chunked_meeting();
    let design_id = meeting_id(&world.record_design_review());

    // `taskvoice meeting delete <id> --delete-markdown --yes --json` removes the session and Markdown file.
    let del_out = world
        .env
        .cmd()
        .args([
            "meeting",
            "delete",
            &design_id,
            "--delete-markdown",
            "--yes",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        del_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&del_out.stderr)
    );
    assert_eq!(world.list().len(), 1);
}

/// Repository A, where a meeting is saved with `--keep-audio` while transcription fails
/// ([`KeptMeeting::ingest_with_failing_asr`]), a second repository B beside it, and servers to
/// reprocess the meeting: working ones and, for the LLM, a failing one.
struct KeptMeeting {
    env: IsolatedEnv,
    repo_b: PathBuf,
    asr_ok: MockServer,
    llm_fail: MockServer,
    _asr_fail: MockServer,
    _llm_ok: MockServer,
}

impl KeptMeeting {
    async fn new() -> Self {
        let asr_fail = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&asr_fail)
            .await;

        let asr_ok = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "text": "Alice will benchmark FlashAttention-3 by Friday."
            })))
            .mount(&asr_ok)
            .await;

        let llm_ok = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": {
                        "content": r#"{
                            "title": "Preserved Sync",
                            "summary": "Confirmed FlashAttention-3 benchmark plan.",
                            "key_decisions": ["Run FA3 benchmark"],
                            "discussion_topics": [],
                            "open_questions": [],
                            "items": [
                                {"kind": "todo", "description": "[Alice] Benchmark FlashAttention-3", "project": null, "due": "2026-12-11", "priority": "H", "tags": ["perf"]}
                            ]
                        }"#
                    }
                }]
            })))
            .mount(&llm_ok)
            .await;

        let llm_fail = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&llm_fail)
            .await;

        let env = IsolatedEnv::new(
            &format!("{}/v1", asr_fail.uri()),
            &format!("{}/v1", llm_ok.uri()),
        );
        fs::write(
            env.repo.join(".taskvoice.toml"),
            "project = \"paper.ablation\"\nmeetings_dir = \".taskvoice/meetings\"\n",
        )
        .unwrap();

        // Create a second unrelated repo B to verify `reprocess` stays anchored to repo A.
        let repo_b = env._tmp.path().join("other-repo-b");
        fs::create_dir_all(&repo_b).unwrap();
        support::git::init(&repo_b);
        fs::write(
            repo_b.join(".taskvoice.toml"),
            "project = \"other.proj\"\nmeetings_dir = \".taskvoice/meetings\"\n",
        )
        .unwrap();
        env.approve_settings_in(&env.repo);
        env.approve_settings_in(&repo_b);
        Self {
            env,
            repo_b,
            asr_ok,
            llm_fail,
            _asr_fail: asr_fail,
            _llm_ok: llm_ok,
        }
    }

    /// `meeting --file tone_meeting.wav --keep-audio --yes --json` while transcription fails.
    fn ingest_with_failing_asr(&self) -> std::process::Output {
        let env = &self.env;
        // Generate a 1-second audible 440Hz tone WAV so silence filtering does not skip ASR.
        let sr = 16_000_u32;
        let tone: Vec<f32> = (0..sr as usize)
            .map(|i| (std::f32::consts::TAU * 440.0 * (i as f32) / (sr as f32)).sin() * 0.4)
            .collect();
        let wav_path = env.repo.join("tone_meeting.wav");
        fs::write(&wav_path, encode_mono_wav_i16(&tone, sr).unwrap()).unwrap();

        env.cmd()
            .args([
                "meeting",
                "--file",
                wav_path.to_str().unwrap(),
                "--keep-audio",
                "--yes",
                "--json",
            ])
            .output()
            .unwrap()
    }

    fn meeting_id(&self) -> String {
        let list_failed = self
            .env
            .cmd()
            .args(["meeting", "list", "--json"])
            .output()
            .unwrap();
        assert!(list_failed.status.success());
        let list_failed_json: Value = serde_json::from_slice(&list_failed.stdout).unwrap();
        list_failed_json[0]["id"].as_str().unwrap().to_string()
    }

    fn chunk_wav(&self, meeting_id: &str) -> PathBuf {
        taskvoice::testing::session_chunks_dir(&self.env.state_dir, meeting_id)
            .join("chunk_0000.wav")
    }

    /// Reprocess from repo B with working ASR & LLM (using --all to target repo A's meeting
    /// from repo B): its JSON result.
    fn reprocess_from_repo_b(&self, meeting_id: &str) -> Value {
        let repro1 = self
            .env
            .cmd()
            .current_dir(&self.repo_b)
            .env(
                "TASKVOICE_ASR_BASE_URL",
                format!("{}/v1", self.asr_ok.uri()),
            )
            .args([
                "meeting",
                "reprocess",
                meeting_id,
                "--all",
                "--yes",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(
            repro1.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&repro1.stderr)
        );
        serde_json::from_slice(&repro1.stdout).unwrap()
    }
}

#[tokio::test]
async fn a_meeting_whose_transcription_fails_keeps_its_session_and_audio() {
    if !task_installed() {
        return;
    }
    let kept = KeptMeeting::new().await;
    let first = kept.ingest_with_failing_asr();
    assert!(
        !first.status.success(),
        "initial ingest with 503 ASR should fail after preserving audio"
    );
    let chunk_wav = kept.chunk_wav(&kept.meeting_id());
    assert!(chunk_wav.exists(), "failed chunk WAV should be retained");
}

#[tokio::test]
async fn reprocessing_from_another_repository_keeps_the_meetings_project_audio_and_notes() {
    if !task_installed() {
        return;
    }
    let kept = KeptMeeting::new().await;
    kept.ingest_with_failing_asr();
    let meeting_id = kept.meeting_id();
    let repro1_json = kept.reprocess_from_repo_b(&meeting_id);
    assert_eq!(repro1_json["meeting"]["project"], "paper.ablation");
    assert_eq!(
        repro1_json["committed_batch"]["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        kept.chunk_wav(&meeting_id).exists(),
        "persisted --keep-audio flag must retain WAV after successful reprocess"
    );
    let md_path = PathBuf::from(repro1_json["markdown_path"].as_str().unwrap());
    assert!(
        md_path.starts_with(
            kept.env
                .repo
                .canonicalize()
                .unwrap()
                .join(".taskvoice/meetings")
        ),
        "markdown should stay in repo A meetings_dir, got {}",
        md_path.display()
    );
}

#[tokio::test]
async fn reprocessing_again_without_recommit_does_not_duplicate_committed_tasks() {
    if !task_installed() {
        return;
    }
    let kept = KeptMeeting::new().await;
    let env = &kept.env;
    kept.ingest_with_failing_asr();
    let meeting_id = kept.meeting_id();
    kept.reprocess_from_repo_b(&meeting_id);

    let repro2 = env
        .cmd()
        .env(
            "TASKVOICE_ASR_BASE_URL",
            format!("{}/v1", kept.asr_ok.uri()),
        )
        .args(["meeting", "reprocess", &meeting_id, "--yes", "--json"])
        .output()
        .unwrap();
    assert!(repro2.status.success());
    let repro2_json: Value = serde_json::from_slice(&repro2.stdout).unwrap();
    assert!(
        repro2_json["committed_batch"].is_null(),
        "reprocess without --recommit must skip duplicating already-committed tasks"
    );
    let today_out = env.cmd().args(["today", "--json"]).output().unwrap();
    let today_json: Value = serde_json::from_slice(&today_out.stdout).unwrap();
    assert_eq!(today_json["ready"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_reprocess_whose_llm_fails_keeps_the_previous_summary() {
    if !task_installed() {
        return;
    }
    let kept = KeptMeeting::new().await;
    let env = &kept.env;
    kept.ingest_with_failing_asr();
    let meeting_id = kept.meeting_id();
    let md_path = PathBuf::from(
        kept.reprocess_from_repo_b(&meeting_id)["markdown_path"]
            .as_str()
            .unwrap(),
    );

    let repro_fail = env
        .cmd()
        .env(
            "TASKVOICE_ASR_BASE_URL",
            format!("{}/v1", kept.asr_ok.uri()),
        )
        .env(
            "TASKVOICE_LLM_BASE_URL",
            format!("{}/v1", kept.llm_fail.uri()),
        )
        .args(["meeting", "reprocess", &meeting_id, "--no-tasks", "--json"])
        .output()
        .unwrap();
    assert!(
        !repro_fail.status.success(),
        "reprocess with 503 LLM should fail rather than clobbering prior summary"
    );
    let show_after_fail = env
        .cmd()
        .args(["meeting", "show", &meeting_id, "--json"])
        .output()
        .unwrap();
    assert!(show_after_fail.status.success());
    let show_json: Value = serde_json::from_slice(&show_after_fail.stdout).unwrap();
    assert_eq!(
        show_json["analysis"]["summary"],
        "Confirmed FlashAttention-3 benchmark plan."
    );
    assert!(
        fs::read_to_string(&md_path)
            .unwrap()
            .contains("Confirmed FlashAttention-3 benchmark plan."),
        "existing Markdown summary must remain intact after failed reprocess"
    );
}

/// A relative `--output notes.md` is stored as an absolute path; deleting from repo B leaves
/// repo B's `notes.md` untouched.
#[tokio::test]
async fn deleting_a_meeting_from_another_repository_removes_only_its_own_notes() {
    if !task_installed() {
        return;
    }
    let kept = KeptMeeting::new().await;
    let env = &kept.env;
    let repo_b = &kept.repo_b;
    let tx_file = env.repo.join("quick.txt");
    fs::write(&tx_file, "Quick note transcript.").unwrap();
    let rel_out = env
        .cmd()
        .args([
            "meeting",
            "--transcript",
            tx_file.to_str().unwrap(),
            "--output",
            "notes.md",
            "--no-tasks",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(rel_out.status.success());
    let rel_json: Value = serde_json::from_slice(&rel_out.stdout).unwrap();
    let rel_id = rel_json["meeting"]["id"].as_str().unwrap().to_string();
    let repo_a_notes = env.repo.join("notes.md");
    assert!(repo_a_notes.exists());

    let repo_b_notes = repo_b.join("notes.md");
    fs::write(&repo_b_notes, "DO NOT DELETE REPO B NOTES").unwrap();

    let del_from_b = env
        .cmd()
        .current_dir(repo_b)
        .args([
            "meeting",
            "delete",
            &rel_id,
            "--all",
            "--delete-markdown",
            "--yes",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        del_from_b.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&del_from_b.stderr)
    );
    assert!(!repo_a_notes.exists(), "repo A notes.md should be deleted");
    assert_eq!(
        fs::read_to_string(&repo_b_notes).unwrap(),
        "DO NOT DELETE REPO B NOTES",
        "repo B notes.md must NEVER be touched"
    );
}

#[test]
fn today_plain_renders_15_tasks_and_counts_native_waiting_tasks() {
    if !task_installed() {
        return;
    }

    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    // Keep a CLI addition for each status. The other rows only exercise list length.
    let rows: Vec<_> = (1..=14)
        .map(|n| {
            json!({
                "uuid": format!("00000000-0000-4000-8000-{n:012}"),
                "project": "paper.ablation",
                "description": format!("Ready task #{n:02}"),
                "entry": "20250101T000000Z",
                "status": "pending"
            })
        })
        .collect();
    env.import_tasks(&rows);
    let ready_out = env
        .cmd()
        .args(["add", "Ready task #15", "--json"])
        .output()
        .unwrap();
    assert!(ready_out.status.success(), "{ready_out:?}");
    let wait_out = env
        .cmd()
        .args([
            "add",
            "Deferred future task",
            "--wait",
            "2099-01-01",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(wait_out.status.success());

    let today_plain = env.cmd().args(["today", "--plain"]).output().unwrap();
    assert!(
        today_plain.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&today_plain.stderr)
    );
    let plain_txt = String::from_utf8(today_plain.stdout).unwrap();
    assert!(plain_txt.contains("15 open"), "got: {plain_txt}");
    assert!(plain_txt.contains("1 waiting"), "got: {plain_txt}");
    for n in 1..=15 {
        assert!(
            plain_txt.contains(&format!("Ready task #{n:02}")),
            "missing task {n} in today --plain output"
        );
    }

    let status_out = env.cmd().args(["status", "--json"]).output().unwrap();
    assert!(status_out.status.success());
    let status_json: Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_json["ready"], 15);
    assert_eq!(status_json["waiting"], 1);
}

/// Without a task to show, Today and Triage say so and name the command to go on with.
#[test]
fn empty_today_and_triage_name_the_next_step() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let run = |args: &[&str]| {
        let out = env.cmd().args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let today = run(&["today"]);
    assert!(
        today.contains("No open tasks in paper.ablation."),
        "{today}"
    );
    assert!(today.contains("taskvoice add"), "{today}");
    assert!(today.contains("taskvoice today --all"), "{today}");
    let everywhere = run(&["today", "--all"]);
    assert!(everywhere.contains("No open tasks in any project."));
    assert_eq!(
        run(&["triage"]),
        "No open task in paper.ablation has been untouched for 14 days or more.\n\
         See every open task with `taskvoice today`.\n"
    );
    assert_eq!(
        run(&["triage", "--all", "--stale-days", "1"]),
        "No open task in any project has been untouched for 1 day or more.\n\
         See every open task with `taskvoice today --all`.\n"
    );
}

/// Only the interactive list is grouped by date: `--json` and `--plain` list the active task, the
/// overdue ones and then the rest by urgency.
#[test]
fn today_json_and_plain_list_active_then_overdue_then_urgent_tasks() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let project = "project:paper.ablation";
    env.task(&["add", project, "due:today+30d", "Dated"]);
    env.task(&["add", project, "Undated"]);
    env.task(&["add", project, "priority:H", "Undated and urgent"]);
    env.task(&["add", project, "due:today-9d", "Overdue"]);
    env.task(&["add", project, "Active"]);
    env.task(&["5", "start"]);
    // Whatever its due date adds, the dated task is the least urgent one.
    env.task(&[
        "rc.confirmation=0",
        "config",
        "urgency.due.coefficient",
        "-5",
    ]);
    let expected = [
        "Active",
        "Overdue",
        "Undated and urgent",
        "Undated",
        "Dated",
    ];

    let json = env.cmd().args(["today", "--json"]).output().unwrap();
    assert!(json.status.success(), "{json:?}");
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    let listed: Vec<_> = json["ready"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["description"].as_str().unwrap())
        .collect();
    assert_eq!(listed, expected);

    let plain = env.cmd().args(["today", "--plain"]).output().unwrap();
    assert!(plain.status.success(), "{plain:?}");
    let plain = String::from_utf8(plain.stdout).unwrap();
    // One row per task under the title and a blank row.
    let rows: Vec<_> = plain.lines().skip(2).collect();
    assert_eq!(rows.len(), expected.len(), "{plain}");
    for (row, title) in rows.iter().zip(expected) {
        let text = row.split_once('#').unwrap().1[1..].trim_start();
        assert!(text.starts_with(title), "{title:?} in {plain}");
    }
}

#[tokio::test]
async fn retry_partial_commit_items_recovery_drop_and_interleaved_isolation() {
    if !task_installed() {
        return;
    }

    let llm_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "message": {
                    "content": r#"{"items":[
                        {"kind":"todo","description":"First committed task","project":null,"due":null,"priority":"H","tags":[]},
                        {"kind":"todo","description":"Second remaining task","project":null,"due":null,"priority":"M","tags":[]}
                    ]}"#
                }
            }]
        })))
        .mount(&llm_server)
        .await;

    let asr_fail = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&asr_fail)
        .await;

    let env = IsolatedEnv::new(
        &format!("{}/v1", asr_fail.uri()),
        &format!("{}/v1", llm_server.uri()),
    );

    // Build a tiny fake `task` wrapper script that succeeds on `First committed task`
    // and fails on `Second remaining task`, producing a real PartialBatch.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let real_task = Command::new("which")
            .arg("task")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap();
        let fake_bin_dir = env._tmp.path().join("fake-bin");
        fs::create_dir_all(&fake_bin_dir).unwrap();
        let fake_task = fake_bin_dir.join("task");
        fs::write(
            &fake_task,
            format!(
                "#!/bin/sh\ninput=''\nfor arg in \"$@\"; do [ \"$arg\" = import ] && input=$(cat); done\ncase \"$input $*\" in\n  *\"Second remaining task\"*) echo \"simulated task failure\" >&2; exit 1 ;;\nesac\nif [ -n \"$input\" ]; then printf '%s' \"$input\" | \"{real_task}\" \"$@\"; exit $?; fi\nexec \"{real_task}\" \"$@\"\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_task, fs::Permissions::from_mode(0o755)).unwrap();

        let orig_path = std::env::var("PATH").unwrap_or_default();
        let patched_path = format!("{}:{orig_path}", fake_bin_dir.display());

        let partial = env
            .cmd()
            .env("PATH", &patched_path)
            .args([
                "text",
                "First committed task and second remaining task",
                "--yes",
            ])
            .output()
            .unwrap();
        assert!(
            !partial.status.success(),
            "partial commit should return non-zero exit"
        );

        // `retry --list --json` holds an `items` capture with only the uncommitted item.
        let list_out = env
            .cmd()
            .args(["retry", "--list", "--json"])
            .output()
            .unwrap();
        assert!(list_out.status.success());
        let list_json: Value = serde_json::from_slice(&list_out.stdout).unwrap();
        assert_eq!(list_json.as_array().unwrap().len(), 1);
        assert_eq!(list_json[0]["kind"], "items");

        // Retrying with the real `task` binary commits only the second item (no duplicates).
        let retry_ok = env
            .cmd()
            .args(["retry", "--yes", "--json"])
            .output()
            .unwrap();
        assert!(
            retry_ok.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&retry_ok.stderr)
        );
        let retry_batch: Value = serde_json::from_slice(&retry_ok.stdout).unwrap();
        assert_eq!(retry_batch["items"].as_array().unwrap().len(), 1);
        assert_eq!(
            retry_batch["items"][0]["description"],
            "Second remaining task"
        );

        let today_out = env.cmd().args(["today", "--json"]).output().unwrap();
        let today_json: Value = serde_json::from_slice(&today_out.stdout).unwrap();
        assert_eq!(
            today_json["ready"].as_array().unwrap().len(),
            2,
            "Taskwarrior must have exactly 2 tasks with zero duplicates"
        );
    }

    // Verify interleaved failing retries never delete unrelated captures, and `--drop` removes by ID.
    let wav = encode_mono_wav_i16(&vec![0.0_f32; 800], 16_000).unwrap();
    let meta = FailedCaptureMeta {
        project: Some("paper.ablation".into()),
        cwd: env.repo.clone(),
        stage: "asr".into(),
        created_at: Utc::now(),
        instructions: None,
        meeting_id: None,
        source_annotation: None,
        clipboard: None,
        captured_at: None,
        kind: Default::default(),
    };
    let wav_a = save_failed_audio_with_meta(&env.state_dir, &wav, Some(&meta)).unwrap();
    let wav_b = save_failed_audio_with_meta(&env.state_dir, &wav, Some(&meta)).unwrap();
    let b_name = wav_b.file_name().unwrap().to_str().unwrap().to_string();

    let fail_retry = env
        .cmd()
        .args(["retry", &b_name, "--yes"])
        .output()
        .unwrap();
    assert!(!fail_retry.status.success());
    assert!(wav_a.exists(), "unrelated wav A must remain untouched");
    assert!(wav_b.exists(), "failed wav B must remain intact");

    let drop_out = env
        .cmd()
        .args(["retry", &b_name, "--drop", "--json"])
        .output()
        .unwrap();
    assert!(drop_out.status.success());
    assert!(!wav_b.exists(), "dropped wav B should be removed");
    assert!(wav_a.exists(), "wav A should remain untouched");
}

#[cfg(unix)]
#[test]
fn mcp_sigterm_exits_cleanly_with_stdin_open_and_honors_project_flag() {
    if !task_installed() {
        return;
    }

    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let mut child = env
        .cmd()
        .args(["-p", "override.proj", "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn taskvoice mcp");

    // Send a request and keep stdin OPEN while delivering SIGTERM.
    {
        let stdin = child.stdin.as_mut().unwrap();
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "add_todo",
                "arguments": { "description": "Scoped via CLI -p flag" }
            }
        });
        writeln!(stdin, "{}", serde_json::to_string(&req).unwrap()).unwrap();
        stdin.flush().unwrap();
    }

    // Read the first response line so we know the server processed it and is waiting on stdin.
    let mut stdout_reader = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    std::io::BufRead::read_line(&mut stdout_reader, &mut line).unwrap();
    let resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp["result"]["isError"], false);
    assert_eq!(
        resp["result"]["structuredContent"]["item"]["project"],
        "override.proj"
    );

    // Send SIGTERM while stdin is still open.
    let pid = child.id() as libc::pid_t;
    // SAFETY: signal only our unreaped child.
    support::assert_os_ok(unsafe { libc::kill(pid, libc::SIGTERM) }, "kill");

    let status = support::wait::wait_for_exit(
        "taskvoice mcp to exit on SIGTERM while its stdin is open",
        &mut child,
    );
    assert!(
        status.success(),
        "expected clean exit on SIGTERM, got {status}"
    );
}

#[tokio::test]
async fn voice_file_with_no_project_ignores_git_repo_project() {
    if !task_installed() {
        return;
    }

    let asr_server = MockServer::start().await;
    let llm_server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "text": "Buy milk on the way home"
        })))
        .mount(&asr_server)
        .await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "message": {
                    "content": serde_json::to_string(&json!({
                        "items": [{
                            "kind": "todo",
                            "description": "Buy milk on the way home",
                            "tags": ["errands"]
                        }]
                    })).unwrap()
                }
            }]
        })))
        .mount(&llm_server)
        .await;

    let env = IsolatedEnv::new(
        &format!("{}/v1", asr_server.uri()),
        &format!("{}/v1", llm_server.uri()),
    );
    let wav_path = write_test_wav(&env.repo);

    let output = env
        .cmd()
        .args([
            "--no-project",
            "--yes",
            "--plain",
            "--json",
            "--file",
            wav_path.to_str().unwrap(),
        ])
        .output()
        .expect("run taskvoice --no-project");

    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let batch: Value = serde_json::from_slice(&output.stdout).expect("valid json output");
    assert_eq!(batch["items"].as_array().unwrap().len(), 1);
    assert_eq!(batch["items"][0]["project"], Value::Null);
    assert_eq!(batch["items"][0]["description"], "Buy milk on the way home");
    // Repo sync_markdown must not be created/touched when --no-project is used.
    assert!(!env.repo.join(".taskvoice/TASKS.md").exists());
}

/// Answer, once, a chat request that carries `focus` as custom instructions for `input` (the
/// prompt's section header), with `content` as the model's reply.
async fn answer_focused(llm_server: &MockServer, focus: &str, input: &str, content: Value) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("Custom instructions:"))
        .and(body_string_contains(focus))
        .and(body_string_contains(input))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "message": {
                    "content": serde_json::to_string(&content).unwrap()
                }
            }]
        })))
        .up_to_n_times(1)
        .mount(llm_server)
        .await;
}

/// `meeting --transcript sync.txt --focus "Emphasize API design decisions" --no-tasks`, which
/// must reach the LLM with its focus.
async fn meeting_with_focus(llm_server: &MockServer, env: &IsolatedEnv) {
    answer_focused(
        llm_server,
        "Emphasize API design decisions",
        "Meeting transcript:",
        json!({
            "title": "API Review",
            "summary": "Focused on API design decisions.",
            "key_decisions": ["Freeze v2 schema"],
            "discussion_topics": [],
            "open_questions": [],
            "items": []
        }),
    )
    .await;
    let transcript_path = env.repo.join("sync.txt");
    fs::write(
        &transcript_path,
        "Alice: We should freeze the v2 schema, and I am blocked on staging credentials.",
    )
    .unwrap();

    let meet_out = env
        .cmd()
        .args([
            "meeting",
            "--transcript",
            transcript_path.to_str().unwrap(),
            "--focus",
            "Emphasize API design decisions",
            "--no-tasks",
            "--plain",
            "--json",
        ])
        .output()
        .expect("run taskvoice meeting --focus");
    assert!(
        meet_out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&meet_out.stdout),
        String::from_utf8_lossy(&meet_out.stderr)
    );
}

#[tokio::test]
async fn text_focus_is_forwarded_to_the_llm_as_custom_instructions() {
    if !task_installed() {
        return;
    }
    let asr_server = MockServer::start().await;
    let llm_server = MockServer::start().await;
    answer_focused(
        &llm_server,
        "Focus on GPU memory regressions",
        "Utterance to structure:",
        json!({
            "items": [{
                "kind": "finding",
                "description": "Peak VRAM jumped by 4GB after RoPE change",
                "tags": ["gpu"]
            }]
        }),
    )
    .await;
    let env = IsolatedEnv::new(
        &format!("{}/v1", asr_server.uri()),
        &format!("{}/v1", llm_server.uri()),
    );

    let text_out = env
        .cmd()
        .args([
            "text",
            "--focus",
            "Focus on GPU memory regressions",
            "--yes",
            "--plain",
            "--json",
            "Peak VRAM jumped by 4GB after RoPE change",
        ])
        .output()
        .expect("run taskvoice text --focus");
    assert!(
        text_out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&text_out.stdout),
        String::from_utf8_lossy(&text_out.stderr)
    );
}

#[tokio::test]
async fn meeting_focus_is_forwarded_to_the_llm_as_custom_instructions() {
    if !task_installed() {
        return;
    }
    let asr_server = MockServer::start().await;
    let llm_server = MockServer::start().await;
    let env = IsolatedEnv::new(
        &format!("{}/v1", asr_server.uri()),
        &format!("{}/v1", llm_server.uri()),
    );
    meeting_with_focus(&llm_server, &env).await;
}

#[tokio::test]
async fn meeting_reprocess_focus_replaces_the_saved_one() {
    if !task_installed() {
        return;
    }
    let asr_server = MockServer::start().await;
    let llm_server = MockServer::start().await;
    let env = IsolatedEnv::new(
        &format!("{}/v1", asr_server.uri()),
        &format!("{}/v1", llm_server.uri()),
    );
    meeting_with_focus(&llm_server, &env).await;
    answer_focused(
        &llm_server,
        "Extract only blockers for Alice",
        "Meeting transcript:",
        json!({
            "title": "API Review (Alice Blockers)",
            "summary": "Focused on Alice's blockers.",
            "key_decisions": [],
            "discussion_topics": [],
            "open_questions": ["Alice blocked on staging credentials"],
            "items": []
        }),
    )
    .await;

    let reprocess_out = env
        .cmd()
        .args([
            "meeting",
            "reprocess",
            "latest",
            "--focus",
            "Extract only blockers for Alice",
            "--no-tasks",
            "--plain",
            "--json",
        ])
        .output()
        .expect("run taskvoice meeting reprocess --focus");
    assert!(
        reprocess_out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&reprocess_out.stdout),
        String::from_utf8_lossy(&reprocess_out.stderr)
    );
    let rep_json: Value = serde_json::from_slice(&reprocess_out.stdout).expect("valid json");
    assert_eq!(rep_json["meeting"]["title"], "API Review (Alice Blockers)");
}

#[test]
fn undo_warns_when_a_corrupt_trailing_history_line_is_skipped() {
    if !task_installed() {
        return;
    }
    // No ASR/LLM traffic: the URLs are never contacted by `undo`.
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let batch = json!({
        "batch_id": "cli-older-batch",
        "timestamp": "2026-12-01T00:00:00Z",
        "source": "test",
        "project": null,
        "finding_tag": "finding",
        "items": []
    });
    fs::write(
        env.state_dir.join("history.jsonl"),
        format!("{batch}\n{{\"batch_id\": \"newer-but-corrupt\n"),
    )
    .unwrap();

    // Human mode reports the damage on stderr.
    let dry_human = env.cmd().args(["undo", "--dry-run"]).output().unwrap();
    assert!(dry_human.status.success());
    let human_stderr = String::from_utf8_lossy(&dry_human.stderr);
    assert!(
        human_stderr.contains("undo history:")
            && human_stderr.contains("skipped 1 unreadable line"),
        "stderr: {human_stderr}"
    );

    // `--json` mode carries it in `history_warnings` and keeps stderr quiet.
    let dry = env
        .cmd()
        .args(["undo", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(dry.status.success());
    let dry_json: Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(dry_json["batch"]["batch_id"], "cli-older-batch");
    assert_eq!(dry_json["history_warnings"].as_array().unwrap().len(), 1);
    assert!(
        dry_json["history_warnings"][0]
            .as_str()
            .unwrap()
            .contains("skipped 1 unreadable line")
    );
    assert!(
        !String::from_utf8_lossy(&dry.stderr).contains("undo history:"),
        "stderr: {}",
        String::from_utf8_lossy(&dry.stderr)
    );

    let undo = env.cmd().args(["undo", "--json"]).output().unwrap();
    assert!(
        undo.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&undo.stderr)
    );
    let undo_json: Value = serde_json::from_slice(&undo.stdout).unwrap();
    assert_eq!(undo_json["batch_id"], "cli-older-batch");
    let warnings = undo_json["history_warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .contains("skipped 1 unreadable line")
    );
    let stderr = String::from_utf8_lossy(&undo.stderr);
    assert!(!stderr.contains("undo history:"), "stderr: {stderr}");
}

#[test]
fn done_with_yes_refuses_an_ambiguous_query_unless_first_is_given() {
    if !task_installed() {
        return;
    }
    // No ASR/LLM traffic: `add`, `done` and `today` never contact the URLs.
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    for description in [
        "Benchmark attention kernels",
        "Benchmark optimizer kernels",
        "Write related work",
    ] {
        let out = env
            .cmd()
            .args(["add", description, "--json"])
            .output()
            .unwrap();
        assert!(out.status.success());
    }
    let pending_descriptions = || -> Vec<String> {
        let out = env.cmd().args(["today", "--json"]).output().unwrap();
        assert!(out.status.success());
        let json: Value = serde_json::from_slice(&out.stdout).unwrap();
        json["ready"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["description"].as_str().unwrap().to_string())
            .collect()
    };

    // Ambiguous query with `--yes`: non-zero exit, candidates listed, nothing completed.
    let ambiguous = env
        .cmd()
        .args(["done", "benchmark", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(!ambiguous.status.success());
    let stderr = String::from_utf8_lossy(&ambiguous.stderr);
    assert!(
        stderr.contains("Benchmark attention kernels")
            && stderr.contains("Benchmark optimizer kernels")
            && stderr.contains("#1")
            && stderr.contains("#2")
            && stderr.contains("--first"),
        "stderr: {stderr}"
    );
    assert_eq!(pending_descriptions().len(), 3);

    // `--first` explicitly takes the top-ranked match.
    let first = env
        .cmd()
        .args(["done", "benchmark", "--first", "--json"])
        .output()
        .unwrap();
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first_json: Value = serde_json::from_slice(&first.stdout).unwrap();
    let completed = first_json["items"][0]["description"].as_str().unwrap();
    assert!(completed.starts_with("Benchmark"), "{first_json}");
    let remaining = pending_descriptions();
    assert_eq!(remaining.len(), 2);
    assert!(!remaining.iter().any(|d| d == completed));

    // A unique match with `--yes` still completes it.
    let unique = env
        .cmd()
        .args(["done", "related work", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(
        unique.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&unique.stderr)
    );
    let unique_json: Value = serde_json::from_slice(&unique.stdout).unwrap();
    assert_eq!(unique_json["items"][0]["description"], "Write related work");
    assert_eq!(pending_descriptions().len(), 1);
}

/// Put a substitute `task` first on `PATH` that fails whenever an argument contains `needle` and
/// otherwise runs the real `task` (still isolated by the `TASKRC`/`TASKDATA` that `cmd()` sets).
#[cfg(unix)]
fn path_with_task_failing_on(env: &IsolatedEnv, needle: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let real_task = Command::new("which")
        .arg("task")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap();
    let fake_bin_dir = env._tmp.path().join("failing-task-bin");
    fs::create_dir_all(&fake_bin_dir).unwrap();
    let fake_task = fake_bin_dir.join("task");
    fs::write(
        &fake_task,
        format!(
            "#!/bin/sh\ninput=''\nfor arg in \"$@\"; do [ \"$arg\" = import ] && input=$(cat); done\ncase \"$input $*\" in\n  *\"{needle}\"*) echo \"simulated task failure\" >&2; exit 1 ;;\nesac\nif [ -n \"$input\" ]; then printf '%s' \"$input\" | \"{real_task}\" \"$@\"; exit $?; fi\nexec \"{real_task}\" \"$@\"\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_task, fs::Permissions::from_mode(0o755)).unwrap();
    format!(
        "{}:{}",
        fake_bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

fn ready_descriptions(env: &IsolatedEnv) -> Vec<String> {
    let out = env.cmd().args(["today", "--json"]).output().unwrap();
    assert!(out.status.success());
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    let mut descriptions: Vec<String> = json["ready"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["description"].as_str().unwrap().to_string())
        .collect();
    descriptions.sort();
    descriptions
}

/// A meeting from a transcript with three tasks whose second one Taskwarrior refuses: the LLM
/// server, the environment and the failed `meeting --transcript --yes --json` run.
#[cfg(unix)]
async fn partially_committed_meeting() -> (MockServer, IsolatedEnv, std::process::Output) {
    let llm_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "message": {
                    "content": serde_json::to_string(&json!({
                        "title": "Kernel Sync",
                        "summary": "Planned the kernel benchmarks.",
                        "key_decisions": [],
                        "discussion_topics": [],
                        "open_questions": [],
                        "items": [
                            {"kind": "todo", "description": "Benchmark the fused kernel"},
                            {"kind": "todo", "description": "Profile memory traffic"},
                            {"kind": "todo", "description": "Write up kernel results"}
                        ]
                    })).unwrap()
                }
            }]
        })))
        .mount(&llm_server)
        .await;

    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm_server.uri()),
    );
    let transcript = env.repo.join("kernel-sync.txt");
    fs::write(
        &transcript,
        "We will benchmark, profile and write up the kernel.",
    )
    .unwrap();

    let partial = env
        .cmd()
        .env(
            "PATH",
            path_with_task_failing_on(&env, "Profile memory traffic"),
        )
        .args([
            "meeting",
            "--transcript",
            transcript.to_str().unwrap(),
            "--yes",
            "--json",
        ])
        .output()
        .unwrap();
    (llm_server, env, partial)
}

/// The only meeting's ID, from `meeting list --json`.
fn only_meeting_id(env: &IsolatedEnv) -> String {
    let list = env
        .cmd()
        .args(["meeting", "list", "--json"])
        .output()
        .unwrap();
    let list_json: Value = serde_json::from_slice(&list.stdout).unwrap();
    list_json[0]["id"].as_str().unwrap().to_string()
}

/// `meeting show <id> --json`.
fn show_meeting(env: &IsolatedEnv, meeting_id: &str) -> Value {
    let show = env
        .cmd()
        .args(["meeting", "show", meeting_id, "--json"])
        .output()
        .unwrap();
    serde_json::from_slice(&show.stdout).unwrap()
}

/// `meeting reprocess <id> --yes --json`: its JSON result.
fn reprocess_meeting(env: &IsolatedEnv, meeting_id: &str) -> Value {
    let reprocess = env
        .cmd()
        .args(["meeting", "reprocess", meeting_id, "--yes", "--json"])
        .output()
        .unwrap();
    assert!(
        reprocess.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&reprocess.stderr)
    );
    serde_json::from_slice(&reprocess.stdout).unwrap()
}

/// The second task fails: the first one is committed, the other two are not.
#[cfg(unix)]
#[tokio::test]
async fn meeting_partial_commit_keeps_the_tasks_before_the_failure_and_points_at_retry() {
    if !task_installed() {
        return;
    }
    let (_llm_server, env, partial) = partially_committed_meeting().await;
    let stderr = String::from_utf8_lossy(&partial.stderr);
    assert!(!partial.status.success(), "partial commit must fail");
    assert!(stderr.contains("1 task was saved, so"), "{stderr}");
    let saved = env.failed_captures();
    let name = saved[0].file_name().unwrap().to_string_lossy();
    assert!(
        stderr.contains(&format!("`taskvoice inbox {name}`")),
        "{stderr}"
    );
    assert_eq!(ready_descriptions(&env), ["Benchmark the fused kernel"]);

    // Discarding the rest through the inbox tells the meeting nothing waits any more, so the
    // meeting can be deleted, which it refuses before.
    let id = only_meeting_id(&env);
    let delete = || {
        let out = env.cmd().args(["meeting", "delete", &id, "--yes"]).output();
        out.unwrap()
    };
    let refused = delete();
    assert!(!refused.status.success(), "{refused:?}");
    let dropped = env.cmd().args(["inbox", &name, "--drop"]).output().unwrap();
    assert!(dropped.status.success(), "{dropped:?}");
    assert!(env.failed_captures().is_empty());
    let deleted = delete();
    assert!(deleted.status.success(), "{deleted:?}");
    assert_eq!(ready_descriptions(&env), ["Benchmark the fused kernel"]);
}

/// The session record holds the committed task.
#[cfg(unix)]
#[tokio::test]
async fn meeting_partial_commit_records_the_committed_task_in_the_session() {
    if !task_installed() {
        return;
    }
    let (_llm_server, env, _) = partially_committed_meeting().await;
    let record = show_meeting(&env, &only_meeting_id(&env));
    assert_eq!(record["committed_task_count"], 1);
    assert_eq!(record["committed_uuids"].as_array().unwrap().len(), 1);
}

/// Exactly the two uncommitted tasks are saved for `retry`, with the meeting's project.
#[cfg(unix)]
#[tokio::test]
async fn meeting_partial_commit_saves_exactly_the_uncommitted_tasks_for_retry() {
    if !task_installed() {
        return;
    }
    let (_llm_server, env, _) = partially_committed_meeting().await;
    let meeting_id = only_meeting_id(&env);
    let retry_list = env
        .cmd()
        .args(["retry", "--list", "--json"])
        .output()
        .unwrap();
    let retry_json: Value = serde_json::from_slice(&retry_list.stdout).unwrap();
    assert_eq!(retry_json.as_array().unwrap().len(), 1);
    assert_eq!(retry_json[0]["kind"], "items");
    assert_eq!(retry_json[0]["meta"]["stage"], "commit_partial");
    assert_eq!(retry_json[0]["meta"]["project"], "paper.ablation");
    assert_eq!(retry_json[0]["meta"]["meeting_id"], meeting_id.as_str());
    let saved = PathBuf::from(retry_json[0]["path"].as_str().unwrap());
    let saved_descriptions: Vec<String> = taskvoice::testing::read_failed_items(&saved)
        .unwrap()
        .into_iter()
        .map(|i| i.description)
        .collect();
    assert_eq!(
        saved_descriptions,
        ["Profile memory traffic", "Write up kernel results"]
    );
}

/// `meeting reprocess` without `--recommit` does not create the committed task again.
#[cfg(unix)]
#[tokio::test]
async fn reprocessing_a_partly_committed_meeting_does_not_commit_its_task_again() {
    if !task_installed() {
        return;
    }
    let (_llm_server, env, _) = partially_committed_meeting().await;
    let reprocess_json = reprocess_meeting(&env, &only_meeting_id(&env));
    assert!(reprocess_json["committed_batch"].is_null());
    assert_eq!(ready_descriptions(&env), ["Benchmark the fused kernel"]);
}

/// After a reprocess, `retry` commits only the remainder, with the meeting's link like the
/// first task, and records it in the meeting session, so `reprocess` will not propose it again.
#[cfg(unix)]
#[tokio::test]
async fn retrying_a_partly_committed_meeting_commits_the_rest_linked_to_the_meeting() {
    if !task_installed() {
        return;
    }
    let (_llm_server, env, _) = partially_committed_meeting().await;
    let meeting_id = only_meeting_id(&env);
    reprocess_meeting(&env, &meeting_id);

    let retry = env
        .cmd()
        .args(["retry", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(
        retry.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&retry.stderr)
    );
    assert_eq!(
        ready_descriptions(&env),
        [
            "Benchmark the fused kernel",
            "Profile memory traffic",
            "Write up kernel results"
        ]
    );

    // The retried tasks carry the meeting's link like the first one did.
    let export = Command::new("task")
        .env("TASKRC", &env.taskrc)
        .env("TASKDATA", &env.taskdata)
        .args(["rc.verbose=nothing", "export"])
        .output()
        .unwrap();
    assert!(export.status.success());
    let tasks: Vec<Value> = serde_json::from_slice(&export.stdout).unwrap();
    let meeting_links = |task: &Value| -> Vec<String> {
        task["annotations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a["description"].as_str())
            .filter(|d| d.starts_with("meeting: Kernel Sync"))
            .map(ToString::to_string)
            .collect()
    };
    let first_link = tasks
        .iter()
        .find(|t| t["description"] == "Benchmark the fused kernel")
        .map(meeting_links)
        .unwrap();
    assert_eq!(first_link.len(), 1, "{tasks:?}");
    for description in ["Profile memory traffic", "Write up kernel results"] {
        let task = tasks
            .iter()
            .find(|t| t["description"] == description)
            .unwrap();
        assert_eq!(meeting_links(task), first_link, "{task}");
    }

    // ...and are recorded in the meeting session, so `reprocess` will not propose them again.
    let record = show_meeting(&env, &meeting_id);
    assert_eq!(record["committed_task_count"], 3);
    let mut recorded: Vec<String> = record["committed_uuids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u.as_str().unwrap().to_string())
        .collect();
    recorded.sort();
    let mut committed: Vec<String> = tasks
        .iter()
        .map(|t| t["uuid"].as_str().unwrap().to_string())
        .collect();
    committed.sort();
    assert_eq!(recorded, committed);
}

#[tokio::test]
async fn inbox_tag_marks_yes_captures_but_not_direct_commands() {
    if !task_installed() {
        return;
    }

    let llm_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "message": {
                    "content": r#"{"items":[{"kind":"todo","description":"Rerun the ablation"}]}"#
                }
            }]
        })))
        .mount(&llm_server)
        .await;

    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm_server.uri()),
    );
    let config = fs::read_to_string(&env.config_path).unwrap();
    fs::write(
        &env.config_path,
        config.replace("[behavior]\n", "[behavior]\ninbox_tag = \"inbox\"\n"),
    )
    .unwrap();

    let capture = env
        .cmd()
        .args(["text", "rerun the ablation", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(
        capture.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&capture.stderr)
    );
    let added = env
        .cmd()
        .args(["add", "Typed by hand", "--json"])
        .output()
        .unwrap();
    assert!(added.status.success());

    let export = Command::new("task")
        .env("TASKRC", &env.taskrc)
        .env("TASKDATA", &env.taskdata)
        .args(["rc.verbose=nothing", "export"])
        .output()
        .unwrap();
    assert!(export.status.success());
    let tasks: Vec<Value> = serde_json::from_slice(&export.stdout).unwrap();
    let tags_of = |description: &str| -> Vec<String> {
        let task = tasks
            .iter()
            .find(|t| t["description"] == description)
            .unwrap_or_else(|| panic!("no task `{description}` in {tasks:?}"));
        task["tags"]
            .as_array()
            .map(|tags| {
                tags.iter()
                    .map(|t| t.as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default()
    };
    assert!(tags_of("Rerun the ablation").contains(&"inbox".to_string()));
    assert!(!tags_of("Typed by hand").contains(&"inbox".to_string()));
}

/// Wait up to `limit` for `child` to exit. Tests that check a command ends instead of waiting
/// for a slow server keep `limit` below the 15 s an [`IsolatedEnv`] gives the server to answer.
#[cfg(unix)]
fn wait_with_deadline(
    child: &mut std::process::Child,
    limit: std::time::Duration,
) -> Option<std::process::ExitStatus> {
    let deadline = std::time::Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Wait until `server` has received a request, i.e. the child is in the middle of that call.
#[cfg(unix)]
async fn wait_for_request(server: &MockServer) {
    support::wait::wait_for_async("the request", || async {
        let requests = server.received_requests().await?;
        (!requests.is_empty()).then_some(())
    })
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_during_retry_transcription_keeps_the_capture_and_exits_non_zero() {
    let asr_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "text": "never arrives" }))
                .set_delay(std::time::Duration::from_secs(60)),
        )
        .mount(&asr_server)
        .await;
    let env = IsolatedEnv::new(
        &format!("{}/v1", asr_server.uri()),
        &support::net::unreachable_url(),
    );
    let wav = encode_mono_wav_i16(&vec![0.1_f32; 1600], 16_000).unwrap();
    let saved = save_failed_audio_with_meta(&env.state_dir, &wav, None).unwrap();

    let mut child = env
        .cmd()
        .args(["retry", "--yes"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_request(&asr_server).await;
    // SAFETY: signal only our unreaped child.
    let result = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    support::assert_os_ok(result, "kill");
    let status = wait_with_deadline(&mut child, std::time::Duration::from_secs(10))
        .expect("retry must end promptly on SIGTERM");
    let mut stderr = String::new();
    std::io::Read::read_to_string(child.stderr.as_mut().unwrap(), &mut stderr).unwrap();
    // Exit code 1 (not death by signal) shows the handler ran and the flow ended normally.
    assert_eq!(status.code(), Some(1), "{status} {stderr}");
    assert!(stderr.contains("stopped by SIGTERM"), "{stderr}");
    assert!(saved.exists(), "the capture being retried must be kept");

    let list = env
        .cmd()
        .args(["retry", "--list", "--json"])
        .output()
        .unwrap();
    let listed: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["path"], saved.to_str().unwrap());
}

#[tokio::test]
async fn retrying_a_failed_spoken_question_answers_it_and_never_creates_tasks() {
    if !task_installed() {
        return;
    }
    const QUESTION: &str = "What is still due for the paper this week?";
    // Only in the structuring system prompt, never in a question-answering request.
    const STRUCTURING_MARKER: &str = "structured Taskwarrior actions";

    let asr_server = MockServer::start().await;
    let llm_server = MockServer::start().await;
    // The first retry's transcription fails (HTTP 400 is not retried); the next one succeeds.
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(400).set_body_string("bad audio"))
        .up_to_n_times(1)
        .mount(&asr_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "text": QUESTION })))
        .mount(&asr_server)
        .await;
    // Structuring would turn the question into a task; it must never be asked.
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains(STRUCTURING_MARKER))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"content":
                r#"{"items":[{"kind":"todo","description":"What is still due for the paper","tags":[]}]}"#
            }}]
        })))
        .expect(0)
        .mount(&llm_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains(QUESTION))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"content": "Nothing is due in `paper.ablation` this week."}}]
        })))
        .mount(&llm_server)
        .await;

    let env = IsolatedEnv::new(
        &format!("{}/v1", asr_server.uri()),
        &format!("{}/v1", llm_server.uri()),
    );
    let wav = encode_mono_wav_i16(&vec![0.1_f32; 1600], 16_000).unwrap();
    let meta = FailedCaptureMeta {
        project: Some("paper.ablation".into()),
        cwd: env.repo.clone(),
        stage: "ask_asr".into(),
        created_at: Utc::now(),
        instructions: None,
        meeting_id: None,
        source_annotation: None,
        clipboard: None,
        captured_at: None,
        kind: Default::default(),
    };
    let saved = save_failed_audio_with_meta(&env.state_dir, &wav, Some(&meta)).unwrap();
    let task_count = || {
        let export = Command::new("task")
            .env("TASKRC", &env.taskrc)
            .env("TASKDATA", &env.taskdata)
            .args(["rc.verbose=nothing", "export"])
            .output()
            .unwrap();
        assert!(export.status.success());
        serde_json::from_slice::<Vec<Value>>(&export.stdout)
            .unwrap()
            .len()
    };

    // `retry --list` says the saved recording is a question.
    let list = env.cmd().args(["retry", "--list"]).output().unwrap();
    let listed = String::from_utf8_lossy(&list.stdout);
    assert!(listed.contains("[question]"), "{listed}");
    // The step that failed is in words (the stage is in `--json`).
    assert!(
        listed.contains("the speech server could not transcribe it"),
        "{listed}"
    );

    // A failed attempt keeps the question. Answering needs no confirmation: without `--yes` it
    // still reaches transcription.
    let failed = env
        .cmd()
        .args(["retry", "--json"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!failed.status.success());
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(stderr.contains("HTTP 400"), "{stderr}");
    assert!(saved.exists() && meta_path_for(&saved).exists());

    // The next attempt answers it and removes it. `--yes` would commit proposed items without
    // review, so a question wrongly structured into tasks would show up in Taskwarrior.
    let answered = env
        .cmd()
        .args(["retry", "--yes", "--json"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        answered.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&answered.stderr)
    );
    let answer: Value = serde_json::from_slice(&answered.stdout).unwrap();
    assert!(
        answer["answer_markdown"]
            .as_str()
            .unwrap()
            .contains("Nothing is due"),
        "{answer}"
    );
    assert!(!saved.exists() && !meta_path_for(&saved).exists());

    assert_eq!(task_count(), 0, "a question must never become a task");
    let requests = llm_server.received_requests().await.unwrap();
    assert!(!requests.is_empty());
    assert!(
        requests
            .iter()
            .all(|r| !String::from_utf8_lossy(&r.body).contains(STRUCTURING_MARKER)),
        "the structuring endpoint was called"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sighup_during_text_structuring_exits_non_zero_instead_of_dying() {
    let llm_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": "{\"items\":[]}"}}]}))
                .set_delay(std::time::Duration::from_secs(60)),
        )
        .mount(&llm_server)
        .await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm_server.uri()),
    );

    let mut child = env
        .cmd()
        .args(["text", "--yes", "email the reviewers"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_request(&llm_server).await;
    // SAFETY: signal only our unreaped child.
    let result = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGHUP) };
    support::assert_os_ok(result, "kill");
    let status = wait_with_deadline(&mut child, std::time::Duration::from_secs(10))
        .expect("text must end promptly on SIGHUP");
    let mut stderr = String::new();
    std::io::Read::read_to_string(child.stderr.as_mut().unwrap(), &mut stderr).unwrap();
    assert_eq!(status.code(), Some(1), "{status} {stderr}");
    assert!(stderr.contains("stopped by SIGHUP"), "{stderr}");
}

#[test]
fn retry_never_sees_a_capture_still_being_processed_but_recovers_one_whose_process_died() {
    use taskvoice::testing::{InFlightCapture, processing_dir};

    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let listed = |env: &IsolatedEnv| -> Vec<Value> {
        let out = env
            .cmd()
            .args(["retry", "--list", "--json"])
            .output()
            .unwrap();
        assert!(out.status.success());
        serde_json::from_slice::<Value>(&out.stdout)
            .unwrap()
            .as_array()
            .unwrap()
            .clone()
    };
    let meta = FailedCaptureMeta {
        project: Some("paper.ablation".into()),
        cwd: env.repo.clone(),
        stage: "processing".into(),
        created_at: Utc::now(),
        instructions: None,
        meeting_id: None,
        source_annotation: None,
        clipboard: None,
        captured_at: None,
        kind: Default::default(),
    };

    // This test process owns the capture: `retry --list` and `retry --drop` cannot touch it.
    let live = InFlightCapture::begin_with_audio(&env.state_dir, b"RIFFlive", &meta).unwrap();
    assert!(listed(&env).is_empty());
    let drop_out = env.cmd().args(["retry", "--drop"]).output().unwrap();
    assert!(drop_out.status.success());
    assert!(live.path().join("audio.wav").exists());
    live.remove().unwrap();

    // A capture left behind by a process that died (its lock file is free) becomes retryable.
    let orphan = processing_dir(&env.state_dir).join("20261210-101500-000-abc123");
    fs::create_dir_all(&orphan).unwrap();
    fs::write(orphan.join("owner.lock"), "").unwrap();
    fs::write(orphan.join("meta.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
    fs::write(orphan.join("audio.wav"), b"RIFForphan").unwrap();
    let recovered = listed(&env);
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0]["kind"], "audio");
    assert_eq!(recovered[0]["meta"]["stage"], "interrupted");
    assert_eq!(recovered[0]["meta"]["project"], "paper.ablation");
    assert_eq!(
        fs::read(recovered[0]["path"].as_str().unwrap()).unwrap(),
        b"RIFForphan"
    );
    assert!(!orphan.exists());
}

/// A substitute `task` (a shell script) for one test, in its own directory.
#[cfg(unix)]
fn task_substitute(env: &IsolatedEnv, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = env._tmp.path().join("substitute-task-bin");
    fs::create_dir_all(&dir).unwrap();
    let task = dir.join("task");
    fs::write(&task, script).unwrap();
    fs::set_permissions(&task, fs::Permissions::from_mode(0o755)).unwrap();
    task
}

#[cfg(unix)]
#[tokio::test]
async fn metrics_match_native_calls_for_automatic_capture_items_retry_and_ask() {
    if !task_installed() {
        return;
    }
    let llm = MockServer::start().await;
    let items = r#"{"items":[{"kind":"todo","description":"Verify the timing report"}]}"#;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message":{"content":items}}]
        })))
        .mount(&llm)
        .await;
    let env = IsolatedEnv::new("unused", &format!("{}/v1", llm.uri()));
    // Taskwarrior creates its store on first use. Reads that run side by side on a store that
    // does not exist yet can race to create it, and the failed one runs again: this count is
    // about a store in use.
    env.task(&["count"]);
    // taskvoice passes none of its own variables to `task`, so the log's path is written in.
    let task = task_substitute(
        &env,
        &format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nexec task \"$@\"\n",
            env.state_dir.join("native-calls").display()
        ),
    );
    let queue = env.state_dir.join("failed");
    fs::create_dir_all(&queue).unwrap();
    fs::write(queue.join("saved.items.json"), items).unwrap();
    for args in [
        &["text", "Verify the timing report", "--plain", "--yes"][..],
        &["retry", "--yes", "--json"],
        &["ask", "What needs checking?", "--plain", "--timings"],
    ] {
        let log = env.state_dir.join("native-calls");
        fs::write(&log, "").unwrap();
        let out = env
            .cmd()
            .args(args)
            .env("TASKVOICE_TASK_BIN", &task)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?} {out:?}");
        let calls = fs::read_to_string(log).unwrap();
        let records = taskvoice::testing::load_perf_records(&env.state_dir);
        let rec = records.last().unwrap();
        assert_eq!(rec.task_calls, calls.lines().count(), "{args:?} {calls}");
        assert!(rec.ms.snapshot.is_some());
        assert_eq!(rec.ms.llm.is_some(), args[0] != "retry");
        if args[0] == "ask" {
            assert_eq!(rec.task_calls, 2);
            assert!(rec.ms.commit.is_none());
            let timing = String::from_utf8_lossy(&out.stderr);
            assert!(
                timing.contains("snapshot ")
                    && timing.contains("model ")
                    && timing.contains("2 task calls"),
                "{timing}"
            );
        } else {
            // Only Markdown sync needs completed findings on these paths.
            assert_eq!(calls.matches("status:completed").count(), 1, "{calls}");
            assert_eq!(calls.matches("status:pending").count(), 2, "{calls}");
            assert!(rec.ms.sync_md.is_some() && rec.ms.commit.is_some());
        }
    }
}

#[cfg(unix)]
#[test]
fn status_and_today_point_at_failed_captures_waiting_for_retry() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    // Every export is empty: the counts here come from the state directory only.
    let task = task_substitute(&env, "#!/bin/sh\necho '[]'\n");
    let run = |args: &[&str]| -> String {
        let out = env
            .cmd()
            .env("TASKVOICE_TASK_BIN", &task)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let json_count = |args: &[&str]| -> Value {
        serde_json::from_str::<Value>(&run(args)).unwrap()["failed_captures"].clone()
    };

    assert!(!run(&["status"]).contains("inbox"));
    assert!(!run(&["status", "--oneline"]).contains("inbox"));
    assert_eq!(json_count(&["status", "--json"]), json!(0));
    assert!(!run(&["today", "--plain"]).contains("inbox"));
    assert_eq!(json_count(&["today", "--json"]), json!(0));

    let meta = FailedCaptureMeta {
        project: Some("paper.ablation".into()),
        cwd: env.repo.clone(),
        stage: "asr".into(),
        created_at: Utc::now(),
        instructions: None,
        meeting_id: None,
        source_annotation: None,
        clipboard: None,
        captured_at: None,
        kind: Default::default(),
    };
    save_failed_audio_with_meta(&env.state_dir, b"RIFFone", Some(&meta)).unwrap();
    save_failed_audio_with_meta(&env.state_dir, b"RIFFtwo", Some(&meta)).unwrap();

    // A queued capture beside the failed ones: `status` counts them together, with one command.
    let queued = env
        .state_dir
        .join("failed/20261222-093000-000-aaaaaa.inbox.json");
    fs::write(
        &queued,
        r#"{"v": 1, "source": "hotkey", "transcript": "email the reviewers"}"#,
    )
    .unwrap();
    let status = run(&["status"]);
    assert!(
        status.contains("⚠ 3 captures wait in the inbox: run `taskvoice inbox`"),
        "{status}"
    );
    assert_eq!(status.matches("capture").count(), 1, "{status}");
    let counts: Value = serde_json::from_str(&run(&["status", "--json"])).unwrap();
    assert_eq!(
        (&counts["failed_captures"], &counts["inbox"]),
        (&json!(2), &json!(1))
    );
    fs::remove_file(&queued).unwrap();
    let oneline = run(&["status", "--oneline"]);
    assert!(
        oneline.contains("⚠ 2 in inbox (taskvoice inbox)"),
        "{oneline}"
    );
    assert_eq!(oneline.lines().count(), 1, "{oneline}");
    assert_eq!(json_count(&["status", "--json"]), json!(2));
    let today = run(&["today", "--plain"]);
    assert!(
        today
            .trim_end()
            .ends_with("⚠ 2 captures wait in the inbox: run `taskvoice inbox`"),
        "{today}"
    );
    assert_eq!(json_count(&["today", "--json"]), json!(2));

    // A chpwd hook shows waiting captures even with no tasks, and stays silent in its cooldown.
    let first = run(&["status", "--oneline", "--cooldown", "60m"]);
    assert!(first.contains("2 in inbox"), "{first}");
    assert_eq!(run(&["status", "--oneline", "--cooldown", "60m"]), "");
    // Listing for `status` moves nothing.
    assert_eq!(
        fs::read_dir(env.state_dir.join("failed")).unwrap().count(),
        4
    );
}

#[cfg(unix)]
#[tokio::test]
async fn text_capture_says_when_taskwarrior_could_not_be_read() {
    let llm_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"content":
                r#"{"items":[{"kind":"todo","description":"Mark the benchmark task done"}]}"#
            }}]
        })))
        .mount(&llm_server)
        .await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm_server.uri()),
    );
    let task = task_substitute(
        &env,
        "#!/bin/sh\necho \"simulated export failure\" >&2\nexit 1\n",
    );

    let out = env
        .cmd()
        .env("TASKVOICE_TASK_BIN", &task)
        .args(["--plain", "text", "--yes", "mark the benchmark task done"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    // Committing fails as well, but the user learns before that why no task was matched.
    assert!(!out.status.success(), "{stderr}");
    let warning = stderr
        .lines()
        .find(|l| l.contains("could not read your Taskwarrior open tasks"))
        .unwrap_or_else(|| panic!("no workspace warning in:\n{stderr}"));
    assert!(warning.contains("simulated export failure"), "{warning}");
}

#[cfg(unix)]
#[tokio::test]
async fn json_capture_output_carries_the_taskwarrior_read_warning() {
    if !task_installed() {
        return;
    }
    let llm_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"content":
                r#"{"items":[{"kind":"todo","description":"Email the reviewers"}]}"#
            }}]
        })))
        .mount(&llm_server)
        .await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm_server.uri()),
    );
    // Reading open tasks fails; committing works.
    let path_env = path_with_task_failing_on(&env, "status:pending");

    let out = env
        .cmd()
        .env("PATH", path_env)
        .args(["--json", "text", "--yes", "email the reviewers"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["items"][0]["description"], "Email the reviewers");
    let warnings = json["warnings"].as_array().expect("warnings in the output");
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .starts_with("could not read your Taskwarrior open tasks"),
        "{warnings:?}"
    );
}

#[tokio::test]
async fn text_json_without_yes_is_refused_before_the_llm_is_called() {
    let llm_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"content":
                r#"{"items":[{"kind":"todo","description":"Email the reviewers"}]}"#
            }}]
        })))
        .mount(&llm_server)
        .await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm_server.uri()),
    );

    let out = env
        .cmd()
        .args(["text", "email the reviewers", "--json"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success(), "must not succeed without --yes");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("`--json`"), "{stderr}");
    assert!(stderr.contains("pass --yes"), "{stderr}");
    assert!(out.stdout.is_empty(), "nothing on stdout");
    assert!(
        llm_server.received_requests().await.unwrap().is_empty(),
        "the LLM must not be called for a result that could not be committed"
    );
    assert!(
        !env.state_dir.join("failed").exists()
            || fs::read_dir(env.state_dir.join("failed"))
                .unwrap()
                .next()
                .is_none(),
        "nothing to retry: the text was never processed"
    );
}

#[test]
fn flags_that_would_be_ignored_are_usage_errors() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let out = env
        .cmd()
        .args(["--file", "/nonexistent.wav", "status", "--oneline"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty(), "status must not run");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("`status` does not read an audio file"),
        "{stderr}"
    );
}

#[test]
fn a_missing_config_file_is_reported_once_with_a_pointer_to_init() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let missing = env.state_dir.join("no-such-config.toml");
    let out = env
        .cmd()
        .arg("--config")
        .arg(&missing)
        .args(["perf"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.matches("No such file or directory").count(),
        1,
        "the cause is printed once: {stderr}"
    );
    assert!(stderr.contains("taskvoice init --config"), "{stderr}");
}

#[test]
fn config_warnings_go_to_stderr_but_never_into_json_or_the_status_hook() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let mut config = fs::read_to_string(&env.config_path).unwrap();
    config.push_str("\n[llmm]\nmodel = \"x\"\n\n[behaviour]\nnotify = false\n");
    fs::write(&env.config_path, config).unwrap();

    let run = |args: &[&str]| {
        env.cmd()
            .env("TASKVOICE_ASR_TIMEOUT_SECS", "sixty")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };

    let human = run(&["perf"]);
    assert!(human.status.success());
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert_eq!(stderr.matches("[llmm]").count(), 1, "{stderr}");
    assert!(
        stderr.contains("[behaviour]` (did you mean `behavior`?)"),
        "{stderr}"
    );
    assert_eq!(
        stderr.matches("TASKVOICE_ASR_TIMEOUT_SECS").count(),
        1,
        "{stderr}"
    );
    assert!(
        !stderr.contains("sixty"),
        "values are never printed: {stderr}"
    );

    let json = run(&["perf", "--json"]);
    assert!(json.status.success());
    assert!(
        json.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&json.stderr)
    );
    serde_json::from_slice::<Value>(&json.stdout).expect("stdout stays pure JSON");

    if task_installed() {
        let hook = run(&["status", "--oneline"]);
        assert!(hook.status.success());
        assert!(
            hook.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&hook.stderr)
        );
    }
}

#[test]
fn digest_summarize_without_an_llm_still_prints_the_digest() {
    if !task_installed() {
        return;
    }
    // Nothing listens on port 9: the LLM is unavailable.
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let note = env
        .cmd()
        .args(["note", "AdamW lr=1e-2 diverged on fp16", "--json"])
        .output()
        .unwrap();
    assert!(
        note.status.success(),
        "{}",
        String::from_utf8_lossy(&note.stderr)
    );

    let human = env.cmd().args(["digest", "--summarize"]).output().unwrap();
    assert!(
        human.status.success(),
        "{}",
        String::from_utf8_lossy(&human.stderr)
    );
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(
        stdout.contains("AdamW lr=1e-2 diverged on fp16"),
        "{stdout}"
    );
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(stderr.contains("no summary"), "{stderr}");

    let json = env
        .cmd()
        .args(["digest", "--summarize", "--json"])
        .output()
        .unwrap();
    assert!(json.status.success());
    let digest: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert!(digest["summary"].is_null());
    assert!(
        digest["summary_warning"]
            .as_str()
            .is_some_and(|w| w.contains("no summary")),
        "{digest}"
    );
    assert_eq!(digest["findings"].as_array().unwrap().len(), 1);
}

#[test]
fn yes_json_includes_llm_fallback_warning() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let out = env
        .cmd()
        // `--yes` alone keeps the capture for `retry` instead.
        .args([
            "text",
            "Fallback warning check",
            "--yes",
            "--json",
            "--allow-fallback",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: Value = serde_json::from_slice(&out.stdout).expect("stdout must be valid JSON");
    assert_eq!(payload["items"].as_array().unwrap().len(), 1);
    let warnings = payload["warnings"]
        .as_array()
        .expect("LLM fallback warning must appear in JSON warnings");
    assert!(
        warnings
            .iter()
            .filter_map(Value::as_str)
            .any(|w| w.contains("language model")),
        "expected a warning about the language model in {warnings:?}"
    );
}

#[test]
fn retry_drop_without_name_requires_confirmation_and_retry_honors_project_scope() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let meta = FailedCaptureMeta {
        project: Some("paper.ablation".into()),
        cwd: env.repo.clone(),
        stage: "commit".into(),
        created_at: Utc::now(),
        instructions: None,
        meeting_id: None,
        source_annotation: None,
        clipboard: None,
        captured_at: None,
        kind: Default::default(),
    };
    let saved = taskvoice::testing::save_failed_transcript_with_meta(
        &env.state_dir,
        "Check unnamed drop confirmation",
        Some(&meta),
    )
    .unwrap();

    // Non-interactive `retry --drop` without NAME or --yes refuses and preserves the capture.
    let refused = env
        .cmd()
        .args(["retry", "--drop"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("--yes"), "{stderr}");
    assert!(
        saved.exists(),
        "capture must stay intact when drop is refused"
    );

    // `--json` without NAME or --yes also refuses.
    let refused_json = env
        .cmd()
        .args(["retry", "--drop", "--json"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!refused_json.status.success());
    assert!(saved.exists());

    // Passing `--yes` drops the newest capture cleanly.
    let dropped = env
        .cmd()
        .args(["retry", "--drop", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(
        dropped.status.success(),
        "{}",
        String::from_utf8_lossy(&dropped.stderr)
    );
    assert!(!saved.exists());

    // `retry --no-project` overrides a saved project.
    let _saved_proj = taskvoice::testing::save_failed_transcript_with_meta(
        &env.state_dir,
        "Retry without project override",
        Some(&meta),
    )
    .unwrap();
    let retry_no_proj = env
        .cmd()
        // The LLM is unreachable: commit the raw words, as 0.1.1 did.
        .args([
            "retry",
            "--no-project",
            "--yes",
            "--json",
            "--allow-fallback",
        ])
        .output()
        .unwrap();
    assert!(
        retry_no_proj.status.success(),
        "{}",
        String::from_utf8_lossy(&retry_no_proj.stderr)
    );
    let payload: Value = serde_json::from_slice(&retry_no_proj.stdout).unwrap();
    assert!(
        payload["items"][0]["project"].is_null(),
        "expected global task when retrying with --no-project, got {payload}"
    );

    // A capture saved globally (`project: None`) inside a Git repo stays global on bare `retry`.
    let global_meta = FailedCaptureMeta {
        project: None,
        cwd: env.repo.clone(),
        stage: "commit".into(),
        created_at: Utc::now(),
        instructions: None,
        meeting_id: None,
        source_annotation: None,
        clipboard: None,
        captured_at: None,
        kind: Default::default(),
    };
    let _saved_global = taskvoice::testing::save_failed_transcript_with_meta(
        &env.state_dir,
        "Retry stays global",
        Some(&global_meta),
    )
    .unwrap();
    let retry_global = env
        .cmd()
        .args(["retry", "--yes", "--json", "--allow-fallback"])
        .output()
        .unwrap();
    assert!(
        retry_global.status.success(),
        "{}",
        String::from_utf8_lossy(&retry_global.stderr)
    );
    let payload: Value = serde_json::from_slice(&retry_global.stdout).unwrap();
    assert!(
        payload["items"][0]["project"].is_null(),
        "expected saved global capture to stay global on retry, got {payload}"
    );
}

#[cfg(unix)]
#[test]
fn doctor_plain_prints_header_once_on_stdout_only() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let task = task_substitute(
        &env,
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo '3.4.0'; else echo '[]'; fi\n",
    );
    let out = env
        .cmd()
        .env("TASKVOICE_TASK_BIN", &task)
        .args(["doctor", "--plain", "--skip-mic"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stdout.matches("◆ taskvoice doctor").count(),
        1,
        "stdout should contain header exactly once:\n{stdout}"
    );
    assert_eq!(
        stderr.matches("◆ taskvoice doctor").count(),
        0,
        "stderr must not repeat header in --plain mode:\n{stderr}"
    );
}

/// Write `bytes` to `dir/name` and date it a minute back, past the time a syncing file needs.
fn settled_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, bytes).unwrap();
    age(&path);
    path
}

fn age(path: &Path) {
    let minute_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(minute_ago)
        .unwrap();
}

fn folder_snapshot(dir: &Path) -> Vec<(String, Option<Vec<u8>>, std::time::SystemTime)> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .map(|path| {
            let meta = fs::symlink_metadata(&path).unwrap();
            let bytes =
                (meta.is_file() && meta.len() < 1024 * 1024).then(|| fs::read(&path).unwrap());
            (
                path.file_name().unwrap().to_string_lossy().into_owned(),
                bytes,
                meta.modified().unwrap(),
            )
        })
        .collect();
    files.sort();
    files
}

fn names(list: &Value, key: &str) -> Vec<String> {
    let mut names: Vec<String> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry[key].as_str().unwrap().to_string())
        .collect();
    names.sort();
    names
}

/// `taskvoice import DIR` queues each new recording once, as words waiting in the
/// inbox; files that may still be syncing, symbolic links and oversized files wait or are left
/// alone, a failed transcription is tried again next time, the folder is never changed, and a
/// ledger from a newer taskvoice stops the import before anything is sent.
#[tokio::test]
async fn phone_recordings_are_imported_once_and_the_folder_is_left_alone() {
    let asr_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .and(BodyBytesContains(b"BROKEN".to_vec()))
        .respond_with(ResponseTemplate::new(400).set_body_string("unsupported file"))
        .with_priority(1)
        .mount(&asr_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"text": "call the plumber about the leak"})),
        )
        .mount(&asr_server)
        .await;
    let env = IsolatedEnv::new(
        &format!("{}/v1", asr_server.uri()),
        &support::net::unreachable_url(),
    );
    let phone = env._tmp.path().join("phone");
    fs::create_dir_all(&phone).unwrap();
    let wav = encode_mono_wav_i16(&vec![0.1_f32; 1600], 16_000).unwrap();
    settled_file(&phone, "memo-1.wav", &wav);
    settled_file(&phone, "Memo 2.M4A", b"fake m4a audio");
    settled_file(&phone, "broken.m4a", b"BROKEN audio");
    settled_file(&phone, "notes.txt", b"not a recording");
    settled_file(&phone, ".memo-3.m4a.icloud", b"placeholder");
    settled_file(&phone, "empty.wav", b"");
    fs::write(phone.join("fresh.wav"), b"still arriving").unwrap();
    let big = fs::File::create(phone.join("big.wav")).unwrap();
    big.set_len(26 * 1024 * 1024).unwrap();
    drop(big);
    age(&phone.join("big.wav"));
    std::os::unix::fs::symlink(phone.join("memo-1.wav"), phone.join("link.wav")).unwrap();
    let mkfifo = Command::new("mkfifo")
        .arg(phone.join("stream.wav"))
        .status()
        .unwrap();
    assert!(mkfifo.success());
    // A tiny WAV whose header says 1 Hz would convert to more than two hours.
    let one_hz = encode_mono_wav_i16(&vec![0.0_f32; 7_201], 1).unwrap();
    let one_hz = settled_file(&phone, "header-lies.wav", &one_hz);
    let before = folder_snapshot(&phone);
    let import = |env: &IsolatedEnv| {
        let out = env
            .cmd()
            .args(["--json", "import"])
            .arg(&phone)
            .output()
            .unwrap();
        let report: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|err| panic!("{err}: {out:?}"));
        (
            out.status.code(),
            report,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let (code, report, stderr) = import(&env);
    assert_eq!(
        code,
        Some(1),
        "a failed transcription is reported: {report}"
    );
    assert!(
        stderr.contains("1 recording could not be imported"),
        "{stderr}"
    );
    assert_eq!(
        names(&report["imported"], "file"),
        ["Memo 2.M4A", "memo-1.wav"]
    );
    assert_eq!(names(&report["failed"], "file"), ["broken.m4a"]);
    assert_eq!(
        names(&report["skipped"], "file"),
        [
            ".memo-3.m4a.icloud",
            "big.wav",
            "empty.wav",
            "fresh.wav",
            "header-lies.wav",
            "link.wav",
            "stream.wav"
        ]
    );
    let reasons = report["skipped"].to_string();
    assert!(reasons.contains("symbolic link"), "{reasons}");
    assert!(reasons.contains("not a regular file"), "{reasons}");
    assert!(reasons.contains("taskvoice meeting --file"), "{reasons}");
    assert!(reasons.contains("larger than the 25 MiB"), "{reasons}");
    assert!(reasons.contains("still be syncing"), "{reasons}");
    // How long to wait before trying again.
    assert!(
        reasons.contains("changed less than 15 seconds ago"),
        "{reasons}"
    );
    assert_eq!(report["already_imported"], 0);
    assert_eq!(asr_server.received_requests().await.unwrap().len(), 3);

    let listed: Value = serde_json::from_slice(
        &env.cmd()
            .args(["inbox", "--list", "--json"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(names(&listed, "source_file"), ["Memo 2.M4A", "memo-1.wav"]);
    for entry in listed.as_array().unwrap() {
        assert_eq!(entry["source"], "import");
        assert_eq!(entry["proposals"], Value::Null, "not structured yet");
        assert_eq!(
            entry["project"],
            Value::Null,
            "the repository is not the recording's"
        );
        assert!(
            entry["preview"]
                .as_str()
                .unwrap()
                .starts_with("call the plumber")
        );
    }
    let ledger = fs::read_to_string(env.state_dir.join("imported.json")).unwrap();
    assert!(
        !ledger.contains("plumber"),
        "the ledger holds no words: {ledger}"
    );

    // Nothing is imported twice, also under another name; the failed file is tried again.
    fs::copy(phone.join("memo-1.wav"), phone.join("memo-1 copy.wav")).unwrap();
    age(&phone.join("memo-1 copy.wav"));
    age(&phone.join("fresh.wav"));
    let (code, report, _) = import(&env);
    assert_eq!(code, Some(1), "{report}");
    assert_eq!(names(&report["imported"], "file"), ["fresh.wav"]);
    assert_eq!(names(&report["failed"], "file"), ["broken.m4a"]);
    assert_eq!(report["already_imported"], 3);
    assert_eq!(asr_server.received_requests().await.unwrap().len(), 5);
    fs::remove_file(phone.join("memo-1 copy.wav")).unwrap();
    let mut after = folder_snapshot(&phone);
    for (name, _, modified) in &mut after {
        if name == "fresh.wav" {
            // Only this test touched it (to age it).
            *modified = before.iter().find(|f| f.0 == *name).unwrap().2;
        }
    }
    assert_eq!(after, before, "the folder is only read");

    // `record --file` refuses the same file with a clear error instead of sending it as it is.
    let out = env
        .cmd()
        .args(["--yes", "record", "--file"])
        .arg(&one_hz)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("taskvoice meeting --file"),
        "{out:?}"
    );
    assert_eq!(asr_server.received_requests().await.unwrap().len(), 5);

    // A ledger a newer taskvoice wrote stops the import before any file is sent.
    fs::write(
        env.state_dir.join("imported.json"),
        r#"{"v": 99, "files": []}"#,
    )
    .unwrap();
    let out = env.cmd().arg("import").arg(&phone).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("newer"),
        "{out:?}"
    );
    assert_eq!(asr_server.received_requests().await.unwrap().len(), 5);
    let listed: Value = serde_json::from_slice(
        &env.cmd()
            .args(["inbox", "--list", "--json"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn yes_json_keeps_stderr_quiet_for_left_out_and_other_owners() {
    if !task_installed() {
        return;
    }
    // 1. `text --yes --json` with a left-out delete request keeps stderr free of left-out prose.
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "message": {
                    "content": r#"{"items":[
                        {"kind":"todo","description":"Send draft"},
                        {"kind":"delete","target":"1","description":"remove old task"}
                    ]}"#
                }
            }]
        })))
        .mount(&llm)
        .await;
    let env = IsolatedEnv::new(&format!("{}/v1", llm.uri()), &format!("{}/v1", llm.uri()));
    let out = env
        .cmd()
        .args([
            "--yes",
            "--json",
            "--no-notify",
            "text",
            "send draft and delete 1",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.trim().is_empty(), "stderr was not quiet: {stderr:?}");
    let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(receipt["items"].as_array().unwrap().len(), 1);

    // 2. `meeting --yes --json` with `meeting.my_name` skips another owner's task silently on stderr.
    let meeting_llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "message": {
                    "content": r#"{"title":"Sync","summary":"Short sync.","key_decisions":[],"discussion_topics":[],"open_questions":[],"items":[
                        {"kind":"todo","description":"[Nicolas] Send draft"},
                        {"kind":"todo","description":"[Ana] Check split"}
                    ]}"#
                }
            }]
        })))
        .mount(&meeting_llm)
        .await;
    let menv = IsolatedEnv::new(
        &format!("{}/v1", meeting_llm.uri()),
        &format!("{}/v1", meeting_llm.uri()),
    );
    let mut cfg = fs::read_to_string(&menv.config_path).unwrap();
    cfg.push_str("\n[meeting]\nmy_name = \"Nicolas\"\n");
    fs::write(&menv.config_path, cfg).unwrap();
    let transcript = menv._tmp.path().join("meeting.txt");
    fs::write(
        &transcript,
        "Nicolas will send draft. Ana will check split.\n",
    )
    .unwrap();
    let out = menv
        .cmd()
        .args(["--yes", "--json", "--no-notify", "meeting", "--transcript"])
        .arg(&transcript)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.trim().is_empty(), "stderr was not quiet: {stderr:?}");
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        result["committed_batch"]["items"].as_array().unwrap().len(),
        1
    );
}
