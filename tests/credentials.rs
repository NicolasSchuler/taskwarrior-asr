//! Exercise the real credential resolution path using disposable configuration and mock HTTP.

mod support;

use std::io::Cursor;

use serde_json::json;
use support::{IsolatedEnv, task_installed};
use taskvoice::config::Config;
use taskvoice::init::{InitEnvironment, Prompter, run_init_with};
use taskvoice::taskwarrior::TaskwarriorClient;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn changing_servers_in_init_never_forwards_old_keys_on_doctor_requests() {
    if !task_installed() {
        return;
    }
    let server = MockServer::start().await;
    for (route, response) in [
        ("/v1/audio/transcriptions", json!({"text": ""})),
        (
            "/v1/chat/completions",
            json!({"choices":[{"message":{"content":r#"{"ok":true}"#}}]}),
        ),
    ] {
        Mock::given(method("POST"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(response))
            .mount(&server)
            .await;
    }
    let env = IsolatedEnv::new("http://127.0.0.1:1/v1", "http://127.0.0.1:1/v1");
    let mut config = Config::load_from_file(&env.config_path).unwrap();
    config.asr.api_key = Some("sk-synthetic-old-asr".into());
    config.llm.api_key_env = Some("OLD_TEST_LLM_KEY".into());
    config.save_to_file(&env.config_path).unwrap();

    // Inject an empty device list to avoid enumerating the machine's microphones.
    let setup = InitEnvironment {
        in_kitty: false,
        taskwarrior: TaskwarriorClient::with_isolated_store("task", &env.taskrc, &env.taskdata),
        input_devices: Vec::new,
    };
    let endpoint = format!("{}/v1", server.uri());
    let mut input = Cursor::new(format!("y\n{endpoint}\n\n\n\n{endpoint}\n\n\n\n"));
    let mut output = Vec::new();
    let mut wizard = Prompter {
        input: &mut input,
        out: &mut output,
        secret_from_terminal: false,
        color: false,
    };
    run_init_with(&env.config_path, &mut wizard, &setup).unwrap();
    assert!(!String::from_utf8_lossy(&output).contains("sk-synthetic-old-asr"));

    for explicit_override in [false, true] {
        let mut cmd = env.cmd();
        cmd.env("OLD_TEST_LLM_KEY", "sk-synthetic-old-llm")
            .env("HOME", env._tmp.path())
            .env("XDG_CONFIG_HOME", env._tmp.path())
            .args(["--no-notify", "--json", "doctor", "--skip-mic"]);
        if explicit_override {
            cmd.env("TASKVOICE_ASR_API_KEY", "sk-synthetic-new")
                .env("TASKVOICE_LLM_API_KEY_ENV", "NEW_TEST_LLM_KEY")
                .env("NEW_TEST_LLM_KEY", "sk-synthetic-new");
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!String::from_utf8_lossy(&output.stdout).contains("sk-synthetic"));
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 4);
    for request in &requests[..2] {
        assert!(!request.headers.contains_key("authorization"));
    }
    for request in &requests[2..] {
        assert_eq!(request.headers["authorization"], "Bearer sk-synthetic-new");
    }
}

#[test]
fn malformed_config_diagnostics_do_not_repeat_values_in_either_output_stream() {
    let env = IsolatedEnv::new("http://127.0.0.1:1/v1", "http://127.0.0.1:1/v1");
    for (raw, secret) in [
        ("[asr]\napi_key=12345678", "12345678"),
        ("[llm]\ntimeout_secs='synthetic-secret'", "synthetic-secret"),
        (
            "[behavior]\ndefault_due_time='synthetic-secret'",
            "synthetic-secret",
        ),
    ] {
        std::fs::write(&env.config_path, raw).unwrap();
        for mode in ["--plain", "--json"] {
            let output = env
                .cmd()
                .args(["--no-notify", mode, "perf"])
                .output()
                .unwrap();
            assert!(!output.status.success());
            let diagnostic = String::from_utf8_lossy(&output.stderr);
            assert!(diagnostic.contains("config.toml"));
            assert!(!diagnostic.contains(secret));
            assert!(!String::from_utf8_lossy(&output.stdout).contains(secret));
        }
    }
}
