use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use chrono::Utc;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

use taskvoice::audio::encode_mono_wav_i16;
use taskvoice::toggle::{FailedCaptureMeta, meta_path_for, save_failed_audio_with_meta};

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

fn taskvoice_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_taskvoice"))
}

fn task_installed() -> bool {
    let ok = Command::new("task")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ok && std::env::var_os("CI").is_some() {
        panic!("Taskwarrior (`task`) is required in CI; refusing to skip integration tests");
    }
    ok
}

struct IsolatedEnv {
    _tmp: TempDir,
    repo: PathBuf,
    state_dir: PathBuf,
    config_path: PathBuf,
    taskrc: PathBuf,
    taskdata: PathBuf,
}

impl IsolatedEnv {
    fn new(asr_url: &str, llm_url: &str) -> Self {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("paper-ablation");
        let state_dir = tmp.path().join("state");
        let taskdata = tmp.path().join("taskdata");
        let taskrc = tmp.path().join("taskrc");
        let config_path = tmp.path().join("config.toml");

        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&taskdata).unwrap();
        fs::write(&taskrc, format!("data.location={}\n", taskdata.display())).unwrap();

        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .status()
            .expect("git init");
        assert!(status.success());

        // Create an initial commit so `git rev-parse --short HEAD` yields branch@sha provenance.
        fs::write(repo.join("README.md"), "# paper-ablation\n").unwrap();
        assert!(
            Command::new("git")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "add",
                    "README.md",
                ])
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "-q",
                    "-m",
                    "init",
                ])
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );

        fs::write(
            repo.join(".taskvoice.toml"),
            r#"
project = "paper.ablation"
tags = ["research"]
vocabulary = ["RoPE", "FlashAttention-3"]
sync_markdown = ".taskvoice/TASKS.md"
"#,
        )
        .unwrap();

        fs::write(
            &config_path,
            format!(
                r#"
vocabulary = ["Taskwarrior"]

[asr]
base_url = "{asr_url}"
model = "whisper-large-v3"
timeout_secs = 15

[llm]
base_url = "{llm_url}"
model = "qwen3"
timeout_secs = 15

[behavior]
default_due_time = "23:59:59"
auto_detect_repo = true
notify = false
finding_tag = "finding"
attach_git_context = true
record_metrics = true
"#
            ),
        )
        .unwrap();

        Self {
            _tmp: tmp,
            repo,
            state_dir,
            config_path,
            taskrc,
            taskdata,
        }
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(taskvoice_bin());
        // Scrub any inherited TASKVOICE_* environment variables from the developer shell.
        for (k, _) in std::env::vars() {
            if k.starts_with("TASKVOICE_") {
                c.env_remove(k);
            }
        }
        c.current_dir(&self.repo)
            .env("TASKVOICE_CONFIG", &self.config_path)
            .env("TASKVOICE_STATE_DIR", &self.state_dir)
            .env("TASKRC", &self.taskrc)
            .env("TASKDATA", &self.taskdata)
            .env("NO_COLOR", "1");
        c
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
    assert!(mirror.contains("# Taskvoice Context (paper.ablation)"));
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
    assert!(mirror_after.contains("_No open TODOs._"));
    assert!(!mirror_after.contains("Cosine warmup already worked"));
}

#[test]
fn researcher_cli_workflows_add_note_done_today_status_digest_and_findings() {
    if !task_installed() {
        return;
    }

    let env = IsolatedEnv::new("http://127.0.0.1:9/v1", "http://127.0.0.1:9/v1");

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
        s1.contains("[paper.ablation]") && s1.contains("1 ready"),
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

    // 6. `done <fuzzy query>` completes the task, and `undo` restores it to pending!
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

    // Undo `done` restores task #1 to pending!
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

    let env = IsolatedEnv::new("http://127.0.0.1:9/v1", &format!("{}/v1", llm_server.uri()));

    // Non-TTY `--plain` WITHOUT `--yes` must refuse silent commit.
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

    // 2. Running `retry` non-interactively WITHOUT `--yes` fails cleanly and MUST keep the `.wav`!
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
fn mcp_stdio_subprocess_emits_pure_jsonrpc_batch_and_11_tools() {
    if !task_installed() {
        return;
    }

    let env = IsolatedEnv::new("http://127.0.0.1:9/v1", "http://127.0.0.1:9/v1");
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
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}),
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

#[tokio::test]
async fn meeting_end_to_end_chunked_wav_transcript_list_show_reprocess_delete_and_mcp() {
    if !task_installed() {
        return;
    }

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

    // Run `taskvoice meeting --file long_meeting.wav --chunk-secs 15 --attendees "Alice, Bob" --yes --json`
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

    let res: Value = serde_json::from_slice(&out.stdout).unwrap();
    let meeting_id = res["meeting"]["id"].as_str().unwrap().to_string();
    assert_eq!(res["meeting"]["title"], "FlashAttention-3 Sync");
    assert_eq!(res["meeting"]["chunks"].as_array().unwrap().len(), 2);
    assert_eq!(res["committed_batch"]["source"], "meeting");
    assert_eq!(res["committed_batch"]["items"].as_array().unwrap().len(), 2);
    // Taskwarrior annotation should carry crisp `meeting: <title> (<file>)` provenance, NOT raw transcript!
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

    // Run `taskvoice meeting --transcript` with `--no-tasks --json`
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
    let tx_res: Value = serde_json::from_slice(&tx_out.stdout).unwrap();
    let design_id = tx_res["meeting"]["id"].as_str().unwrap().to_string();
    assert!(tx_res["committed_batch"].is_null());

    // `taskvoice meeting list --json` lists both meetings newest-first.
    let list_out = env
        .cmd()
        .args(["meeting", "list", "--json"])
        .output()
        .unwrap();
    assert!(list_out.status.success());
    let list_json: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(list_json.as_array().unwrap().len(), 2);

    // `taskvoice meeting show <id> --transcript --raw` prints clean Markdown.
    let show_out = env
        .cmd()
        .args(["meeting", "show", &meeting_id, "--transcript", "--raw"])
        .output()
        .unwrap();
    assert!(show_out.status.success());
    let show_text = String::from_utf8(show_out.stdout).unwrap();
    assert!(!show_text.contains('\x1b'));
    assert!(show_text.contains("FlashAttention-3 Sync"));
    assert!(show_text.contains("Bob confirmed cosine warmup"));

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

    // `taskvoice meeting delete` non-interactively WITHOUT `--yes` must refuse deletion.
    let del_refused = env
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

    // `taskvoice meeting delete <id> --delete-markdown --yes --json` removes the session and Markdown file.
    let del_out = env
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
    let list_after = env
        .cmd()
        .args(["meeting", "list", "--json"])
        .output()
        .unwrap();
    let list_after_json: Value = serde_json::from_slice(&list_after.stdout).unwrap();
    assert_eq!(list_after_json.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn meeting_reprocess_preserves_audio_repo_summary_no_dupes_and_safe_delete() {
    if !task_installed() {
        return;
    }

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
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo_b)
            .status()
            .unwrap()
            .success()
    );
    fs::write(
        repo_b.join(".taskvoice.toml"),
        "project = \"other.proj\"\nmeetings_dir = \".taskvoice/meetings\"\n",
    )
    .unwrap();

    // Generate a 1-second audible 440Hz tone WAV so silence filtering does not skip ASR.
    let sr = 16_000_u32;
    let tone: Vec<f32> = (0..sr as usize)
        .map(|i| (std::f32::consts::TAU * 440.0 * (i as f32) / (sr as f32)).sin() * 0.4)
        .collect();
    let wav_path = env.repo.join("tone_meeting.wav");
    fs::write(&wav_path, encode_mono_wav_i16(&tone, sr).unwrap()).unwrap();

    // 1. Initial ingest with `--keep-audio` while ASR fails -> exits non-zero but preserves session & WAV!
    let first = env
        .cmd()
        .args([
            "meeting",
            "--file",
            wav_path.to_str().unwrap(),
            "--keep-audio",
            "--yes",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        !first.status.success(),
        "initial ingest with 503 ASR should fail after preserving audio"
    );
    let list_failed = env
        .cmd()
        .args(["meeting", "list", "--json"])
        .output()
        .unwrap();
    assert!(list_failed.status.success());
    let list_failed_json: Value = serde_json::from_slice(&list_failed.stdout).unwrap();
    let meeting_id = list_failed_json[0]["id"].as_str().unwrap().to_string();
    let chunk_wav =
        taskvoice::meeting::session_chunks_dir(&env.state_dir, &meeting_id).join("chunk_0000.wav");
    assert!(chunk_wav.exists(), "failed chunk WAV should be retained");

    // 2. Reprocess from repo B with working ASR & LLM (using --all to target repo A's meeting from repo B).
    let repro1 = env
        .cmd()
        .current_dir(&repo_b)
        .env("TASKVOICE_ASR_BASE_URL", format!("{}/v1", asr_ok.uri()))
        .args([
            "meeting",
            "reprocess",
            &meeting_id,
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
    let repro1_json: Value = serde_json::from_slice(&repro1.stdout).unwrap();
    assert_eq!(repro1_json["meeting"]["project"], "paper.ablation");
    assert_eq!(
        repro1_json["committed_batch"]["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        chunk_wav.exists(),
        "persisted --keep-audio flag must retain WAV after successful reprocess"
    );
    let md_path = PathBuf::from(repro1_json["markdown_path"].as_str().unwrap());
    assert!(
        md_path.starts_with(env.repo.canonicalize().unwrap().join(".taskvoice/meetings")),
        "markdown should stay in repo A meetings_dir, got {}",
        md_path.display()
    );

    // 3. Reprocess again with `--yes` (without `--recommit`) -> MUST NOT duplicate committed tasks!
    let repro2 = env
        .cmd()
        .env("TASKVOICE_ASR_BASE_URL", format!("{}/v1", asr_ok.uri()))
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

    // 4. Reprocess when LLM returns 503 -> MUST fail cleanly AND preserve prior good summary!
    let repro_fail = env
        .cmd()
        .env("TASKVOICE_ASR_BASE_URL", format!("{}/v1", asr_ok.uri()))
        .env("TASKVOICE_LLM_BASE_URL", format!("{}/v1", llm_fail.uri()))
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

    // 5. Relative `--output notes.md` stored as absolute path; deleting from repo B leaves repo B's `notes.md` untouched!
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
        .current_dir(&repo_b)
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

    let env = IsolatedEnv::new("http://127.0.0.1:9/v1", "http://127.0.0.1:9/v1");
    for n in 1..=15 {
        let out = env
            .cmd()
            .args(["add", &format!("Ready task #{n:02}"), "--json"])
            .output()
            .unwrap();
        assert!(out.status.success());
    }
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
    assert!(plain_txt.contains("15 ready"), "got: {plain_txt}");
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
    // and fails on `Second remaining task` to trigger a genuine PartialBatch!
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
                "#!/bin/sh\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    *\"Second remaining task\"*) echo \"simulated task failure\" >&2; exit 1 ;;\n  esac\ndone\nexec \"{real_task}\" \"$@\"\n"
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

        // `retry --list --json` MUST hold an `items` capture (only the 1 uncommitted item)!
        let list_out = env
            .cmd()
            .args(["retry", "--list", "--json"])
            .output()
            .unwrap();
        assert!(list_out.status.success());
        let list_json: Value = serde_json::from_slice(&list_out.stdout).unwrap();
        assert_eq!(list_json.as_array().unwrap().len(), 1);
        assert_eq!(list_json[0]["kind"], "items");

        // Now retry with the REAL `task` binary -> commits ONLY the 2nd item (zero duplicates)!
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

    let env = IsolatedEnv::new("http://127.0.0.1:9/v1", "http://127.0.0.1:9/v1");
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

    // Read the 1st response line so we know the server processed it and is now waiting on stdin.
    let mut stdout_reader = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    std::io::BufRead::read_line(&mut stdout_reader, &mut line).unwrap();
    let resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp["result"]["isError"], false);
    assert_eq!(
        resp["result"]["structuredContent"]["item"]["project"],
        "override.proj"
    );

    // Send SIGTERM while stdin is STILL open!
    let pid = child.id() as libc::pid_t;
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let exited = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let status = exited.expect("taskvoice mcp must exit promptly on SIGTERM even with stdin open");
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
    assert_eq!(
        batch["items"][0]["description"],
        "Buy milk on the way home"
    );
    // Repo sync_markdown must not be created/touched when --no-project is used.
    assert!(!env.repo.join(".taskvoice/TASKS.md").exists());
}

#[tokio::test]
async fn custom_instructions_flag_is_forwarded_to_text_and_meeting_reprocess_llm_passes() {
    if !task_installed() {
        return;
    }

    let asr_server = MockServer::start().await;
    let llm_server = MockServer::start().await;

    // 1. Expect `text --focus` to forward the custom instructions block to the LLM.
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("Custom instructions:"))
        .and(body_string_contains("Focus on GPU memory regressions"))
        .and(body_string_contains("Utterance to structure:"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "message": {
                    "content": serde_json::to_string(&json!({
                        "items": [{
                            "kind": "finding",
                            "description": "Peak VRAM jumped by 4GB after RoPE change",
                            "tags": ["gpu"]
                        }]
                    })).unwrap()
                }
            }]
        })))
        .up_to_n_times(1)
        .mount(&llm_server)
        .await;

    // 2. Expect `meeting --transcript --focus` to forward initial focus and persist it.
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("Custom instructions:"))
        .and(body_string_contains("Emphasize API design decisions"))
        .and(body_string_contains("Meeting transcript:"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "message": {
                    "content": serde_json::to_string(&json!({
                        "title": "API Review",
                        "summary": "Focused on API design decisions.",
                        "key_decisions": ["Freeze v2 schema"],
                        "discussion_topics": [],
                        "open_questions": [],
                        "items": []
                    })).unwrap()
                }
            }]
        })))
        .up_to_n_times(1)
        .mount(&llm_server)
        .await;

    // 3. Expect `meeting reprocess latest --focus` to override the saved focus.
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("Custom instructions:"))
        .and(body_string_contains("Extract only blockers for Alice"))
        .and(body_string_contains("Meeting transcript:"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{
                "message": {
                    "content": serde_json::to_string(&json!({
                        "title": "API Review (Alice Blockers)",
                        "summary": "Focused on Alice's blockers.",
                        "key_decisions": [],
                        "discussion_topics": [],
                        "open_questions": ["Alice blocked on staging credentials"],
                        "items": []
                    })).unwrap()
                }
            }]
        })))
        .up_to_n_times(1)
        .mount(&llm_server)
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
