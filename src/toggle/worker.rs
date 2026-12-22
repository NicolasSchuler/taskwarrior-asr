//! The background capture worker: owns `capture.lock`, records until stopped, then hands the
//! recording to the pipeline.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use chrono::{Local, Utc};

use super::{
    CapturePidRecord, WorkerCapture, default_lock_file, default_pid_file,
    remove_pid_file_if_matches, write_pid_file,
};
use crate::application::capture::{NOTHING_HEARD_TITLE, nothing_heard_message};
use crate::application::workspace::spawn_workspace_prefetch_at;
use crate::application::{capture_clock, capture_origin};
use crate::audio::speech::heard_nothing;
use crate::audio::{AudioCapture, AudioCaptureResult};
use crate::capture_commit::{
    CaptureOrigin, CaptureReview, KeptWords, ModelUnavailable, OriginalAfterFailure, commit_capture,
};
use crate::config::Config;
use crate::context::{
    ResolvedContext, merge_instructions, resolve_context, sync_markdown_if_configured,
};
use crate::domain::CommitOptions;
use crate::in_flight::InFlightCapture;
use crate::llm::{LlmError, StructureOutcome};
use crate::notify::{send_notification, summarize_commit_failure, summarize_committed_items};
use crate::perf::{RunMetrics, record_perf};
use crate::providers::{Providers, WarmUp};
use crate::recovery::store::save_failed_transcript_with_meta;
use crate::state::{LockGuard, try_acquire_exclusive_lock};
use crate::taskwarrior::TaskwarriorClient;
use crate::worker_log::{WorkerLog, error_fact};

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
pub(super) async fn run_capture_worker_with(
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
    let mut metrics = RunMetrics::new("toggle");
    metrics.asr_model = Some(crate::asr::AsrClient::model_label(&cfg.asr));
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
    let stop_reason = wait_for_stop_or_limit(&capture, &mut signals).await;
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
        WorkerProviders { providers, warming },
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
pub(super) fn with_warnings(body: String, warnings: &[String]) -> String {
    if warnings.is_empty() {
        body
    } else {
        format!("{body} · ⚠ {}", warnings.join("; "))
    }
}

/// The clients built when the recording started, if they could be, and their connection
/// warm-up, which ends once the transcription is done.
pub(crate) struct WorkerProviders {
    pub(crate) providers: Option<Providers>,
    pub(crate) warming: Option<crate::providers::Warming>,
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
    clients: WorkerProviders,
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
    let WorkerProviders { providers, warming } = clients;
    let built = providers.map_or_else(|| Providers::new(cfg), Ok);
    let Providers { asr, llm, .. } = match built {
        Ok(providers) => providers,
        Err(err) => {
            let note = preserve_for_retry(in_flight, "asr", no_safety_copy.as_deref());
            log.error(&format!("could not set up the HTTP client: {err} — {note}"));
            return (
                WorkerNotice::new("taskvoice · ASR error", format!("{err} — {note}")),
                Err(anyhow::Error::from(err).context(note)),
            );
        }
    };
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
    drop(warming);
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
pub(super) struct UnstructuredCapture<'a> {
    cfg: &'a Config,
    state_dir: &'a Path,
    origin: &'a CaptureOrigin,
    transcript: &'a str,
    metrics: RunMetrics,
}

/// Where a kept capture is, for the log and the notification.
pub(super) fn kept_at(failure: &ModelUnavailable) -> String {
    failure
        .saved_path()
        .map(|path| path.display().to_string())
        .unwrap_or_default()
}

/// Decision D3 for the hotkey: keep the words for `taskvoice retry` (the in-flight copy at stage
/// `llm`, or the transcript when there is no copy), log it, record perf and say so in the
/// notification. Ends with [`ModelUnavailable`], so the worker exits non-zero.
pub(super) fn keep_unstructured_for_retry(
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
pub(super) fn preserve_for_retry(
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
) -> &'static str {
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
