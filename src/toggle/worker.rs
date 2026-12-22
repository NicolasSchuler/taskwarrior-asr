//! The background capture worker: owns `capture.lock`, records until stopped, then hands the
//! recording to [`super::pipeline`].

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use chrono::{Local, Utc};
use tokio::sync::mpsc;

use super::pipeline::{WorkerJob, WorkerProviders, process_worker_capture};
use super::{
    CapturePidRecord, WorkerCapture, default_lock_file, default_pid_file,
    remove_pid_file_if_matches, write_pid_file,
};
use crate::application::capture_origin;
use crate::audio::endpoint::{SilenceState, SilenceStop};
use crate::audio::{AudioCapture, AudioCaptureResult, AudioLevel, RawCapturedAudio};
use crate::capture_commit::CaptureOrigin;
use crate::config::Config;
use crate::context::{ResolvedContext, merge_instructions, resolve_context};
use crate::notify::{Event, EventKind, emit_event, send_notification};
use crate::perf::RunMetrics;
use crate::providers::{Providers, WarmUp};
use crate::state::{LockGuard, try_acquire_exclusive_lock};
use crate::taskwarrior::TaskwarriorClient;
use crate::worker_log::WorkerLog;

/// A worker's right to record: `capture.lock` held and its PID published, so a `toggle` press
/// can stop it. Dropping it removes the PID file (while it is still this worker's) and then
/// releases the lock, so a successor's PID file is never removed.
pub(crate) struct CaptureSlot {
    pub(super) lock_path: PathBuf,
    pub(super) pid_path: PathBuf,
    pub(super) pid: u32,
    pub(super) released: bool,
    pub(super) lock: LockGuard,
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

/// What `_capture-worker` was started with: where it records and the flags `toggle` forwarded.
#[derive(Debug, Clone, Copy)]
pub struct WorkerRun<'a> {
    pub cfg: &'a Config,
    pub state_dir: &'a Path,
    /// The directory the capture was started from.
    pub cwd: &'a Path,
    /// `--project` as `toggle` resolved it; `None` resolves the repository's project again.
    pub explicit_project: Option<&'a str>,
    pub capture: WorkerCapture<'a>,
    /// Where to publish the PID (`--pid-file`); `capture.pid` in the state directory otherwise.
    pub pid_file: Option<&'a Path>,
    pub notify_enabled: bool,
}

/// Hidden background worker spawned by `taskvoice toggle`. Reports through desktop notifications
/// and the worker log ([`crate::worker_log`]): its own output goes nowhere.
pub async fn run_capture_worker(run: WorkerRun<'_>) -> anyhow::Result<()> {
    let cfg = run.cfg;
    run_capture_worker_with(run, || {
        let max_duration = (cfg.audio.max_duration_secs > 0)
            .then(|| Duration::from_secs(cfg.audio.max_duration_secs));
        AudioCapture::start_with_limit(
            cfg.audio.device.as_deref(),
            cfg.audio.sample_rate,
            max_duration,
        )
    })
    .await
}

/// Title of the notification for a capture that failed before transcription.
const CAPTURE_ERROR: &str = "taskvoice · capture error";

/// Keep the device boundary after signal registration and PID publication.
///
/// Steps: open the redacting log, register stop signals, claim `capture.lock`, open the
/// microphone, resolve the repository context while recording, record until stopped, release the
/// slot, encode, and hand the recording to [`process_worker_capture`].
pub(super) async fn run_capture_worker_with(
    run: WorkerRun<'_>,
    open_microphone: impl FnOnce() -> Result<
        (AudioCapture, mpsc::UnboundedReceiver<AudioLevel>),
        crate::audio::AudioError,
    >,
) -> anyhow::Result<()> {
    let WorkerRun {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        capture: capture_flags,
        pid_file,
        notify_enabled,
    } = run;
    let mut metrics = RunMetrics::new("toggle");
    metrics.asr_model = Some(crate::asr::AsrClient::model_label(&cfg.asr));
    metrics.llm_model = Some(cfg.llm.model.clone());
    let mut log = open_worker_log(&run);

    let pid_path = pid_file
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_pid_file(state_dir));
    let lock_path = default_lock_file(state_dir);

    // Signal handlers go in before the PID is published, so a fast second hotkey press stops the
    // recording instead of killing the worker. A signal that arrives while the microphone is
    // still opening is kept and ends the recording at once. Without them a press would kill the
    // worker and lose the recording, so the worker stops before it records anything.
    #[cfg(unix)]
    let mut signals = register_stop_signals().map_err(|err| {
        let err = anyhow::Error::new(err).context(
            "could not handle the stop signal, so a second hotkey press would lose the recording; not recording",
        );
        let text = format!("{err:#}");
        give_up(&mut log, &run, CAPTURE_ERROR, &text, &text);
        err
    })?;

    // `capture.lock` is taken and the PID published before opening the microphone, which can
    // take seconds (e.g. a Bluetooth profile switch).
    let mut record = CapturePidRecord {
        pid: std::process::id(),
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
            let text = format!("{err:#}");
            give_up(&mut log, &run, CAPTURE_ERROR, &text, &text);
            return Err(err);
        }
    };
    log.info(&format!("PID published in {}", pid_path.display()));

    let mic_t0 = Instant::now();
    let (capture, levels) = open_microphone().map_err(|err| {
        let body = err.to_string();
        let logged = format!("microphone error: {body}");
        give_up(&mut log, &run, "taskvoice · mic error", &logged, &body);
        anyhow::Error::from(err)
    })?;
    // The worker has no meter: it reads the levels only to stop after silence, and otherwise
    // drops the receiver before they queue up.
    let silence =
        SilenceStop::from_setting(cfg.audio.stop_after_silence_secs).map(|stop| (stop, levels));
    let device_name = capture.device_name.clone();
    metrics.ms.mic_open = Some(mic_t0.elapsed().as_millis() as u64);
    // Connections to both servers open while the user speaks; a client that cannot be built is
    // reported after the recording, which is kept for `taskvoice retry`.
    let providers = Providers::new(cfg).ok();
    let warming = providers
        .as_ref()
        .map(|providers| providers.warm_up(WarmUp::Both));
    log.info(&format!(
        "microphone open: {device_name} ({} ms)",
        mic_t0.elapsed().as_millis()
    ));

    let (ctx, origin) = resolve_while_recording(&run, &mut log, &mut metrics);
    record.project = ctx.project.clone();
    record.cwd = origin.cwd.clone();
    record.mic_open = true;
    if let Err(err) = slot.update(&record) {
        // The PID itself is already published, so the worker can still be stopped.
        log.error(&format!("{err:#}; `toggle` may report the start late"));
    }
    let event = |kind| Event::new(kind, "hotkey", ctx.project.as_deref());
    emit_event(&cfg.behavior.on_event, &event(EventKind::RecordingStarted));

    // Record until a stop signal, the length cap, or a lost microphone stream.
    let stop_reason = wait_for_stop_or_limit(&capture, &mut signals, silence).await;
    log.info(&format!("recording stopped ({stop_reason})"));
    emit_event(&cfg.behavior.on_event, &event(EventKind::RecordingStopped));

    let raw_audio = capture.stop_raw().map_err(|err| {
        let body = err.to_string();
        let logged = format!("capture error: {body}");
        give_up(&mut log, &run, CAPTURE_ERROR, &logged, &body);
        anyhow::Error::from(err)
    })?;

    // The PID file is removed while `capture.lock` is still held, then the lock is released, so
    // this exiting worker cannot unlink a successor's PID file.
    if let Err(err) = slot.release() {
        log.error(&format!(
            "could not clear the capture record in {} ({err}); the next `toggle` clears it",
            lock_path.display()
        ));
    }

    let enc_t0 = Instant::now();
    let audio = encode_recording(raw_audio).await.map_err(|err| {
        let logged = format!("could not encode the recording: {err:#}");
        give_up(&mut log, &run, CAPTURE_ERROR, &logged, &err.to_string());
        err
    })?;
    metrics.ms.encode = Some(enc_t0.elapsed().as_millis() as u64);

    let tw = TaskwarriorClient::default();
    let job = WorkerJob {
        cfg,
        state_dir,
        ctx: &ctx,
        origin: &origin,
        tw: &tw,
        device_name: &device_name,
        allow_fallback: capture_flags.allow_fallback,
        inbox: capture_flags.inbox,
    };
    let clients = WorkerProviders { providers, warming };
    let (notice, result) = process_worker_capture(job, clients, audio, metrics, &mut log).await;
    send_notification(notify_enabled, &notice.title, &notice.body);
    result
}

/// The worker log with the keys and this capture's instructions registered for redaction, and
/// its start line written. The start line names the directory and project, never the
/// instructions.
fn open_worker_log(run: &WorkerRun<'_>) -> WorkerLog {
    let explicit_instructions = run.capture.instructions;
    let mut log = WorkerLog::new(run.state_dir);
    for secret in [run.cfg.asr.resolve_api_key(), run.cfg.llm.resolve_api_key()]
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
        run.cwd.display(),
        run.explicit_project.unwrap_or("from repository"),
        if explicit_instructions.is_some_and(|s| !s.trim().is_empty()) {
            "given"
        } else {
            "none"
        }
    ));
    log
}

/// Log a failure that ends the worker before transcription, say so in a notification and tell
/// the event command.
fn give_up(log: &mut WorkerLog, run: &WorkerRun<'_>, title: &str, logged: &str, body: &str) {
    log.error(logged);
    send_notification(run.notify_enabled, title, body);
    let event = Event::new(EventKind::Failed, "hotkey", run.explicit_project);
    emit_event(&run.cfg.behavior.on_event, &event);
}

/// Resolve the repository context while already recording: project, merged instructions (all
/// registered for redaction first) and the capture's origin.
fn resolve_while_recording(
    run: &WorkerRun<'_>,
    log: &mut WorkerLog,
    metrics: &mut RunMetrics,
) -> (ResolvedContext, CaptureOrigin) {
    let explicit_instructions = run.capture.instructions;
    let ctx_t0 = Instant::now();
    if let Some(text) = &run.cfg.llm.instructions {
        log.redact(text);
    }
    if let Some(text) = explicit_instructions {
        log.redact(text);
    }
    let mut ctx = resolve_context(
        run.cfg,
        run.cwd,
        run.state_dir,
        run.explicit_project,
        true,
        true,
    );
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
        run.cwd,
        explicit_instructions,
        Local::now().fixed_offset(),
    );
    (ctx, origin)
}

/// Encode the recording to WAV off the async runtime.
async fn encode_recording(raw_audio: RawCapturedAudio) -> anyhow::Result<AudioCaptureResult> {
    tokio::task::spawn_blocking(move || raw_audio.into_wav_result())
        .await
        .map_err(anyhow::Error::from)
        .and_then(|res| res.map_err(anyhow::Error::from))
}

/// Why the recording must end without a stop signal: the length cap or a lost microphone.
pub(super) fn capture_end_reason(capture: &AudioCapture) -> Option<&'static str> {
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
pub(super) struct StopSignals {
    terminate: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
}

#[cfg(all(unix, test))]
thread_local! {
    /// Makes [`register_stop_signals`] fail on this thread, as it would without file descriptors.
    pub(super) static FAIL_SIGNAL_REGISTRATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(unix)]
pub(super) fn register_stop_signals() -> std::io::Result<StopSignals> {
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
pub(super) async fn wait_for_stop_or_limit(
    capture: &AudioCapture,
    signals: &mut StopSignals,
    mut silence: Option<(SilenceStop, mpsc::UnboundedReceiver<AudioLevel>)>,
) -> &'static str {
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    loop {
        if let Some(reason) = capture_end_reason(capture) {
            return reason;
        }
        if let Some((stop, levels)) = &mut silence {
            while let Ok(level) = levels.try_recv() {
                if stop.observe(&level) == SilenceState::Stop {
                    return "quiet after speech";
                }
            }
        }
        tokio::select! {
            _ = signals.terminate.recv() => return "stop signal",
            _ = signals.interrupt.recv() => return "interrupt signal",
            _ = tick.tick() => {}
        }
    }
}
