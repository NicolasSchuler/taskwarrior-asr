//! Each integration test binary uses a subset of these isolated test helpers.
#![allow(dead_code)]

pub mod git;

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

        // Create an initial commit so `git rev-parse --short HEAD` yields branch@sha provenance.
        git::init_with_commit(&repo, "README.md", "# paper-ablation\n");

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

    pub fn cmd(&self) -> Command {
        let mut c = Command::new(taskvoice_bin());
        // Scrub any inherited TASKVOICE_* environment variables from the developer shell.
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("TASKVOICE_") {
                c.env_remove(k);
            }
        }
        // The binary's own `git` children inherit this hermetic Git configuration.
        git::isolate(&mut c);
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

/// Where a [`IsolatedEnv::task_rejecting`] stand-in prints its rejection.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RejectOn {
    Stdout,
    Stderr,
}

impl IsolatedEnv {
    /// A `task` stand-in for `TASKVOICE_TASK_BIN`: it rejects (exit 1, printing `message` on the
    /// chosen stream) any write whose arguments contain `needle`, and otherwise runs the real
    /// `task` in this environment's isolated database.
    #[cfg(unix)]
    pub fn task_rejecting(&self, needle: &str, message: &str, stream: RejectOn) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let real = Command::new("which")
            .arg("task")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap();
        let redirect = match stream {
            RejectOn::Stdout => "",
            RejectOn::Stderr => " >&2",
        };
        let script = self._tmp.path().join("task-rejecting");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    *\"{needle}\"*) echo \"{message}\"{redirect}; exit 1 ;;\n  esac\ndone\nexec \"{real}\" \"$@\"\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// The captures waiting in `failed/` (not their `.meta.json` sidecars), oldest first.
    pub fn failed_captures(&self) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(self.state_dir.join("failed")) else {
            return Vec::new();
        };
        let mut paths: Vec<PathBuf> = entries
            .map(|e| e.unwrap().path())
            .filter(|p| {
                let name = p.file_name().unwrap().to_string_lossy();
                name.ends_with(".txt") || name.ends_with(".wav") || name.ends_with(".items.json")
            })
            .collect();
        paths.sort();
        paths
    }

    /// The `.meta.json` sidecar of a saved capture.
    pub fn failed_meta(&self, capture: &std::path::Path) -> Value {
        let mut name = capture.file_name().unwrap().to_os_string();
        name.push(".meta.json");
        serde_json::from_slice(&fs::read(capture.with_file_name(name)).unwrap()).unwrap()
    }
}

/// An OpenAI-compatible chat reply whose message content is `content`.
pub fn chat_reply(content: &str) -> Value {
    serde_json::json!({ "choices": [{ "message": { "content": content } }] })
}
