//! Exercise the real credential resolution path using disposable configuration and mock HTTP.

mod support;

use std::io::Cursor;

use serde_json::json;
use support::{IsolatedEnv, task_installed};
use taskvoice::testing::Config;
use taskvoice::testing::TaskwarriorClient;
use taskvoice::testing::{InitEnvironment, Prompter, run_init_with};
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
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let mut config = Config::load_from_file(&env.config_path).unwrap();
    config.asr.api_key = Some("sk-synthetic-old-asr".into());
    config.llm.api_key_env = Some("OLD_TEST_LLM_KEY".into());
    config.save_to_file(&env.config_path).unwrap();

    // Inject an empty device list to avoid enumerating the machine's microphones.
    let setup = InitEnvironment {
        in_kitty: false,
        taskwarrior: TaskwarriorClient::with_isolated_store("task", &env.taskrc, &env.taskdata),
        input_devices: Vec::new,
        local_servers: Vec::new(),
        initialize_taskwarrior: |_| Ok(true),
        agents_on_path: Vec::new,
    };
    let endpoint = format!("{}/v1", server.uri());
    // Update; voice; "Another server" for each (after "Keep", the presets and, for
    // speech-to-text, the language model's server); default model; no key; no test.
    let mut input = Cursor::new(format!(
        "y\n\n8\n{endpoint}\n\n\nn\n8\n{endpoint}\n\n\nn\n\n\n\n"
    ));
    let mut output = Vec::new();
    let mut wizard = Prompter {
        input: &mut input,
        out: &mut output,
        terminal: false,
        color: false,
    };
    run_init_with(&env.config_path, &mut wizard, &setup)
        .await
        .unwrap();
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
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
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

/// A key pasted into a setting meant for something else (`api_key_env`, `base_url`) is never
/// shown: not by `config get`, `doctor` (text or JSON), a refused `config set`, or a failing
/// capture. The worker log gets the same load warnings (see the unit test in `src/lib.rs`).
#[test]
fn keys_pasted_into_the_wrong_setting_never_reach_any_output() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let file = format!(
        "[asr]\nbase_url = \"{}\"\napi_key_env = \"sk-pasted-secret\"\n\n[llm]\nbase_url = \"sk-pasted-secret\"\n",
        support::net::unreachable_url()
    );
    let runs: &[&[&str]] = &[
        &["config", "get"],
        &["--json", "config", "get"],
        &["config", "get", "asr.api_key_env"],
        &["config", "get", "llm.base_url"],
        &["--json", "config", "get", "llm.base_url"],
        &["doctor", "--skip-mic"],
        &["--json", "doctor", "--skip-mic"],
        &["config", "set", "asr.api_key_env", "sk-pasted-secret"],
        &["config", "set", "llm.base_url", "sk-pasted-secret"],
        &["--yes", "text", "buy milk"],
    ];
    for args in runs {
        std::fs::write(&env.config_path, &file).unwrap();
        let output = env
            .cmd()
            .env("TASKVOICE_DOCTOR_SKIP_MIC", "true")
            .arg("--no-notify")
            .args(*args)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stdout.contains("sk-pasted-secret") && !stderr.contains("sk-pasted-secret"),
            "{args:?}\nstdout: {stdout}\nstderr: {stderr}"
        );
        if args[..2] == ["config", "get"] && args.len() == 2 {
            assert!(output.status.success(), "{stderr}");
            assert!(
                stdout.contains("asr.api_key_env = (set, hidden)"),
                "{stdout}"
            );
            assert!(
                stderr.contains("add http:// or https:// in front"),
                "{stderr}"
            );
        }
    }
}
