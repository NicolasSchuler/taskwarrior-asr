//! Each integration test binary uses a subset of these isolated test helpers.
#![allow(dead_code)]

use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output};
use tempfile::TempDir;

fn taskvoice_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_taskvoice"))
}

pub fn task_installed() -> bool {
    let ok = Command::new("task")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ok && std::env::var_os("CI").is_some() {
        panic!("Taskwarrior (`task`) is required in CI; refusing to skip integration tests");
    }
    if !ok {
        // Written straight to the stderr handle so the test harness does not capture it.
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED (task not installed): integration test needs Taskwarrior"
        );
    }
    ok
}

pub struct IsolatedEnv {
    pub _tmp: TempDir,
    pub repo: PathBuf,
    pub state_dir: PathBuf,
    pub config_path: PathBuf,
    pub taskrc: PathBuf,
    pub taskdata: PathBuf,
}

impl IsolatedEnv {
    pub fn new(asr_url: &str, llm_url: &str) -> Self {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("paper-ablation");
        let state_dir = tmp.path().join("state");
        let taskdata = tmp.path().join("taskdata");
        let taskrc = tmp.path().join("taskrc");
        let config_path = tmp.path().join("config.toml");

        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&taskdata).unwrap();
        // An explicit, empty hook directory: Taskwarrior would otherwise run the hooks in the
        // developer's own `~/.task/hooks` against this disposable store.
        let hooks = tmp.path().join("hooks");
        fs::create_dir_all(&hooks).unwrap();
        fs::write(
            &taskrc,
            format!(
                "data.location={}\nhooks.location={}\n",
                taskdata.display(),
                hooks.display()
            ),
        )
        .unwrap();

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

        let env = Self {
            _tmp: tmp,
            repo,
            state_dir,
            config_path,
            taskrc,
            taskdata,
        };
        // The repository's `.taskvoice.toml` text for models is approved, as after
        // `taskvoice trust`; tests about approval revoke it first.
        let trusted = env.cmd().args(["--yes", "trust"]).output().unwrap();
        assert!(trusted.status.success(), "{trusted:?}");
        env
    }

    pub fn cmd(&self) -> Command {
        let mut c = Command::new(taskvoice_bin());
        // Scrub any inherited TASKVOICE_* environment variables from the developer shell.
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("TASKVOICE_") {
                c.env_remove(k);
            }
        }
        // An MCP client's project folder would otherwise point `taskvoice mcp` at a real repository.
        c.env_remove("CLAUDE_PROJECT_DIR");
        c.current_dir(&self.repo)
            .env("HOME", self._tmp.path())
            .env("XDG_CONFIG_HOME", self._tmp.path().join("config"))
            .env("TASKVOICE_CONFIG", &self.config_path)
            .env("TASKVOICE_STATE_DIR", &self.state_dir)
            .env("TASKRC", &self.taskrc)
            .env("TASKDATA", &self.taskdata)
            .env("NO_COLOR", "1");
        c
    }

    /// Install an executable Taskwarrior hook script (for example `on-exit.sync`) in this
    /// store's private hook directory.
    #[cfg(unix)]
    pub fn install_hook(&self, name: &str, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let path = self._tmp.path().join("hooks").join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Remove a hook installed with [`Self::install_hook`].
    pub fn remove_hook(&self, name: &str) {
        fs::remove_file(self._tmp.path().join("hooks").join(name)).unwrap();
    }

    /// Invoke native Taskwarrior in the same disposable database as the CLI.
    pub fn task(&self, args: &[&str]) -> Output {
        let out = Command::new("task")
            .current_dir(&self.repo)
            .env("TASKRC", &self.taskrc)
            .env("TASKDATA", &self.taskdata)
            .args(["rc.verbose=nothing", "rc.json.array=on"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "task {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    /// Seed list fixtures in one native call, outside the CLI paths under test.
    pub fn import_tasks(&self, tasks: &[Value]) {
        let path = self._tmp.path().join("tasks.json");
        fs::write(&path, serde_json::to_vec(tasks).unwrap()).unwrap();
        self.task(&["import", path.to_str().unwrap()]);
    }

    pub fn export(&self) -> Vec<Value> {
        serde_json::from_slice(&self.task(&["export"]).stdout).unwrap()
    }
}

/// Run `command` (a `taskvoice mcp` invocation) with an `initialize` at `version`, then each of
/// `calls` as a `tools/call`. Returns each call's payload (`structuredContent`, or the parsed
/// text block when the version has none) and whether it was a tool error.
pub fn mcp_calls(command: Command, version: &str, calls: &[(&str, Value)]) -> Vec<(Value, bool)> {
    use serde_json::json;
    use std::process::Stdio;

    let mut command = command;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        let init = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":version,"capabilities":{}}});
        writeln!(stdin, "{init}").unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
        )
        .unwrap();
        for (i, (name, args)) in calls.iter().enumerate() {
            let call = json!({"jsonrpc":"2.0","id":i + 1,"method":"tools/call","params":{"name":name,"arguments":args}});
            writeln!(stdin, "{call}").unwrap();
        }
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let lines: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), calls.len() + 1, "{lines:?}");
    lines[1..]
        .iter()
        .map(|line| {
            let result = &line["result"];
            let is_error = result["isError"] == true;
            let payload = match result.get("structuredContent") {
                Some(structured) => structured.clone(),
                None => {
                    let text = result["content"][0]["text"].as_str().unwrap_or_default();
                    serde_json::from_str(text).unwrap_or_else(|_| json!(text))
                }
            };
            (payload, is_error)
        })
        .collect()
}
