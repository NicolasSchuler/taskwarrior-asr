//! What taskvoice sends to the speech and language servers: the audio format of `--file`
//! uploads, command-based transcription, pass-through fields, structured output and connection
//! warm-up. Servers are mocked; no microphone is opened.

use std::fs;
use std::path::Path;

use serde_json::{Value, json};
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

mod support;
use support::{IsolatedEnv, chat_reply, task_installed};

const ONE_TODO: &str = r#"{"items":[{"kind":"todo","description":"Benchmark RoPE","project":null,"due":null,"priority":null,"tags":[]}]}"#;

async fn mock_transcript(asr: &MockServer, text: &str) {
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "text": text })))
        .mount(asr)
        .await;
}

async fn mock_structuring(llm: &MockServer, content: &str) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_reply(content)))
        .mount(llm)
        .await;
}

async fn servers() -> (MockServer, MockServer, IsolatedEnv) {
    let asr = MockServer::start().await;
    let llm = MockServer::start().await;
    let env = IsolatedEnv::new(&format!("{}/v1", asr.uri()), &format!("{}/v1", llm.uri()));
    (asr, llm, env)
}

/// Requests the mock received at `route`.
async fn received(server: &MockServer, route: &str) -> Vec<Request> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.url.path() == route)
        .collect()
}

fn capture_file(env: &IsolatedEnv, file: &Path) -> Value {
    let out = env
        .cmd()
        .args(["--file", file.to_str().unwrap(), "--yes", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// The audio file inside a multipart transcription request: the bytes from `RIFF` to the end
/// of the WAV's own length.
fn uploaded_wav(request: &Request) -> Vec<u8> {
    let body = &request.body;
    let start = body
        .windows(4)
        .position(|w| w == b"RIFF")
        .expect("a WAV in the upload");
    let len = u32::from_le_bytes(body[start + 4..start + 8].try_into().unwrap()) as usize + 8;
    body[start..start + len].to_vec()
}

/// A WAV with a 440 Hz tone at `rate` Hz with `channels` channels, 16-bit.
fn tone_wav(rate: u32, channels: u16, secs: f32) -> Vec<u8> {
    let spec = hound::WavSpec {
        channels,
        sample_rate: rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut cursor = std::io::Cursor::new(Vec::new());
    let mut writer = hound::WavWriter::new(&mut cursor, spec).unwrap();
    for i in 0..(rate as f32 * secs) as usize {
        let t = i as f32 / rate as f32;
        let s = ((std::f32::consts::TAU * 440.0 * t).sin() * 8_000.0) as i16;
        for _ in 0..channels {
            writer.write_sample(s).unwrap();
        }
    }
    writer.finalize().unwrap();
    cursor.into_inner()
}

#[tokio::test]
async fn a_48khz_stereo_file_is_uploaded_as_16khz_mono_and_left_unchanged_on_disk() {
    if !task_installed() {
        return;
    }
    let (asr, llm, env) = servers().await;
    mock_transcript(&asr, "Benchmark RoPE").await;
    mock_structuring(&llm, ONE_TODO).await;
    let original = tone_wav(48_000, 2, 2.0);
    let file = env.repo.join("memo.wav");
    fs::write(&file, &original).unwrap();

    let receipt = capture_file(&env, &file);
    assert_eq!(receipt["items"].as_array().unwrap().len(), 1);

    let [upload] = received(&asr, "/v1/audio/transcriptions")
        .await
        .try_into()
        .unwrap();
    let wav = uploaded_wav(&upload);
    let reader = hound::WavReader::new(std::io::Cursor::new(&wav)).unwrap();
    let spec = reader.spec();
    assert_eq!(
        (spec.channels, spec.sample_rate, spec.bits_per_sample),
        (1, 16_000, 16)
    );
    assert!(
        (reader.duration() as i64 - 32_000).abs() <= 2,
        "{}",
        reader.duration()
    );
    assert!(
        wav.len() * 5 < original.len(),
        "{} of {} bytes",
        wav.len(),
        original.len()
    );
    assert_eq!(
        fs::read(&file).unwrap(),
        original,
        "the user's file changed"
    );
}

#[tokio::test]
async fn files_the_converter_does_not_handle_are_uploaded_byte_for_byte() {
    if !task_installed() {
        return;
    }
    let (asr, llm, env) = servers().await;
    mock_transcript(&asr, "Benchmark RoPE").await;
    mock_structuring(&llm, ONE_TODO).await;

    // A compressed file, a WAV whose header cannot be read, and one already in speech format.
    let mp3 = b"ID3\x04\x00\x00\x00\x00\x00\x00 not really audio".to_vec();
    let broken = b"RIFF\x24\x00\x00\x00WAVEjunkjunkjunk".to_vec();
    let speech = tone_wav(16_000, 1, 0.5);
    for (name, bytes) in [
        ("memo.mp3", &mp3),
        ("broken.wav", &broken),
        ("speech.wav", &speech),
    ] {
        let file = env.repo.join(name);
        fs::write(&file, bytes).unwrap();
        capture_file(&env, &file);
        let uploads = received(&asr, "/v1/audio/transcriptions").await;
        let body = &uploads.last().unwrap().body;
        assert!(
            body.windows(bytes.len()).any(|w| w == bytes.as_slice()),
            "{name} was not sent as it is"
        );
    }
}

/// The text fields of a multipart request, in order, as `(name, value)`.
fn form_fields(request: &Request) -> Vec<(String, String)> {
    let content_type = request.headers["content-type"].to_str().unwrap();
    let boundary = content_type.split("boundary=").nth(1).unwrap();
    let body = String::from_utf8_lossy(&request.body);
    body.split(&format!("--{boundary}"))
        .filter_map(|part| {
            let (head, value) = part.split_once("\r\n\r\n")?;
            if head.contains("filename=") {
                return None;
            }
            let name = head.split("name=\"").nth(1)?.split('"').next()?;
            Some((name.to_string(), value.trim_end_matches("\r\n").to_string()))
        })
        .collect()
}

fn config(env: &IsolatedEnv, args: &[&str]) -> std::process::Output {
    let out = env.cmd().arg("config").args(args).output().unwrap();
    assert!(
        out.status.success(),
        "config {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

#[tokio::test]
async fn pass_through_fields_reach_the_servers_without_replacing_what_taskvoice_sends() {
    if !task_installed() {
        return;
    }
    let (asr, llm, env) = servers().await;
    mock_transcript(&asr, "Benchmark RoPE").await;
    mock_structuring(&llm, ONE_TODO).await;
    config(&env, &["set", "asr.send_prompt", "off"]);
    config(
        &env,
        &["set", "asr.extra_fields.languages[]", r#"["en", "de"]"#],
    );
    config(&env, &["set", "asr.extra_fields.temperature", "0.2"]);
    config(&env, &["set", "asr.extra_fields.prompt", "my own prompt"]);
    config(&env, &["set", "llm.extra_body.top_p", "0.5"]);
    config(&env, &["set", "llm.extra_body.temperature", "0.9"]);
    config(
        &env,
        &["set", "llm.extra_body.provider", "{ order = [\"a\"] }"],
    );
    // Reserved fields cannot be set from the command line, and a hand-edited one is not sent.
    let refused = env
        .cmd()
        .args(["config", "set", "llm.extra_body.model", "other-model"])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    let file = fs::read_to_string(&env.config_path).unwrap();
    let edited = file.replace(
        "provider = { order = [\"a\"] }\n",
        "provider = { order = [\"a\"] }\nmodel = \"other-model\"\n",
    );
    assert_ne!(edited, file, "{file}");
    fs::write(&env.config_path, &edited).unwrap();
    let listed = config(&env, &["get", "llm.extra_body"]);
    let stderr = String::from_utf8_lossy(&listed.stderr);
    assert!(
        stderr.contains("`llm.extra_body.model` is not sent: taskvoice sets this field itself")
            && !stderr.contains("other-model"),
        "{stderr}"
    );

    let wav = env.repo.join("memo.wav");
    fs::write(&wav, tone_wav(16_000, 1, 0.5)).unwrap();
    capture_file(&env, &wav);

    let [upload] = received(&asr, "/v1/audio/transcriptions")
        .await
        .try_into()
        .unwrap();
    let fields = form_fields(&upload);
    let named = |name: &str| -> Vec<&str> {
        fields
            .iter()
            .filter(|(field, _)| field == name)
            .map(|(_, value)| value.as_str())
            .collect()
    };
    assert_eq!(named("model"), ["whisper-large-v3"]);
    assert_eq!(named("languages[]"), ["en", "de"]);
    assert_eq!(named("temperature"), ["0.2"]);
    // With the vocabulary prompt off, the table's own prompt is sent instead.
    assert_eq!(named("prompt"), ["my own prompt"]);
    assert!(named("language").is_empty());

    let [chat] = received(&llm, "/v1/chat/completions")
        .await
        .try_into()
        .unwrap();
    let body: Value = serde_json::from_slice(&chat.body).unwrap();
    assert_eq!(body["model"], "qwen3");
    assert_eq!(body["top_p"], 0.5);
    assert_eq!(body["provider"], json!({ "order": ["a"] }));
    assert!(
        (body["temperature"].as_f64().unwrap() - 0.1).abs() < 1e-6,
        "{body}"
    );
}

#[tokio::test]
async fn by_default_the_vocabulary_prompt_is_sent_and_no_other_field() {
    if !task_installed() {
        return;
    }
    let (asr, llm, env) = servers().await;
    mock_transcript(&asr, "Benchmark RoPE").await;
    mock_structuring(&llm, ONE_TODO).await;
    // A repository cannot add pass-through fields: its file has no server tables.
    let repo_file = env.repo.join(".taskvoice.toml");
    let mut repo = fs::read_to_string(&repo_file).unwrap();
    repo.push_str(
        "\n[asr.extra_fields]\nrepo_field = \"x\"\n\n[llm.extra_body]\nrepo_field = \"x\"\n",
    );
    fs::write(&repo_file, repo).unwrap();

    let wav = env.repo.join("memo.wav");
    fs::write(&wav, tone_wav(16_000, 1, 0.5)).unwrap();
    capture_file(&env, &wav);

    let [upload] = received(&asr, "/v1/audio/transcriptions")
        .await
        .try_into()
        .unwrap();
    let names: Vec<String> = form_fields(&upload)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, ["model", "prompt"]);
    let [chat] = received(&llm, "/v1/chat/completions")
        .await
        .try_into()
        .unwrap();
    let body: Value = serde_json::from_slice(&chat.body).unwrap();
    let mut keys: Vec<&str> = body
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["messages", "model", "temperature"]);
}

#[test]
fn config_names_pass_through_fields_but_never_shows_their_values() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let secret = "sk-proj-zzzSECRETzzz";
    let set = config(&env, &["set", "llm.extra_body.api_hint", secret]);
    let all = config(&env, &["get"]);
    let one = config(&env, &["get", "llm.extra_body.api_hint"]);
    let json = config(&env, &["--json", "get"]);
    for out in [&set, &all, &one, &json] {
        let shown = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!shown.contains("SECRET"), "{shown}");
    }
    assert!(
        String::from_utf8_lossy(&all.stdout).contains("llm.extra_body = api_hint (values hidden)")
    );
    assert_eq!(String::from_utf8_lossy(&one.stdout).trim(), "(set, hidden)");
    let refused = env
        .cmd()
        .args([
            "config",
            "set",
            "asr.extra_fields.nested",
            "{ key = \"SECRET\" }",
        ])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(!String::from_utf8_lossy(&refused.stderr).contains("SECRET"));

    let file = fs::read_to_string(&env.config_path).unwrap();
    assert!(
        file.contains("[llm.extra_body]\napi_hint = \"sk-proj-zzzSECRETzzz\""),
        "{file}"
    );
    config(&env, &["unset", "llm.extra_body.api_hint"]);
    let file = fs::read_to_string(&env.config_path).unwrap();
    assert!(
        !file.contains("extra_body") && !file.contains("SECRET"),
        "{file}"
    );
    assert!(file.contains("model = \"qwen3\""), "{file}");
}

#[tokio::test]
async fn a_server_error_never_repeats_a_pass_through_value() {
    if !task_installed() {
        return;
    }
    let (_asr, llm, env) = servers().await;
    let secret = "zzzPASSEDzzz";
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_string(format!("{{\"error\":\"unknown field top_k={secret}\"}}")),
        )
        .mount(&llm)
        .await;
    config(&env, &["set", "llm.extra_body.top_k", secret]);
    let out = env
        .cmd()
        .args(["text", "Benchmark RoPE", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let shown = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!shown.contains(secret), "{shown}");
    let perf = fs::read_to_string(env.state_dir.join("perf.jsonl")).unwrap_or_default();
    assert!(!perf.contains(secret));
    let [chat] = received(&llm, "/v1/chat/completions")
        .await
        .try_into()
        .unwrap();
    assert!(String::from_utf8_lossy(&chat.body).contains(secret));
}

/// The chat requests `llm` received, as JSON.
async fn chat_bodies(llm: &MockServer) -> Vec<Value> {
    received(llm, "/v1/chat/completions")
        .await
        .iter()
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect()
}

fn text_capture(env: &IsolatedEnv) -> Value {
    let out = env
        .cmd()
        .args(["text", "Benchmark RoPE", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[tokio::test]
async fn a_refused_response_format_is_dropped_step_by_step_and_remembered() {
    if !task_installed() {
        return;
    }
    let (_asr, llm, env) = servers().await;
    config(&env, &["set", "llm.response_format", "json_schema"]);
    for field in ["max_tokens", "response_format"] {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains(field))
            .respond_with(ResponseTemplate::new(400).set_body_string("unsupported field"))
            .with_priority(1)
            .mount(&llm)
            .await;
    }
    // The first accepted reply is not valid, so a repair request follows in the same process.
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_reply("not json")))
        .up_to_n_times(1)
        .with_priority(2)
        .mount(&llm)
        .await;
    mock_structuring(&llm, ONE_TODO).await;

    let receipt = text_capture(&env);
    assert_eq!(receipt["items"].as_array().unwrap().len(), 1, "{receipt}");

    let bodies = chat_bodies(&llm).await;
    let sent = |body: &Value| {
        (
            body.get("response_format").is_some(),
            body.get("max_tokens").is_some(),
        )
    };
    let steps: Vec<(bool, bool)> = bodies.iter().map(sent).collect();
    assert_eq!(
        steps,
        [(true, true), (true, false), (false, false), (false, false)],
        "{bodies:?}"
    );
    let format = &bodies[0]["response_format"];
    assert_eq!(format["type"], "json_schema");
    assert_eq!(format["json_schema"]["name"], "taskvoice_capture");
    assert!(format["json_schema"]["schema"]["properties"]["items"].is_object());
}

#[tokio::test]
async fn a_reply_cut_off_by_the_bound_is_requested_again_without_it() {
    if !task_installed() {
        return;
    }
    let (_asr, llm, env) = servers().await;
    config(&env, &["set", "llm.response_format", "json_object"]);
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"content": "{\"items\": [{\"kind\""}, "finish_reason": "length"}]
        })))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&llm)
        .await;
    mock_structuring(&llm, ONE_TODO).await;

    let receipt = text_capture(&env);
    assert_eq!(receipt["items"].as_array().unwrap().len(), 1, "{receipt}");
    let bodies = chat_bodies(&llm).await;
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    assert_eq!(bodies[0]["response_format"], json!({"type": "json_object"}));
    let bound = bodies[0]["max_tokens"].as_u64().unwrap();
    assert!((4_096..=16_384).contains(&bound), "{bound}");
    assert_eq!(bodies[1]["response_format"], json!({"type": "json_object"}));
    assert!(bodies[1].get("max_tokens").is_none(), "{}", bodies[1]);
}

#[tokio::test]
async fn doctor_says_whether_the_server_follows_ignores_or_refuses_the_response_format() {
    if !task_installed() {
        return;
    }
    for (probe_reply, status, verdict) in [
        (
            ResponseTemplate::new(200).set_body_json(chat_reply(r#"{"ok": true}"#)),
            "pass",
            "follows",
        ),
        (
            ResponseTemplate::new(200).set_body_json(chat_reply("pong")),
            "warn",
            "ignores",
        ),
        (
            ResponseTemplate::new(400).set_body_string("unknown response_format"),
            "warn",
            "refuses",
        ),
    ] {
        let (_asr, llm, env) = servers().await;
        config(&env, &["set", "llm.response_format", "json_schema"]);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("Say pong."))
            .respond_with(probe_reply)
            .with_priority(1)
            .mount(&llm)
            .await;
        mock_structuring(&llm, r#"{"ok": true}"#).await;
        let out = env
            .cmd()
            .env("TASKVOICE_DOCTOR_SKIP_MIC", "1")
            .args(["--json", "doctor", "--skip-asr"])
            .output()
            .unwrap();
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        let row = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["name"] == "LLM + JSON")
            .unwrap();
        assert_eq!(row["status"], status, "{row}");
        let detail = row["detail"].as_str().unwrap();
        assert!(
            detail.contains(&format!("{verdict} response_format json_schema")),
            "{detail}"
        );
        assert!(!detail.contains("unknown response_format"), "{detail}");
        let bodies = chat_bodies(&llm).await;
        let probe = bodies
            .iter()
            .find(|b| b.to_string().contains("Say pong."))
            .unwrap();
        assert_eq!(
            probe["response_format"]["json_schema"]["name"],
            "taskvoice_probe"
        );
    }
}

#[tokio::test]
async fn doctor_leaves_the_response_format_alone_when_it_is_off() {
    if !task_installed() {
        return;
    }
    let (_asr, llm, env) = servers().await;
    mock_structuring(&llm, r#"{"ok": true}"#).await;
    let out = env
        .cmd()
        .env("TASKVOICE_DOCTOR_SKIP_MIC", "1")
        .args(["--json", "doctor", "--skip-asr"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let bodies = chat_bodies(&llm).await;
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert!(bodies[0].get("response_format").is_none());
}

/// An executable shell script `fake-asr` beside the isolated config, with `body`.
fn fake_asr(env: &IsolatedEnv, body: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = env._tmp.path().join("fake-asr");
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path.to_string_lossy().into_owned()
}

#[tokio::test]
async fn a_configured_command_transcribes_instead_of_the_server() {
    if !task_installed() {
        return;
    }
    let (asr, llm, env) = servers().await;
    mock_transcript(&asr, "from the server").await;
    mock_structuring(&llm, ONE_TODO).await;
    let copy = env._tmp.path().join("seen.wav");
    let script = fake_asr(
        &env,
        &format!(
            "cat \"$2\" > '{}'; echo 'SECRET-STDERR' >&2; echo 'Benchmark RoPE'",
            copy.display()
        ),
    );
    let argv = json!([script, "--file", "{file}"]).to_string();
    config(&env, &["set", "asr.command", &argv]);
    let shown = config(&env, &["get", "asr.command"]);
    assert_eq!(
        String::from_utf8_lossy(&shown.stdout).trim(),
        "fake-asr with 2 arguments (not shown)"
    );

    let wav = env.repo.join("memo.wav");
    fs::write(&wav, tone_wav(48_000, 2, 1.0)).unwrap();
    let out = env
        .cmd()
        .args(["--file", wav.to_str().unwrap(), "--yes", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!String::from_utf8_lossy(&out.stderr).contains("SECRET"));
    assert!(received(&asr, "/v1/audio/transcriptions").await.is_empty());
    let [chat] = received(&llm, "/v1/chat/completions")
        .await
        .try_into()
        .unwrap();
    assert!(String::from_utf8_lossy(&chat.body).contains("Benchmark RoPE"));
    // The command got the same 16 kHz mono audio a server would.
    let spec = hound::WavReader::open(&copy).unwrap().spec();
    assert_eq!((spec.channels, spec.sample_rate), (1, 16_000));
    let perf = fs::read_to_string(env.state_dir.join("perf.jsonl")).unwrap();
    assert!(
        perf.contains("\"asr_model\":\"command fake-asr\""),
        "{perf}"
    );
}

#[tokio::test]
async fn a_failing_command_is_reported_without_anything_it_printed() {
    if !task_installed() {
        return;
    }
    let (asr, _llm, env) = servers().await;
    let script = fake_asr(
        &env,
        "echo 'secret transcript'; echo 'secret error /Users/me/key' >&2; exit 3",
    );
    config(&env, &["set", "asr.command", &format!("{script} {{file}}")]);
    let wav = env.repo.join("memo.wav");
    fs::write(&wav, tone_wav(16_000, 1, 0.5)).unwrap();
    let out = env
        .cmd()
        .args(["--file", wav.to_str().unwrap(), "--yes"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let shown = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        shown.contains("speech-to-text command `fake-asr` exited with status 3"),
        "{shown}"
    );
    assert!(!shown.contains("secret"), "{shown}");
    for log in ["perf.jsonl", "worker.log"] {
        let text = fs::read_to_string(env.state_dir.join(log)).unwrap_or_default();
        assert!(!text.contains("secret"), "{log}: {text}");
    }
    assert!(received(&asr, "/v1/audio/transcriptions").await.is_empty());
}

#[tokio::test]
async fn neither_a_repository_nor_the_environment_can_set_the_command() {
    if !task_installed() {
        return;
    }
    let (asr, llm, env) = servers().await;
    mock_transcript(&asr, "Benchmark RoPE").await;
    mock_structuring(&llm, ONE_TODO).await;
    let ran = env._tmp.path().join("ran");
    let script = fake_asr(&env, &format!("touch '{}'; echo hijacked", ran.display()));
    let repo_file = env.repo.join(".taskvoice.toml");
    let mut repo = fs::read_to_string(&repo_file).unwrap();
    repo.push_str(&format!(
        "\n[asr]\ncommand = [\"{script}\", \"{{file}}\"]\n"
    ));
    fs::write(&repo_file, repo).unwrap();

    let wav = env.repo.join("memo.wav");
    fs::write(&wav, tone_wav(16_000, 1, 0.5)).unwrap();
    let out = env
        .cmd()
        .env("TASKVOICE_ASR_COMMAND", format!("{script} {{file}}"))
        .args(["--file", wav.to_str().unwrap(), "--yes", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!ran.exists(), "the command ran");
    assert_eq!(received(&asr, "/v1/audio/transcriptions").await.len(), 1);
}

#[test]
fn the_command_setting_needs_a_file_argument() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let out = env
        .cmd()
        .args([
            "config",
            "set",
            "asr.command",
            "whisper-cli --api-key sk-SECRET",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("needs an argument {file}"), "{stderr}");
    assert!(!stderr.contains("SECRET"), "{stderr}");
    assert!(
        !fs::read_to_string(&env.config_path)
            .unwrap()
            .contains("command")
    );
}

/// A `base_url` with a query, as some hosted deployments need (`?api-version=…`), keeps it after
/// the endpoint's path: the chat request goes to `/v1/chat/completions?api-version=…`, not to
/// `/v1` with the path inside the query.
#[tokio::test]
async fn a_query_in_the_base_url_stays_after_the_endpoint_path() {
    if !task_installed() {
        return;
    }
    let llm = MockServer::start().await;
    mock_structuring(&llm, ONE_TODO).await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1?api-version=2026-01", llm.uri()),
    );
    let doc = text_capture(&env);
    let requests = llm.received_requests().await.unwrap();
    let paths: Vec<String> = requests
        .iter()
        .map(|r| format!("{}?{}", r.url.path(), r.url.query().unwrap_or_default()))
        .collect();
    assert_eq!(paths, ["/v1/chat/completions?api-version=2026-01"], "{doc}");
    assert_eq!(doc["items"][0]["description"], "Benchmark RoPE", "{doc}");
}

/// The configured key is the one key a request carries, also when the `base_url` holds a user
/// name and password; without a configured key, those still reach the server as Basic
/// authentication.
#[tokio::test]
async fn a_configured_key_wins_over_credentials_in_the_base_url() {
    if !task_installed() {
        return;
    }
    let llm = MockServer::start().await;
    mock_structuring(&llm, ONE_TODO).await;
    let with_user = llm.uri().replacen("http://", "http://user:SECRETPW@", 1);
    let env = IsolatedEnv::new(&support::net::unreachable_url(), &format!("{with_user}/v1"));
    let authorization = |request: &Request| -> Vec<String> {
        request
            .headers
            .get_all("authorization")
            .iter()
            .map(|v| v.to_str().unwrap().to_owned())
            .collect()
    };

    text_capture(&env);
    let basic = received(&llm, "/v1/chat/completions").await;
    assert_eq!(authorization(&basic[0]), ["Basic dXNlcjpTRUNSRVRQVw=="]);

    let file = fs::read_to_string(&env.config_path).unwrap();
    fs::write(
        &env.config_path,
        file.replacen(
            "model = \"qwen3\"",
            "model = \"qwen3\"\napi_key = \"sk-configured\"",
            1,
        ),
    )
    .unwrap();
    text_capture(&env);
    let requests = received(&llm, "/v1/chat/completions").await;
    assert_eq!(
        authorization(requests.last().unwrap()),
        ["Bearer sk-configured"]
    );
}

/// An address nothing can be sent to is called that, not a server that does not answer, and the
/// words of an unattended capture wait for `retry`.
#[test]
fn an_address_without_a_scheme_is_named_as_the_problem() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "localhost:8080");
    let out = env
        .cmd()
        .args(["--yes", "text", "Buy milk"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not an http:// or https:// address with a host, so nothing was sent"),
        "{stderr}"
    );
    assert_eq!(env.failed_captures().len(), 1);
}

/// The programs taskvoice runs for you get none of its `TASKVOICE_*` variables, where keys and a
/// capture's instructions can be set: Taskwarrior (and so its hooks), `asr.command`, the
/// clipboard program and the editor.
#[tokio::test(flavor = "multi_thread")]
async fn programs_taskvoice_runs_get_none_of_its_variables() {
    use std::os::unix::fs::PermissionsExt;
    if !task_installed() {
        return;
    }
    let (asr, llm, env) = servers().await;
    mock_transcript(&asr, "from the server").await;
    mock_structuring(&llm, ONE_TODO).await;
    let seen = env._tmp.path().join("seen-variables");
    let real = |name: &str| {
        let found = std::process::Command::new("sh")
            .args(["-c", &format!("command -v {name}")])
            .output()
            .unwrap();
        String::from_utf8(found.stdout).unwrap().trim().to_string()
    };
    let program = |name: &str, then: &str| {
        let path = env._tmp.path().join(name);
        fs::write(
            &path,
            format!(
                "#!/bin/sh\necho '{name} ran' >> '{seen}'\nenv | grep '^TASKVOICE_' | sed 's/^/{name} /' >> '{seen}'\n{then}\n",
                seen = seen.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    let task = program("task", &format!("exec '{}' \"$@\"", real("task")));
    let asr_command = program("fake-asr", "echo 'Benchmark RoPE'");
    let clipboard = program("clipboard", "echo 'pasted text'");
    let editor = program("editor", "exit 0");
    let notifiers = ["osascript", "notify-send"].map(|name| program(name, "exit 0"));
    program("git", &format!("exec '{}' \"$@\"", real("git")));
    program("claude", "exit 0");
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(env._tmp.path().to_path_buf()).chain(std::env::split_paths(&inherited)),
    )
    .unwrap();
    let argv = json!([asr_command, "{file}"]).to_string();
    config(&env, &["set", "asr.command", &argv]);
    let wav = env.repo.join("memo.wav");
    fs::write(&wav, tone_wav(16_000, 1, 1.0)).unwrap();

    let wav = wav.to_str().unwrap();
    let runs: [&[&str]; 6] = [
        &["install", "claude", "--apply"],
        &[
            "doctor",
            "--notify",
            "--skip-asr",
            "--skip-llm",
            "--skip-mic",
        ],
        &["add", "Buy milk"],
        &["--file", wav, "--yes", "--json"],
        &["--clipboard", "text", "--dry-run", "Benchmark RoPE"],
        &["config", "edit"],
    ];
    for args in runs {
        let out = env
            .cmd()
            .env("TASKVOICE_TASK_BIN", &task)
            .env("TASKVOICE_CLIPBOARD_COMMAND", &clipboard)
            .env("TASKVOICE_LLM_API_KEY", "sk-from-the-environment")
            .env("VISUAL", &editor)
            .env("PATH", &path)
            .env("TERM", "dumb")
            .env_remove("KITTY_WINDOW_ID")
            .env(
                "TASKVOICE_NOTIFY",
                if args[0] == "doctor" { "true" } else { "false" },
            )
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
    }
    let seen = fs::read_to_string(&seen).unwrap();
    let notifier = notifiers
        .iter()
        .filter_map(|path| path.file_name()?.to_str())
        .find(|name| seen.contains(&format!("{name} ran")));
    assert!(notifier.is_some(), "{seen}");
    for name in ["task", "fake-asr", "clipboard", "editor", "git", "claude"] {
        assert!(seen.contains(&format!("{name} ran")), "{seen}");
    }
    assert!(!seen.contains("TASKVOICE_"), "{seen}");
}
