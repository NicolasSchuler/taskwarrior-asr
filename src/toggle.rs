//! The global-hotkey flow (`taskvoice toggle`) and its detached capture worker
//! (`taskvoice _capture-worker`).
//!
//! The first press spawns a worker in its own session; the worker records until it receives
//! SIGTERM (the next press), SIGINT, the length cap or a lost microphone, then transcribes,
//! structures and commits without Review (every hotkey capture is unreviewed). It reports through
//! desktop notifications and [`crate::worker_log`] only: its stdio is `/dev/null`.
//!
//! `launcher` handles a press (stop the running worker or start one); `worker` is the background
//! process (stop signals, `capture.lock`, the microphone); `pipeline` is what it does with a
//! recording: transcribe, structure, then commit or keep the capture for `taskvoice inbox`.
//! This file holds what both sides read: the PID record and the lock and PID file paths.
//!
//! Files in the state directory owned here:
//! - `capture.lock`: `flock`ed by the recording worker for as long as it records. A worker is
//!   running if and only if this lock is held; a press never signals a PID while it is free, so
//!   a PID the OS reused after a worker died is not signalled.
//! - `capture.pid`: the worker's [`CapturePidRecord`], written by the lock holder right after it
//!   takes the lock and removed by it (while still holding the lock) when recording ends.
//! - `toggle.lock`: serializes concurrent presses, and holds when a `--stop` last found nothing
//!   to stop (so a `--start` it overtook starts nothing).
//!
//! This module does not decide what is committed: that goes through
//! [`crate::capture_commit::commit_capture`] like every other flow.

mod launcher;
mod pipeline;
#[cfg(test)]
mod tests;
mod worker;

pub use launcher::{ToggleIntent, ToggleRequest, run_toggle};
pub use worker::{WorkerRun, run_capture_worker};

use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::process::{is_valid_signal_pid, process_is_alive};
use crate::state::{
    Durability, FileAccess, ensure_private_dir, try_acquire_exclusive_lock, write_file_atomic_with,
};

/// Environment variable that carries the per-invocation `--instructions` / `--focus` text from
/// `toggle` to the background worker. Not a command-line argument: those are visible to every
/// user in the process list.
pub const WORKER_INSTRUCTIONS_ENV: &str = "TASKVOICE_WORKER_INSTRUCTIONS";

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

pub fn default_pid_file(state_dir: &Path) -> PathBuf {
    state_dir.join("capture.pid")
}

pub fn default_lock_file(state_dir: &Path) -> PathBuf {
    state_dir.join("capture.lock")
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
    // It names a running worker, which a power cut ends anyway: no full disk flush on the way
    // to the microphone.
    write_file_atomic_with(
        pid_file,
        body.as_bytes(),
        FileAccess::Private,
        Durability::Crash,
    )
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

/// Read an active worker's PID record directly from `capture.lock` when present.
fn inspect_lock_payload(
    lock_file: &Path,
    is_alive: impl Fn(u32) -> bool,
) -> Option<CapturePidRecord> {
    let raw = fs::read_to_string(lock_file).ok()?;
    let rec = serde_json::from_str::<CapturePidRecord>(raw.trim()).ok()?;
    (is_valid_signal_pid(rec.pid) && is_alive(rec.pid)).then_some(rec)
}

/// Returns true iff an active capture worker currently holds `capture.lock`.
pub fn is_capture_lock_held(lock_file: &Path) -> bool {
    if !lock_file.exists() {
        return false;
    }
    matches!(try_acquire_exclusive_lock(lock_file), Ok(None))
}

/// A hotkey recording in progress, as `status` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordingNow {
    /// The capture's project, once the worker has resolved it.
    pub project: Option<String>,
    /// When the worker started.
    pub since: DateTime<Utc>,
    /// The microphone is open (it can take a moment after the start).
    pub mic_open: bool,
}

impl RecordingNow {
    /// The `recording` object of `status --json`: `{"active": false}` when nothing records.
    pub(crate) fn json(now: Option<&Self>) -> serde_json::Value {
        match now {
            None => serde_json::json!({ "active": false }),
            Some(rec) => serde_json::json!({
                "active": true,
                "project": rec.project,
                "since": rec.since.to_rfc3339(),
                "mic_open": rec.mic_open,
            }),
        }
    }
}

/// The hotkey recording in progress: the record a live worker published in `capture.lock`
/// (written as it takes the lock, cleared as soon as its recording stops). Read only, and it
/// never tries the lock itself, so polling `status` cannot make a starting worker believe
/// another one is recording.
pub(crate) fn current_recording(state_dir: &Path) -> Option<RecordingNow> {
    let rec = inspect_lock_payload(&default_lock_file(state_dir), process_is_alive)?;
    Some(RecordingNow {
        project: rec.project,
        since: rec.started_at,
        mic_open: rec.mic_open,
    })
}

/// The global flags `toggle` passes on to the capture it starts.
#[derive(Debug, Clone, Copy, Default)]
pub struct WorkerCapture<'a> {
    /// `-i/--instructions` for this capture.
    pub instructions: Option<&'a str>,
    /// `--allow-fallback`: commit the raw words as one task when the LLM cannot structure them,
    /// instead of keeping the capture for `taskvoice inbox`.
    pub allow_fallback: bool,
    /// What is saved without a Review and what waits in the inbox.
    pub mode: HotkeyMode,
}

/// What becomes of a hotkey capture, which nobody reviews before it is saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HotkeyMode {
    /// Save new tasks and findings. Changes to existing tasks, and what cannot be saved, wait in
    /// the inbox: a misheard "done" must not close a task.
    #[default]
    SaveNew,
    /// Queue everything in the inbox (`--inbox`, or `behavior.hotkey_inbox`).
    QueueAll,
    /// Save everything, changes to existing tasks included (`--no-inbox`).
    SaveAll,
}

impl HotkeyMode {
    /// The mode of a press with `--inbox` or `--no-inbox`, else the one `behavior.hotkey_inbox`
    /// sets.
    pub fn of(inbox: bool, no_inbox: bool, hotkey_inbox: bool) -> Self {
        match (inbox, no_inbox) {
            (true, _) => Self::QueueAll,
            (false, true) => Self::SaveAll,
            (false, false) if hotkey_inbox => Self::QueueAll,
            (false, false) => Self::SaveNew,
        }
    }

    /// The flag that asks a worker for this mode.
    fn worker_flag(self) -> Option<&'static str> {
        match self {
            Self::SaveNew => None,
            Self::QueueAll => Some("--inbox"),
            Self::SaveAll => Some("--no-inbox"),
        }
    }
}
