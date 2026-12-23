//! `taskvoice doctor` through the CLI: servers nobody set up are optional, each problem ends
//! with a next step, and coding agents are found by their registered MCP server. The
//! microphone is never opened (`TASKVOICE_DOCTOR_SKIP_MIC`), and every server is a mock or a
//! closed port.

mod support;

use std::fs;
use std::process::{Command, Output};

use serde_json::{Value, json};
use support::{IsolatedEnv, task_installed};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// `taskvoice` in `env` with the microphone check off and no Kitty, tmux or Codex settings
/// inherited from the developer's terminal.
fn doctor(env: &IsolatedEnv) -> Command {
    let mut cmd = env.cmd();
    cmd.env("TASKVOICE_DOCTOR_SKIP_MIC", "1")
        .env("TERM", "xterm-256color")
        .env_remove("KITTY_WINDOW_ID")
        .env_remove("TMUX")
        .env_remove("CODEX_HOME");
    cmd
}

fn report(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
}

fn check<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == name)
        .unwrap_or_else(|| panic!("no {name} row in {report}"))
}

async fn healthy_llm() -> MockServer {
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"content": "{\"ok\": true}"}}]
        })))
        .mount(&llm)
        .await;
    llm
}

/// Keep only the `[llm]` server in the isolated config file.
fn drop_asr_settings(env: &IsolatedEnv) {
    let config = fs::read_to_string(&env.config_path).unwrap();
    let start = config.find("[asr]").unwrap();
    let end = config.find("[llm]").unwrap();
    fs::write(
        &env.config_path,
        format!("{}{}", &config[..start], &config[end..]),
    )
    .unwrap();
}

#[tokio::test]
async fn a_text_only_setup_passes_with_voice_marked_as_not_set_up() {
    if !task_installed() {
        return;
    }
    let llm = healthy_llm().await;
    let env = IsolatedEnv::new("unused", &format!("{}/v1", llm.uri()));
    drop_asr_settings(&env);

    // `--skip-asr` keeps the built-in speech-to-text address (a real local port) untouched.
    let out = doctor(&env)
        .args(["--json", "doctor", "--skip-asr"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let report = report(&out);
    assert_eq!(report["all_passed"], true);
    let asr = check(&report, "ASR endpoint");
    assert_eq!(asr["status"], "skip");
    assert_eq!(asr["required"], false);
    let mic = check(&report, "Microphone");
    assert_eq!(mic["status"], "skip");
    assert_eq!(mic["detail"], "not checked: voice capture is not set up");
    let llm_row = check(&report, "LLM + JSON");
    assert_eq!(llm_row["status"], "pass", "{llm_row}");
    assert_eq!(llm_row["required"], true);
    // Nothing that is not used warns: no Kitty keys and no agent means a skipped row.
    assert_eq!(check(&report, "Integrations")["status"], "skip");
    assert_eq!(check(&report, "Configuration")["status"], "pass");
}

#[tokio::test]
async fn a_failing_server_ends_with_next_steps_and_its_address_once() {
    if !task_installed() {
        return;
    }
    let llm = healthy_llm().await;
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );

    let out = doctor(&env).args(["--plain", "doctor"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stdout}\n{stderr}");
    assert!(stderr.contains("1 doctor check failed"), "{stderr}");
    let address = support::net::unreachable_addr().to_string();
    assert_eq!(stdout.matches(&address).count(), 1, "{stdout}");
    let steps = stdout.find("Next steps").expect("a next-steps block");
    let after = &stdout[steps..];
    assert!(
        after.contains("Speech server: start your local server"),
        "{stdout}"
    );
    assert!(
        after
            .lines()
            .any(|line| line.trim() == "taskvoice config set asr.base_url ADDRESS"),
        "{stdout}"
    );
    // The problem comes first; what is fine is only counted, and `--all` shows it.
    assert!(
        stdout.starts_with("◆ taskvoice doctor\n\n  ✗ Speech server "),
        "{stdout}"
    );
    let passed = stdout.find(" checks passed\n").expect("a count");
    assert!(passed < steps, "{stdout}");
    assert!(!stdout.contains("Taskwarrior"), "{stdout}");
    assert!(stdout.contains("`taskvoice doctor --all`"), "{stdout}");

    // The config file is named from the home folder, and `TASKVOICE_CONFIG` (which only picks
    // the file) and `TASKVOICE_DOCTOR_SKIP_MIC` are not setting overrides.
    let out = doctor(&env)
        .args(["--plain", "doctor", "--all"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Taskwarrior"), "{stdout}");
    assert!(stdout.contains("Next steps"), "{stdout}");
    assert!(stdout.contains("using ~/config.toml"), "{stdout}");
    assert!(stdout.contains("no TASKVOICE_* overrides"), "{stdout}");
    assert!(stdout.contains("skipped (--skip-mic)"), "{stdout}");

    let out = doctor(&env).args(["--json", "doctor"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let report = report(&out);
    let asr = check(&report, "ASR endpoint");
    assert_eq!(asr["status"], "fail");
    assert_eq!(asr["required"], true);
    assert_eq!(
        asr["next_steps"][0]["command"],
        "taskvoice config set asr.base_url ADDRESS"
    );
}

/// `doctor` is what to run when something is wrong, so a config file that does not load is a
/// failed row with the way to fix it, and the rest is still checked.
#[test]
fn a_config_file_that_does_not_load_is_a_failed_check_with_its_fix() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let missing = env._tmp.path().join("nowhere.toml");
    fs::write(&env.config_path, "[llm]\ntimeout_secs = \"soon\"\n").unwrap();
    for (args, problem, command) in [
        (
            vec!["--json", "doctor"],
            "`llm.timeout_secs` must be a whole number",
            "taskvoice config edit".to_string(),
        ),
        (
            vec!["--json", "--config", missing.to_str().unwrap(), "doctor"],
            "nowhere.toml",
            "taskvoice init --config ~/nowhere.toml".to_string(),
        ),
    ] {
        let out = doctor(&env).args(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let report = report(&out);
        let config = check(&report, "Configuration");
        assert_eq!(config["status"], "fail", "{config}");
        assert!(
            config["detail"].as_str().unwrap().contains(problem),
            "{config}"
        );
        assert_eq!(config["next_steps"][0]["command"], command, "{config}");
        for name in ["ASR endpoint", "Microphone", "LLM + JSON"] {
            assert_eq!(check(&report, name)["status"], "skip", "{report}");
        }
        assert_eq!(check(&report, "Taskwarrior")["status"], "pass", "{report}");
    }

    // Any other command stops, and says how to open the file.
    let out = env.cmd().arg("status").output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        stderr.contains("fix it with `taskvoice config edit`"),
        "{stderr}"
    );
    let named = env
        .cmd()
        .env_remove("TASKVOICE_CONFIG")
        .args(["--config", env.config_path.to_str().unwrap(), "status"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&named.stderr).replace('\n', " ");
    assert!(
        stderr.contains("fix it with `taskvoice --config ") && stderr.contains(" config edit`"),
        "{stderr}"
    );
}

/// A value in the config file is not used while a variable overrides it, so the next step names
/// the variable instead of a `config set` that would change nothing.
#[test]
fn a_server_address_from_a_variable_is_fixed_in_the_variable() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let out = doctor(&env)
        .env("TASKVOICE_LLM_BASE_URL", support::net::unreachable_url())
        .env("TASKVOICE_ASR_BASE_URL", "asr.example")
        .args(["--json", "doctor"])
        .output()
        .unwrap();
    let report = report(&out);
    let steps = |name: &str| check(&report, name)["next_steps"].to_string();
    let llm = steps("LLM + JSON");
    assert!(llm.contains("TASKVOICE_LLM_BASE_URL sets it now"), "{llm}");
    assert!(!llm.contains("config set llm.base_url"), "{llm}");
    // An address nothing can be sent to is called that, not a server that does not answer.
    let asr = steps("ASR endpoint");
    assert!(asr.contains("a whole address"), "{asr}");
    assert!(asr.contains("TASKVOICE_ASR_BASE_URL sets it now"), "{asr}");
}

#[test]
fn integrations_name_the_coding_agents_that_registered_taskvoice() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let home = env._tmp.path();
    fs::write(
        home.join(".claude.json"),
        r#"{"mcpServers": {"taskvoice": {"type": "stdio", "command": "taskvoice", "args": ["mcp"]}}}"#,
    )
    .unwrap();
    fs::create_dir_all(home.join(".codex")).unwrap();
    fs::write(
        home.join(".codex/config.toml"),
        "[mcp_servers.taskvoice]\ncommand = \"taskvoice\"\nargs = [\"mcp\"]\n",
    )
    .unwrap();

    let out = doctor(&env)
        .args(["--json", "doctor", "--skip-asr", "--skip-llm"])
        .output()
        .unwrap();
    let report = report(&out);
    let integrations = check(&report, "Integrations");
    assert_eq!(integrations["status"], "pass", "{integrations}");
    assert!(
        integrations["detail"]
            .as_str()
            .unwrap()
            .contains("MCP server registered with Claude Code, Codex"),
        "{integrations}"
    );
    assert_eq!(integrations["required"], false);
    // Both servers are set up but skipped: nothing failed.
    assert!(out.status.success(), "{out:?}");
    assert_eq!(check(&report, "ASR endpoint")["status"], "skip");
    assert_eq!(check(&report, "LLM + JSON")["status"], "skip");
}

/// The Timewarrior row says whether Timewarrior's `on-modify` hook is in Taskwarrior's
/// hook folder and would run. It is optional, so without the hook it is skipped, not a warning.
/// The hook is looked for, never run: it would leave a marker file.
#[test]
fn the_timewarrior_row_finds_the_hook_without_running_it() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new("unused", "unused");
    let marker = env.repo.join("hook-ran");
    let run = |env: &IsolatedEnv| {
        let out = doctor(env)
            .args(["--json", "doctor", "--skip-asr", "--skip-llm"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        check(&report(&out), "Timewarrior hook").clone()
    };

    let row = run(&env);
    assert_eq!(row["status"], "skip", "{row}");
    assert_eq!(row["required"], false, "{row}");
    assert!(
        row["detail"].as_str().unwrap().contains("not found"),
        "{row}"
    );
    assert_eq!(row["next_steps"], json!([]), "{row}");

    env.install_hook(
        "on-modify.timewarrior",
        &format!("#!/bin/sh\ntouch '{}'\ncat\n", marker.display()),
    );
    let row = run(&env);
    assert_eq!(row["status"], "pass", "{row}");
    assert!(
        row["detail"]
            .as_str()
            .unwrap()
            .contains("on-modify.timewarrior"),
        "{row}"
    );

    // Taskwarrior skips a hook that is not executable, and every hook while `hooks` is off.
    let hook = env
        .taskrc
        .parent()
        .unwrap()
        .join("hooks/on-modify.timewarrior");
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o644)).unwrap();
    }
    let row = run(&env);
    assert_eq!(row["status"], "warn", "{row}");
    assert!(
        row["next_steps"][0]["command"]
            .as_str()
            .unwrap()
            .starts_with("chmod +x "),
        "{row}"
    );
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let rc = fs::read_to_string(&env.taskrc).unwrap();
    fs::write(&env.taskrc, format!("{rc}hooks=off\n")).unwrap();
    let row = run(&env);
    assert_eq!(row["status"], "warn", "{row}");
    assert_eq!(
        row["next_steps"][0]["command"], "task config hooks on",
        "{row}"
    );

    assert!(!marker.exists(), "doctor ran the hook");
}
