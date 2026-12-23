//! A `taskvoice toggle` press: stop the running worker or start a new one.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{
    CapturePidRecord, PidState, WORKER_INSTRUCTIONS_ENV, WorkerCapture, default_lock_file,
    default_pid_file, inspect_lock_payload, inspect_pid_file, is_capture_lock_held,
    remove_pid_file_if_matches,
};
use crate::application::capture::{VoiceNotSetUp, check_speech_to_text_is_set_up};
use crate::config::Config;
use crate::context::resolve_context;
use crate::notify::send_notification;
use crate::process::{
    detach_from_terminal, is_no_such_process, process_is_alive, send_stop_signal,
};
use crate::state::{acquire_blocking_lock, try_acquire_exclusive_lock};
use crate::worker_log::{last_logged_error, worker_log_path};

/// How long a `toggle` press waits for a worker that holds `capture.lock` to publish its PID.
/// The worker publishes it right after taking the lock, so this only covers scheduling delays.
pub(super) const PID_PUBLICATION_WAIT: Duration = Duration::from_secs(2);

/// How long `toggle` waits for a new worker to report its microphone open before reporting
/// "started" anyway (the PID is published, so the next press still stops it).
pub(super) const MIC_READY_WAIT: Duration = Duration::from_millis(1200);

/// What one `toggle` press did; printed as JSON with `--json`.
#[derive(Debug, Clone, Serialize)]
pub struct ToggleOutcome {
    /// `started` or `stopped`; with `--start` also `already_recording`, with `--stop` (or a
    /// `--start` that a `--stop` overtook) also `not_recording`.
    pub action: String,
    /// The worker started, signalled or already recording; `null` for `not_recording`.
    pub pid: Option<u32>,
    /// PID of a dead worker whose leftover `capture.pid` this press removed.
    pub recovered_stale_pid: Option<u32>,
    pub project: Option<String>,
}

impl ToggleOutcome {
    fn not_recording() -> Self {
        Self {
            action: "not_recording".to_string(),
            pid: None,
            recovered_stale_pid: None,
            project: None,
        }
    }

    /// The line `toggle` prints without `--json`.
    pub fn summary(&self) -> String {
        let project = self
            .project
            .as_deref()
            .map(|project| format!(" [{}]", crate::ui::sanitize_display_text(project)))
            .unwrap_or_default();
        match self.action.as_str() {
            "started" => format!("Recording{project}. Press the hotkey again to save."),
            "already_recording" => format!("Already recording{project}."),
            "stopped" => format!("Saving{project}. A notification says what was saved."),
            _ => "Nothing is recording.".to_string(),
        }
    }
}

/// What a press asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToggleIntent {
    /// Plain `toggle`: stop a recording, or start one.
    #[default]
    Toggle,
    /// `toggle --start` (push-to-talk key down): start unless a recording runs.
    Start,
    /// `toggle --stop` (key up): stop a recording if one runs.
    Stop,
}

/// One `toggle` press.
#[derive(Debug, Clone, Copy)]
pub struct ToggleRequest<'a> {
    pub cfg: &'a Config,
    pub state_dir: &'a Path,
    pub cwd: &'a Path,
    pub explicit_project: Option<&'a str>,
    pub capture: WorkerCapture<'a>,
    /// `--config`, forwarded to the worker.
    pub config_path: Option<&'a Path>,
    pub notify_enabled: bool,
    pub intent: ToggleIntent,
    /// When this press began, as early as the caller can tell: a `--start` that began before a
    /// `--stop` which found nothing to stop was overtaken by it, and starts nothing.
    pub pressed_at: DateTime<Utc>,
    /// Whether the config file or a `TASKVOICE_ASR_*` variable set up a speech-to-text server.
    /// Without one (and without `asr.command`), a press that would start a recording first checks
    /// that something answers at the built-in address, as the first recording in a terminal does.
    pub asr_configured: bool,
}

/// Title of the notification for a press that started no recording.
const NOT_RECORDING: &str = "taskvoice · not recording";

pub(super) fn toggle_mutex_file(state_dir: &Path) -> PathBuf {
    state_dir.join("toggle.lock")
}

/// What `toggle.lock` holds between presses: when a `--stop` last found nothing to stop.
#[derive(Debug, Default, Serialize, Deserialize)]
struct PressRecord {
    #[serde(default)]
    unmatched_stop_at: Option<DateTime<Utc>>,
}

impl PressRecord {
    /// The record in `toggle.lock`; an empty or unreadable one is no record.
    fn read(state_dir: &Path) -> Self {
        fs::read(toggle_mutex_file(state_dir))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default()
    }
}

/// Execute `taskvoice toggle`: serialize concurrent hotkey presses on `toggle.lock`, then either
/// stop the running worker or spawn `_capture-worker`, as `request.intent` allows. A PID is
/// signalled only while some worker holds `capture.lock`, so a dead worker's PID reused by
/// another process is not signalled.
///
/// Whenever a worker holds `capture.lock`, a press that may stop stops it: the worker publishes
/// its PID right after taking the lock, before it opens the microphone, so a press during a slow
/// microphone start waits for that PID instead of starting a second worker. `--start` and
/// `--stop` are idempotent: a repeated key-down finds the recording and leaves it alone, and a
/// key-up that finds nothing notes it in `toggle.lock`, so a key-down that it overtook (pressed
/// earlier, but slower to get the lock) starts nothing.
pub fn run_toggle(request: ToggleRequest<'_>) -> anyhow::Result<ToggleOutcome> {
    let ToggleRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        capture,
        config_path,
        notify_enabled,
        intent,
        pressed_at,
        asr_configured,
    } = request;
    let toggle_guard = acquire_blocking_lock(&toggle_mutex_file(state_dir))?;
    let pid_file = default_pid_file(state_dir);
    let lock_file = default_lock_file(state_dir);
    let mut recovered_stale_pid = None;

    if let Some(outcome) = existing_recording(&pid_file, &lock_file, intent, notify_enabled)? {
        return Ok(outcome);
    }
    match intent {
        ToggleIntent::Stop => {
            let record = PressRecord {
                unmatched_stop_at: Some(Utc::now()),
            };
            // Best effort: without the note, an overtaken `--start` records until the next press.
            let _ = toggle_guard.write_payload(&serde_json::to_vec(&record)?);
            return Ok(ToggleOutcome::not_recording());
        }
        ToggleIntent::Start
            if PressRecord::read(state_dir)
                .unmatched_stop_at
                .is_some_and(|stop| stop >= pressed_at) =>
        {
            return Ok(ToggleOutcome::not_recording());
        }
        ToggleIntent::Start | ToggleIntent::Toggle => {}
    }
    // Only a press that would start a recording gets here, so a stop is never held up. With a
    // server set up this costs nothing; otherwise one local connection attempt.
    if let Err(err) = check_speech_to_text_is_set_up(cfg, asr_configured) {
        let body = if err.is::<VoiceNotSetUp>() {
            "No speech-to-text server is set up, so nothing was recorded. Run `taskvoice init` in a terminal to set one up."
        } else {
            "The address of the speech-to-text server is not a whole http:// or https:// address, so nothing was recorded. Run `taskvoice doctor` in a terminal."
        };
        send_notification(notify_enabled, NOT_RECORDING, body);
        return Err(err);
    }
    if lock_file.exists()
        && let Ok(Some(stale_lock)) = try_acquire_exclusive_lock(&lock_file)
    {
        // A record left in a free lock could be taken for the next worker's before it publishes.
        stale_lock.clear_payload().with_context(|| {
            format!(
                "could not clear the stale capture record in {}",
                lock_file.display()
            )
        })?;
    }
    if let PidState::Stale(stale) = inspect_pid_file(&pid_file, |_| false) {
        recovered_stale_pid = Some(stale.pid);
        if let Err(err) = fs::remove_file(&pid_file)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            return Err(err).with_context(|| {
                format!(
                    "could not remove stale capture PID file {}",
                    pid_file.display()
                )
            });
        }
    }

    let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, true, true);
    let exe = std::env::current_exe()?;
    let mut cmd = capture_worker_command(&WorkerLaunch {
        exe: &exe,
        config_path,
        project: ctx.project.as_deref(),
        auto_detect_repo: cfg.behavior.auto_detect_repo,
        notify_enabled,
        capture,
        cwd,
        pid_file: &pid_file,
    });
    let mut child = cmd.spawn()?;
    let child_pid = child.id();
    wait_for_startup(&mut child, state_dir, MIC_READY_WAIT)?;

    let body = match &ctx.project {
        Some(p) => format!("Listening for [{p}] — press hotkey again to stop."),
        None => "Listening — press hotkey again to stop.".to_string(),
    };
    send_notification(notify_enabled, "taskvoice · recording", &body);

    Ok(ToggleOutcome {
        action: "started".to_string(),
        pid: Some(child_pid),
        recovered_stale_pid,
        project: ctx.project,
    })
}

/// The press's outcome when a worker holds `capture.lock`: stopped (or, for `--start`, left
/// alone as `already_recording`). `None` when no worker records, including one that exited as
/// the press arrived. An error when a holder never publishes a PID it could be stopped by.
fn existing_recording(
    pid_file: &Path,
    lock_file: &Path,
    intent: ToggleIntent,
    notify_enabled: bool,
) -> anyhow::Result<Option<ToggleOutcome>> {
    let act = |rec: CapturePidRecord| -> anyhow::Result<Option<ToggleOutcome>> {
        if intent == ToggleIntent::Start {
            return Ok(Some(ToggleOutcome {
                action: "already_recording".to_string(),
                pid: Some(rec.pid),
                recovered_stale_pid: None,
                project: rec.project,
            }));
        }
        stop_worker_or_esrch(rec, notify_enabled)
    };
    // A worker is active if and only if it holds `capture.lock`; a PID file without the lock is
    // stale even when some process now has that PID. Prefer the payload stored inside
    // `capture.lock` itself so a stale `capture.pid` from an earlier killed worker cannot be
    // mistaken for a newly started lock holder.
    let active_rec = if is_capture_lock_held(lock_file) {
        inspect_lock_payload(lock_file, process_is_alive).or_else(|| {
            match inspect_pid_file(pid_file, process_is_alive) {
                PidState::Running(rec) => Some(rec),
                _ => None,
            }
        })
    } else {
        None
    };
    if let Some(rec) = active_rec
        && let Some(outcome) = act(rec)?
    {
        return Ok(Some(outcome));
    }
    // Otherwise the worker exited cleanly just before SIGTERM arrived, or has not published yet.
    if is_capture_lock_held(lock_file) {
        if let Some(rec) = wait_for_published_pid(pid_file, lock_file, PID_PUBLICATION_WAIT)
            && let Some(outcome) = act(rec)?
        {
            return Ok(Some(outcome));
        }
        if is_capture_lock_held(lock_file) {
            let state_dir = lock_file.parent().unwrap_or(Path::new("."));
            anyhow::bail!(
                "a capture worker holds {} but published no PID in {} within {}s, so it cannot be stopped from here; see {}",
                lock_file.display(),
                pid_file.display(),
                PID_PUBLICATION_WAIT.as_secs(),
                worker_log_path(state_dir).display()
            );
        }
        // The holder finished meanwhile: this press may start a new capture.
    }
    Ok(None)
}

/// Keep ownership until this child is identified as the lock holder. A child
/// that has not published by the deadline must never begin recording later.
pub(super) fn wait_for_startup(
    child: &mut std::process::Child,
    state_dir: &Path,
    wait: Duration,
) -> anyhow::Result<()> {
    let pid = child.id();
    let pid_file = default_pid_file(state_dir);
    let lock_file = default_lock_file(state_dir);
    let deadline = Instant::now() + wait;
    let mut published = false;
    let error = loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                if !published && is_capture_lock_held(&lock_file) {
                    anyhow::bail!("another background capture worker is already running")
                }
                anyhow::bail!(
                    "background capture worker exited before recording started; see {}",
                    worker_log_path(state_dir).display()
                )
            }
            Ok(Some(status)) => return Err(worker_exited_early_error(state_dir, pid, &status)),
            Err(error) => break anyhow::Error::from(error),
            Ok(None) => {}
        }
        if let PidState::Running(rec) = inspect_pid_file(&pid_file, process_is_alive)
            && rec.pid == pid
            && is_capture_lock_held(&lock_file)
        {
            published = true;
            if rec.mic_open {
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            // A slow microphone is fine once the next press can stop this worker.
            if published {
                return Ok(());
            }
            break anyhow::anyhow!(
                "background capture worker did not publish its PID within {:.1}s; see {}",
                wait.as_secs_f64(),
                worker_log_path(state_dir).display()
            );
        }
        std::thread::sleep(Duration::from_millis(15));
    };

    // SIGTERM is the normal "stop AND commit" command, not startup cancellation.
    // Kill only our own unreaped child and wait before dropping toggle.lock.
    if let Err(kill_error) = child.kill()
        && child.try_wait()?.is_none()
    {
        return Err(error.context(format!("could not cancel worker {pid}: {kill_error}")));
    }
    child
        .wait()
        .with_context(|| format!("could not reap worker {pid}"))?;
    if let Some(slot) = try_acquire_exclusive_lock(&lock_file)? {
        // The startup error is what this press reports; a record left in the free lock is
        // cleared by the next press before it starts a worker.
        let _ = slot.clear_payload();
        remove_pid_file_if_matches(&pid_file, pid);
    }
    Err(error)
}

pub(super) fn stop_worker_or_esrch(
    rec: CapturePidRecord,
    notify_enabled: bool,
) -> anyhow::Result<Option<ToggleOutcome>> {
    match send_stop_signal(rec.pid) {
        Ok(()) => {
            send_notification(
                notify_enabled,
                "taskvoice · processing",
                "Stopped recording — transcribing and saving to Taskwarrior…",
            );
            Ok(Some(ToggleOutcome {
                action: "stopped".to_string(),
                pid: Some(rec.pid),
                recovered_stale_pid: None,
                project: rec.project,
            }))
        }
        Err(err) if is_no_such_process(&err) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Wait up to `wait` for the holder of `lock_file` to publish a live PID; `None` when the lock is
/// released first or the time runs out.
pub(super) fn wait_for_published_pid(
    pid_file: &Path,
    lock_file: &Path,
    wait: Duration,
) -> Option<CapturePidRecord> {
    let deadline = Instant::now() + wait;
    loop {
        if let Some(rec) = inspect_lock_payload(lock_file, process_is_alive)
            && is_capture_lock_held(lock_file)
        {
            return Some(rec);
        }
        if let PidState::Running(rec) = inspect_pid_file(pid_file, process_is_alive)
            && is_capture_lock_held(lock_file)
        {
            return Some(rec);
        }
        if Instant::now() >= deadline || !is_capture_lock_held(lock_file) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The error `toggle` reports when the worker it started exited during startup: with the last
/// error that worker logged, and where its log is.
pub(super) fn worker_exited_early_error(
    state_dir: &Path,
    worker_pid: u32,
    status: &dyn std::fmt::Display,
) -> anyhow::Error {
    let log = worker_log_path(state_dir);
    match last_logged_error(state_dir, worker_pid) {
        Some(error) => anyhow::anyhow!(
            "background capture worker exited immediately ({status}): {error} (worker log: {})",
            log.display()
        ),
        None => anyhow::anyhow!(
            "background capture worker exited immediately ({status}) without logging an error; see {}",
            log.display()
        ),
    }
}

/// What a press passes on to the worker it starts.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WorkerLaunch<'a> {
    /// This executable.
    pub(crate) exe: &'a Path,
    /// `--config`, when one was given.
    pub(crate) config_path: Option<&'a Path>,
    /// The project the press resolved, passed as `--project`.
    pub(crate) project: Option<&'a str>,
    /// `false` passes `--no-project` when no project was resolved.
    pub(crate) auto_detect_repo: bool,
    pub(crate) notify_enabled: bool,
    pub(crate) capture: WorkerCapture<'a>,
    pub(crate) cwd: &'a Path,
    pub(crate) pid_file: &'a Path,
}

/// The command `toggle` starts the background worker with: arguments, environment and detached
/// stdio. Everything that shapes a capture is forwarded here, so a new global flag in
/// `src/cli.rs` that matters to the worker must be added here too. The per-invocation
/// instructions travel in [`WORKER_INSTRUCTIONS_ENV`], never on the command line.
pub(crate) fn capture_worker_command(launch: &WorkerLaunch<'_>) -> Command {
    let WorkerLaunch {
        exe,
        config_path,
        project,
        auto_detect_repo,
        notify_enabled,
        capture,
        cwd,
        pid_file,
    } = *launch;
    let mut cmd = Command::new(exe);
    if let Some(cfg_p) = config_path {
        cmd.arg("--config").arg(cfg_p);
    }
    if let Some(proj) = project {
        cmd.arg("--project").arg(proj);
    } else if !auto_detect_repo {
        cmd.arg("--no-project");
    }
    if !notify_enabled {
        cmd.arg("--no-notify");
    }
    if capture.allow_fallback {
        cmd.arg("--allow-fallback");
    }
    match capture
        .instructions
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(text) => cmd.env(WORKER_INSTRUCTIONS_ENV, text),
        // Never let a value inherited from the caller's environment reach the worker.
        None => cmd.env_remove(WORKER_INSTRUCTIONS_ENV),
    };
    cmd.arg("_capture-worker")
        // Resolved here, so the worker does what this press asked for.
        .args(capture.mode.worker_flag())
        .arg("--cwd")
        .arg(cwd)
        .arg("--pid-file")
        .arg(pid_file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // A closing terminal (SIGHUP) must not end an active recording.
    detach_from_terminal(&mut cmd);
    cmd
}
