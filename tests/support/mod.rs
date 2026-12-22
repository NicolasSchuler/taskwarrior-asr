//! Each integration test binary uses a subset of these isolated test helpers.
#![allow(dead_code)]

pub mod git;
pub mod net;
pub mod wait;

use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

fn taskvoice_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_taskvoice"))
}

/// Panic with the operating system's error unless a C library call (`openpty`, `kill`, ...)
/// returned 0. Call it straight after the call, before anything else can change `errno`.
#[cfg(unix)]
#[track_caller]
pub fn assert_os_ok(result: i32, call: &str) {
    if result != 0 {
        panic!("{call} failed: {}", std::io::Error::last_os_error());
    }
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

        let env = Self {
            _tmp: tmp,
            repo,
            state_dir,
            config_path,
            taskrc,
            taskdata,
        };
        // A store in use, as for anyone who runs taskvoice: Taskwarrior 3 creates its database
        // on first use, and reads that run side by side while it does may be repeated once,
        // which would change the counts of `task` calls tests assert.
        if task_installed() {
            env.task(&["count"]);
        }
        // The repository's `.taskvoice.toml` settings are approved, as after `taskvoice trust`;
        // tests about approval revoke it first.
        env.approve_settings_in(&env.repo);
        env
    }

    /// Approve the `.taskvoice.toml` of the repository at `dir` as `taskvoice --yes trust` does:
    /// needed again after a test rewrites a file's `instructions`, `vocabulary`,
    /// `sync_markdown` or `meetings_dir`.
    pub fn approve_settings_in(&self, dir: &Path) {
        let trusted = self
            .cmd()
            .args(["--yes", "trust"])
            .arg(dir)
            .output()
            .unwrap();
        assert!(trusted.status.success(), "{trusted:?}");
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
        // An MCP client's project folder or terminal/agent env would otherwise leak host state.
        for var in [
            "CLAUDE_PROJECT_DIR",
            "CODEX_HOME",
            "COPILOT_HOME",
            "KITTY_WINDOW_ID",
            "TMUX",
            "XDG_STATE_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
        ] {
            c.env_remove(var);
        }
        c.current_dir(&self.repo)
            .env("HOME", self._tmp.path())
            .env("XDG_CONFIG_HOME", self._tmp.path().join("config"))
            .env("TASKVOICE_CONFIG", &self.config_path)
            .env("TASKVOICE_STATE_DIR", &self.state_dir)
            .env("TASKRC", &self.taskrc)
            .env("TASKDATA", &self.taskdata)
            .env("NO_COLOR", "1")
            // Never open the developer's microphone in tests (even if a test invokes `doctor`).
            .env("TASKVOICE_DOCTOR_SKIP_MIC", "1")
            // `--clipboard` never reads the developer's clipboard: this command fails, and a test
            // that needs clipboard text names its own program (`clipboard_command`).
            .env("TASKVOICE_CLIPBOARD_COMMAND", "false");
        c
    }

    /// A program for `TASKVOICE_CLIPBOARD_COMMAND` that prints `text` as the clipboard.
    #[cfg(unix)]
    pub fn clipboard_command(&self, text: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let clipboard = self._tmp.path().join("clipboard.txt");
        fs::write(&clipboard, text).unwrap();
        let program = self._tmp.path().join("paste");
        fs::write(
            &program,
            format!(
                "#!/bin/sh
exec cat '{}'
",
                clipboard.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        // macOS checks a new executable the first time it runs, which on a busy computer can take
        // longer than taskvoice waits for a clipboard program.
        assert!(Command::new(&program).output().unwrap().status.success());
        program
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

/// The calls logged by the stand-ins of [`IsolatedEnv::log_subprocesses`].
pub struct SubprocessLog {
    path: PathBuf,
}

impl SubprocessLog {
    /// How many times `program` ran since the last [`Self::clear`].
    pub fn count(&self, program: &str) -> usize {
        self.calls(program).len()
    }

    /// The arguments of each call of `program`, oldest first.
    pub fn calls(&self, program: &str) -> Vec<String> {
        let prefix = format!("{program} ");
        fs::read_to_string(&self.path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.strip_prefix(&prefix).map(str::to_owned))
            .collect()
    }

    pub fn clear(&self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl IsolatedEnv {
    /// Put logging stand-ins for `programs` (such as `git`, `task` or `tput`) first on the `PATH`
    /// of `cmd`. Each call appends the program's name and arguments to the returned log, then
    /// runs the real program found on the current `PATH`. Starts a new, empty log.
    #[cfg(unix)]
    pub fn log_subprocesses(&self, cmd: &mut Command, programs: &[&str]) -> SubprocessLog {
        use std::os::unix::fs::PermissionsExt;
        let shims = self._tmp.path().join("logging-shims");
        fs::create_dir_all(&shims).unwrap();
        let log = self._tmp.path().join("subprocess-calls");
        for program in programs {
            let real = Command::new("sh")
                .args(["-c", &format!("command -v {program}")])
                .output()
                .unwrap();
            let real = String::from_utf8(real.stdout).unwrap();
            assert!(!real.trim().is_empty(), "{program} is not installed");
            let shim = shims.join(program);
            fs::write(
                &shim,
                format!(
                    "#!/bin/sh\necho \"{program} $*\" >> '{}'\nexec '{}' \"$@\"\n",
                    log.display(),
                    real.trim()
                ),
            )
            .unwrap();
            fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = format!("{}:{}", shims.display(), std::env::var("PATH").unwrap());
        cmd.env("PATH", path);
        let log = SubprocessLog { path: log };
        log.clear();
        log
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
    /// chosen stream) any write whose arguments, or for `task import` whose JSON on standard
    /// input, contain `needle`, and otherwise runs the real `task` in this environment's
    /// isolated database.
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
                "#!/bin/sh\ninput=''\nfor arg in \"$@\"; do [ \"$arg\" = import ] && input=$(cat); done\nfor arg in \"$@\" \"$input\"; do\n  case \"$arg\" in\n    *\"{needle}\"*) echo \"{message}\"{redirect}; exit 1 ;;\n  esac\ndone\nif [ -n \"$input\" ]; then printf '%s' \"$input\" | \"{real}\" \"$@\"; exit $?; fi\nexec \"{real}\" \"$@\"\n"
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

    /// Stand-ins for the desktop notifiers (`osascript`, `notify-send`) that write what they
    /// were asked to show to a file instead, so no real notification is ever sent.
    #[cfg(unix)]
    pub fn notifier_stub(&self) -> NotifierStub {
        use std::os::unix::fs::PermissionsExt;
        let bin = self._tmp.path().join("notifier-bin");
        let log = self._tmp.path().join("notifications.log");
        fs::create_dir_all(&bin).unwrap();
        for name in ["osascript", "notify-send"] {
            let script = bin.join(name);
            fs::write(
                &script,
                format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", log.display()),
            )
            .unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        NotifierStub { bin, log }
    }
}

/// Desktop notifiers that record instead of showing; see [`IsolatedEnv::notifier_stub`].
pub struct NotifierStub {
    bin: PathBuf,
    log: PathBuf,
}

impl NotifierStub {
    /// Turn notifications on for `cmd` and send them to this stub (never to Kitty).
    pub fn attach<'a>(&self, cmd: &'a mut Command) -> &'a mut Command {
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(self.bin.clone()).chain(std::env::split_paths(&inherited)),
        )
        .unwrap();
        cmd.env("PATH", path)
            .env("TASKVOICE_NOTIFY", "true")
            .env("TERM", "dumb")
            .env_remove("KITTY_WINDOW_ID")
    }

    /// The notifications shown so far, one line each, waiting up to a minute for `count`.
    pub fn wait_for(&self, count: usize) -> Vec<String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let shown: Vec<String> = fs::read_to_string(&self.log)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect();
            if shown.len() >= count || std::time::Instant::now() > deadline {
                return shown;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

/// An OpenAI-compatible chat reply whose message content is `content`.
pub fn chat_reply(content: &str) -> Value {
    serde_json::json!({ "choices": [{ "message": { "content": content } }] })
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
