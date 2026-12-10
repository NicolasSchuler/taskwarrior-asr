//! The global-hotkey flow (`taskvoice toggle`) and its detached capture worker
//! (`taskvoice _capture-worker`), plus the `failed/` store that `taskvoice retry` reads.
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
//! - `retry.lock`: serializes `taskvoice retry` runs.
//! - `failed/`: captures that could not be finished, each `<UTC stamp>-<suffix>.{wav,txt,items.json}`
//!   with an optional `<name>.meta.json` sidecar ([`FailedCaptureMeta`]). Written by the
//!   interactive, hotkey and meeting flows; consumed only by `retry`.
//!
//! This module does not decide what is committed: that goes through
//! [`crate::capture_commit::commit_capture`] like every other flow.

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::asr::{AsrClient, build_http_client};
use crate::audio::{AudioCapture, AudioCaptureResult};
use crate::capture_commit::{CaptureOrigin, CaptureReview, commit_capture};
use crate::config::{Config, ensure_private_dir, write_private_file_atomic};
use crate::context::{
    ResolvedContext, merge_instructions, resolve_context, sync_markdown_if_configured,
};
use crate::in_flight::InFlightCapture;
use crate::llm::{LlmClient, StructureOutcome};
use crate::notify::{send_notification, summarize_committed_items};
use crate::perf::{RunMetrics, record_perf};
use crate::taskwarrior::{CommitOptions, StructuredItem, TaskwarriorClient};
use crate::worker_log::{WorkerLog, last_logged_error, worker_log_path};
use crate::{
    NOTHING_HEARD_TITLE, capture_origin, heard_nothing, nothing_heard_message,
    spawn_workspace_prefetch,
};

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

/// A capture saved in `failed/` for `taskvoice retry`, by how far processing got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailedCapture {
    /// `.wav`: the recording; retry starts with transcription.
    AudioWav(PathBuf),
    /// `.txt`: the transcript; retry starts with structuring.
    Transcript(PathBuf),
    /// `.items.json` ([`FailedItemsPayload`]): the items a partially committed batch did not
    /// commit; retry goes straight to Review with only those.
    Items(PathBuf),
}

impl FailedCapture {
    pub fn path(&self) -> &Path {
        match self {
            Self::AudioWav(p) | Self::Transcript(p) | Self::Items(p) => p,
        }
    }

    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::AudioWav(_) => "audio",
            Self::Transcript(_) => "transcript",
            Self::Items(_) => "items",
        }
    }
}

/// Contents of a `failed/*.items.json` file (pretty JSON). Unlike the metadata sidecar, a file
/// that does not parse makes `retry` fail with the parse error rather than being skipped.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailedItemsPayload {
    pub items: Vec<StructuredItem>,
}

/// [`FailedCaptureMeta::stage`] of a spoken `taskvoice ask` question whose transcription failed:
/// `retry` asks it again rather than structuring it into tasks.
pub const ASK_ASR_STAGE: &str = "ask_asr";

/// The `<capture>.meta.json` sidecar of a capture in `failed/`, and the `meta.json` of an
/// in-flight capture in `processing/<id>/` (see [`crate::in_flight`]). Pretty JSON.
///
/// `retry` reads it to run in the same project, directory and instructions. A sidecar that is
/// missing or does not parse is ignored (`retry` then uses the current directory and flags), so
/// fields added later must keep `#[serde(default)]`; the optional ones are also omitted when
/// empty so older binaries can read new files.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FailedCaptureMeta {
    /// Project the capture resolved to (`None`: no project); `--project` on `retry` overrides it.
    pub project: Option<String>,
    /// Directory `retry` resolves context in (the repository root when there was one); ignored
    /// when it no longer exists.
    pub cwd: PathBuf,
    /// Where processing stopped, for `retry --list`: `processing` while in flight, then `asr`,
    /// `review`, `commit`, `commit_partial`, [`ASK_ASR_STAGE`], `error` or
    /// [`crate::in_flight::INTERRUPTED_STAGE`]. The capture's file extension decides how `retry`
    /// resumes, except that a recording at [`ASK_ASR_STAGE`] is answered as a question again
    /// instead of being turned into tasks.
    pub stage: String,
    pub created_at: DateTime<Utc>,
    /// Instructions given for this capture only; config and repository instructions are
    /// resolved again on retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// The meeting session the capture came from, so `retry` records committed tasks there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meeting_id: Option<String>,
    /// Annotation the original commit added to every task (e.g. `meeting: <title> (<file>)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_annotation: Option<String>,
}

pub fn default_pid_file(state_dir: &Path) -> PathBuf {
    state_dir.join("capture.pid")
}

pub fn default_lock_file(state_dir: &Path) -> PathBuf {
    state_dir.join("capture.lock")
}

fn toggle_mutex_file(state_dir: &Path) -> PathBuf {
    state_dir.join("toggle.lock")
}

pub fn failed_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("failed")
}

pub fn meta_path_for(capture_path: &Path) -> PathBuf {
    let mut name = capture_path
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    name.push(".meta.json");
    capture_path.with_file_name(name)
}

/// Persist raw WAV audio (mode `0600`) when ASR fails so offline captures are never lost.
pub fn save_failed_audio(state_dir: &Path, wav_bytes: &[u8]) -> std::io::Result<PathBuf> {
    save_failed_audio_with_meta(state_dir, wav_bytes, None)
}

pub fn save_failed_audio_with_meta(
    state_dir: &Path,
    wav_bytes: &[u8],
    meta: Option<&FailedCaptureMeta>,
) -> std::io::Result<PathBuf> {
    save_failed_capture(state_dir, "wav", wav_bytes, meta)
}

/// Persist raw transcript text (mode `0600`) when Taskwarrior or structuring fails.
pub fn save_failed_transcript(state_dir: &Path, transcript: &str) -> std::io::Result<PathBuf> {
    save_failed_transcript_with_meta(state_dir, transcript, None)
}

pub fn save_failed_transcript_with_meta(
    state_dir: &Path,
    transcript: &str,
    meta: Option<&FailedCaptureMeta>,
) -> std::io::Result<PathBuf> {
    save_failed_capture(state_dir, "txt", transcript.as_bytes(), meta)
}

/// Persist remaining uncommitted structured items (mode `0600`) after a partial batch failure
/// so `taskvoice retry` commits only the outstanding items and never repeats committed ones.
pub fn save_failed_items_with_meta(
    state_dir: &Path,
    items: &[StructuredItem],
    meta: Option<&FailedCaptureMeta>,
) -> std::io::Result<PathBuf> {
    let payload = FailedItemsPayload {
        items: items.to_vec(),
    };
    let body = serde_json::to_vec_pretty(&payload)?;
    save_failed_capture(state_dir, "items.json", &body, meta)
}

/// Write `body` as a new capture under `failed/`, preceded by its `.meta.json` sidecar so a
/// capture listed by `list_failed_captures` always carries the project and directory it belongs
/// to. Any failure is returned; a sidecar left without its capture is ignored by the listing.
fn save_failed_capture(
    state_dir: &Path,
    extension: &str,
    body: &[u8],
    meta: Option<&FailedCaptureMeta>,
) -> std::io::Result<PathBuf> {
    let meta_bytes = meta.map(serde_json::to_vec_pretty).transpose()?;
    let path = new_failed_capture_path(state_dir, Utc::now(), extension)?;
    if let Some(meta_bytes) = meta_bytes {
        write_private_file_atomic(&meta_path_for(&path), &meta_bytes, true)?;
    }
    if let Err(err) = write_private_file_atomic(&path, body, true) {
        let _ = fs::remove_file(meta_path_for(&path));
        return Err(err);
    }
    Ok(path)
}

/// A fresh path under `failed/` (created private if missing) for a capture made at `stamp`.
/// Names sort by time, so `list_failed_captures` lists the newest capture first.
pub(crate) fn new_failed_capture_path(
    state_dir: &Path,
    stamp: DateTime<Utc>,
    extension: &str,
) -> std::io::Result<PathBuf> {
    let dir = failed_dir(state_dir);
    ensure_private_dir(&dir)?;
    let stamp = stamp.format("%Y%m%d-%H%M%S-%3f");
    let suffix = &Uuid::new_v4().simple().to_string()[..6];
    Ok(dir.join(format!("{stamp}-{suffix}.{extension}")))
}

pub fn read_failed_items(capture_path: &Path) -> anyhow::Result<Vec<StructuredItem>> {
    let raw = fs::read_to_string(capture_path)?;
    let payload: FailedItemsPayload = serde_json::from_str(&raw)?;
    Ok(payload.items)
}

pub fn read_failed_meta(capture_path: &Path) -> Option<FailedCaptureMeta> {
    let raw = fs::read_to_string(meta_path_for(capture_path)).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn remove_failed_capture(capture_path: &Path) {
    let _ = fs::remove_file(capture_path);
    let _ = fs::remove_file(meta_path_for(capture_path));
}

/// Remove a saved capture and its optional metadata sidecar, reporting an error if the capture
/// file itself cannot be deleted.
pub fn delete_failed_capture(capture_path: &Path) -> std::io::Result<()> {
    fs::remove_file(capture_path)?;
    match fs::remove_file(meta_path_for(capture_path)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Whether a file name in `failed/` is a capture (not a metadata sidecar or a stray file).
fn is_failed_capture_name(name: &str) -> bool {
    !name.ends_with(".meta.json")
        && (name.ends_with(".wav") || name.ends_with(".txt") || name.ends_with(".items.json"))
}

/// How many captures wait in `failed/` for `taskvoice retry`. Cheap enough for `status`: one
/// directory listing, and unlike `retry` it never moves orphaned in-flight captures.
pub fn count_failed_captures(state_dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(failed_dir(state_dir)) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| e.file_name().to_str().is_some_and(is_failed_capture_name))
        .count()
}

/// List all saved failed captures sorted newest-first.
pub fn list_failed_captures(state_dir: &Path) -> Vec<FailedCapture> {
    let dir = failed_dir(state_dir);
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut candidates: Vec<(String, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(is_failed_capture_name)
        })
        .filter_map(|p| {
            let name = p.file_name()?.to_str()?.to_string();
            Some((name, p))
        })
        .collect();

    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates
        .into_iter()
        .filter_map(|(name, path)| {
            if name.ends_with(".wav") {
                Some(FailedCapture::AudioWav(path))
            } else if name.ends_with(".txt") {
                Some(FailedCapture::Transcript(path))
            } else if name.ends_with(".items.json") {
                Some(FailedCapture::Items(path))
            } else {
                None
            }
        })
        .collect()
}

/// The newest capture in `failed/` (`.wav`, `.txt` or `.items.json`) for `taskvoice retry`.
pub fn find_latest_failed_capture(state_dir: &Path) -> Option<FailedCapture> {
    list_failed_captures(state_dir).into_iter().next()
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

fn open_lock_file(path: &Path) -> std::io::Result<File> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// An exclusive `flock` held until dropped. On non-Unix builds no lock is taken.
pub(crate) struct LockGuard {
    file: File,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            // Explicitly unlock before closing so any concurrent fork() in another thread
            // cannot briefly keep the flock held until exec() closes O_CLOEXEC descriptors.
            // SAFETY: file descriptor is valid and owned by this guard.
            unsafe {
                let _ = libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

#[cfg(unix)]
fn try_lock(file: File) -> std::io::Result<Option<LockGuard>> {
    use std::os::unix::io::AsRawFd;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        Ok(Some(LockGuard { file }))
    } else {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) || err.raw_os_error() == Some(libc::EAGAIN)
        {
            Ok(None)
        } else {
            Err(err)
        }
    }
}

#[cfg(not(unix))]
fn try_lock(file: File) -> std::io::Result<Option<LockGuard>> {
    Ok(Some(LockGuard { file }))
}

fn try_acquire_exclusive_lock(path: &Path) -> std::io::Result<Option<LockGuard>> {
    try_lock(open_lock_file(path)?)
}

/// Try to lock an existing lock file without creating it (or its directory). `Ok(None)` means
/// another holder has it; a missing file is an error of kind `NotFound`.
pub(crate) fn try_lock_existing(path: &Path) -> std::io::Result<Option<LockGuard>> {
    try_lock(OpenOptions::new().read(true).write(true).open(path)?)
}

#[cfg(unix)]
pub(crate) fn acquire_blocking_lock(path: &Path) -> std::io::Result<LockGuard> {
    use std::os::unix::io::AsRawFd;
    let file = open_lock_file(path)?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if rc == 0 {
        Ok(LockGuard { file })
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
pub(crate) fn acquire_blocking_lock(path: &Path) -> std::io::Result<LockGuard> {
    open_lock_file(path).map(|file| LockGuard { file })
}

pub struct RetryLockGuard {
    _lock: LockGuard,
}

/// Serialize concurrent `taskvoice retry` invocations so two processes cannot double-commit the same capture.
pub fn acquire_retry_lock(state_dir: &Path) -> std::io::Result<RetryLockGuard> {
    let lock = acquire_blocking_lock(&state_dir.join("retry.lock"))?;
    Ok(RetryLockGuard { _lock: lock })
}

/// Returns true iff an active capture worker currently holds `capture.lock`.
pub fn is_capture_lock_held(lock_file: &Path) -> bool {
    if !lock_file.exists() {
        return false;
    }
    matches!(try_acquire_exclusive_lock(lock_file), Ok(None))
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
    explicit_instructions: Option<&str>,
    config_path: Option<&Path>,
    notify_enabled: bool,
) -> anyhow::Result<ToggleOutcome> {
    let _toggle_guard = acquire_blocking_lock(&toggle_mutex_file(state_dir))?;
    let pid_file = default_pid_file(state_dir);
    let lock_file = default_lock_file(state_dir);
    let mut recovered_stale_pid = None;

    // A worker is active if and only if it holds `capture.lock`; a PID file without the lock is
    // stale even when some process now has that PID.
    let lock_held = is_capture_lock_held(&lock_file);
    let pid_state = inspect_pid_file(&pid_file, |pid| lock_held && process_is_alive(pid));
    if let PidState::Running(rec) = pid_state {
        return stop_worker(rec, notify_enabled);
    }
    if lock_held {
        if let Some(rec) = wait_for_published_pid(&pid_file, &lock_file, PID_PUBLICATION_WAIT) {
            return stop_worker(rec, notify_enabled);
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
    if let PidState::Stale(stale) = pid_state {
        recovered_stale_pid = Some(stale.pid);
        let _ = fs::remove_file(&pid_file);
    }

    let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, true, true);
    let exe = std::env::current_exe()?;
    let mut cmd = capture_worker_command(
        &exe,
        config_path,
        ctx.project.as_deref(),
        cfg.behavior.auto_detect_repo,
        notify_enabled,
        explicit_instructions,
        cwd,
        &pid_file,
    );
    let mut child = cmd.spawn()?;
    let child_pid = child.id();

    // Wait briefly until the worker reports its microphone open, or exits early on a startup or
    // microphone error. A worker that has published its PID but is still opening the microphone
    // counts as started: the next press stops it.
    let wait_deadline = Instant::now() + MIC_READY_WAIT;
    let mut published = false;
    while Instant::now() < wait_deadline {
        if let PidState::Running(rec) = inspect_pid_file(&pid_file, process_is_alive)
            && rec.pid == child_pid
        {
            published = true;
            if rec.mic_open {
                break;
            }
        }
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Err(worker_exited_early_error(state_dir, child_pid, &status));
            }
            anyhow::bail!("another background capture worker is already running");
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    if !published {
        if let Some(status) = child.try_wait()? {
            return Err(worker_exited_early_error(state_dir, child_pid, &status));
        }
        if !is_capture_lock_held(&lock_file) {
            anyhow::bail!(
                "background capture worker did not become ready within {:.1}s; see {}",
                MIC_READY_WAIT.as_secs_f64(),
                worker_log_path(state_dir).display()
            );
        }
    }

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

fn stop_worker(rec: CapturePidRecord, notify_enabled: bool) -> anyhow::Result<ToggleOutcome> {
    send_stop_signal(rec.pid)?;
    send_notification(
        notify_enabled,
        "taskvoice · processing",
        "Stopped recording — transcribing and saving to Taskwarrior…",
    );
    Ok(ToggleOutcome {
        action: "stopped".to_string(),
        pid: rec.pid,
        recovered_stale_pid: None,
        project: rec.project,
    })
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
        if let PidState::Running(rec) = inspect_pid_file(pid_file, process_is_alive) {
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
    instructions: Option<&str>,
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
    match instructions.map(str::trim).filter(|s| !s.is_empty()) {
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
    pid_path: PathBuf,
    pid: u32,
    _lock: LockGuard,
}

impl CaptureSlot {
    /// Rewrite the published record (project resolved, microphone open).
    pub(crate) fn update(&self, rec: &CapturePidRecord) -> std::io::Result<()> {
        write_pid_file(&self.pid_path, rec)
    }
}

impl Drop for CaptureSlot {
    fn drop(&mut self) {
        remove_pid_file_if_matches(&self.pid_path, self.pid);
    }
}

/// Take `capture.lock` and publish `rec` in `pid_path`. `Ok(None)` when another worker holds the
/// lock. A PID that cannot be published is an error and the lock is released: a worker nobody
/// can stop must not start recording.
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
    write_pid_file(pid_path, rec).with_context(|| {
        format!(
            "could not publish the worker PID in {}, so `taskvoice toggle` could not stop the recording",
            pid_path.display()
        )
    })?;
    Ok(Some(CaptureSlot {
        pid_path: pid_path.to_path_buf(),
        pid: rec.pid,
        _lock: lock,
    }))
}

/// Hidden background worker spawned by `taskvoice toggle`. Reports through desktop notifications
/// and the worker log ([`crate::worker_log`]): its own output goes nowhere.
pub async fn run_capture_worker(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    explicit_project: Option<&str>,
    explicit_instructions: Option<&str>,
    pid_file: Option<&Path>,
    notify_enabled: bool,
) -> anyhow::Result<()> {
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
    // still opening is kept and ends the recording at once.
    #[cfg(unix)]
    let mut signals = {
        use tokio::signal::unix::{SignalKind, signal};
        (
            signal(SignalKind::terminate()).ok(),
            signal(SignalKind::interrupt()).ok(),
        )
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

    let max_duration =
        (cfg.audio.max_duration_secs > 0).then(|| Duration::from_secs(cfg.audio.max_duration_secs));
    let mic_t0 = Instant::now();
    let (capture, level_rx) = match AudioCapture::start_with_limit(
        cfg.audio.device.as_deref(),
        cfg.audio.sample_rate,
        max_duration,
    ) {
        Ok(pair) => pair,
        Err(err) => {
            log.error(&format!("microphone error: {err}"));
            send_notification(notify_enabled, "taskvoice · mic error", &err.to_string());
            return Err(err.into());
        }
    };
    // Nothing here shows levels. With the receiver gone each send from the audio callback fails
    // at once instead of queueing levels in the unbounded channel for the whole recording.
    drop(level_rx);
    let device_name = capture.device_name.clone();
    metrics.ms.mic_open = Some(mic_t0.elapsed().as_millis() as u64);
    log.info(&format!(
        "microphone open: {device_name} ({} ms)",
        mic_t0.elapsed().as_millis()
    ));

    // Resolve repository context while already recording.
    let ctx_t0 = Instant::now();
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

    let origin = capture_origin(&ctx, cwd, explicit_instructions);
    record.project = ctx.project.clone();
    record.cwd = origin.cwd.clone();
    record.mic_open = true;
    if let Err(err) = slot.update(&record) {
        // The PID itself is already published, so the worker can still be stopped.
        log.error(&format!(
            "could not update the PID file {} ({err}); `toggle` may report the start late",
            pid_path.display()
        ));
    }

    // Record until a stop signal, the length cap, or a lost microphone stream.
    #[cfg(unix)]
    let stop_reason = wait_for_stop_or_limit(&capture, &mut signals.0, &mut signals.1).await;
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
    drop(slot);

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
    extra_warnings.extend(crate::mic_warning(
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
    let prefetch = spawn_workspace_prefetch(
        tw.clone(),
        ctx.clone(),
        cfg.behavior.default_due_time.clone(),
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
    metrics.ms.snapshot = Some(prefetched.elapsed_ms);
    metrics.task_calls += prefetched.task_calls;
    if let Some(warning) = prefetched.warning {
        log.error(&warning);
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
        } => {
            metrics.llm_fallback = true;
            metrics.prompt_tokens = usage.prompt_tokens;
            metrics.completion_tokens = usage.completion_tokens;
            log.error(&format!("structuring fell back: {warning}"));
            extra_warnings.push(format!("saved unparsed ({warning})"));
            items
        }
    };
    for item in &items {
        log.redact(&item.description);
    }

    // The hotkey worker never shows items for confirmation, so every capture is unreviewed.
    let commit_opts =
        CommitOptions::for_capture(cfg, ctx, CaptureReview::Unreviewed, Some(&transcript));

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
    // The in-flight capture is superseded once the items are committed or what was not committed
    // is saved for `retry`; otherwise it moves to `failed/` so the capture is not lost.
    let superseded = committed
        .as_ref()
        .err()
        .is_none_or(|failure| failure.saved_path().is_some());
    let batch = match committed {
        Ok(b) => b,
        Err(failure) => {
            let note = if superseded {
                if let Some(capture) = in_flight {
                    let _ = capture.remove();
                }
                None
            } else {
                Some(preserve_for_retry(
                    in_flight,
                    "commit",
                    no_safety_copy.as_deref(),
                ))
            };
            let body = match &note {
                Some(note) => format!("{failure} — {note}"),
                None => failure.to_string(),
            };
            log.error(&format!("commit failed: {body}"));
            metrics.ms.commit = Some(commit_t0.elapsed().as_millis() as u64);
            metrics.task_calls += tw.call_count();
            record_perf(
                state_dir,
                cfg.behavior.record_metrics,
                &metrics.into_record("commit_error"),
            );
            let notice = WorkerNotice::new(
                "taskvoice · Taskwarrior error",
                with_warnings(body, &extra_warnings),
            );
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
    if let Some(capture) = in_flight {
        let dir = capture.path().to_path_buf();
        if let Err(err) = capture.remove() {
            let warning = format!(
                "could not delete the processed copy at {} ({err}); `taskvoice retry` may offer it again",
                dir.display()
            );
            log.error(&warning);
            extra_warnings.push(warning);
        }
    }
    metrics.ms.commit = Some(commit_t0.elapsed().as_millis() as u64);
    metrics.task_calls += tw.call_count();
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
        log.error(&format!("markdown brief sync failed: {err}"));
    }
    metrics.ms.sync_md = Some(sync_t0.elapsed().as_millis() as u64);

    record_perf(
        state_dir,
        cfg.behavior.record_metrics,
        &metrics.into_record("ok"),
    );

    (notice, Ok(()))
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

#[cfg(unix)]
async fn wait_for_stop_or_limit(
    capture: &AudioCapture,
    sigterm: &mut Option<tokio::signal::unix::Signal>,
    sigint: &mut Option<tokio::signal::unix::Signal>,
) -> &'static str {
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    loop {
        if let Some(reason) = capture_end_reason(capture) {
            return reason;
        }
        tokio::select! {
            _ = async {
                if let Some(s) = sigterm.as_mut() {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => return "stop signal",
            _ = async {
                if let Some(s) = sigint.as_mut() {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => return "interrupt signal",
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
            Some("  focus on deadlines  "),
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
        let cmd = capture_worker_command(exe, None, None, false, true, Some("  "), cwd, pid);
        assert_eq!(
            args(&cmd),
            [
                "--no-project",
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

        let outcome =
            run_toggle(&Config::default(), state, state, None, None, None, false).unwrap();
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

        let outcome =
            run_toggle(&Config::default(), &state, &state, None, None, None, false).unwrap();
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
        let err = run_toggle(&Config::default(), state, state, None, None, None, false)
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
            let origin = capture_origin(&ctx, tmp.path(), Some(INSTRUCTIONS));
            let mut tw = TaskwarriorClient::default();
            tw.task_bin = tmp.path().join("no-such-task");
            Self {
                tmp,
                cfg,
                ctx,
                origin,
                tw,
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
            fs::write(&taskrc, format!("data.location={}\n", data.display())).unwrap();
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

        let (notice, result) = harness.run().await;
        result.unwrap();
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

    #[tokio::test]
    async fn worker_without_llm_commits_the_raw_transcript_with_the_inbox_tag() {
        if !crate::taskwarrior::task_available_for_tests(
            "worker_without_llm_commits_the_raw_transcript_with_the_inbox_tag",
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

        let (notice, result) = harness.run().await;
        result.unwrap();
        assert!(notice.body.contains("saved unparsed"), "{}", notice.body);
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
            log.contains(
                "ERROR could not read your Taskwarrior open tasks, findings, projects, tags"
            ),
            "{log}"
        );
        assert!(log.contains("simulated export failure"), "{log}");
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
