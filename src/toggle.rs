//! The global-hotkey flow (`taskvoice toggle`) and its detached capture worker
//! (`taskvoice _capture-worker`).
//!
//! The first press spawns a worker in its own session; the worker records until it receives
//! SIGTERM (the next press), SIGINT, the length cap or a lost microphone, then transcribes,
//! structures and commits without Review (every hotkey capture is unreviewed). It reports through
//! desktop notifications and [`crate::worker_log`] only: its stdio is `/dev/null`.
//!
//! Files in the state directory owned here:
//! - `capture.lock`: `flock`ed by the recording worker for as long as it records. A worker is
//!   running if and only if this lock is held; a press never signals a PID while it is free, so
//!   a PID the OS reused after a worker died is not signalled.
//! - `capture.pid`: the worker's [`CapturePidRecord`], written by the lock holder right after it
//!   takes the lock and removed by it (while still holding the lock) when recording ends.
//! - `toggle.lock`: serializes concurrent presses.
//!
//! This module does not decide what is committed: that goes through
//! [`crate::capture_commit::commit_capture`] like every other flow.

use crate::state::{LockGuard, acquire_blocking_lock, try_acquire_exclusive_lock};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};

use crate::application::capture::{NOTHING_HEARD_TITLE, nothing_heard_message};
use crate::application::workspace::spawn_workspace_prefetch_at;
use crate::application::{capture_clock, capture_origin};
use crate::asr::AsrClient;
use crate::audio::speech::heard_nothing;
use crate::audio::{AudioCapture, AudioCaptureResult};
use crate::capture_commit::{
    CaptureOrigin, CaptureReview, KeptWords, ModelUnavailable, OriginalAfterFailure, commit_capture,
};
use crate::config::Config;
use crate::context::{
    ResolvedContext, merge_instructions, resolve_context, sync_markdown_if_configured,
};
use crate::http::build_http_client;
use crate::in_flight::InFlightCapture;
use crate::llm::{LlmClient, LlmError, StructureOutcome};
use crate::notify::{send_notification, summarize_commit_failure, summarize_committed_items};
use crate::perf::{RunMetrics, record_perf};
use crate::state::{ensure_private_dir, write_private_file_atomic};
use crate::taskwarrior::{CommitOptions, TaskwarriorClient};
use crate::worker_log::{WorkerLog, error_fact, last_logged_error, worker_log_path};

/// Environment variable that carries the per-invocation `--instructions` / `--focus` text from
/// `toggle` to the background worker. Not a command-line argument: those are visible to every
/// user in the process list.
pub const WORKER_INSTRUCTIONS_ENV: &str = "TASKVOICE_WORKER_INSTRUCTIONS";

/// How long a `toggle` press waits for a worker that holds `capture.lock` to publish its PID.
/// The worker publishes it right after taking the lock, so this only covers scheduling delays.
const PID_PUBLICATION_WAIT: Duration = Duration::from_secs(2);

/// How long `toggle` waits for a new worker to report its microphone open before reporting
/// "started" anyway (the PID is published, so the next press still stops it).
const MIC_READY_WAIT: Duration = Duration::from_millis(1200);

/// Contents of `capture.pid` (pretty JSON): the recording worker a `toggle` press stops.
///
/// Written only by the holder of `capture.lock`. A file that does not parse is deleted and
/// treated as no worker, so fields added later must keep `#[serde(default)]` to stay readable by
/// a newer `toggle` while an older worker runs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CapturePidRecord {
    /// Process to send SIGTERM to.
    pub pid: u32,
    pub started_at: DateTime<Utc>,
    /// The capture's project: the `--project` given at first, the resolved one once the
    /// microphone is open. Shown in the "stopped" outcome.
    pub project: Option<String>,
    /// Working directory of the capture: the one given at first, the repository root once
    /// context is resolved.
    pub cwd: PathBuf,
    /// The worker's microphone is open. The PID is published before the microphone is opened,
    /// so a `toggle` press can stop a worker whose microphone is slow to start.
    #[serde(default)]
    pub mic_open: bool,
}

/// What `capture.pid` says, judged by a liveness check ([`inspect_pid_file`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PidState {
    /// No PID file, or one that could not be parsed (it is deleted).
    Idle,
    /// The recorded process is alive (and, in `run_toggle`, `capture.lock` is held).
    Running(CapturePidRecord),
    /// The recorded process is gone or the PID is invalid; the file is left for the caller.
    Stale(CapturePidRecord),
}

/// What one `toggle` press did; printed as JSON with `--json`.
#[derive(Debug, Clone, Serialize)]
pub struct ToggleOutcome {
    /// `started` or `stopped`.
    pub action: String,
    /// The worker started or signalled.
    pub pid: u32,
    /// PID of a dead worker whose leftover `capture.pid` this press removed.
    pub recovered_stale_pid: Option<u32>,
    pub project: Option<String>,
}

// Compatibility for callers that used the storage API before recovery
// became independent of the hotkey worker.
pub use crate::recovery::store::*;

pub fn default_pid_file(state_dir: &Path) -> PathBuf {
    state_dir.join("capture.pid")
}

pub fn default_lock_file(state_dir: &Path) -> PathBuf {
    state_dir.join("capture.lock")
}

fn toggle_mutex_file(state_dir: &Path) -> PathBuf {
    state_dir.join("toggle.lock")
}

/// Inspect a PID file using an injectable liveness predicate (for deterministic tests).
pub fn inspect_pid_file(pid_file: &Path, is_alive: impl Fn(u32) -> bool) -> PidState {
    let Ok(raw) = fs::read_to_string(pid_file) else {
        return PidState::Idle;
    };
    let Ok(rec) = serde_json::from_str::<CapturePidRecord>(raw.trim()) else {
        // Unparseable: there is no PID to signal or report, so delete it and report no worker
        // (`Idle`, not `Stale`). The worker writes the file atomically, so this is not a
        // half-written record of a live worker.
        let _ = fs::remove_file(pid_file);
        return PidState::Idle;
    };
    if is_valid_signal_pid(rec.pid) && is_alive(rec.pid) {
        PidState::Running(rec)
    } else {
        PidState::Stale(rec)
    }
}

pub fn write_pid_file(pid_file: &Path, rec: &CapturePidRecord) -> std::io::Result<()> {
    if let Some(parent) = pid_file.parent() {
        ensure_private_dir(parent)?;
    }
    let body = serde_json::to_string_pretty(rec)?;
    write_private_file_atomic(pid_file, body.as_bytes(), true)
}

pub fn remove_pid_file_if_matches(pid_file: &Path, expected_pid: u32) {
    if let Ok(raw) = fs::read_to_string(pid_file)
        && let Ok(rec) = serde_json::from_str::<CapturePidRecord>(raw.trim())
        && rec.pid != expected_pid
    {
        return;
    }
    let _ = fs::remove_file(pid_file);
}

fn is_valid_signal_pid(pid: u32) -> bool {
    pid > 0 && pid <= i32::MAX as u32
}

#[cfg(unix)]
pub fn process_is_alive(pid: u32) -> bool {
    if !is_valid_signal_pid(pid) {
        return false;
    }
    // SAFETY: kill(pid, 0) only probes process existence and delivers no signal.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
pub fn process_is_alive(_pid: u32) -> bool {
    false
}

#[cfg(unix)]
pub fn send_stop_signal(pid: u32) -> std::io::Result<()> {
    if !is_valid_signal_pid(pid) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to signal invalid PID {pid}"),
        ));
    }
    // SAFETY: sending SIGTERM to our own verified capture worker PID.
    let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
pub fn send_stop_signal(_pid: u32) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "signal-based toggle stop requires Unix",
    ))
}

/// Read an active worker's PID record directly from `capture.lock` when present.
fn inspect_lock_payload(
    lock_file: &Path,
    is_alive: impl Fn(u32) -> bool,
) -> Option<CapturePidRecord> {
    let raw = fs::read_to_string(lock_file).ok()?;
    let rec = serde_json::from_str::<CapturePidRecord>(raw.trim()).ok()?;
    (is_valid_signal_pid(rec.pid) && is_alive(rec.pid)).then_some(rec)
}

#[cfg(unix)]
fn is_esrch(err: &std::io::Error) -> bool {
    err.raw_os_error() == Some(libc::ESRCH)
}

#[cfg(not(unix))]
fn is_esrch(_err: &std::io::Error) -> bool {
    false
}

/// Returns true iff an active capture worker currently holds `capture.lock`.
pub fn is_capture_lock_held(lock_file: &Path) -> bool {
    if !lock_file.exists() {
        return false;
    }
    matches!(try_acquire_exclusive_lock(lock_file), Ok(None))
}

/// The global flags `toggle` passes on to the capture it starts.
#[derive(Debug, Clone, Copy, Default)]
pub struct WorkerCapture<'a> {
    /// `-i/--instructions` for this capture.
    pub instructions: Option<&'a str>,
    /// `--allow-fallback`: commit the raw words as one task when the LLM cannot structure them,
    /// instead of keeping the capture for `taskvoice retry`.
    pub allow_fallback: bool,
}

/// Execute `taskvoice toggle`: serialize concurrent hotkey presses on `toggle.lock`, then either
/// stop the running worker or spawn `_capture-worker`. A PID is signalled only while some worker
/// holds `capture.lock`, so a dead worker's PID reused by another process is not signalled.
///
/// Whenever a worker holds `capture.lock`, the press stops it: the worker publishes its PID right
/// after taking the lock, before it opens the microphone, so a press during a slow microphone
/// start waits for that PID instead of starting a second worker.
pub fn run_toggle(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    explicit_project: Option<&str>,
    capture: WorkerCapture<'_>,
    config_path: Option<&Path>,
    notify_enabled: bool,
) -> anyhow::Result<ToggleOutcome> {
    let _toggle_guard = acquire_blocking_lock(&toggle_mutex_file(state_dir))?;
    let pid_file = default_pid_file(state_dir);
    let lock_file = default_lock_file(state_dir);
    let mut recovered_stale_pid = None;

    // A worker is active if and only if it holds `capture.lock`; a PID file without the lock is
    // stale even when some process now has that PID. Prefer the payload stored inside
    // `capture.lock` itself so a stale `capture.pid` from an earlier killed worker cannot be
    // mistaken for a newly started lock holder.
    let lock_held = is_capture_lock_held(&lock_file);
    let active_rec = if lock_held {
        inspect_lock_payload(&lock_file, process_is_alive).or_else(|| {
            match inspect_pid_file(&pid_file, process_is_alive) {
                PidState::Running(rec) => Some(rec),
                _ => None,
            }
        })
    } else {
        None
    };
    if let Some(rec) = active_rec {
        match stop_worker_or_esrch(rec, notify_enabled)? {
            Some(outcome) => return Ok(outcome),
            None if !is_capture_lock_held(&lock_file) => {
                // Worker exited cleanly just before SIGTERM arrived: start a new capture below.
            }
            None => {}
        }
    }
    if is_capture_lock_held(&lock_file) {
        if let Some(rec) = wait_for_published_pid(&pid_file, &lock_file, PID_PUBLICATION_WAIT)
            && let Some(outcome) = stop_worker_or_esrch(rec, notify_enabled)?
        {
            return Ok(outcome);
        }
        if is_capture_lock_held(&lock_file) {
            anyhow::bail!(
                "a capture worker holds {} but published no PID in {} within {}s, so it cannot be stopped from here; see {}",
                lock_file.display(),
                pid_file.display(),
                PID_PUBLICATION_WAIT.as_secs(),
                worker_log_path(state_dir).display()
            );
        }
        // The holder finished meanwhile: this press starts a new capture.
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
    let mut cmd = capture_worker_command(
        &exe,
        config_path,
        ctx.project.as_deref(),
        cfg.behavior.auto_detect_repo,
        notify_enabled,
        capture,
        cwd,
        &pid_file,
    );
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
        pid: child_pid,
        recovered_stale_pid,
        project: ctx.project,
    })
}

/// Keep ownership until this child is identified as the lock holder. A child
/// that has not published by the deadline must never begin recording later.
fn wait_for_startup(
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

fn stop_worker_or_esrch(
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
                pid: rec.pid,
                recovered_stale_pid: None,
                project: rec.project,
            }))
        }
        Err(err) if is_esrch(&err) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Wait up to `wait` for the holder of `lock_file` to publish a live PID; `None` when the lock is
/// released first or the time runs out.
fn wait_for_published_pid(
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
fn worker_exited_early_error(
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

/// The command `toggle` starts the background worker with: arguments, environment and detached
/// stdio. Everything that shapes a capture is forwarded here, so a new global flag in
/// `src/cli.rs` that matters to the worker must be added here too. The per-invocation
/// instructions travel in [`WORKER_INSTRUCTIONS_ENV`], never on the command line.
#[allow(clippy::too_many_arguments)]
pub(crate) fn capture_worker_command(
    exe: &Path,
    config_path: Option<&Path>,
    project: Option<&str>,
    auto_detect_repo: bool,
    notify_enabled: bool,
    capture: WorkerCapture<'_>,
    cwd: &Path,
    pid_file: &Path,
) -> Command {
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
        .arg("--cwd")
        .arg(cwd)
        .arg("--pid-file")
        .arg(pid_file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid() is async-signal-safe and detaches the background worker from the
        // launching shell's session/controlling terminal so SIGHUP cannot kill an active recording.
        unsafe {
            cmd.pre_exec(|| {
                let _ = libc::setsid();
                Ok(())
            });
        }
    }
    cmd
}

/// A worker's right to record: `capture.lock` held and its PID published, so a `toggle` press
/// can stop it. Dropping it removes the PID file (while it is still this worker's) and then
/// releases the lock, so a successor's PID file is never removed.
pub(crate) struct CaptureSlot {
    lock_path: PathBuf,
    pid_path: PathBuf,
    pid: u32,
    released: bool,
    lock: LockGuard,
}

impl CaptureSlot {
    /// Rewrite the published record (project resolved, microphone open) in `capture.lock` and the
    /// PID file. Both are attempted; the first failure is returned.
    pub(crate) fn update(&self, rec: &CapturePidRecord) -> anyhow::Result<()> {
        let payload = serde_json::to_vec_pretty(rec)?;
        let in_lock = self
            .lock
            .write_payload(&payload)
            .with_context(|| format!("could not update {}", self.lock_path.display()));
        let in_pid_file = write_pid_file(&self.pid_path, rec)
            .with_context(|| format!("could not update {}", self.pid_path.display()));
        in_lock.and(in_pid_file)
    }

    /// Give the slot up as dropping it does, reporting a record that could not be cleared from
    /// `capture.lock`. The lock is released either way, and the next `toggle` clears such a
    /// record before it starts a worker.
    pub(crate) fn release(mut self) -> std::io::Result<()> {
        self.unpublish()
    }

    fn unpublish(&mut self) -> std::io::Result<()> {
        if std::mem::replace(&mut self.released, true) {
            return Ok(());
        }
        let cleared = self.lock.clear_payload();
        remove_pid_file_if_matches(&self.pid_path, self.pid);
        cleared
    }
}

impl Drop for CaptureSlot {
    fn drop(&mut self) {
        // Only early exits get here unreleased, with nowhere to report; see `release`.
        let _ = self.unpublish();
    }
}

/// Take `capture.lock` and publish `rec` in both `capture.lock` and `pid_path`. `Ok(None)` when
/// another worker holds the lock. A PID that cannot be published is an error and the lock is
/// released: a worker nobody can stop must not start recording.
pub(crate) fn claim_capture_slot(
    lock_path: &Path,
    pid_path: &Path,
    rec: &CapturePidRecord,
) -> anyhow::Result<Option<CaptureSlot>> {
    let Some(lock) = try_acquire_exclusive_lock(lock_path)
        .with_context(|| format!("could not take the capture lock {}", lock_path.display()))?
    else {
        return Ok(None);
    };
    let payload = serde_json::to_vec_pretty(rec)?;
    lock.write_payload(&payload).with_context(|| {
        format!(
            "could not publish the worker PID in {}",
            lock_path.display()
        )
    })?;
    if let Err(err) = write_pid_file(pid_path, rec) {
        // The PID file error is the one to report; the next `toggle` clears a record left behind.
        let _ = lock.clear_payload();
        return Err(err).with_context(|| {
            format!(
                "could not publish the worker PID in {}, so `taskvoice toggle` could not stop the recording",
                pid_path.display()
            )
        });
    }
    Ok(Some(CaptureSlot {
        lock_path: lock_path.to_path_buf(),
        pid_path: pid_path.to_path_buf(),
        pid: rec.pid,
        released: false,
        lock,
    }))
}

/// Hidden background worker spawned by `taskvoice toggle`. Reports through desktop notifications
/// and the worker log ([`crate::worker_log`]): its own output goes nowhere.
pub async fn run_capture_worker(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    explicit_project: Option<&str>,
    capture: WorkerCapture<'_>,
    pid_file: Option<&Path>,
    notify_enabled: bool,
) -> anyhow::Result<()> {
    run_capture_worker_with(
        cfg,
        state_dir,
        cwd,
        explicit_project,
        capture,
        pid_file,
        notify_enabled,
        || {
            let max_duration = (cfg.audio.max_duration_secs > 0)
                .then(|| Duration::from_secs(cfg.audio.max_duration_secs));
            let (capture, levels) = AudioCapture::start_with_limit(
                cfg.audio.device.as_deref(),
                cfg.audio.sample_rate,
                max_duration,
            )?;
            // The worker has no meter. Discard the receiver before levels queue up.
            drop(levels);
            Ok(capture)
        },
    )
    .await
}

/// Keep the device boundary after signal registration and PID publication.
#[allow(clippy::too_many_arguments)]
async fn run_capture_worker_with(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    explicit_project: Option<&str>,
    capture_flags: WorkerCapture<'_>,
    pid_file: Option<&Path>,
    notify_enabled: bool,
    open_microphone: impl FnOnce() -> Result<AudioCapture, crate::audio::AudioError>,
) -> anyhow::Result<()> {
    let explicit_instructions = capture_flags.instructions;
    let process_start = Instant::now();
    let mut metrics = RunMetrics::new("toggle", process_start);
    metrics.asr_model = Some(cfg.asr.model.clone());
    metrics.llm_model = Some(cfg.llm.model.clone());

    let mut log = WorkerLog::new(state_dir);
    for secret in [cfg.asr.resolve_api_key(), cfg.llm.resolve_api_key()]
        .into_iter()
        .flatten()
    {
        log.redact(&secret);
    }
    if let Some(text) = explicit_instructions {
        log.redact(text);
    }
    log.info(&format!(
        "worker started (cwd: {}, project: {}, instructions for this capture: {})",
        cwd.display(),
        explicit_project.unwrap_or("from repository"),
        if explicit_instructions.is_some_and(|s| !s.trim().is_empty()) {
            "given"
        } else {
            "none"
        }
    ));

    let my_pid = std::process::id();
    let pid_path = pid_file
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_pid_file(state_dir));
    let lock_path = default_lock_file(state_dir);

    // Signal handlers go in before the PID is published, so a fast second hotkey press stops the
    // recording instead of killing the worker. A signal that arrives while the microphone is
    // still opening is kept and ends the recording at once. Without them a press would kill the
    // worker and lose the recording, so the worker stops before it records anything.
    #[cfg(unix)]
    let mut signals = match register_stop_signals() {
        Ok(signals) => signals,
        Err(err) => {
            let err = anyhow::Error::new(err).context(
                "could not handle the stop signal, so a second hotkey press would lose the recording; not recording",
            );
            log.error(&format!("{err:#}"));
            send_notification(
                notify_enabled,
                "taskvoice · capture error",
                &format!("{err:#}"),
            );
            return Err(err);
        }
    };

    // `capture.lock` is taken and the PID published before opening the microphone, which can
    // take seconds (e.g. a Bluetooth profile switch).
    let mut record = CapturePidRecord {
        pid: my_pid,
        started_at: Utc::now(),
        project: explicit_project.map(ToString::to_string),
        cwd: cwd.to_path_buf(),
        mic_open: false,
    };
    let slot = match claim_capture_slot(&lock_path, &pid_path, &record) {
        Ok(Some(slot)) => slot,
        Ok(None) => {
            log.info(&format!(
                "another capture worker holds {}; exiting",
                lock_path.display()
            ));
            return Ok(());
        }
        Err(err) => {
            log.error(&format!("{err:#}"));
            send_notification(
                notify_enabled,
                "taskvoice · capture error",
                &format!("{err:#}"),
            );
            return Err(err);
        }
    };
    log.info(&format!("PID published in {}", pid_path.display()));

    let mic_t0 = Instant::now();
    let capture = match open_microphone() {
        Ok(capture) => capture,
        Err(err) => {
            log.error(&format!("microphone error: {err}"));
            send_notification(notify_enabled, "taskvoice · mic error", &err.to_string());
            return Err(err.into());
        }
    };
    let device_name = capture.device_name.clone();
    metrics.ms.mic_open = Some(mic_t0.elapsed().as_millis() as u64);
    log.info(&format!(
        "microphone open: {device_name} ({} ms)",
        mic_t0.elapsed().as_millis()
    ));

    // Resolve repository context while already recording.
    let ctx_t0 = Instant::now();
    if let Some(text) = &cfg.llm.instructions {
        log.redact(text);
    }
    if let Some(text) = explicit_instructions {
        log.redact(text);
    }
    let mut ctx = resolve_context(cfg, cwd, state_dir, explicit_project, true, true);
    if let Some(text) = &ctx.instructions {
        log.redact(text);
    }
    ctx.instructions = merge_instructions(&[ctx.instructions.as_deref(), explicit_instructions]);
    if let Some(text) = &ctx.instructions {
        log.redact(text);
    }
    metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
    metrics.project = ctx.project.clone();
    if let Some(warning) = &ctx.config_warning {
        log.error(&format!("repository configuration: {warning}"));
    }

    let origin = capture_origin(
        &ctx,
        cwd,
        explicit_instructions,
        Local::now().fixed_offset(),
    );
    record.project = ctx.project.clone();
    record.cwd = origin.cwd.clone();
    record.mic_open = true;
    if let Err(err) = slot.update(&record) {
        // The PID itself is already published, so the worker can still be stopped.
        log.error(&format!("{err:#}; `toggle` may report the start late"));
    }

    // Record until a stop signal, the length cap, or a lost microphone stream.
    #[cfg(unix)]
    let stop_reason = wait_for_stop_or_limit(&capture, &mut signals).await;
    #[cfg(not(unix))]
    let stop_reason = wait_for_stop_or_limit(&capture).await;
    log.info(&format!("recording stopped ({stop_reason})"));

    let raw_audio = match capture.stop_raw() {
        Ok(res) => res,
        Err(err) => {
            log.error(&format!("capture error: {err}"));
            send_notification(
                notify_enabled,
                "taskvoice · capture error",
                &err.to_string(),
            );
            return Err(err.into());
        }
    };

    // The PID file is removed while `capture.lock` is still held, then the lock is released, so
    // this exiting worker cannot unlink a successor's PID file.
    if let Err(err) = slot.release() {
        log.error(&format!(
            "could not clear the capture record in {} ({err}); the next `toggle` clears it",
            lock_path.display()
        ));
    }

    let enc_t0 = Instant::now();
    let encoded = tokio::task::spawn_blocking(move || raw_audio.into_wav_result())
        .await
        .map_err(anyhow::Error::from)
        .and_then(|res| res.map_err(anyhow::Error::from));
    let audio = match encoded {
        Ok(audio) => audio,
        Err(err) => {
            log.error(&format!("could not encode the recording: {err:#}"));
            send_notification(
                notify_enabled,
                "taskvoice · capture error",
                &err.to_string(),
            );
            return Err(err);
        }
    };
    metrics.ms.encode = Some(enc_t0.elapsed().as_millis() as u64);

    let tw = TaskwarriorClient::default();
    let (notice, result) = process_worker_capture(
        cfg,
        state_dir,
        &ctx,
        &origin,
        &tw,
        audio,
        &device_name,
        metrics,
        &mut log,
        capture_flags.allow_fallback,
    )
    .await;
    send_notification(notify_enabled, &notice.title, &notice.body);
    result
}

/// The desktop notification the worker sends once it has handled a capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkerNotice {
    pub(crate) title: String,
    pub(crate) body: String,
}

impl WorkerNotice {
    fn new(title: &str, body: impl Into<String>) -> Self {
        Self {
            title: title.to_string(),
            body: body.into(),
        }
    }
}

/// Append the worker's warnings to a notification body.
fn with_warnings(body: String, warnings: &[String]) -> String {
    if warnings.is_empty() {
        body
    } else {
        format!("{body} · ⚠ {}", warnings.join("; "))
    }
}

/// Everything the worker does after recording stops: skip a silent recording, keep the
/// recording in the in-flight spool, transcribe, structure, commit, clean up and record perf.
/// Returns the notification to send and the outcome. Separate from the microphone half so it
/// runs in tests against mock endpoints and an isolated Taskwarrior.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn process_worker_capture(
    cfg: &Config,
    state_dir: &Path,
    ctx: &ResolvedContext,
    origin: &CaptureOrigin,
    tw: &TaskwarriorClient,
    audio: AudioCaptureResult,
    device_name: &str,
    mut metrics: RunMetrics,
    log: &mut WorkerLog,
    allow_fallback: bool,
) -> (WorkerNotice, anyhow::Result<()>) {
    metrics.ms.first_audio = audio.first_audio_ms;
    metrics.audio_secs = Some(audio.duration.as_secs_f64());

    // Skip ASR when the recording is near-silent or too short to contain speech.
    if heard_nothing(audio.duration, audio.peak_rms) {
        log.info(&format!(
            "nothing heard from {device_name} ({:.2}s, peak level {:.4}); nothing saved",
            audio.duration.as_secs_f64(),
            audio.peak_rms
        ));
        record_perf(
            state_dir,
            cfg.behavior.record_metrics,
            &metrics.into_record("silent"),
        );
        return (
            WorkerNotice::new(NOTHING_HEARD_TITLE, nothing_heard_message(device_name)),
            Ok(()),
        );
    }
    log.info(&format!(
        "recorded {:.1}s from {device_name}",
        audio.duration.as_secs_f64()
    ));

    let mut extra_warnings = Vec::new();
    if audio.truncated_by_limit {
        extra_warnings.push(format!(
            "hit {}s max recording cap",
            cfg.audio.max_duration_secs
        ));
    }
    extra_warnings.extend(crate::application::capture::mic_warning(
        audio.stream_error.as_deref(),
        audio.microphone_lost,
        audio.duration,
    ));
    for warning in &extra_warnings {
        log.error(warning);
    }

    // Keep the recording in the in-flight spool before anything else can fail, so that a crash,
    // sleep or kill during ASR, structuring or commit never loses it. `taskvoice retry` cannot
    // see it while this worker owns it.
    let (in_flight, no_safety_copy) = match InFlightCapture::begin_with_audio(
        state_dir,
        &audio.wav_bytes,
        &origin.failed_meta("processing"),
    ) {
        Ok(capture) => {
            log.info(&format!("recording kept at {}", capture.path().display()));
            (Some(capture), None)
        }
        Err(err) => {
            let warning = format!("the recording has no safety copy ({err})");
            log.error(&warning);
            (None, Some(warning))
        }
    };
    if let Some(ref warning) = no_safety_copy {
        extra_warnings.push(warning.clone());
    }

    // One HTTP client for ASR and LLM; the Taskwarrior workspace is read while ASR runs.
    let shared_http = match build_http_client(cfg.asr.timeout_secs.max(cfg.llm.timeout_secs)) {
        Ok(client) => client,
        Err(err) => {
            let note = preserve_for_retry(in_flight, "asr", no_safety_copy.as_deref());
            log.error(&format!("could not set up the HTTP client: {err} — {note}"));
            return (
                WorkerNotice::new("taskvoice · ASR error", format!("{err} — {note}")),
                Err(anyhow::Error::from(err).context(note)),
            );
        }
    };
    let asr = AsrClient::with_http_client(cfg.asr.clone(), shared_http.clone());
    let llm = LlmClient::with_http_client(cfg.llm.clone(), shared_http);
    // The same clock a later `taskvoice retry` of this capture uses.
    let prefetch = spawn_workspace_prefetch_at(
        tw.clone(),
        ctx.clone(),
        cfg.behavior.default_due_time.clone(),
        capture_clock(origin.captured_at),
        false,
    );

    let asr_t0 = Instant::now();
    let transcript = match asr
        .transcribe(audio.wav_bytes, "audio.wav", &ctx.vocabulary)
        .await
    {
        Ok(t) => t,
        Err(err) => {
            prefetch.abort();
            let note = preserve_for_retry(in_flight, "asr", no_safety_copy.as_deref());
            log.error(&format!("transcription failed: {err} — {note}"));
            metrics.ms.asr = Some(asr_t0.elapsed().as_millis() as u64);
            record_perf(
                state_dir,
                cfg.behavior.record_metrics,
                &metrics.into_record("asr_error"),
            );
            return (
                WorkerNotice::new("taskvoice · ASR error", format!("{err} — {note}")),
                Err(anyhow::Error::from(err).context(note)),
            );
        }
    };
    metrics.ms.asr = Some(asr_t0.elapsed().as_millis() as u64);
    log.redact(&transcript);
    log.info(&format!(
        "transcribed {} characters",
        transcript.chars().count()
    ));
    if let Some(ref capture) = in_flight
        && let Err(err) = capture.save_transcript(&transcript)
    {
        let warning = format!("the transcript has no safety copy ({err})");
        log.error(&warning);
        extra_warnings.push(warning);
    }

    let wait_started = Instant::now();
    let prefetched = match prefetch.await {
        Ok(prefetched) => prefetched,
        Err(err) => {
            let note = preserve_for_retry(in_flight, "error", no_safety_copy.as_deref());
            log.error(&format!("reading Taskwarrior crashed: {err} — {note}"));
            return (
                WorkerNotice::new("taskvoice · Taskwarrior error", format!("{err} — {note}")),
                Err(anyhow::Error::from(err).context(note)),
            );
        }
    };
    metrics.ms.snapshot = Some(
        prefetched
            .elapsed_ms
            .min(wait_started.elapsed().as_millis() as u64),
    );
    metrics.task_calls += prefetched.task_calls;
    if let Some(warning) = prefetched.warning {
        log.error(prefetched.log_warning.as_deref().unwrap_or_default());
        extra_warnings.push(warning);
    }

    let llm_t0 = Instant::now();
    let outcome = llm
        .structure_with_fallback(&transcript, &prefetched.snapshot)
        .await;
    metrics.ms.llm = Some(llm_t0.elapsed().as_millis() as u64);

    let items = match outcome {
        StructureOutcome::Structured {
            items,
            repaired,
            usage,
        } => {
            metrics.llm_repaired = repaired;
            metrics.prompt_tokens = usage.prompt_tokens;
            metrics.completion_tokens = usage.completion_tokens;
            log.info(&format!("structured {} item(s)", items.len()));
            items
        }
        StructureOutcome::Fallback {
            items,
            warning,
            usage,
            error,
        } => {
            metrics.llm_fallback = true;
            metrics.prompt_tokens = usage.prompt_tokens;
            metrics.completion_tokens = usage.completion_tokens;
            if !allow_fallback {
                // Decision D3: nobody reviews a hotkey capture, so its words are kept for
                // `taskvoice retry` instead of becoming a raw-text task.
                return keep_unstructured_for_retry(
                    error,
                    in_flight,
                    no_safety_copy.as_deref(),
                    log,
                    UnstructuredCapture {
                        cfg,
                        state_dir,
                        origin,
                        transcript: &transcript,
                        metrics,
                    },
                );
            }
            // `LlmError` never quotes provider bodies or model text, so `warning` is log-safe.
            log.error(&format!("structuring fell back: {warning}"));
            extra_warnings.push(format!("{}: saved your words as one task", error.summary()));
            items
        }
    };
    for item in &items {
        log.redact(&item.description);
    }

    // The hotkey worker never shows items for confirmation, so every capture is unreviewed.
    let commit_opts =
        CommitOptions::for_capture(cfg, ctx, CaptureReview::Unreviewed, Some(&transcript));

    if let Some(ref capture) = in_flight
        && let Err(err) = capture.begin_commit()
    {
        let message = format!(
            "Could not mark the recording for commit ({err}). No tasks were written. Check `taskvoice retry`."
        );
        log.error(&message);
        record_perf(
            state_dir,
            cfg.behavior.record_metrics,
            &metrics.into_record("commit_error"),
        );
        return (
            WorkerNotice::new("taskvoice · recording error", message.clone()),
            Err(anyhow::Error::new(err).context(message)),
        );
    }
    tw.reset_call_count();
    let commit_t0 = Instant::now();
    let committed = commit_capture(
        tw,
        state_dir,
        &items,
        &commit_opts,
        "toggle",
        origin,
        Some(&transcript),
    );
    let batch = match committed {
        Ok(b) => b,
        Err(failure) => {
            // An uncertain or partially applied transcript cannot be replayed as a unit.
            // Dropping the marked capture keeps it available for reconciliation only.
            let note = match failure.original_after_failure() {
                OriginalAfterFailure::Reconcile => {
                    drop(in_flight);
                    Some(
                        "Check Taskwarrior before manually recovering the original recording."
                            .into(),
                    )
                }
                OriginalAfterFailure::Superseded => crate::application::remove_in_flight(in_flight),
                OriginalAfterFailure::Keep => {
                    if let Some(ref recording) = in_flight {
                        recording.clear_commit_marker();
                    }
                    Some(preserve_for_retry(
                        in_flight,
                        "commit",
                        no_safety_copy.as_deref(),
                    ))
                }
            };
            // Never `failure.reason`: Taskwarrior can name an existing task in it.
            let logged = match &note {
                Some(note) => format!("{} — {note}", failure.log_summary()),
                None => failure.log_summary(),
            };
            log.error(&format!("commit failed: {logged}"));
            metrics.ms.commit = Some(commit_t0.elapsed().as_millis() as u64);
            metrics.task_calls += tw.call_count();
            record_perf(
                state_dir,
                cfg.behavior.record_metrics,
                &metrics.into_record("commit_error"),
            );
            if !failure.committed_items().is_empty()
                && let Err(err) = sync_markdown_if_configured(ctx, tw)
            {
                log.error(&format!("markdown brief sync failed: {}", error_fact(&err)));
            }
            let (title, summary) =
                summarize_commit_failure(&failure, ctx.project.as_deref(), Some(&transcript));
            let body = match &note {
                Some(note) => format!("{summary} · {note}"),
                None => summary,
            };
            let notice = WorkerNotice::new(&title, with_warnings(body, &extra_warnings));
            let err = anyhow::Error::new(failure);
            return (
                notice,
                Err(match note {
                    Some(note) => err.context(note),
                    None => err,
                }),
            );
        }
    };
    for warning in crate::application::remove_in_flight(in_flight)
        .into_iter()
        .chain((!batch.undo_available()).then(|| {
            "Some changes cannot be reversed with `taskvoice undo`. Check Taskwarrior.".to_string()
        }))
    {
        log.error(&warning);
        extra_warnings.push(warning);
    }
    // Item warnings can quote Taskwarrior or a hook (a task title, say): the notification shows
    // the first one without the transcript, the log only how many there were.
    let item_warnings: Vec<&str> = batch
        .items
        .iter()
        .filter_map(|item| item.warning.as_deref())
        .collect();
    if let Some(first) = item_warnings.first() {
        log.error(&format!(
            "Taskwarrior saved {} change(s) with a warning",
            item_warnings.len()
        ));
        let more = match item_warnings.len() {
            1 => String::new(),
            n => format!(" (and {} more)", n - 1),
        };
        extra_warnings.push(format!(
            "{}{more}",
            crate::notify::without_words(first, &transcript)
        ));
    }
    metrics.ms.commit = Some(commit_t0.elapsed().as_millis() as u64);
    metrics.items = batch.items.len();
    let ids: Vec<String> = batch
        .items
        .iter()
        .filter_map(|item| item.id.map(|id| format!("#{id}")))
        .collect();
    log.info(&format!(
        "committed {} item(s){}",
        batch.items.len(),
        if ids.is_empty() {
            String::new()
        } else {
            format!(" ({})", ids.join(", "))
        }
    ));

    let total_secs = (metrics.ms.total_machine_ms() as f64) / 1000.0;
    let (base_title, body) = summarize_committed_items(&batch.items, ctx.project.as_deref());
    let notice = WorkerNotice::new(
        &format!("{base_title} · {total_secs:.1}s"),
        with_warnings(body, &extra_warnings),
    );

    let sync_t0 = Instant::now();
    if let Err(err) = sync_markdown_if_configured(ctx, tw) {
        log.error(&format!("markdown brief sync failed: {}", error_fact(&err)));
    }
    metrics.ms.sync_md = Some(sync_t0.elapsed().as_millis() as u64);
    metrics.task_calls += tw.call_count();

    record_perf(
        state_dir,
        cfg.behavior.record_metrics,
        &metrics.into_record("ok"),
    );

    (notice, Ok(()))
}

/// A hotkey capture whose words the LLM could not structure.
struct UnstructuredCapture<'a> {
    cfg: &'a Config,
    state_dir: &'a Path,
    origin: &'a CaptureOrigin,
    transcript: &'a str,
    metrics: RunMetrics,
}

/// Where a kept capture is, for the log and the notification.
fn kept_at(failure: &ModelUnavailable) -> String {
    failure
        .saved_path()
        .map(|path| path.display().to_string())
        .unwrap_or_default()
}

/// Decision D3 for the hotkey: keep the words for `taskvoice retry` (the in-flight copy at stage
/// `llm`, or the transcript when there is no copy), log it, record perf and say so in the
/// notification. Ends with [`ModelUnavailable`], so the worker exits non-zero.
fn keep_unstructured_for_retry(
    error: LlmError,
    in_flight: Option<InFlightCapture>,
    no_safety_copy: Option<&str>,
    log: &WorkerLog,
    capture: UnstructuredCapture<'_>,
) -> (WorkerNotice, anyhow::Result<()>) {
    let UnstructuredCapture {
        cfg,
        state_dir,
        origin,
        transcript,
        metrics,
    } = capture;
    let kept = match in_flight {
        Some(recording) => match recording.move_to_failed("llm") {
            Ok(saved) => KeptWords::Saved(saved.path().to_path_buf()),
            Err(err) => KeptWords::NotKept(err.to_string()),
        },
        None => match save_failed_transcript_with_meta(
            state_dir,
            transcript,
            Some(&origin.failed_meta("llm")),
        ) {
            Ok(path) => KeptWords::Saved(path),
            Err(err) => KeptWords::NotKept(format!(
                "{err}; {}",
                no_safety_copy.unwrap_or("the recording has no safety copy")
            )),
        },
    };
    let failure = ModelUnavailable { error, kept };
    log.error(&format!(
        "structuring failed: {} — {}",
        failure.error,
        match &failure.kept {
            KeptWords::NotKept(why) => format!("could NOT be kept for retry ({why})"),
            _ => format!("kept for `taskvoice retry` at {}", kept_at(&failure)),
        }
    ));
    record_perf(
        state_dir,
        cfg.behavior.record_metrics,
        &metrics.into_record("llm_error"),
    );
    let summary = failure.error.summary();
    let notice = match &failure.kept {
        KeptWords::NotKept(why) => WorkerNotice::new(
            "taskvoice · not saved, NOT kept for retry",
            format!(
                "{summary}: nothing saved to Taskwarrior, and your words could NOT be kept for retry ({why})"
            ),
        ),
        _ => WorkerNotice::new(
            "taskvoice · not saved, kept for retry",
            format!(
                "{summary}: nothing saved to Taskwarrior. Your words are kept for `taskvoice retry` ({})",
                kept_at(&failure)
            ),
        ),
    };
    (notice, Err(anyhow::Error::new(failure)))
}

/// Move the worker's in-flight capture into `failed/` at `stage` and say where it went, for the
/// failure notification.
fn preserve_for_retry(
    in_flight: Option<InFlightCapture>,
    stage: &str,
    no_safety_copy: Option<&str>,
) -> String {
    match in_flight {
        Some(capture) => match capture.move_to_failed(stage) {
            Ok(saved) => format!(
                "{} saved to {} (run `taskvoice retry`)",
                saved.kind_label(),
                saved.path().display()
            ),
            Err(err) => format!("the capture could NOT be saved for `taskvoice retry`: {err}"),
        },
        None => no_safety_copy
            .unwrap_or("the recording has no safety copy")
            .to_string(),
    }
}

/// Why the recording must end without a stop signal: the length cap or a lost microphone.
fn capture_end_reason(capture: &AudioCapture) -> Option<&'static str> {
    if capture.is_limit_hit() {
        Some("max recording length reached")
    } else if capture.microphone_lost() {
        Some("microphone stream lost")
    } else {
        None
    }
}

/// The worker's handlers for the stop (SIGTERM, sent by `toggle`) and interrupt signals.
#[cfg(unix)]
struct StopSignals {
    terminate: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
}

#[cfg(all(unix, test))]
thread_local! {
    /// Makes [`register_stop_signals`] fail on this thread, as it would without file descriptors.
    static FAIL_SIGNAL_REGISTRATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(unix)]
fn register_stop_signals() -> std::io::Result<StopSignals> {
    use tokio::signal::unix::{SignalKind, signal};
    #[cfg(test)]
    if FAIL_SIGNAL_REGISTRATION.with(std::cell::Cell::get) {
        return Err(std::io::Error::other(
            "injected signal registration failure",
        ));
    }
    Ok(StopSignals {
        terminate: signal(SignalKind::terminate())?,
        interrupt: signal(SignalKind::interrupt())?,
    })
}

#[cfg(unix)]
async fn wait_for_stop_or_limit(capture: &AudioCapture, signals: &mut StopSignals) -> &'static str {
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    loop {
        if let Some(reason) = capture_end_reason(capture) {
            return reason;
        }
        tokio::select! {
            _ = signals.terminate.recv() => return "stop signal",
            _ = signals.interrupt.recv() => return "interrupt signal",
            _ = tick.tick() => {}
        }
    }
}

#[cfg(not(unix))]
async fn wait_for_stop_or_limit(capture: &AudioCapture) -> &'static str {
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    loop {
        if let Some(reason) = capture_end_reason(capture) {
            return reason;
        }
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return "interrupt signal",
            _ = tick.tick() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn pid_state_machine_handles_idle_running_and_stale_recovery() {
        let tmp = TempDir::new().unwrap();
        let pid_file = default_pid_file(tmp.path());

        assert_eq!(inspect_pid_file(&pid_file, |_| true), PidState::Idle);

        let rec = CapturePidRecord {
            pid: 999_999,
            started_at: Utc::now(),
            project: Some("my-paper".into()),
            cwd: tmp.path().to_path_buf(),
            mic_open: true,
        };
        write_pid_file(&pid_file, &rec).unwrap();

        assert_eq!(
            inspect_pid_file(&pid_file, |p| p == 999_999),
            PidState::Running(rec.clone())
        );
        assert_eq!(
            inspect_pid_file(&pid_file, |_| false),
            PidState::Stale(rec.clone())
        );

        // Guard matching logic: mismatched PID must not remove newer PID file.
        remove_pid_file_if_matches(&pid_file, 12345);
        assert!(pid_file.exists());
        remove_pid_file_if_matches(&pid_file, 999_999);
        assert!(!pid_file.exists());
    }

    #[test]
    fn rejects_zero_and_overflow_pids_before_signaling() {
        assert!(!is_valid_signal_pid(0));
        assert!(!is_valid_signal_pid(u32::MAX));
        assert!(!is_valid_signal_pid((i32::MAX as u32) + 1));
        assert!(is_valid_signal_pid(42));
        assert!(send_stop_signal(0).is_err());
        assert!(send_stop_signal(u32::MAX).is_err());
    }

    #[test]
    fn capture_lock_detects_active_holder_and_releases_on_drop() {
        let tmp = TempDir::new().unwrap();
        let lock_path = default_lock_file(tmp.path());

        assert!(!is_capture_lock_held(&lock_path));
        {
            let _held = try_acquire_exclusive_lock(&lock_path).unwrap().unwrap();
            assert!(is_capture_lock_held(&lock_path));
            assert!(try_acquire_exclusive_lock(&lock_path).unwrap().is_none());
        }
        assert!(!is_capture_lock_held(&lock_path));
    }

    #[test]
    fn corrupt_pid_file_is_cleaned_up_as_idle() {
        let tmp = TempDir::new().unwrap();
        let pid_file = default_pid_file(tmp.path());
        fs::write(&pid_file, "not valid json").unwrap();
        assert_eq!(inspect_pid_file(&pid_file, |_| true), PidState::Idle);
        assert!(!pid_file.exists());
    }

    #[test]
    fn failed_capture_preservation_sidecar_meta_and_removal() {
        let tmp = TempDir::new().unwrap();
        assert!(find_latest_failed_capture(tmp.path()).is_none());

        let meta = FailedCaptureMeta {
            project: Some("my-paper".into()),
            cwd: PathBuf::from("/tmp/repo"),
            stage: "asr".into(),
            created_at: Utc::now(),
            instructions: None,
            meeting_id: None,
            source_annotation: None,
            captured_at: None,
        };
        let wav = save_failed_audio_with_meta(tmp.path(), b"RIFFdemo", Some(&meta)).unwrap();
        assert!(wav.exists());
        assert_eq!(read_failed_meta(&wav), Some(meta.clone()));
        assert_eq!(
            find_latest_failed_capture(tmp.path()),
            Some(FailedCapture::AudioWav(wav.clone()))
        );

        std::thread::sleep(std::time::Duration::from_millis(5));
        let txt = save_failed_transcript(tmp.path(), "saved thought").unwrap();
        assert!(txt.exists());
        assert_eq!(list_failed_captures(tmp.path()).len(), 2);
        assert_eq!(
            find_latest_failed_capture(tmp.path()),
            Some(FailedCapture::Transcript(txt.clone()))
        );

        remove_failed_capture(&wav);
        assert!(!wav.exists());
        assert!(!meta_path_for(&wav).exists());
        assert_eq!(list_failed_captures(tmp.path()).len(), 1);
    }

    #[test]
    fn failed_capture_meta_written_before_meeting_links_still_parses() {
        let tmp = TempDir::new().unwrap();
        let capture = tmp.path().join("20261201-101500-000-abc123.items.json");
        fs::write(
            meta_path_for(&capture),
            r#"{
  "project": "paper",
  "cwd": "/tmp/repo",
  "stage": "commit_partial",
  "created_at": "2026-12-01T10:15:00Z",
  "instructions": "focus on deadlines"
}"#,
        )
        .unwrap();
        let meta = read_failed_meta(&capture).expect("meta in the earlier shape parses");
        assert_eq!(meta.stage, "commit_partial");
        assert_eq!(meta.instructions.as_deref(), Some("focus on deadlines"));
        assert_eq!(meta.meeting_id, None);
        assert_eq!(meta.source_annotation, None);
    }

    #[test]
    fn worker_command_forwards_capture_flags_and_keeps_instructions_off_the_command_line() {
        let exe = Path::new("/opt/taskvoice");
        let cwd = Path::new("/work/paper");
        let pid = Path::new("/state/capture.pid");
        let args = |cmd: &Command| -> Vec<String> {
            cmd.get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        let forwarded_instructions = |cmd: &Command| -> Vec<Option<String>> {
            cmd.get_envs()
                .filter(|(k, _)| *k == WORKER_INSTRUCTIONS_ENV)
                .map(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
                .collect()
        };

        let cmd = capture_worker_command(
            exe,
            Some(Path::new("/cfg/config.toml")),
            Some("paper"),
            true,
            false,
            WorkerCapture {
                instructions: Some("  focus on deadlines  "),
                allow_fallback: false,
            },
            cwd,
            pid,
        );
        assert_eq!(cmd.get_program(), exe.as_os_str());
        assert_eq!(
            args(&cmd),
            [
                "--config",
                "/cfg/config.toml",
                "--project",
                "paper",
                "--no-notify",
                "_capture-worker",
                "--cwd",
                "/work/paper",
                "--pid-file",
                "/state/capture.pid",
            ]
        );
        assert_eq!(
            forwarded_instructions(&cmd),
            [Some("focus on deadlines".to_string())]
        );
        // Nothing else is set in the worker's environment.
        assert_eq!(cmd.get_envs().count(), 1);

        // Without instructions an inherited value is removed, not passed on.
        let cmd = capture_worker_command(
            exe,
            None,
            None,
            false,
            true,
            WorkerCapture {
                instructions: Some("  "),
                allow_fallback: true,
            },
            cwd,
            pid,
        );
        assert_eq!(
            args(&cmd),
            [
                "--no-project",
                "--allow-fallback",
                "_capture-worker",
                "--cwd",
                "/work/paper",
                "--pid-file",
                "/state/capture.pid",
            ]
        );
        assert_eq!(forwarded_instructions(&cmd), [None]);
    }

    #[test]
    fn worker_that_exits_at_startup_is_reported_with_its_logged_error_and_log_path() {
        let tmp = TempDir::new().unwrap();
        let log_path = worker_log_path(tmp.path()).display().to_string();

        let silent = worker_exited_early_error(tmp.path(), 4242, &"exit status: 1").to_string();
        assert!(
            silent.contains("exited immediately (exit status: 1)"),
            "{silent}"
        );
        assert!(silent.contains("without logging an error"), "{silent}");
        assert!(silent.contains(&log_path), "{silent}");

        // In the test, this process plays the worker that logged the error.
        let log = WorkerLog::new(tmp.path());
        log.error("microphone error: no audio input device available");
        log.info("a later event that is not an error");
        let msg = worker_exited_early_error(tmp.path(), std::process::id(), &"exit status: 1")
            .to_string();
        assert!(
            msg.contains(
                "exited immediately (exit status: 1): microphone error: no audio input device available"
            ),
            "{msg}"
        );
        assert!(msg.contains(&log_path), "{msg}");
    }

    fn pid_record(pid: u32) -> CapturePidRecord {
        CapturePidRecord {
            pid,
            started_at: Utc::now(),
            project: Some("paper".into()),
            cwd: PathBuf::from("/tmp"),
            mic_open: false,
        }
    }

    /// A process this test owns, standing in for a recording worker that a toggle press stops.
    #[cfg(unix)]
    fn spawn_stand_in_worker() -> std::process::Child {
        Command::new("sleep").arg("30").spawn().unwrap()
    }

    #[cfg(unix)]
    fn assert_stopped_by_sigterm(child: &mut std::process::Child) {
        use std::os::unix::process::ExitStatusExt;
        let status = child.wait().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGTERM), "{status}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_without_stop_signal_handlers_stops_before_the_microphone_opens() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path();
        let mut cfg = Config::default();
        cfg.behavior.auto_detect_repo = false;
        FAIL_SIGNAL_REGISTRATION.with(|fail| fail.set(true));
        let result = run_capture_worker_with(
            &cfg,
            state,
            state,
            Some("paper"),
            WorkerCapture::default(),
            None,
            false,
            || -> Result<AudioCapture, crate::audio::AudioError> {
                panic!("the microphone must not open without stop-signal handlers")
            },
        )
        .await;
        FAIL_SIGNAL_REGISTRATION.with(|fail| fail.set(false));

        let err = result.expect_err("a worker that cannot be stopped must not record");
        assert!(format!("{err:#}").contains("stop signal"), "{err:#}");
        // Nothing was published, so `toggle` never signals this worker.
        assert!(!default_pid_file(state).exists());
        assert!(!is_capture_lock_held(&default_lock_file(state)));
        let log = fs::read_to_string(worker_log_path(state)).unwrap();
        assert!(
            log.contains("could not handle the stop signal")
                && log.contains("injected signal registration failure")
                && !log.contains("PID published"),
            "{log}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_handles_a_stop_during_startup_and_releases_the_slot() {
        // Run the real Unix signal handlers in their own process. Neither the
        // test runner nor another concurrent test may receive this SIGTERM.
        const CHILD: &str = "TASKVOICE_TEST_WORKER_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let result = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "toggle::tests::worker_handles_a_stop_during_startup_and_releases_the_slot",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                result.status.success()
                    && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
                "{result:?}"
            );
            return;
        }
        let tmp = TempDir::new().unwrap();
        let state = tmp.path();
        let pid = default_pid_file(state);
        let lock = default_lock_file(state);
        let mut cfg = Config::default();
        cfg.behavior.record_metrics = true;
        cfg.behavior.auto_detect_repo = false;
        for fail_open in [true, false] {
            let run = run_capture_worker_with(
                &cfg,
                state,
                state,
                Some("paper"),
                WorkerCapture::default(),
                None,
                false,
                || {
                    let PidState::Running(record) =
                        inspect_pid_file(&pid, |p| p == std::process::id())
                    else {
                        panic!("worker must publish its own PID before starting audio");
                    };
                    assert!(!record.mic_open && is_capture_lock_held(&lock));
                    if fail_open {
                        return Err(crate::audio::AudioError::NoInputDevice);
                    }
                    send_stop_signal(std::process::id()).unwrap();
                    // Too short to enter transcription or touch Taskwarrior.
                    Ok(AudioCapture::without_device_for_tests(
                        vec![0.0; 160],
                        16_000,
                    ))
                },
            );
            let result = tokio::time::timeout(Duration::from_secs(5), run)
                .await
                .unwrap();
            assert_eq!(result.is_err(), fail_open, "{result:?}");
            assert!(!pid.exists());
            assert!(!is_capture_lock_held(&lock));
        }
        let log = fs::read_to_string(worker_log_path(state)).unwrap();
        assert!(
            log.contains("microphone error") && log.contains("recording stopped (stop signal)"),
            "{log}"
        );
        let records = crate::perf::load_perf_records(state);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].outcome, "silent");
        assert_eq!(records[0].task_calls, 0);
    }

    #[cfg(unix)]
    #[test]
    fn unpublished_workers_are_cancelled_and_reaped_even_if_another_process_holds_the_lock() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path();
        for occupied in [false, true] {
            let _slot = occupied.then(|| {
                claim_capture_slot(
                    &default_lock_file(state),
                    &default_pid_file(state),
                    &pid_record(std::process::id()),
                )
                .unwrap()
                .unwrap()
            });
            let mut child = spawn_stand_in_worker();
            let error = wait_for_startup(&mut child, state, Duration::ZERO).unwrap_err();
            assert!(error.to_string().contains("did not publish"), "{error}");
            assert!(child.try_wait().unwrap().is_some());
            assert_eq!(default_pid_file(state).exists(), occupied);
            assert_eq!(is_capture_lock_held(&default_lock_file(state)), occupied);
        }
    }

    #[cfg(unix)]
    #[test]
    fn published_workers_can_finish_opening_a_slow_microphone_after_the_deadline() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path();
        let mut child = spawn_stand_in_worker();
        let _slot = claim_capture_slot(
            &default_lock_file(state),
            &default_pid_file(state),
            &pid_record(child.id()),
        )
        .unwrap()
        .unwrap();
        wait_for_startup(&mut child, state, Duration::ZERO).unwrap();
        assert!(child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_second_toggle_stops_a_worker_that_claimed_the_slot_before_its_microphone_opened() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path();
        let mut worker = spawn_stand_in_worker();
        // The slot is claimed (lock held, PID published) but the microphone is not open yet.
        let slot = claim_capture_slot(
            &default_lock_file(state),
            &default_pid_file(state),
            &pid_record(worker.id()),
        )
        .unwrap()
        .expect("the slot is free");

        let outcome = run_toggle(
            &Config::default(),
            state,
            state,
            None,
            WorkerCapture::default(),
            None,
            false,
        )
        .unwrap();
        assert_eq!(outcome.action, "stopped");
        assert_eq!(outcome.pid, worker.id());
        assert_stopped_by_sigterm(&mut worker);
        drop(slot);
        assert!(!default_pid_file(state).exists());
        assert!(!is_capture_lock_held(&default_lock_file(state)));
    }

    #[cfg(unix)]
    #[test]
    fn a_toggle_while_the_lock_is_held_waits_for_the_pid_instead_of_starting_a_worker() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().to_path_buf();
        let mut worker = spawn_stand_in_worker();
        let lock = try_acquire_exclusive_lock(&default_lock_file(&state))
            .unwrap()
            .unwrap();
        // The lock holder publishes its PID a moment after the press.
        let publisher = {
            let pid_file = default_pid_file(&state);
            let rec = pid_record(worker.id());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                write_pid_file(&pid_file, &rec).unwrap();
            })
        };

        let outcome = run_toggle(
            &Config::default(),
            &state,
            &state,
            None,
            WorkerCapture::default(),
            None,
            false,
        )
        .unwrap();
        publisher.join().unwrap();
        assert_eq!(outcome.action, "stopped");
        assert_eq!(outcome.pid, worker.id());
        assert_stopped_by_sigterm(&mut worker);
        drop(lock);
    }

    #[cfg(unix)]
    #[test]
    fn a_toggle_while_the_lock_is_held_without_a_pid_is_an_error_not_a_second_worker() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path();
        let _lock = try_acquire_exclusive_lock(&default_lock_file(state))
            .unwrap()
            .unwrap();
        let err = run_toggle(
            &Config::default(),
            state,
            state,
            None,
            WorkerCapture::default(),
            None,
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("published no PID"), "{err}");
        assert!(err.contains("worker.log"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn a_pid_that_cannot_be_published_fails_the_claim_and_frees_the_lock() {
        let tmp = TempDir::new().unwrap();
        let lock_path = default_lock_file(tmp.path());
        // A file where the PID file's directory belongs makes publication fail.
        fs::write(tmp.path().join("blocker"), "not a directory").unwrap();
        let pid_path = tmp.path().join("blocker").join("capture.pid");

        let err = claim_capture_slot(&lock_path, &pid_path, &pid_record(std::process::id()))
            .err()
            .expect("a failed publication is an error");
        assert!(
            format!("{err:#}").contains("could not publish the worker PID"),
            "{err:#}"
        );
        assert!(!is_capture_lock_held(&lock_path));

        // A slot that was claimed removes its PID and frees the lock when dropped; while it is
        // held, nobody else can claim it.
        let pid_path = default_pid_file(tmp.path());
        let slot = claim_capture_slot(&lock_path, &pid_path, &pid_record(std::process::id()))
            .unwrap()
            .unwrap();
        assert!(pid_path.exists());
        assert!(
            claim_capture_slot(&lock_path, &pid_path, &pid_record(1))
                .unwrap()
                .is_none()
        );
        drop(slot);
        assert!(!pid_path.exists());
        assert!(!is_capture_lock_held(&lock_path));
    }

    #[cfg(unix)]
    #[test]
    fn a_capture_record_that_cannot_be_rewritten_or_cleared_is_reported() {
        let tmp = TempDir::new().unwrap();
        let lock_path = default_lock_file(tmp.path());
        let pid_path = default_pid_file(tmp.path());
        let mut rec = pid_record(std::process::id());
        drop(claim_capture_slot(&lock_path, &pid_path, &rec).unwrap());
        // The lock is really held, but through a descriptor that cannot write its record.
        let lock = crate::state::try_lock_read_only_for_tests(&lock_path)
            .unwrap()
            .unwrap();
        write_pid_file(&pid_path, &rec).unwrap();
        let slot = CaptureSlot {
            lock_path: lock_path.clone(),
            pid_path: pid_path.clone(),
            pid: rec.pid,
            released: false,
            lock,
        };

        rec.mic_open = true;
        let err = slot
            .update(&rec)
            .expect_err("the lock record was not written");
        assert!(
            format!("{err:#}").contains(&lock_path.display().to_string()),
            "{err:#}"
        );
        // The PID file is still updated.
        let PidState::Running(published) = inspect_pid_file(&pid_path, |_| true) else {
            panic!("the PID file must stay published");
        };
        assert!(published.mic_open);

        assert!(slot.release().is_err(), "the lock record was not cleared");
        assert!(!pid_path.exists());
        assert!(!is_capture_lock_held(&lock_path));
    }

    const INSTRUCTIONS: &str = "focus on reviewer deadlines";

    /// A finished recording handed to the worker's post-capture half, in a fresh state
    /// directory with mock ASR and LLM endpoints and instructions given for this capture.
    struct WorkerHarness {
        tmp: TempDir,
        cfg: Config,
        ctx: ResolvedContext,
        origin: CaptureOrigin,
        /// Never available unless a test replaces it: every Taskwarrior call fails.
        tw: TaskwarriorClient,
        /// `toggle --allow-fallback`.
        allow_fallback: bool,
    }

    impl WorkerHarness {
        fn new(asr: &wiremock::MockServer, llm: &wiremock::MockServer) -> Self {
            let tmp = TempDir::new().unwrap();
            let mut cfg = Config::default();
            cfg.asr.base_url = format!("{}/v1", asr.uri());
            cfg.llm.base_url = format!("{}/v1", llm.uri());
            cfg.behavior.notify = false;
            cfg.behavior.record_metrics = false;
            cfg.behavior.inbox_tag = Some("inbox".into());
            let mut ctx =
                resolve_context(&cfg, tmp.path(), tmp.path(), Some("paper"), false, false);
            ctx.instructions =
                merge_instructions(&[ctx.instructions.as_deref(), Some(INSTRUCTIONS)]);
            let origin = capture_origin(
                &ctx,
                tmp.path(),
                Some(INSTRUCTIONS),
                Local::now().fixed_offset(),
            );
            let mut tw = TaskwarriorClient::default();
            tw.task_bin = tmp.path().join("no-such-task");
            Self {
                tmp,
                cfg,
                ctx,
                origin,
                tw,
                allow_fallback: false,
            }
        }

        fn state(&self) -> &Path {
            self.tmp.path()
        }

        /// Commit into a Taskwarrior store of its own.
        fn use_isolated_taskwarrior(&mut self) {
            let taskrc = self.state().join("taskrc");
            let data = self.state().join("taskdata");
            fs::create_dir_all(&data).unwrap();
            // An empty hook directory: never run the developer's own Taskwarrior hooks.
            let hooks = data.with_file_name("hooks");
            fs::create_dir_all(&hooks).unwrap();
            fs::write(
                &taskrc,
                format!(
                    "data.location={}\nhooks.location={}\n",
                    data.display(),
                    hooks.display()
                ),
            )
            .unwrap();
            self.tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);
        }

        /// Replace `task` with a shell script.
        #[cfg(unix)]
        fn use_task_substitute(&mut self, script: &str) {
            use std::os::unix::fs::PermissionsExt;
            let bin = self.state().join("substitute-bin");
            fs::create_dir_all(&bin).unwrap();
            let task = bin.join("task");
            fs::write(&task, script).unwrap();
            fs::set_permissions(&task, fs::Permissions::from_mode(0o755)).unwrap();
            self.tw.task_bin = task;
        }

        fn in_flight_dirs(&self) -> Vec<PathBuf> {
            fs::read_dir(crate::in_flight::processing_dir(self.state()))
                .map(|rd| rd.filter_map(Result::ok).map(|e| e.path()).collect())
                .unwrap_or_default()
        }

        fn log(&self) -> String {
            fs::read_to_string(worker_log_path(self.state())).unwrap_or_default()
        }

        fn audio(peak_rms: f32) -> AudioCaptureResult {
            AudioCaptureResult {
                wav_bytes: crate::audio::encode_mono_wav_i16(&[0.1_f32; 8000], 16_000).unwrap(),
                duration: Duration::from_millis(500),
                sample_rate: 16_000,
                peak_rms,
                first_audio_ms: Some(5),
                stream_error: None,
                microphone_lost: false,
                truncated_by_limit: false,
            }
        }

        async fn run_with(&self, peak_rms: f32) -> (WorkerNotice, anyhow::Result<()>) {
            self.run_audio(Self::audio(peak_rms)).await
        }

        async fn run_audio(&self, audio: AudioCaptureResult) -> (WorkerNotice, anyhow::Result<()>) {
            let mut log = WorkerLog::new(self.state());
            // As `run_capture_worker` does once the instructions are known.
            log.redact(INSTRUCTIONS);
            process_worker_capture(
                &self.cfg,
                self.state(),
                &self.ctx,
                &self.origin,
                &self.tw,
                audio,
                "Test Microphone",
                RunMetrics::new("toggle", Instant::now()),
                &mut log,
                self.allow_fallback,
            )
            .await
        }

        async fn run(&self) -> (WorkerNotice, anyhow::Result<()>) {
            self.run_with(0.1).await
        }
    }

    async fn mount(
        server: &wiremock::MockServer,
        route: &str,
        response: wiremock::ResponseTemplate,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(route))
            .respond_with(response)
            .mount(server)
            .await;
    }

    async fn mount_transcript(server: &wiremock::MockServer, text: &str) {
        mount(
            server,
            "/v1/audio/transcriptions",
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({ "text": text })),
        )
        .await;
    }

    async fn mount_one_todo(server: &wiremock::MockServer) {
        mount(
            server,
            "/v1/chat/completions",
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content":
                    r#"{"items":[{"kind":"todo","description":"Email the reviewers","tags":[]}]}"#
                }}]
            })),
        )
        .await;
    }

    #[tokio::test]
    async fn worker_says_the_recording_stopped_because_the_microphone_stopped_working() {
        let asr = wiremock::MockServer::start().await;
        let llm = wiremock::MockServer::start().await;
        let harness = WorkerHarness::new(&asr, &llm);
        let audio = AudioCaptureResult {
            stream_error: Some("The requested device is no longer available".into()),
            microphone_lost: true,
            ..WorkerHarness::audio(0.1)
        };

        // The unmounted ASR endpoint fails, after the warnings are known and logged.
        let (_notice, result) = harness.run_audio(audio).await;
        assert!(result.is_err());
        let log = harness.log();
        assert!(
            log.contains("recording stopped early because the microphone stopped working"),
            "{log}"
        );
        assert!(!log.contains("mic warning"), "{log}");
    }

    #[tokio::test]
    async fn worker_skips_a_silent_recording_and_names_the_input_device() {
        let asr = wiremock::MockServer::start().await;
        let llm = wiremock::MockServer::start().await;
        let harness = WorkerHarness::new(&asr, &llm);

        let (notice, result) = harness.run_with(0.0).await;
        result.unwrap();
        assert_eq!(notice.title, NOTHING_HEARD_TITLE);
        assert!(
            notice.body.contains("\"Test Microphone\""),
            "{}",
            notice.body
        );
        assert!(asr.received_requests().await.unwrap().is_empty());
        assert!(harness.in_flight_dirs().is_empty());
        assert!(list_failed_captures(harness.state()).is_empty());
        assert!(harness.log().contains("nothing heard from Test Microphone"));
    }

    #[tokio::test]
    async fn worker_warns_when_a_saved_task_has_no_undo_history() {
        if !crate::taskwarrior::task_available_for_tests(
            "worker_warns_when_a_saved_task_has_no_undo_history",
        ) {
            return;
        }
        let asr = wiremock::MockServer::start().await;
        let llm = wiremock::MockServer::start().await;
        mount_transcript(&asr, "email the reviewers").await;
        mount_one_todo(&llm).await;
        let mut harness = WorkerHarness::new(&asr, &llm);
        harness.use_isolated_taskwarrior();
        fs::create_dir(harness.state().join("history.jsonl")).unwrap();

        let (notice, result) = harness.run().await;
        result.unwrap();
        assert!(notice.body.contains("undo"), "{}", notice.body);
        assert!(harness.log().contains("undo"));
        assert!(harness.in_flight_dirs().is_empty());
        assert!(list_failed_captures(harness.state()).is_empty());
        assert_eq!(
            harness
                .tw
                .export_tasks(Some("paper"), Some("pending"), None)
                .unwrap()
                .len(),
            1
        );
    }

    /// UX-4: the notification of a partly committed hotkey capture names what was saved, what was
    /// not, that `retry` has the rest, and Taskwarrior's own reason (printed on stdout only).
    #[cfg(unix)]
    #[tokio::test]
    async fn worker_partial_commit_notification_says_what_was_saved_and_where_the_rest_went() {
        use std::os::unix::fs::PermissionsExt;
        if !crate::taskwarrior::task_available_for_tests(
            "worker_partial_commit_notification_says_what_was_saved_and_where_the_rest_went",
        ) {
            return;
        }
        let asr = wiremock::MockServer::start().await;
        let llm = wiremock::MockServer::start().await;
        mount_transcript(&asr, "email the reviewers and book the train").await;
        mount(
            &llm,
            "/v1/chat/completions",
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content": r#"{"items":[
                    {"kind":"todo","description":"Email the reviewers","tags":[]},
                    {"kind":"todo","description":"Book the train","tags":[]}
                ]}"#}}]
            })),
        )
        .await;
        let mut harness = WorkerHarness::new(&asr, &llm);
        harness.use_isolated_taskwarrior();
        let wrapper = harness.state().join("task-rejecting");
        fs::write(
            &wrapper,
            "#!/bin/sh\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    *\"Book the train\"*) echo \"Task 2 'Book the train' is locked by policy.\"; exit 1 ;;\n  esac\ndone\nexec task \"$@\"\n",
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        harness.tw.task_bin = wrapper;

        let (notice, result) = harness.run().await;
        assert!(result.is_err());
        assert_eq!(notice.title, "taskvoice · saved 1 of 2 (paper)");
        for expected in [
            "#1 Email the reviewers",
            "not saved: 1 item(s), kept for `taskvoice retry`",
            "Task 2 'Book the train' is locked by policy.",
        ] {
            assert!(
                notice.body.contains(expected),
                "{expected}: {}",
                notice.body
            );
        }
        let saved = list_failed_captures(harness.state());
        assert_eq!(saved.len(), 1);
        assert_eq!(
            read_failed_items(saved[0].path()).unwrap()[0].description,
            "Book the train"
        );
        assert!(harness.in_flight_dirs().is_empty());
    }

    /// Taskwarrior names the task it refuses to change. That title is in neither the transcript
    /// nor the proposal, so redaction cannot catch it: worker.log must not quote Taskwarrior.
    #[cfg(unix)]
    #[tokio::test]
    async fn worker_log_never_quotes_the_title_taskwarrior_gives_in_a_rejection() {
        use std::os::unix::fs::PermissionsExt;
        if !crate::taskwarrior::task_available_for_tests(
            "worker_log_never_quotes_the_title_taskwarrior_gives_in_a_rejection",
        ) {
            return;
        }
        const TITLE: &str = "Renew the lab license";
        const TRANSCRIPT: &str = "get going on the renewal thing";
        for (kind, word, redirect, message) in [
            (
                "start",
                "start",
                "",
                "Task 1 'Renew the lab license' is locked by policy.",
            ),
            (
                "done",
                "done",
                " >&2",
                "Task 1 'Renew the lab license' cannot be completed now.",
            ),
            // A hook quoting the capture's `transcript:` annotation.
            (
                "done",
                "done",
                " >&2",
                "hook refused: transcript: get going on the renewal thing",
            ),
        ] {
            let asr = wiremock::MockServer::start().await;
            let llm = wiremock::MockServer::start().await;
            mount_transcript(&asr, TRANSCRIPT).await;
            mount(
                &llm,
                "/v1/chat/completions",
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "choices": [{"message": {"content": format!(
                        r#"{{"items":[{{"kind":"{kind}","target":"1","description":""}}]}}"#
                    )}}]
                })),
            )
            .await;
            let mut harness = WorkerHarness::new(&asr, &llm);
            harness.use_isolated_taskwarrior();
            let seeded = std::process::Command::new("task")
                .args(&harness.tw.extra_rc)
                .args(["rc.confirmation=no", "add", "project:paper", TITLE])
                .output()
                .unwrap();
            assert!(seeded.status.success(), "{seeded:?}");
            let wrapper = harness.state().join("task-rejecting");
            fs::write(
                &wrapper,
                format!(
                    "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"{word}\" ]; then echo \"{message}\"{redirect}; exit 1; fi\ndone\nexec task \"$@\"\n"
                ),
            )
            .unwrap();
            fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
            harness.tw.task_bin = wrapper;

            let (notice, result) = harness.run().await;
            assert!(result.is_err(), "{kind}");
            let shown = message.replace(TRANSCRIPT, "[your words]");
            assert!(notice.body.contains(&shown), "{kind}: {}", notice.body);
            assert!(!notice.body.contains(TRANSCRIPT), "{kind}: {}", notice.body);
            let log = harness.log();
            assert!(log.contains("ERROR commit failed"), "{kind}: {log}");
            assert!(log.contains("exit code 1"), "{kind}: {log}");
            for private in [TITLE, TRANSCRIPT] {
                assert!(!log.contains(private), "{kind}: {private} in {log}");
            }
        }
    }

    /// Hooks can print anything, a task title included. For a rejected write, a write saved with
    /// a warning, a write with an unknown outcome and a partial batch, worker.log quotes neither
    /// Taskwarrior nor the hook, while the notification still says what happened.
    #[cfg(unix)]
    #[tokio::test]
    async fn worker_log_stays_clean_when_a_hook_prints_task_text() {
        use std::os::unix::fs::PermissionsExt;
        if !crate::taskwarrior::task_available_for_tests(
            "worker_log_stays_clean_when_a_hook_prints_task_text",
        ) {
            return;
        }
        const TITLE: &str = "Renew the lab license";
        const TRANSCRIPT: &str = "draft the renewal form and book the venue";
        let one = r#"{"items":[{"kind":"todo","description":"Draft the renewal form","tags":[]}]}"#;
        let two = r#"{"items":[
            {"kind":"todo","description":"Draft the renewal form","tags":[]},
            {"kind":"todo","description":"Book the venue","tags":[]}
        ]}"#;
        let refuse_all = format!(
            "#!/bin/sh\ncat >/dev/null\necho \"refused: clashes with '{TITLE}'\"\nexit 1\n"
        );
        let refuse_venue = format!(
            "#!/bin/sh\nread -r task\ncase \"$task\" in *venue*) echo \"refused: clashes with '{TITLE}'\"; exit 1;; esac\necho \"$task\"\n"
        );
        let failing_sync = format!(
            "#!/bin/sh\nif [ -n \"$(cat)\" ]; then echo \"sync failed for '{TITLE}'\"; exit 1; fi\nexit 0\n"
        );
        // After the write, every read fails: the outcome cannot be checked.
        let unreadable_after_write = "#!/bin/sh\ndir=$(dirname \"$0\")\nfor arg in \"$@\"; do\n  if [ \"$arg\" = add ]; then task \"$@\"; status=$?; touch \"$dir/written\"; exit $status; fi\n  if [ \"$arg\" = export ] && [ -e \"$dir/written\" ]; then echo \"database locked\" >&2; exit 1; fi\ndone\nexec task \"$@\"\n";
        let cases = [
            (
                "rejected",
                one,
                ("on-add.policy", &refuse_all),
                false,
                ("nothing saved", "kept for `taskvoice retry`"),
            ),
            (
                "saved with a warning",
                one,
                ("on-exit.sync", &failing_sync),
                false,
                ("saved 1", "#1 Draft the renewal form"),
            ),
            (
                "unknown",
                one,
                ("on-exit.sync", &failing_sync),
                true,
                ("nothing saved", "1 write may have happened"),
            ),
            (
                "partial",
                two,
                ("on-add.policy", &refuse_venue),
                false,
                (
                    "saved 1 of 2",
                    "not saved: 1 item(s), kept for `taskvoice retry`",
                ),
            ),
        ];
        for (case, reply, (hook, script), unknown, (title, body)) in cases {
            let asr = wiremock::MockServer::start().await;
            let llm = wiremock::MockServer::start().await;
            mount_transcript(&asr, TRANSCRIPT).await;
            mount(
                &llm,
                "/v1/chat/completions",
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "choices": [{"message": {"content": reply}}]
                })),
            )
            .await;
            let mut harness = WorkerHarness::new(&asr, &llm);
            harness.use_isolated_taskwarrior();
            let hook_path = harness.state().join("hooks").join(hook);
            fs::write(&hook_path, script).unwrap();
            fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).unwrap();
            if unknown {
                let wrapper = harness.state().join("bin").join("task");
                fs::create_dir_all(wrapper.parent().unwrap()).unwrap();
                fs::write(&wrapper, unreadable_after_write).unwrap();
                fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
                harness.tw.task_bin = wrapper;
            }

            let (notice, result) = harness.run().await;
            assert_eq!(
                result.is_ok(),
                case == "saved with a warning",
                "{case}: {result:?}"
            );
            assert!(notice.title.contains(title), "{case}: {}", notice.title);
            assert!(notice.body.contains(body), "{case}: {}", notice.body);
            assert!(notice.body.contains(TITLE), "{case}: {}", notice.body);
            assert!(!notice.body.contains(TRANSCRIPT), "{case}: {}", notice.body);
            let log = harness.log();
            for private in [TITLE, TRANSCRIPT, "clashes with", "sync failed"] {
                assert!(!log.contains(private), "{case}: {private} in {log}");
            }
        }
    }

    #[tokio::test]
    async fn worker_commits_a_capture_and_leaves_nothing_behind() {
        if !crate::taskwarrior::task_available_for_tests(
            "worker_commits_a_capture_and_leaves_nothing_behind",
        ) {
            return;
        }
        let asr = wiremock::MockServer::start().await;
        let llm = wiremock::MockServer::start().await;
        mount_transcript(&asr, "email the reviewers about the camera-ready").await;
        mount_one_todo(&llm).await;
        let mut harness = WorkerHarness::new(&asr, &llm);
        harness.use_isolated_taskwarrior();
        harness.cfg.behavior.record_metrics = true;

        let (notice, result) = harness.run().await;
        result.unwrap();
        let metrics = crate::perf::load_perf_records(harness.state());
        // The worker has no Review cards. Only pending, projects and tags precede commit.
        assert_eq!(metrics[0].task_calls, 3 + harness.tw.call_count());
        assert!(
            notice.title.starts_with("taskvoice · saved 1 (paper)"),
            "{}",
            notice.title
        );
        assert!(!notice.body.contains('⚠'), "{}", notice.body);
        assert!(harness.in_flight_dirs().is_empty());
        assert!(list_failed_captures(harness.state()).is_empty());
        let committed = harness
            .tw
            .export_tasks(Some("paper"), Some("pending"), None)
            .unwrap();
        assert_eq!(committed.len(), 1);
        assert_eq!(committed[0].description, "Email the reviewers");

        let log = harness.log();
        assert!(log.contains("INFO committed 1 item(s)"), "{log}");
        // No transcript text, task description or instructions in the log.
        for private in ["camera-ready", "reviewers", "deadlines"] {
            assert!(
                !log.contains(private),
                "`{private}` leaked into the log:\n{log}"
            );
        }
    }

    #[tokio::test]
    async fn worker_asr_failure_leaves_a_retryable_capture_and_a_log_entry() {
        let asr = wiremock::MockServer::start().await;
        let llm = wiremock::MockServer::start().await;
        mount(
            &asr,
            "/v1/audio/transcriptions",
            wiremock::ResponseTemplate::new(400),
        )
        .await;
        let harness = WorkerHarness::new(&asr, &llm);

        let (notice, result) = harness.run().await;
        assert!(result.is_err());
        assert_eq!(notice.title, "taskvoice · ASR error");
        let failed = list_failed_captures(harness.state());
        assert_eq!(failed.len(), 1);
        assert!(matches!(failed[0], FailedCapture::AudioWav(_)));
        let meta = read_failed_meta(failed[0].path()).unwrap();
        assert_eq!(meta.stage, "asr");
        assert_eq!(meta.project.as_deref(), Some("paper"));
        // `retry` keeps the instructions given with the hotkey press.
        assert_eq!(meta.instructions.as_deref(), Some(INSTRUCTIONS));
        assert!(harness.in_flight_dirs().is_empty());
        assert!(
            notice
                .body
                .contains(&failed[0].path().display().to_string())
        );

        let log = harness.log();
        let entry = log
            .lines()
            .find(|l| l.contains("ERROR transcription failed"))
            .unwrap_or_else(|| panic!("no ASR error logged:\n{log}"));
        assert!(
            entry.contains(&failed[0].path().display().to_string()),
            "{entry}"
        );
        assert!(llm.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn worker_sends_the_forwarded_instructions_to_the_llm() {
        let asr = wiremock::MockServer::start().await;
        let llm = wiremock::MockServer::start().await;
        mount_transcript(&asr, "email the reviewers").await;
        mount_one_todo(&llm).await;
        let harness = WorkerHarness::new(&asr, &llm);

        // Taskwarrior is unavailable, so the commit fails; the LLM request is what matters.
        let _ = harness.run().await;
        let requests = llm.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let body = String::from_utf8_lossy(&requests[0].body);
        assert!(body.contains(INSTRUCTIONS), "{body}");
    }

    /// Decision D3: nobody reviews a hotkey capture, so words the LLM could not structure are
    /// kept for `taskvoice retry` (and the worker fails) unless `--allow-fallback` was given.
    #[tokio::test]
    async fn worker_without_llm_keeps_the_capture_for_retry_and_notifies() {
        if !crate::taskwarrior::task_available_for_tests(
            "worker_without_llm_keeps_the_capture_for_retry_and_notifies",
        ) {
            return;
        }
        let asr = wiremock::MockServer::start().await;
        let llm = wiremock::MockServer::start().await;
        mount_transcript(&asr, "email the reviewers about the camera-ready").await;
        mount(
            &llm,
            "/v1/chat/completions",
            wiremock::ResponseTemplate::new(401),
        )
        .await;
        let mut harness = WorkerHarness::new(&asr, &llm);
        harness.use_isolated_taskwarrior();

        let (notice, result) = harness.run().await;
        let err = result.unwrap_err();
        assert!(
            err.chain().any(|cause| matches!(
                cause.downcast_ref::<LlmError>(),
                Some(LlmError::Unauthorized { .. })
            )),
            "the CLI hint needs the model error: {err:#}"
        );
        assert_eq!(notice.title, "taskvoice · not saved, kept for retry");
        assert!(
            notice
                .body
                .starts_with("LLM rejected the API key: nothing saved to Taskwarrior"),
            "{}",
            notice.body
        );
        assert!(notice.body.contains("`taskvoice retry`"), "{}", notice.body);
        assert!(
            harness
                .tw
                .export_tasks(Some("paper"), Some("pending"), None)
                .unwrap()
                .is_empty()
        );
        let saved = list_failed_captures(harness.state());
        assert_eq!(saved.len(), 1);
        assert!(
            matches!(saved[0], FailedCapture::Transcript(_)),
            "{saved:?}"
        );
        assert_eq!(
            fs::read_to_string(saved[0].path()).unwrap(),
            "email the reviewers about the camera-ready"
        );
        let meta = read_failed_meta(saved[0].path()).unwrap();
        assert_eq!(meta.stage, "llm");
        assert_eq!(meta.instructions.as_deref(), Some(INSTRUCTIONS));
        assert_eq!(meta.captured_at, Some(harness.origin.captured_at));
        assert!(harness.in_flight_dirs().is_empty());
        let log = harness.log();
        assert!(log.contains("ERROR structuring failed"), "{log}");
        assert!(!log.contains("camera-ready"), "{log}");
    }

    /// The notification must not promise a retry when the words could not be kept, and says where
    /// the recording still is.
    #[tokio::test]
    async fn worker_without_llm_says_so_when_the_capture_cannot_be_kept_for_retry() {
        let asr = wiremock::MockServer::start().await;
        let llm = wiremock::MockServer::start().await;
        mount_transcript(&asr, "email the reviewers about the camera-ready").await;
        mount(
            &llm,
            "/v1/chat/completions",
            wiremock::ResponseTemplate::new(401),
        )
        .await;
        let harness = WorkerHarness::new(&asr, &llm);
        // `failed/` cannot be created.
        fs::write(harness.state().join("failed"), "").unwrap();

        let (notice, result) = harness.run().await;
        assert!(result.is_err());
        assert_eq!(notice.title, "taskvoice · not saved, NOT kept for retry");
        let [in_flight] = harness.in_flight_dirs().try_into().unwrap();
        for text in [notice.body, harness.log()] {
            assert!(text.contains("could NOT be kept for retry"), "{text}");
            assert!(text.contains(&in_flight.display().to_string()), "{text}");
            assert!(!text.contains("camera-ready"), "{text}");
        }
    }

    #[tokio::test]
    async fn worker_with_allow_fallback_commits_the_raw_transcript_with_the_inbox_tag() {
        if !crate::taskwarrior::task_available_for_tests(
            "worker_with_allow_fallback_commits_the_raw_transcript_with_the_inbox_tag",
        ) {
            return;
        }
        let asr = wiremock::MockServer::start().await;
        let llm = wiremock::MockServer::start().await;
        mount_transcript(&asr, "email the reviewers about the camera-ready").await;
        mount(
            &llm,
            "/v1/chat/completions",
            wiremock::ResponseTemplate::new(503),
        )
        .await;
        let mut harness = WorkerHarness::new(&asr, &llm);
        harness.use_isolated_taskwarrior();
        harness.allow_fallback = true;

        let (notice, result) = harness.run().await;
        result.unwrap();
        assert!(
            notice.body.contains("saved your words as one task"),
            "{}",
            notice.body
        );
        let committed = harness
            .tw
            .export_tasks(Some("paper"), Some("pending"), None)
            .unwrap();
        assert_eq!(committed.len(), 1);
        assert!(
            committed[0]
                .description
                .contains("email the reviewers about the camera-ready"),
            "{}",
            committed[0].description
        );
        assert!(
            committed[0].tags.iter().any(|t| t == "inbox"),
            "{:?}",
            committed[0].tags
        );
        assert!(harness.in_flight_dirs().is_empty());
        assert!(list_failed_captures(harness.state()).is_empty());
        assert!(harness.log().contains("ERROR structuring fell back"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_reports_a_taskwarrior_that_cannot_be_read_in_its_notification_and_log() {
        let asr = wiremock::MockServer::start().await;
        let llm = wiremock::MockServer::start().await;
        mount_transcript(&asr, "mark the benchmark task done").await;
        mount_one_todo(&llm).await;
        let mut harness = WorkerHarness::new(&asr, &llm);
        harness.use_task_substitute("#!/bin/sh\necho \"simulated export failure\" >&2\nexit 1\n");

        let (notice, result) = harness.run().await;
        // The commit fails too, but the reason the LLM saw no tasks is reported with it.
        assert!(result.is_err());
        assert!(
            notice
                .body
                .contains("could not read your Taskwarrior open tasks"),
            "{}",
            notice.body
        );
        let log = harness.log();
        assert!(
            log.contains("ERROR could not read your Taskwarrior open tasks, projects, tags"),
            "{log}"
        );
        // Taskwarrior's message reaches the notification, but the log keeps only the facts:
        // Taskwarrior and its hooks can print task text.
        assert!(
            notice.body.contains("simulated export failure"),
            "{}",
            notice.body
        );
        assert!(
            log.contains("(taskwarrior command failed (exit code 1))"),
            "{log}"
        );
        assert!(!log.contains("simulated export failure"), "{log}");
        // The capture is kept for `retry`.
        assert_eq!(list_failed_captures(harness.state()).len(), 1);
        assert!(harness.in_flight_dirs().is_empty());
    }

    #[test]
    fn failed_captures_are_counted_without_metadata_or_stray_files() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(count_failed_captures(tmp.path()), 0);
        let meta = FailedCaptureMeta {
            project: None,
            cwd: PathBuf::from("/tmp"),
            stage: "asr".into(),
            created_at: Utc::now(),
            instructions: None,
            meeting_id: None,
            source_annotation: None,
            captured_at: None,
        };
        save_failed_audio_with_meta(tmp.path(), b"RIFFdemo", Some(&meta)).unwrap();
        save_failed_transcript(tmp.path(), "saved thought").unwrap();
        fs::write(failed_dir(tmp.path()).join("notes.md"), "stray").unwrap();
        assert_eq!(count_failed_captures(tmp.path()), 2);
        assert_eq!(
            count_failed_captures(tmp.path()),
            list_failed_captures(tmp.path()).len()
        );
    }
}
