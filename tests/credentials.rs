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
    // Update; voice; "Another server" for each (after "Keep", the presets and, for speech, the
    // language model's server); default model. A server on this computer is tested without
    // asking and without a key.
    let mut input = Cursor::new(format!("y\n\n8\n{endpoint}\n\n8\n{endpoint}\n\n\n"));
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
    // Two from the setup, then two from each doctor run.
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 6);
    for request in &requests[..4] {
        assert!(!request.headers.contains_key("authorization"));
    }
    for request in &requests[4..] {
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

/// Some servers take their key in the path of the address: it is hidden wherever the address is
/// shown, and the rest of the path stays.
#[test]
fn a_key_in_the_path_of_an_address_is_hidden() {
    let env = IsolatedEnv::new("unused", "unused");
    // Assembled so that secret scanners don't take it for a real key.
    let key = ["sk", "synthetic0123456789abcdefABCDEF"].join("-");
    let address = support::net::unreachable_url().replace("/v1", &format!("/{key}/v1"));
    std::fs::write(
        &env.config_path,
        format!("[asr]\nbase_url = \"{address}\"\n\n[llm]\nbase_url = \"{address}\"\n"),
    )
    .unwrap();
    let runs: [&[&str]; 6] = [
        &["config", "get"],
        &["--json", "config", "get"],
        &["config", "get", "llm.base_url"],
        &["config", "set", "llm.base_url", &address],
        &["doctor"],
        &["--json", "doctor"],
    ];
    for args in runs {
        let output = env
            .cmd()
            .env("TASKVOICE_DOCTOR_SKIP_MIC", "true")
            .args(args)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stdout.contains(&key) && !stderr.contains(&key),
            "{args:?}\nstdout: {stdout}\nstderr: {stderr}"
        );
        if args == ["config", "get", "llm.base_url"] {
            assert!(stdout.contains("/***/v1"), "{stdout}");
        }
    }
}

/// A key typed where a model's name or a setting's name belongs is treated as a key: `config
/// get`, `doctor` (text and JSON), a refused `config set|get|unset` and a failing capture never
/// repeat it. `config set llm.api_key -` takes a key from standard input, off the command line.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_typed_into_a_model_or_a_setting_name_is_never_repeated() {
    use std::io::Write;
    use std::process::Stdio;
    // Assembled so that secret scanners don't take the fixtures for real keys.
    let llm_model = concat!("sk", "-proj-MODELKEY0123456789abcdefXYZ");
    let asr_model = concat!("gsk", "_aB3dE5gH7jK9mN1pQ3sT5vW7yZ9bC1dE3fG5");
    let in_name = concat!("sk", "-proj-NAMEKEY0123456789abcdefXYZ");
    let from_stdin = concat!("sk", "-proj-STDINKEY0123456789abcdefXY");
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let base = format!("{}/v1", server.uri());
    let env = IsolatedEnv::new(&base, &base);
    let file = format!(
        "[asr]\nbase_url = \"{base}\"\nmodel = \"{asr_model}\"\n\n[llm]\nbase_url = \"{base}\"\nmodel = \"{llm_model}\"\n"
    );
    std::fs::write(&env.config_path, &file).unwrap();
    let typed = format!("llm.api_key={in_name}");
    let runs: Vec<Vec<&str>> = vec![
        vec!["config", "get"],
        vec!["--json", "config", "get"],
        vec!["config", "get", "llm.model"],
        vec!["--json", "config", "get", "asr.model"],
        vec!["doctor", "--skip-mic"],
        vec!["--json", "doctor", "--skip-mic"],
        vec!["--yes", "text", "buy milk"],
        vec!["config", "set", &typed, "x"],
        vec!["config", "set", &typed],
        vec!["config", "get", &typed],
        vec!["config", "unset", &typed],
    ];
    for args in &runs {
        let output = env
            .cmd()
            .env("TASKVOICE_DOCTOR_SKIP_MIC", "true")
            .arg("--no-notify")
            .args(args)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        for secret in [llm_model, asr_model, in_name] {
            assert!(
                !stdout.contains(secret) && !stderr.contains(secret),
                "{args:?}\nstdout: {stdout}\nstderr: {stderr}"
            );
        }
        if args[..] == ["config", "get", "llm.model"] {
            assert_eq!(stdout, "(set, hidden)\n");
            assert!(
                stderr.contains("`llm.model` looks like an API key")
                    && stderr.contains("`asr.model` looks like an API key"),
                "{stderr}"
            );
        }
        if args[..] == ["config", "set", &typed, "x"] {
            assert!(!output.status.success());
            assert!(
                stderr.contains("`llm.api_key=…` is not a setting name")
                    && stderr.contains("taskvoice config set llm.api_key -"),
                "{stderr}"
            );
        }
    }
    // `-` with such a name fails at once, whatever standard input holds.
    for input in [format!("{in_name}\n"), format!("{in_name}\nsecond line\n")] {
        for name in [typed.as_str(), "llm.modle"] {
            let mut child = env
                .cmd()
                .args(["config", "set", name, "-"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            // The command may exit before it reads anything.
            let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
            let output = child.wait_with_output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{name}: {stderr}");
            assert!(
                stderr.contains("is not a setting name")
                    || stderr.contains("is not a taskvoice setting"),
                "{stderr}"
            );
            assert!(
                !stdout.contains(in_name) && !stderr.contains(in_name),
                "{name}\nstdout: {stdout}\nstderr: {stderr}"
            );
            assert!(!stderr.contains("Value for"), "{stderr}");
        }
    }
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), file);
    for stored in ["perf.jsonl", "worker.log"] {
        let text = std::fs::read_to_string(env.state_dir.join(stored)).unwrap_or_default();
        for secret in [llm_model, asr_model, in_name] {
            assert!(!text.contains(secret), "{stored}: {text}");
        }
    }

    // `-` reads the value from standard input and repeats it nowhere.
    let mut child = env
        .cmd()
        .args(["config", "set", "llm.api_key", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{from_stdin}").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let shown = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!shown.contains(from_stdin), "{shown}");
    let saved = Config::load_from_file(&env.config_path).unwrap();
    assert_eq!(saved.llm.api_key.as_deref(), Some(from_stdin));
}
