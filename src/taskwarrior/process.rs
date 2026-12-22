//! Executable discovery, subprocess overrides, active pipe drains and deadlines.
use super::TaskwarriorError;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Default deadline for a single `task` invocation. Generous so slow hooks or a sync on a
/// network filesystem still finish, but bounded so a hung hook cannot freeze the CLI, the
/// hotkey worker or the MCP server forever.
pub const DEFAULT_TASK_TIMEOUT: Duration = Duration::from_secs(60);

/// Run `cmd` with stdin closed and stdout/stderr captured, like `Command::output`, but kill
/// and reap the child once `timeout` elapses and return an `ErrorKind::TimedOut` error.
///
/// Both pipes are drained on their own threads so a child writing more than a pipe buffer
/// (a multi-megabyte `task export`, or a chatty hook on stderr) cannot deadlock. On timeout
/// the reader threads are left to finish on their own: a grandchild such as a Taskwarrior
/// hook may still hold the pipes open, and the caller must not wait for it.
pub(crate) fn output_with_deadline(
    cmd: &mut Command,
    timeout: Duration,
) -> std::io::Result<Output> {
    collect_output(spawn_piped(cmd)?, timeout)
}

fn spawn_piped(cmd: &mut Command) -> std::io::Result<std::process::Child> {
    spawn_with_input(cmd, None)
}

/// Spawn `cmd` with its output piped and `input` written to its standard input on a thread of
/// its own (so a child that writes before it has read everything cannot block on a full pipe),
/// or with standard input closed when there is none.
fn spawn_with_input(
    cmd: &mut Command,
    input: Option<Vec<u8>>,
) -> std::io::Result<std::process::Child> {
    let stdin = if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let mut child = cmd
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let (Some(input), Some(mut pipe)) = (input, child.stdin.take()) {
        std::thread::spawn(move || {
            use std::io::Write;
            // A child that exits without reading everything closes the pipe: its exit status
            // tells what happened, so this error is not needed.
            let _ = pipe.write_all(&input);
        });
    }
    Ok(child)
}

/// What the helper threads of [`collect_output`] report.
enum Report {
    /// Everything one pipe (0 stdout, 1 stderr) delivered before end of file.
    Pipe(usize, std::io::Result<Vec<u8>>),
    /// The child exited (it is not reaped yet), or waiting for it failed.
    Exited(std::io::Result<()>),
}

fn collect_output(mut child: std::process::Child, timeout: Duration) -> std::io::Result<Output> {
    let deadline = Instant::now() + timeout;

    let pipes: [Option<Box<dyn Read + Send>>; 2] = [
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    ];
    let (tx, rx) = mpsc::channel();
    for (index, pipe) in pipes.into_iter().enumerate() {
        let Some(mut pipe) = pipe else { continue };
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let result = pipe.read_to_end(&mut buf).map(|_| buf);
            let _ = tx.send(Report::Pipe(index, result));
        });
    }
    // Wait for the exit on a thread of its own instead of polling: `waitid` with `WNOWAIT`
    // leaves the child unreaped, so its PID stays ours until `child.wait()` below, and killing
    // it after the deadline can never hit another process.
    let pid = child.id();
    let exit_tx = tx.clone();
    std::thread::spawn(move || {
        let _ = exit_tx.send(Report::Exited(wait_for_exit(pid)));
    });
    drop(tx);

    let kill_and_reap = |child: &mut std::process::Child| {
        let _ = child.kill();
        let _ = child.wait();
    };
    let timed_out = || {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("did not finish within {}s", timeout.as_secs_f64()),
        )
    };

    let mut captured = [Vec::new(), Vec::new()];
    let mut exit_seen = false;
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Report::Pipe(index, Ok(buf))) => captured[index] = buf,
            Ok(Report::Pipe(_, Err(err))) => {
                kill_and_reap(&mut child);
                return Err(err);
            }
            Ok(Report::Exited(result)) => exit_seen = result.is_ok(),
            // Every helper has reported: both pipes reached end of file and the child exited
            // (or waiting for it failed).
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                kill_and_reap(&mut child);
                return Err(timed_out());
            }
        }
    }

    let status = if exit_seen {
        // Exited already: this only collects the status.
        child.wait()?
    } else {
        // `waitid` failed, which it should not: fall back to polling until the deadline.
        loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                kill_and_reap(&mut child);
                return Err(timed_out());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let [stdout, stderr] = captured;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Block until child `pid` has exited, without reaping it (`waitid` with `WNOWAIT`).
fn wait_for_exit(pid: u32) -> std::io::Result<()> {
    let id = libc::id_t::from(pid);
    loop {
        // SAFETY: `info` is a plain C struct that `waitid` fills in; an all-zero value is valid.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid, writable `siginfo_t` for the duration of the call.
        let rc = unsafe { libc::waitid(libc::P_PID, id, &mut info, libc::WEXITED | libc::WNOWAIT) };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}
/// The only way taskvoice runs Taskwarrior.
///
/// # Invocation contract
///
/// Every call except [`Self::version`] is built by `run_command` as
/// `<task_bin> <extra_rc…> rc.confirmation=no rc.bulk=0 rc.context=none <args…>` with `LC_ALL=C`:
/// - `rc.confirmation=no`: stdin is `/dev/null`, so a confirmation prompt (deleting, modifying a
///   recurring task) could never be answered. Left out while Taskwarrior has no configuration
///   file: with it, 2.x creates a sample file and a data folder without asking, where 3.x
///   refuses. Without it, both refuse ([`TaskwarriorClient::lacks_rc_file`]).
/// - `rc.bulk=0`: no "this command will modify N tasks, proceed?" prompt either, whatever the
///   user's bulk threshold.
/// - `rc.context=none`: the user's active context would otherwise add its filter to every read
///   (hiding tasks from exports and lookups) and its defaults to every write.
/// - `LC_ALL=C`: messages are read in one language (see `FailedExit`).
///
/// Per-call overrides add `rc.verbose=nothing`, and reads add `rc.gc=0` and `rc.recurrence=no`
/// so a query never renumbers IDs or creates recurring instances (except the one read after a
/// batch that closed a task, see `fetch_by_uuids_settled`), plus `rc.json.array=on` for
/// exports. New tasks are written with `task import`, reading JSON from standard input; every
/// other call has its standard input closed.
///
/// Every call, `version` included, is killed after [`Self::timeout`]
/// ([`DEFAULT_TASK_TIMEOUT`] by default). A read reports [`TaskwarriorError::TimedOut`].
/// An interrupted write reports [`TaskwarriorError::UnknownWrite`] once the child was launched.
/// The binary is resolved once, when the client is created, by [`resolve_task_bin`]
/// ([`TASK_BIN_ENV`], then `PATH`, then [`FALLBACK_TASK_DIRS`]). Task identifiers are always
/// passed as separate arguments: a filter on several tasks gets one argument per UUID, never a
/// comma-joined list (see `fetch_by_uuids`).
#[derive(Debug, Clone)]
pub struct TaskwarriorClient {
    /// Binary to run: a bare name looked up on `PATH` at spawn time, or a path.
    pub task_bin: PathBuf,
    /// Arguments placed before the fixed overrides, e.g. `rc:<file>` and
    /// `rc.data.location=<dir>` for an isolated store ([`Self::with_isolated_store`]).
    pub extra_rc: Vec<String>,
    /// Deadline for each `task` invocation (`DEFAULT_TASK_TIMEOUT` unless a test shortens it).
    pub timeout: Duration,
    /// Number of `task` processes run through `run_raw` since the last reset, for perf records.
    pub(super) call_counter: Arc<AtomicUsize>,
}

/// Environment variable that pins the Taskwarrior binary.
pub const TASK_BIN_ENV: &str = "TASKVOICE_TASK_BIN";

/// Directories searched for `task` when it is not on `PATH`: where Homebrew (Apple silicon and
/// Intel) and system packages install it. Global-hotkey daemons often start taskvoice with a
/// minimal `PATH` that lacks them.
pub const FALLBACK_TASK_DIRS: [&str; 3] = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"];

/// The Taskwarrior binary to run: `pinned` (the value of [`TASK_BIN_ENV`]) when set; else the
/// name `task`, looked up on `PATH` when run, if `path` (the value of `PATH`) has it; else the
/// first `task` executable in `fallback_dirs`; else the name `task`, which then fails with
/// [`TaskwarriorError::NotFound`].
pub fn resolve_task_bin(
    pinned: Option<std::ffi::OsString>,
    path: Option<std::ffi::OsString>,
    fallback_dirs: &[PathBuf],
) -> PathBuf {
    if let Some(pinned) = pinned.filter(|p| !p.to_string_lossy().trim().is_empty()) {
        return PathBuf::from(pinned);
    }
    let on_path = path
        .as_deref()
        .is_some_and(|p| find_executable(std::env::split_paths(p), "task").is_some());
    if !on_path && let Some(found) = find_executable(fallback_dirs.iter().cloned(), "task") {
        return found;
    }
    PathBuf::from("task")
}

/// The first `dir/name` among `dirs` that is an executable file.
pub fn find_executable(dirs: impl IntoIterator<Item = PathBuf>, name: &str) -> Option<PathBuf> {
    dirs.into_iter()
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable_file(candidate))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    use std::os::unix::fs::PermissionsExt;
    meta.is_file() && meta.permissions().mode() & 0o111 != 0
}

impl Default for TaskwarriorClient {
    fn default() -> Self {
        let fallback_dirs: Vec<PathBuf> = FALLBACK_TASK_DIRS.iter().map(PathBuf::from).collect();
        let bin = resolve_task_bin(
            std::env::var_os(TASK_BIN_ENV),
            std::env::var_os("PATH"),
            &fallback_dirs,
        );
        Self {
            task_bin: bin,
            extra_rc: Vec::new(),
            timeout: DEFAULT_TASK_TIMEOUT,
            call_counter: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl TaskwarriorClient {
    /// A client for a throwaway store, for tests: `taskrc` and `data_dir` replace the user's.
    ///
    /// Panics when `taskrc` exists but sets no `hooks.location` naming an existing directory:
    /// Taskwarrior would run the hooks in the user's own `~/.task/hooks` against the throwaway
    /// store. A `taskrc` that does not exist yet is not checked; Taskwarrior 3 refuses to run
    /// without one, while 2.x creates it, without hooks, when a command passes
    /// `rc.confirmation=no`.
    pub fn with_isolated_store(
        task_bin: impl Into<PathBuf>,
        taskrc: &Path,
        data_dir: &Path,
    ) -> Self {
        if let Ok(settings) = std::fs::read_to_string(taskrc) {
            let hooks = settings
                .lines()
                .filter_map(|line| line.trim().strip_prefix("hooks.location="))
                .next_back();
            assert!(
                hooks.is_some_and(|dir| Path::new(dir.trim()).is_dir()),
                "{} must set hooks.location to an empty directory, so the user's own \
                 Taskwarrior hooks never run against a test store",
                taskrc.display()
            );
        }
        Self {
            task_bin: task_bin.into(),
            extra_rc: vec![
                format!("rc:{}", taskrc.display()),
                format!("rc.data.location={}", data_dir.display()),
            ],
            timeout: DEFAULT_TASK_TIMEOUT,
            call_counter: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Absolute path of the binary this client runs, if it exists: `task_bin` itself when it is
    /// a path, else the first match for the name on `PATH`.
    pub(crate) fn resolved_bin_path(&self) -> Option<PathBuf> {
        if self.task_bin.components().count() > 1 {
            return is_executable_file(&self.task_bin)
                .then(|| std::path::absolute(&self.task_bin).ok())
                .flatten();
        }
        let name = self.task_bin.to_str()?;
        find_executable(std::env::split_paths(&std::env::var_os("PATH")?), name)
            .and_then(|p| std::path::absolute(p).ok())
    }

    pub fn call_count(&self) -> usize {
        self.call_counter.load(Ordering::Relaxed)
    }

    pub fn reset_call_count(&self) {
        self.call_counter.store(0, Ordering::Relaxed);
    }

    pub(super) fn run_raw(&self, args: &[String]) -> Result<Output, TaskwarriorError> {
        self.run_command(args, false)
    }

    pub(super) fn run_command(
        &self,
        args: &[String],
        mutating: bool,
    ) -> Result<Output, TaskwarriorError> {
        self.run_command_with_input(args, mutating, None)
    }

    /// [`Self::run_command`] with `input` on the command's standard input (closed afterwards)
    /// instead of `/dev/null`, for `task import`.
    pub(super) fn run_command_with_input(
        &self,
        args: &[String],
        mutating: bool,
        input: Option<Vec<u8>>,
    ) -> Result<Output, TaskwarriorError> {
        self.call_counter.fetch_add(1, Ordering::Relaxed);
        let mut cmd = self.task_command();
        for rc in &self.extra_rc {
            cmd.arg(rc);
        }
        if !self.rc_file_missing() {
            cmd.arg("rc.confirmation=no");
        }
        cmd.arg("rc.bulk=0");
        cmd.arg("rc.context=none");
        cmd.arg("rc.date.iso=yes");
        cmd.args(args);
        self.run_with_deadline(&mut cmd, mutating, input)
    }

    /// `task`, in the C locale, without taskvoice's own `TASKVOICE_*` variables: neither
    /// Taskwarrior nor its hooks need them, and keys can be set that way.
    fn task_command(&self) -> Command {
        let mut cmd = Command::new(&self.task_bin);
        crate::process::without_taskvoice_variables(&mut cmd).env("LC_ALL", "C");
        cmd
    }

    /// Run a prepared `task` command under `self.timeout`, mapping spawn and deadline failures
    /// to typed errors (only a missing binary is reported as `NotFound`).
    fn run_with_deadline(
        &self,
        cmd: &mut Command,
        mutating: bool,
        input: Option<Vec<u8>>,
    ) -> Result<Output, TaskwarriorError> {
        let child = spawn_with_input(cmd, input).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                TaskwarriorError::NotFound {
                    bin: self.task_bin.clone(),
                    error,
                }
            } else {
                TaskwarriorError::Spawn {
                    bin: self.task_bin.clone(),
                    error,
                }
            }
        })?;
        // Pipe and wait errors after spawn are just as uncertain as a timeout.
        collect_output(child, self.timeout).map_err(|error| {
            if mutating {
                TaskwarriorError::UnknownWrite {
                    reason: error.to_string(),
                }
            } else if error.kind() == std::io::ErrorKind::TimedOut {
                TaskwarriorError::TimedOut {
                    bin: self.task_bin.clone(),
                    timeout: self.timeout,
                }
            } else {
                TaskwarriorError::Spawn {
                    bin: self.task_bin.clone(),
                    error,
                }
            }
        })
    }

    /// Query installed Taskwarrior version (`task --version`).
    pub(crate) fn version(&self) -> Result<String, TaskwarriorError> {
        let mut cmd = self.task_command();
        cmd.arg("--version");
        let output = self.run_with_deadline(&mut cmd, false, None)?;
        if !output.status.success() {
            return Err(TaskwarriorError::from_failed_output(&output));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Run `task` once on the user's terminal, so that Taskwarrior can create its configuration
    /// file and data store the way it does on a first run: it asks the user first. Returns
    /// whether `task` succeeded.
    pub fn run_first_time_setup(&self) -> std::io::Result<bool> {
        let status = self
            .task_command()
            .args(&self.extra_rc)
            .args(["rc.verbose=nothing", "_version"])
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .status()?;
        Ok(status.success())
    }

    /// Whether `err` is Taskwarrior refusing to run because it has no configuration file yet
    /// (Taskwarrior's own wording; see [`Self::run_first_time_setup`]).
    pub fn lacks_rc_file(err: &TaskwarriorError) -> bool {
        matches!(err, TaskwarriorError::CommandFailed { stderr, .. }
            if stderr.contains("Cannot proceed without rc file"))
    }

    /// Whether Taskwarrior would find no configuration file for this client: the `rc:<file>` it is
    /// given, else the user's (see [`find_rc_file`]).
    fn rc_file_missing(&self) -> bool {
        let file = match self.extra_rc.iter().find_map(|arg| arg.strip_prefix("rc:")) {
            Some(file) => Some(PathBuf::from(file)),
            None => find_rc_file(
                std::env::var_os("TASKRC"),
                std::env::var_os("HOME"),
                std::env::var_os("XDG_CONFIG_HOME"),
            ),
        };
        file.is_some_and(|file| !file.exists())
    }

    /// Check whether Taskwarrior can execute a read query (verifies `.taskrc` / data store).
    pub(crate) fn check_ready(&self) -> Result<(), TaskwarriorError> {
        let args = vec![
            "rc.verbose=nothing".to_string(),
            "rc.gc=0".to_string(),
            "_version".to_string(),
        ];
        let out = self.run_raw(&args)?;
        if !out.status.success() {
            return Err(TaskwarriorError::from_failed_output(&out));
        }
        Ok(())
    }
}

/// The configuration file Taskwarrior reads, given the values of `TASKRC`, `HOME` and
/// `XDG_CONFIG_HOME`: `TASKRC`, else `~/.taskrc`, else `task/taskrc` in the XDG folder if it
/// exists; when none exists, the one Taskwarrior would create. `None` when that cannot be told
/// (no home folder, or a `~` that Taskwarrior expands itself).
pub(super) fn find_rc_file(
    taskrc: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
    xdg_config: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    if let Some(taskrc) = taskrc.filter(|v| !v.is_empty()) {
        let lossy = taskrc.to_string_lossy();
        if let Some(rest) = lossy.strip_prefix("~/") {
            let home = PathBuf::from(home.filter(|h| !h.is_empty())?);
            return Some(home.join(rest));
        }
        if lossy == "~" {
            return Some(PathBuf::from(home.filter(|h| !h.is_empty())?));
        }
        let expands = lossy.starts_with('~');
        return (!expands).then(|| PathBuf::from(taskrc));
    }
    let home = PathBuf::from(home.filter(|home| !home.is_empty())?);
    let default = home.join(".taskrc");
    if default.exists() {
        return Some(default);
    }
    let xdg = xdg_config
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| home.join(".config"), PathBuf::from)
        .join("task/taskrc");
    Some(if xdg.exists() { xdg } else { default })
}
