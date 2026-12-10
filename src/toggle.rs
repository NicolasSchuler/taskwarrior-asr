use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::asr::{AsrClient, build_http_client};
use crate::audio::AudioCapture;
use crate::config::{Config, ensure_private_dir, write_private_file_atomic};
use crate::context::{resolve_context, sync_markdown_if_configured};
use crate::llm::{LlmClient, StructureOutcome, WorkspaceSnapshot};
use crate::notify::{send_notification, summarize_committed_items};
use crate::perf::{RunMetrics, record_perf};
use crate::taskwarrior::{CommitOptions, StructuredItem, TaskwarriorClient, TaskwarriorError};

const MIN_SPEECH_DURATION_MS: u64 = 250;
const MIN_SPEECH_PEAK_RMS: f32 = 0.0015;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CapturePidRecord {
    pub pid: u32,
    pub started_at: DateTime<Utc>,
    pub project: Option<String>,
    pub cwd: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PidState {
    Idle,
    Running(CapturePidRecord),
    Stale(CapturePidRecord),
}

#[derive(Debug, Clone, Serialize)]
pub struct ToggleOutcome {
    pub action: String,
    pub pid: u32,
    pub recovered_stale_pid: Option<u32>,
    pub project: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailedCapture {
    AudioWav(PathBuf),
    Transcript(PathBuf),
    /// Remaining uncommitted structured items preserved after a `PartialBatch` commit failure.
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailedItemsPayload {
    pub items: Vec<StructuredItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FailedCaptureMeta {
    pub project: Option<String>,
    pub cwd: PathBuf,
    pub stage: String,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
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
    let dir = failed_dir(state_dir);
    ensure_private_dir(&dir)?;
    let stamp = Utc::now().format("%Y%m%d-%H%M%S-%3f");
    let suffix = &Uuid::new_v4().simple().to_string()[..6];
    let path = dir.join(format!("{stamp}-{suffix}.wav"));
    write_private_file_atomic(&path, wav_bytes, true)?;
    if let Some(m) = meta {
        let meta_bytes = serde_json::to_vec_pretty(m).unwrap_or_default();
        let _ = write_private_file_atomic(&meta_path_for(&path), &meta_bytes, true);
    }
    Ok(path)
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
    let dir = failed_dir(state_dir);
    ensure_private_dir(&dir)?;
    let stamp = Utc::now().format("%Y%m%d-%H%M%S-%3f");
    let suffix = &Uuid::new_v4().simple().to_string()[..6];
    let path = dir.join(format!("{stamp}-{suffix}.txt"));
    write_private_file_atomic(&path, transcript.as_bytes(), true)?;
    if let Some(m) = meta {
        let meta_bytes = serde_json::to_vec_pretty(m).unwrap_or_default();
        let _ = write_private_file_atomic(&meta_path_for(&path), &meta_bytes, true);
    }
    Ok(path)
}

/// Persist remaining uncommitted structured items (mode `0600`) after a partial batch failure
/// so `taskvoice retry` commits ONLY the outstanding items without duplicating succeeded work.
pub fn save_failed_items_with_meta(
    state_dir: &Path,
    items: &[StructuredItem],
    meta: Option<&FailedCaptureMeta>,
) -> std::io::Result<PathBuf> {
    let dir = failed_dir(state_dir);
    ensure_private_dir(&dir)?;
    let stamp = Utc::now().format("%Y%m%d-%H%M%S-%3f");
    let suffix = &Uuid::new_v4().simple().to_string()[..6];
    let path = dir.join(format!("{stamp}-{suffix}.items.json"));
    let payload = FailedItemsPayload {
        items: items.to_vec(),
    };
    let body = serde_json::to_vec_pretty(&payload).unwrap_or_default();
    write_private_file_atomic(&path, &body, true)?;
    if let Some(m) = meta {
        let meta_bytes = serde_json::to_vec_pretty(m).unwrap_or_default();
        let _ = write_private_file_atomic(&meta_path_for(&path), &meta_bytes, true);
    }
    Ok(path)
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
            if !p.is_file() {
                return false;
            }
            let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                return false;
            };
            if name.ends_with(".meta.json") {
                return false;
            }
            name.ends_with(".wav") || name.ends_with(".txt") || name.ends_with(".items.json")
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

/// Locate the newest failed capture (`.wav` or `.txt`) for `taskvoice retry`.
pub fn find_latest_failed_capture(state_dir: &Path) -> Option<FailedCapture> {
    list_failed_captures(state_dir).into_iter().next()
}

/// Inspect a PID file using an injectable liveness predicate (for deterministic tests).
pub fn inspect_pid_file(pid_file: &Path, is_alive: impl Fn(u32) -> bool) -> PidState {
    let Ok(raw) = fs::read_to_string(pid_file) else {
        return PidState::Idle;
    };
    let Ok(rec) = serde_json::from_str::<CapturePidRecord>(raw.trim()) else {
        // Corrupt PID file: treat as stale so we recover cleanly.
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
    let body = serde_json::to_string_pretty(rec).unwrap_or_default();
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

struct LockGuard {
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
fn try_acquire_exclusive_lock(path: &Path) -> std::io::Result<Option<LockGuard>> {
    use std::os::unix::io::AsRawFd;
    let file = open_lock_file(path)?;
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
fn try_acquire_exclusive_lock(path: &Path) -> std::io::Result<Option<LockGuard>> {
    open_lock_file(path).map(|file| Some(LockGuard { file }))
}

#[cfg(unix)]
fn acquire_blocking_lock(path: &Path) -> std::io::Result<LockGuard> {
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
fn acquire_blocking_lock(path: &Path) -> std::io::Result<LockGuard> {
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

/// Execute `taskvoice toggle`: serialize concurrent hotkey presses, verify worker ownership via
/// `capture.lock` (eliminating PID-reuse risks), and either stop or spawn `_capture-worker`.
pub fn run_toggle(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    explicit_project: Option<&str>,
    config_path: Option<&Path>,
    notify_enabled: bool,
) -> anyhow::Result<ToggleOutcome> {
    let _toggle_guard = acquire_blocking_lock(&toggle_mutex_file(state_dir))?;
    let pid_file = default_pid_file(state_dir);
    let lock_file = default_lock_file(state_dir);
    let mut recovered_stale_pid = None;

    // A worker is genuinely active iff it holds `capture.lock`. This prevents killing an
    // unrelated process if the OS reused a dead worker's PID.
    let lock_held = is_capture_lock_held(&lock_file);
    match inspect_pid_file(&pid_file, |pid| lock_held && process_is_alive(pid)) {
        PidState::Running(rec) => {
            send_stop_signal(rec.pid)?;
            send_notification(
                notify_enabled,
                "taskvoice · processing",
                "Stopped recording — transcribing and saving to Taskwarrior…",
            );
            return Ok(ToggleOutcome {
                action: "stopped".to_string(),
                pid: rec.pid,
                recovered_stale_pid: None,
                project: rec.project,
            });
        }
        PidState::Stale(stale) => {
            recovered_stale_pid = Some(stale.pid);
            let _ = fs::remove_file(&pid_file);
        }
        PidState::Idle => {
            if lock_held {
                // Worker holds the lock and is in the middle of writing its PID file.
                for _ in 0..25 {
                    std::thread::sleep(Duration::from_millis(10));
                    if let PidState::Running(rec) = inspect_pid_file(&pid_file, process_is_alive) {
                        send_stop_signal(rec.pid)?;
                        send_notification(
                            notify_enabled,
                            "taskvoice · processing",
                            "Stopped recording — transcribing and saving to Taskwarrior…",
                        );
                        return Ok(ToggleOutcome {
                            action: "stopped".to_string(),
                            pid: rec.pid,
                            recovered_stale_pid: None,
                            project: rec.project,
                        });
                    }
                }
            }
        }
    }

    let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, true, true);
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    if let Some(cfg_p) = config_path {
        cmd.arg("--config").arg(cfg_p);
    }
    if let Some(proj) = &ctx.project {
        cmd.arg("--project").arg(proj);
    } else if !cfg.behavior.auto_detect_repo {
        cmd.arg("--no-project");
    }
    if !notify_enabled {
        cmd.arg("--no-notify");
    }
    cmd.arg("_capture-worker")
        .arg("--cwd")
        .arg(cwd)
        .arg("--pid-file")
        .arg(&pid_file)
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

    let mut child = cmd.spawn()?;
    let child_pid = child.id();

    // Wait briefly until the worker confirms readiness (writes PID file after opening mic)
    // or exits early on startup/mic error.
    let wait_deadline = Instant::now() + Duration::from_millis(1200);
    let mut worker_ready = false;
    while Instant::now() < wait_deadline {
        if let PidState::Running(rec) = inspect_pid_file(&pid_file, process_is_alive)
            && rec.pid == child_pid
        {
            worker_ready = true;
            break;
        }
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                anyhow::bail!("background capture worker exited immediately ({status})");
            }
            anyhow::bail!("another background capture worker is already running");
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    if !worker_ready {
        if let Some(status) = child.try_wait()? {
            anyhow::bail!("background capture worker exited during startup ({status})");
        }
        if !is_capture_lock_held(&lock_file) {
            anyhow::bail!("background capture worker did not become ready within 1.2s");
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

struct PidGuard {
    path: PathBuf,
    pid: u32,
    active: bool,
}

impl PidGuard {
    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        if self.active {
            remove_pid_file_if_matches(&self.path, self.pid);
        }
    }
}

/// Hidden background worker spawned by `taskvoice toggle`.
pub async fn run_capture_worker(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    explicit_project: Option<&str>,
    pid_file: Option<&Path>,
    notify_enabled: bool,
) -> anyhow::Result<()> {
    let process_start = Instant::now();
    let mut metrics = RunMetrics::new("toggle", process_start);
    metrics.asr_model = Some(cfg.asr.model.clone());
    metrics.llm_model = Some(cfg.llm.model.clone());

    let my_pid = std::process::id();
    let pid_path = pid_file
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_pid_file(state_dir));
    let lock_path = default_lock_file(state_dir);

    // 1. Acquire exclusive `capture.lock` FIRST so concurrent workers never overlap.
    let capture_lock = match try_acquire_exclusive_lock(&lock_path)? {
        Some(file) => Some(file),
        None => return Ok(()),
    };

    // 2. Install Unix signal handlers BEFORE opening the mic so a fast second hotkey press
    //    never terminates the worker before our handler is registered.
    #[cfg(unix)]
    let mut signals = {
        use tokio::signal::unix::{SignalKind, signal};
        (
            signal(SignalKind::terminate()).ok(),
            signal(SignalKind::interrupt()).ok(),
        )
    };

    let mut guard = PidGuard {
        path: pid_path.clone(),
        pid: my_pid,
        active: true,
    };

    // 3. Start mic FIRST (before publishing PID file) so `run_toggle` only reports "started"
    //    once the microphone stream is genuinely live.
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
            guard.disarm();
            send_notification(notify_enabled, "taskvoice · mic error", &err.to_string());
            return Err(err.into());
        }
    };
    // Drop unused level receiver immediately so the audio callback skips channel allocation.
    drop(level_rx);
    metrics.ms.mic_open = Some(mic_t0.elapsed().as_millis() as u64);

    // Publish PID file immediately after mic is live so `run_toggle` sees readiness.
    let _ = write_pid_file(
        &pid_path,
        &CapturePidRecord {
            pid: my_pid,
            started_at: Utc::now(),
            project: explicit_project.map(ToString::to_string),
            cwd: cwd.to_path_buf(),
        },
    );

    // Resolve repository context while already recording.
    let ctx_t0 = Instant::now();
    let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, true, true);
    metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
    metrics.project = ctx.project.clone();

    let effective_cwd = ctx.repo_root.as_deref().unwrap_or(cwd);
    let _ = write_pid_file(
        &pid_path,
        &CapturePidRecord {
            pid: my_pid,
            started_at: Utc::now(),
            project: ctx.project.clone(),
            cwd: effective_cwd.to_path_buf(),
        },
    );

    // 4. Wait until stopped by signal, max-duration cap, or fatal mic stream disconnect.
    #[cfg(unix)]
    wait_for_stop_or_limit(&capture, &mut signals.0, &mut signals.1).await;
    #[cfg(not(unix))]
    wait_for_stop_or_limit(&capture).await;

    let raw_audio = match capture.stop_raw() {
        Ok(res) => res,
        Err(err) => {
            send_notification(
                notify_enabled,
                "taskvoice · capture error",
                &err.to_string(),
            );
            return Err(err.into());
        }
    };

    // Remove PID file WHILE STILL HOLDING `capture.lock`, disarm guard, THEN release lock so a
    // successor worker can never have its PID file unlinked by this exiting worker!
    remove_pid_file_if_matches(&pid_path, my_pid);
    guard.disarm();
    drop(capture_lock);

    let enc_t0 = Instant::now();
    let audio = match tokio::task::spawn_blocking(move || raw_audio.into_wav_result()).await {
        Ok(Ok(res)) => res,
        Ok(Err(err)) => {
            send_notification(
                notify_enabled,
                "taskvoice · capture error",
                &err.to_string(),
            );
            return Err(err.into());
        }
        Err(err) => {
            send_notification(
                notify_enabled,
                "taskvoice · capture error",
                &err.to_string(),
            );
            return Err(err.into());
        }
    };
    metrics.ms.encode = Some(enc_t0.elapsed().as_millis() as u64);
    metrics.ms.first_audio = audio.first_audio_ms;
    metrics.audio_secs = Some(audio.duration.as_secs_f64());

    // Skip ASR when the recording is near-silent or too short to contain speech.
    if audio.duration < Duration::from_millis(MIN_SPEECH_DURATION_MS)
        || audio.peak_rms < MIN_SPEECH_PEAK_RMS
    {
        send_notification(
            notify_enabled,
            "taskvoice · nothing heard",
            "Recording was silent or too short (<0.25s) — skipped.",
        );
        record_perf(
            state_dir,
            cfg.behavior.record_metrics,
            &metrics.into_record("silent"),
        );
        return Ok(());
    }

    let mut extra_warnings = Vec::new();
    if audio.truncated_by_limit {
        extra_warnings.push(format!(
            "hit {}s max recording cap",
            cfg.audio.max_duration_secs
        ));
    }
    if let Some(ref stream_err) = audio.stream_error {
        extra_warnings.push(format!("mic warning: {stream_err}"));
    }

    // Build shared HTTP client and fetch Taskwarrior snapshot concurrently with ASR upload.
    let shared_http = build_http_client(cfg.asr.timeout_secs.max(cfg.llm.timeout_secs))?;
    let asr = AsrClient::with_http_client(cfg.asr.clone(), shared_http.clone());
    let llm = LlmClient::with_http_client(cfg.llm.clone(), shared_http);

    let tw = TaskwarriorClient::default();
    let tw_bg = tw.clone();
    let ctx_bg = ctx.clone();
    let default_due_time = cfg.behavior.default_due_time.clone();
    let snapshot_handle = tokio::task::spawn_blocking(move || {
        let t0 = Instant::now();
        let open_tasks = tw_bg
            .export_tasks(ctx_bg.project.as_deref(), Some("pending"), None)
            .unwrap_or_default();
        let snapshot = WorkspaceSnapshot {
            now: chrono::Local::now(),
            active_project: ctx_bg.project.clone(),
            default_tags: ctx_bg.default_tags.clone(),
            finding_tag: ctx_bg.finding_tag.clone(),
            default_due_time,
            vocabulary: ctx_bg.vocabulary.clone(),
            existing_projects: tw_bg.list_projects(),
            existing_tags: tw_bg.list_tags(),
            open_tasks,
            custom_instructions: ctx_bg.instructions.clone(),
        };
        (
            snapshot,
            t0.elapsed().as_millis() as u64,
            tw_bg.call_count(),
        )
    });

    // Crash-safe spool: persist encoded WAV (0600) to `failed/` BEFORE uploading so sleep, OOM,
    // or unexpected termination during ASR/LLM/commit never loses the recording.
    let pre_asr_meta = FailedCaptureMeta {
        project: ctx.project.clone(),
        cwd: effective_cwd.to_path_buf(),
        stage: "asr".to_string(),
        created_at: Utc::now(),
        instructions: None,
    };
    let spooled_wav =
        save_failed_audio_with_meta(state_dir, &audio.wav_bytes, Some(&pre_asr_meta)).ok();

    let asr_t0 = Instant::now();
    let transcript = match asr
        .transcribe(audio.wav_bytes.clone(), "audio.wav", &ctx.vocabulary)
        .await
    {
        Ok(t) => t,
        Err(err) => {
            let body = match &spooled_wav {
                Some(saved) => format!(
                    "{err} — audio saved to {} (run `taskvoice retry`)",
                    saved.display()
                ),
                None => err.to_string(),
            };
            send_notification(notify_enabled, "taskvoice · ASR error", &body);
            metrics.ms.asr = Some(asr_t0.elapsed().as_millis() as u64);
            record_perf(
                state_dir,
                cfg.behavior.record_metrics,
                &metrics.into_record("asr_error"),
            );
            return Err(err.into());
        }
    };
    metrics.ms.asr = Some(asr_t0.elapsed().as_millis() as u64);

    let (snapshot, snap_ms, snap_calls) = snapshot_handle.await?;
    metrics.ms.snapshot = Some(snap_ms);
    metrics.task_calls += snap_calls;

    let llm_t0 = Instant::now();
    let outcome = llm.structure_with_fallback(&transcript, &snapshot).await;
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
            extra_warnings.push(format!("saved unparsed ({warning})"));
            items
        }
    };

    let commit_opts = CommitOptions {
        default_project: ctx.project.clone(),
        default_tags: ctx.default_tags.clone(),
        default_due_time: cfg.behavior.default_due_time.clone(),
        finding_tag: ctx.finding_tag.clone(),
        raw_transcript: cfg
            .behavior
            .annotate_transcript
            .then_some(transcript.clone()),
        source_annotation: None,
        git_ref: cfg
            .behavior
            .attach_git_context
            .then(|| ctx.git_ref.clone())
            .flatten(),
        extra_tag: cfg.behavior.inbox_tag.clone(),
    };

    tw.reset_call_count();
    let commit_t0 = Instant::now();
    let batch = match tw.commit_batch_with_source(&items, &commit_opts, state_dir, Some("toggle")) {
        Ok(b) => {
            if let Some(ref wav) = spooled_wav {
                remove_failed_capture(wav);
            }
            b
        }
        Err(err) => {
            let meta = FailedCaptureMeta {
                project: ctx.project.clone(),
                cwd: effective_cwd.to_path_buf(),
                stage: "commit".to_string(),
                created_at: Utc::now(),
                instructions: None,
            };
            let saved_res = match &err {
                TaskwarriorError::PartialBatch { remaining, .. } if !remaining.is_empty() => {
                    save_failed_items_with_meta(state_dir, remaining, Some(&meta))
                }
                _ => save_failed_transcript_with_meta(state_dir, &transcript, Some(&meta)),
            };
            if saved_res.is_ok()
                && let Some(ref wav) = spooled_wav
            {
                remove_failed_capture(wav);
            }
            let body = match saved_res {
                Ok(saved) => format!(
                    "{err} — recovery saved to {} (run `taskvoice retry`)",
                    saved.display()
                ),
                Err(_) => err.to_string(),
            };
            send_notification(notify_enabled, "taskvoice · Taskwarrior error", &body);
            metrics.ms.commit = Some(commit_t0.elapsed().as_millis() as u64);
            metrics.task_calls += tw.call_count();
            record_perf(
                state_dir,
                cfg.behavior.record_metrics,
                &metrics.into_record("commit_error"),
            );
            return Err(err.into());
        }
    };
    metrics.ms.commit = Some(commit_t0.elapsed().as_millis() as u64);
    metrics.task_calls += tw.call_count();
    metrics.items = batch.items.len();

    let total_secs = (metrics.ms.total_machine_ms() as f64) / 1000.0;
    let (base_title, mut body) = summarize_committed_items(&batch.items, ctx.project.as_deref());
    let title = format!("{base_title} · {total_secs:.1}s");
    if !extra_warnings.is_empty() {
        body.push_str(&format!(" · ⚠ {}", extra_warnings.join("; ")));
    }
    send_notification(notify_enabled, &title, &body);

    let sync_t0 = Instant::now();
    let _ = sync_markdown_if_configured(&ctx, &tw);
    metrics.ms.sync_md = Some(sync_t0.elapsed().as_millis() as u64);

    record_perf(
        state_dir,
        cfg.behavior.record_metrics,
        &metrics.into_record("ok"),
    );

    Ok(())
}

fn is_fatal_stream_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("no longer available")
        || lower.contains("disconnected")
        || lower.contains("unplugged")
        || lower.contains("device not found")
        || lower.contains("invalidated")
}

#[cfg(unix)]
async fn wait_for_stop_or_limit(
    capture: &AudioCapture,
    sigterm: &mut Option<tokio::signal::unix::Signal>,
    sigint: &mut Option<tokio::signal::unix::Signal>,
) {
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    loop {
        if capture.is_limit_hit()
            || capture
                .stream_error()
                .as_deref()
                .is_some_and(is_fatal_stream_error)
        {
            return;
        }
        tokio::select! {
            _ = async {
                if let Some(s) = sigterm.as_mut() {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => return,
            _ = async {
                if let Some(s) = sigint.as_mut() {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => return,
            _ = tick.tick() => {}
        }
    }
}

#[cfg(not(unix))]
async fn wait_for_stop_or_limit(capture: &AudioCapture) {
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    loop {
        if capture.is_limit_hit()
            || capture
                .stream_error()
                .as_deref()
                .is_some_and(is_fatal_stream_error)
        {
            return;
        }
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return,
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
}
