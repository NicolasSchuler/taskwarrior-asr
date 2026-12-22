//! What the worker does with a recording once it stopped: keep a copy, transcribe, structure,
//! then dispose of the capture (commit it, or keep it for `taskvoice retry`).
//!
//! Every step that ends the capture early returns the notification and the result it ends with
//! ([`Ended`]), after keeping the words for `retry` where it can. Separate from the microphone
//! half, so it runs in tests against mock endpoints and an isolated Taskwarrior.

use std::path::Path;
use std::time::Instant;

use crate::application::capture::{NOTHING_HEARD_TITLE, mic_warning, nothing_heard_message};
use crate::application::capture_clock;
use crate::application::inbox::QueueRequest;
use crate::application::workspace::{PrefetchedWorkspace, spawn_workspace_prefetch_at};
use crate::audio::AudioCaptureResult;
use crate::audio::speech::heard_nothing;
use crate::capture_commit::{
    CaptureCommitFailure, CaptureOrigin, CaptureReview, KeptWords, ModelUnavailable, Original,
    OriginalAfterFailure, OriginalFate, commit_capture, resolve_after_commit,
};
use crate::config::Config;
use crate::context::{ResolvedContext, sync_markdown_if_configured};
use crate::domain::{CommitOptions, StructuredItem};
use crate::history::UndoBatch;
use crate::in_flight::InFlightCapture;
use crate::llm::{LlmClient, LlmError, StructureOutcome};
use crate::notify::{
    Event, EventKind, emit_event, saved_with_warning_note, summarize_commit_failure,
    summarize_committed_items,
};
use crate::perf::{RunMetrics, record_perf};
use crate::providers::{Providers, Warming};
use crate::recovery::inbox::InboxSource;
use crate::recovery::store::{CaptureStage, save_failed_transcript_with_meta};
use crate::taskwarrior::TaskwarriorClient;
use crate::ui::count_noun;
use crate::worker_log::{WorkerLog, error_fact};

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

/// How a capture ended: the notification to send and the worker's result.
pub(crate) type Ended = (WorkerNotice, anyhow::Result<()>);

/// Append the worker's warnings to a notification body.
fn with_warnings(body: String, warnings: &[String]) -> String {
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
    pub(crate) warming: Option<Warming>,
}

/// One hotkey capture after its recording stopped: where it was made and how to commit it.
#[derive(Clone, Copy)]
pub(crate) struct WorkerJob<'a> {
    pub(crate) cfg: &'a Config,
    pub(crate) state_dir: &'a Path,
    pub(crate) ctx: &'a ResolvedContext,
    pub(crate) origin: &'a CaptureOrigin,
    pub(crate) tw: &'a TaskwarriorClient,
    /// The input device, named in the log and the "nothing heard" notification.
    pub(crate) device_name: &'a str,
    /// `--allow-fallback`: commit the raw words as one task when the LLM cannot structure them.
    pub(crate) allow_fallback: bool,
    /// Queue the capture in the inbox for Review instead of committing it (P3).
    pub(crate) inbox: bool,
}

/// Everything the worker does after recording stops: skip a silent recording, keep the
/// recording in the in-flight spool, transcribe, structure, commit, clean up and record perf.
/// Returns the notification to send and the outcome.
pub(crate) async fn process_worker_capture(
    job: WorkerJob<'_>,
    clients: WorkerProviders,
    audio: AudioCaptureResult,
    metrics: RunMetrics,
    log: &mut WorkerLog,
) -> Ended {
    let mut run = Pipeline {
        job,
        metrics,
        log,
        warnings: Vec::new(),
        copy: None,
        no_safety_copy: None,
        written: None,
    };
    let ended = match run.steps(clients, audio).await {
        Ok(ended) | Err(ended) => ended,
    };
    // A silent recording ends without an event: `recording_stopped` already said it ended.
    let event = match (&ended.1, run.written) {
        (Err(_), _) => Some((EventKind::Failed, None)),
        (Ok(()), Some((kind, count))) => Some((kind, Some(count))),
        (Ok(()), None) => None,
    };
    if let Some((kind, count)) = event {
        let event = Event::new(kind, "hotkey", job.ctx.project.as_deref());
        let event = count.map_or(event, |n| event.with_count(n));
        emit_event(&job.cfg.behavior.on_event, &event);
    }
    ended
}

/// The state one capture carries through the steps.
struct Pipeline<'a, 'l> {
    job: WorkerJob<'a>,
    metrics: RunMetrics,
    log: &'l mut WorkerLog,
    /// Shown at the end of the notification. Never task text or the transcript.
    warnings: Vec<String>,
    /// The recording's in-flight copy, until a step retires or keeps it. Dropped unresolved, it
    /// goes to `failed/` (see [`InFlightCapture`]).
    copy: Option<InFlightCapture>,
    /// Why there is no copy, when making one failed.
    no_safety_copy: Option<String>,
    /// What reached Taskwarrior (or the inbox) and how many changes, for the event command.
    written: Option<(EventKind, usize)>,
}

impl Pipeline<'_, '_> {
    /// transcribe -> structure -> dispose, after skipping silence and keeping a copy.
    async fn steps(
        &mut self,
        clients: WorkerProviders,
        audio: AudioCaptureResult,
    ) -> Result<Ended, Ended> {
        self.skip_silence(&audio)?;
        self.keep_recording(&audio);
        let (transcript, llm, workspace) = self.transcribe(clients, audio).await?;
        if self.job.inbox {
            let proposals = self.propose(&llm, &transcript, &workspace).await;
            return Ok(self.queue(proposals, &transcript, &workspace));
        }
        let items = self.structure(&llm, &transcript, &workspace).await?;
        Ok(self.dispose(&items, &transcript))
    }

    fn record_perf(&self, outcome: &str) {
        record_perf(
            self.job.state_dir,
            self.job.cfg.behavior.record_metrics,
            &self.metrics.clone().into_record(outcome),
        );
    }

    /// End a near-silent or too short recording without sending it anywhere.
    fn skip_silence(&mut self, audio: &AudioCaptureResult) -> Result<(), Ended> {
        self.metrics.ms.first_audio = audio.first_audio_ms;
        self.metrics.audio_secs = Some(audio.duration.as_secs_f64());
        let device_name = self.job.device_name;
        if !heard_nothing(audio.duration, audio.peak_rms) {
            self.log.info(&format!(
                "recorded {:.1}s from {device_name}",
                audio.duration.as_secs_f64()
            ));
            return Ok(());
        }
        self.log.info(&format!(
            "nothing heard from {device_name} ({:.2}s, peak level {:.4}); nothing saved",
            audio.duration.as_secs_f64(),
            audio.peak_rms
        ));
        self.record_perf("silent");
        Err((
            WorkerNotice::new(NOTHING_HEARD_TITLE, nothing_heard_message(device_name)),
            Ok(()),
        ))
    }

    /// Note how the recording ended, and keep it in the in-flight spool before anything else
    /// can fail, so that a crash, sleep or kill during ASR, structuring or commit never loses it.
    /// `taskvoice retry` cannot see it while this worker owns it.
    fn keep_recording(&mut self, audio: &AudioCaptureResult) {
        if audio.truncated_by_limit {
            self.warnings.push(format!(
                "hit {}s max recording cap",
                self.job.cfg.audio.max_duration_secs
            ));
        }
        self.warnings.extend(mic_warning(
            audio.stream_error.as_deref(),
            audio.microphone_lost,
            audio.duration,
        ));
        for warning in &self.warnings {
            self.log.error(warning);
        }
        match InFlightCapture::begin_with_audio(
            self.job.state_dir,
            &audio.wav_bytes,
            &self.job.origin.failed_meta(CaptureStage::Processing),
        ) {
            Ok(copy) => {
                self.log
                    .info(&format!("recording kept at {}", copy.path().display()));
                self.copy = Some(copy);
            }
            Err(err) => {
                let warning = format!("the recording has no safety copy ({err})");
                self.log.error(&warning);
                self.warnings.push(warning.clone());
                self.no_safety_copy = Some(warning);
            }
        }
    }

    /// Move the in-flight copy into `failed/` at `stage` and say where it went, for the failure
    /// notification.
    fn keep_for_retry(&mut self, stage: CaptureStage) -> String {
        match self.copy.take() {
            Some(copy) => match copy.move_to_failed(stage) {
                Ok(saved) => format!(
                    "{} saved to {} (run `taskvoice retry`)",
                    saved.kind_label(),
                    saved.path().display()
                ),
                Err(err) => {
                    format!("the capture could NOT be saved for `taskvoice retry`: {err}")
                }
            },
            None => self.no_safety_copy_note().to_string(),
        }
    }

    fn no_safety_copy_note(&self) -> &str {
        self.no_safety_copy
            .as_deref()
            .unwrap_or("the recording has no safety copy")
    }

    /// Transcribe the recording while Taskwarrior is read, and keep the transcript next to the
    /// recording. One HTTP client serves ASR and LLM; the connection warm-up ends once the
    /// transcription is done.
    async fn transcribe(
        &mut self,
        clients: WorkerProviders,
        audio: AudioCaptureResult,
    ) -> Result<(String, LlmClient, PrefetchedWorkspace), Ended> {
        let WorkerJob {
            cfg,
            ctx,
            origin,
            tw,
            ..
        } = self.job;
        let WorkerProviders { providers, warming } = clients;
        let Providers { asr, llm, .. } = match providers.map_or_else(|| Providers::new(cfg), Ok) {
            Ok(providers) => providers,
            Err(err) => {
                let note = self.keep_for_retry(CaptureStage::Asr);
                self.log
                    .error(&format!("could not set up the HTTP client: {err} — {note}"));
                return Err((
                    WorkerNotice::new("taskvoice · ASR error", format!("{err} — {note}")),
                    Err(anyhow::Error::from(err).context(note)),
                ));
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
        let transcribed = asr
            .transcribe(audio.wav_bytes, "audio.wav", &ctx.vocabulary)
            .await;
        self.metrics.ms.asr = Some(asr_t0.elapsed().as_millis() as u64);
        drop(warming);
        let transcript = match transcribed {
            Ok(transcript) => transcript,
            Err(err) => {
                prefetch.abort();
                let note = self.keep_for_retry(CaptureStage::Asr);
                self.log
                    .error(&format!("transcription failed: {err} — {note}"));
                self.record_perf("asr_error");
                return Err((
                    WorkerNotice::new("taskvoice · ASR error", format!("{err} — {note}")),
                    Err(anyhow::Error::from(err).context(note)),
                ));
            }
        };
        self.log.redact(&transcript);
        self.log.info(&format!(
            "transcribed {} characters",
            transcript.chars().count()
        ));
        if let Some(copy) = &self.copy
            && let Err(err) = copy.save_transcript(&transcript)
        {
            let warning = format!("the transcript has no safety copy ({err})");
            self.log.error(&warning);
            self.warnings.push(warning);
        }

        let wait_started = Instant::now();
        let workspace = match prefetch.await {
            Ok(workspace) => workspace,
            Err(err) => {
                let note = self.keep_for_retry(CaptureStage::Error);
                self.log
                    .error(&format!("reading Taskwarrior crashed: {err} — {note}"));
                return Err((
                    WorkerNotice::new("taskvoice · Taskwarrior error", format!("{err} — {note}")),
                    Err(anyhow::Error::from(err).context(note)),
                ));
            }
        };
        self.metrics.ms.snapshot = Some(
            workspace
                .elapsed_ms
                .min(wait_started.elapsed().as_millis() as u64),
        );
        self.metrics.task_calls += workspace.task_calls;
        if let Some(warning) = &workspace.warning {
            self.log
                .error(workspace.log_warning.as_deref().unwrap_or_default());
            self.warnings.push(warning.clone());
        }
        Ok((transcript, llm, workspace))
    }

    /// Have the LLM turn the transcript into items. When it cannot, the words are kept for
    /// `taskvoice retry` (decision D3) unless `--allow-fallback` commits them as one task.
    async fn structure(
        &mut self,
        llm: &LlmClient,
        transcript: &str,
        workspace: &PrefetchedWorkspace,
    ) -> Result<Vec<StructuredItem>, Ended> {
        let llm_t0 = Instant::now();
        let outcome = llm
            .structure_with_fallback(transcript, &workspace.snapshot)
            .await;
        self.metrics.ms.llm = Some(llm_t0.elapsed().as_millis() as u64);
        let items = match outcome {
            StructureOutcome::Structured {
                items,
                repaired,
                usage,
            } => {
                self.metrics.llm_repaired = repaired;
                self.metrics.prompt_tokens = usage.prompt_tokens;
                self.metrics.completion_tokens = usage.completion_tokens;
                self.log
                    .info(&format!("structured {} item(s)", items.len()));
                items
            }
            StructureOutcome::Fallback {
                items,
                warning,
                usage,
                error,
            } => {
                self.metrics.llm_fallback = true;
                self.metrics.prompt_tokens = usage.prompt_tokens;
                self.metrics.completion_tokens = usage.completion_tokens;
                if !self.job.allow_fallback {
                    // Decision D3: nobody reviews a hotkey capture, so its words are kept for
                    // `taskvoice retry` instead of becoming a raw-text task.
                    return Err(self.queue_unstructured(error, transcript));
                }
                // `LlmError` never quotes provider bodies or model text, so `warning` is
                // log-safe.
                self.log.error(&format!("structuring fell back: {warning}"));
                self.warnings
                    .push(format!("{}: saved your words as one task", error.summary()));
                items
            }
        };
        for item in &items {
            self.log.redact(&item.description);
        }
        Ok(items)
    }

    /// Inbox mode: what the model proposes, or why it could not structure the words (the
    /// entry then waits with the words alone, and opening it structures them).
    async fn propose(
        &mut self,
        llm: &LlmClient,
        transcript: &str,
        workspace: &PrefetchedWorkspace,
    ) -> Result<Vec<StructuredItem>, String> {
        let llm_t0 = Instant::now();
        let outcome = llm
            .structure_with_fallback(transcript, &workspace.snapshot)
            .await;
        self.metrics.ms.llm = Some(llm_t0.elapsed().as_millis() as u64);
        match outcome {
            StructureOutcome::Structured {
                items,
                repaired,
                usage,
            } => {
                self.metrics.llm_repaired = repaired;
                self.metrics.prompt_tokens = usage.prompt_tokens;
                self.metrics.completion_tokens = usage.completion_tokens;
                for item in &items {
                    self.log.redact(&item.description);
                }
                self.log
                    .info(&format!("structured {} item(s)", items.len()));
                Ok(items)
            }
            StructureOutcome::Fallback { usage, error, .. } => {
                self.metrics.llm_fallback = true;
                self.metrics.prompt_tokens = usage.prompt_tokens;
                self.metrics.completion_tokens = usage.completion_tokens;
                // `LlmError` never quotes provider bodies or model text.
                self.log.error(&format!("structuring failed: {error}"));
                Err(error.summary())
            }
        }
    }

    /// Inbox mode: queue the proposals (or the words alone) for Review and retire the recording.
    /// Nothing reaches Taskwarrior, a spoken "done" included.
    fn queue(
        &mut self,
        proposals: Result<Vec<StructuredItem>, String>,
        transcript: &str,
        workspace: &PrefetchedWorkspace,
    ) -> Ended {
        let WorkerJob {
            state_dir,
            ctx,
            origin,
            ..
        } = self.job;
        // Marked like a commit: should the worker die after queueing, `retry` does not replay
        // the recording next to its inbox entry.
        if let Some(copy) = &self.copy
            && let Err(err) = copy.begin_commit()
        {
            let note = self.keep_for_retry(CaptureStage::Error);
            let message = format!("could not queue the capture ({err}) — {note}");
            self.log.error(&message);
            self.record_perf("queue_error");
            return (
                WorkerNotice::new("taskvoice · not queued", message.clone()),
                Err(anyhow::Error::new(err).context(message)),
            );
        }
        let (items, unstructured) = match proposals {
            Ok(items) => (Some(items), None),
            Err(summary) => (None, Some(summary)),
        };
        let count = items.as_ref().map_or(0, Vec::len);
        let queued = crate::application::inbox::queue(QueueRequest {
            state_dir,
            origin,
            source: InboxSource::Hotkey,
            transcript,
            items,
            open_tasks: &workspace.snapshot.open_tasks,
            source_file: None,
        });
        let path = match queued {
            Ok(path) => path,
            Err(err) => {
                if let Some(copy) = &self.copy {
                    copy.clear_commit_marker();
                }
                let note = self.keep_for_retry(CaptureStage::Error);
                let message = format!("could not queue the capture in the inbox ({err}) — {note}");
                self.log.error(&message);
                self.record_perf("queue_error");
                return (
                    WorkerNotice::new("taskvoice · not queued", message.clone()),
                    Err(anyhow::Error::new(err).context(message)),
                );
            }
        };
        if let Some(copy) = self.copy.take()
            && let Err(err) = copy.remove()
        {
            let warning = format!("could not delete the processed recording ({err})");
            self.log.error(&warning);
            self.warnings.push(warning);
        }
        self.log.info(&format!(
            "queued {count} item(s) in the inbox at {}",
            path.display()
        ));
        self.metrics.items = count;
        self.written = Some((EventKind::Queued, count));
        self.record_perf("queued");
        let project = ctx
            .project
            .as_deref()
            .map_or_else(|| "no project".to_string(), |p| format!("proj:{p}"));
        let body = match unstructured {
            None => format!(
                "{} for {project} wait for review: run `taskvoice inbox`. Nothing was changed yet",
                count_noun(count, "proposal", "proposals")
            ),
            Some(summary) => format!(
                "{summary}: your words for {project} wait unstructured: run `taskvoice inbox`. Nothing was changed yet"
            ),
        };
        (
            WorkerNotice::new(
                "taskvoice · in the inbox",
                with_warnings(body, &self.warnings),
            ),
            Ok(()),
        )
    }

    /// Decision D3 for the hotkey: keep the words for `taskvoice retry` (the in-flight copy at
    /// stage `llm`, or the transcript when there is no copy), log it, record perf and say so in
    /// the notification. Ends with [`ModelUnavailable`], so the worker exits non-zero.
    fn queue_unstructured(&mut self, error: LlmError, transcript: &str) -> Ended {
        let kept = match self.copy.take() {
            Some(copy) => match copy.move_to_failed(CaptureStage::Llm) {
                Ok(saved) => KeptWords::Saved(saved.path().to_path_buf()),
                Err(err) => KeptWords::NotKept(err.to_string()),
            },
            None => match save_failed_transcript_with_meta(
                self.job.state_dir,
                transcript,
                Some(&self.job.origin.failed_meta(CaptureStage::Llm)),
            ) {
                Ok(path) => KeptWords::Saved(path),
                Err(err) => KeptWords::NotKept(format!("{err}; {}", self.no_safety_copy_note())),
            },
        };
        let failure = ModelUnavailable { error, kept };
        let kept_at = failure
            .saved_path()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        self.log.error(&format!(
            "structuring failed: {} — {}",
            failure.error,
            match &failure.kept {
                KeptWords::NotKept(why) => format!("could NOT be kept for retry ({why})"),
                _ => format!("kept for `taskvoice retry` at {kept_at}"),
            }
        ));
        self.record_perf("llm_error");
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
                    "{summary}: nothing saved to Taskwarrior. Your words are kept for `taskvoice retry` ({kept_at})"
                ),
            ),
        };
        (notice, Err(anyhow::Error::new(failure)))
    }

    /// Commit the items without Review (every hotkey capture is unreviewed), then retire or keep
    /// the capture as every capture surface does ([`resolve_after_commit`]).
    fn dispose(&mut self, items: &[StructuredItem], transcript: &str) -> Ended {
        let WorkerJob {
            cfg,
            state_dir,
            ctx,
            origin,
            tw,
            ..
        } = self.job;
        let commit_opts =
            CommitOptions::for_capture(cfg, ctx, CaptureReview::Unreviewed, Some(transcript));
        if let Some(copy) = &self.copy
            && let Err(err) = copy.begin_commit()
        {
            let message = format!(
                "Could not mark the recording for commit ({err}). No tasks were written. Check `taskvoice retry`."
            );
            self.log.error(&message);
            self.record_perf("commit_error");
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
            items,
            &commit_opts,
            "toggle",
            origin,
            Some(transcript),
        );
        let after = resolve_after_commit(committed.as_ref(), Original::InFlight(self.copy.take()));
        self.metrics.ms.commit = Some(commit_t0.elapsed().as_millis() as u64);
        match committed {
            Ok(batch) => self.committed(&batch, after.warnings, transcript),
            Err(failure) => {
                let note = match after.fate {
                    OriginalFate::HeldForCheck => Some(RECONCILE_NOTE.to_string()),
                    OriginalFate::Retired => after.warnings.into_iter().next(),
                    OriginalFate::Requeued(Some(saved)) => Some(format!(
                        "{} saved to {} (run `taskvoice retry`)",
                        saved.kind_label(),
                        saved.path().display()
                    )),
                    OriginalFate::Requeued(None) => None,
                    OriginalFate::NotRequeued(err) => Some(format!(
                        "the capture could NOT be saved for `taskvoice retry`: {err}"
                    )),
                    // There was no in-flight copy.
                    OriginalFate::Untouched => match failure.original_after_failure() {
                        OriginalAfterFailure::Reconcile => Some(RECONCILE_NOTE.to_string()),
                        OriginalAfterFailure::Superseded => None,
                        OriginalAfterFailure::Keep => Some(self.no_safety_copy_note().to_string()),
                    },
                };
                self.commit_failed(failure, note, transcript)
            }
        }
    }

    /// Report a commit that did not complete: what was saved, where the rest went.
    fn commit_failed(
        &mut self,
        failure: CaptureCommitFailure,
        note: Option<String>,
        transcript: &str,
    ) -> Ended {
        let WorkerJob { ctx, tw, .. } = self.job;
        // Never `failure.reason`: Taskwarrior can name an existing task in it.
        let logged = match &note {
            Some(note) => format!("{} — {note}", failure.log_summary()),
            None => failure.log_summary(),
        };
        self.log.error(&format!("commit failed: {logged}"));
        self.metrics.task_calls += tw.call_count();
        self.record_perf("commit_error");
        if !failure.committed_items().is_empty()
            && let Err(err) = sync_markdown_if_configured(ctx, tw)
        {
            self.log
                .error(&format!("markdown brief sync failed: {}", error_fact(&err)));
        }
        let (title, summary) = summarize_commit_failure(
            &failure,
            ctx.project.as_deref(),
            Some(transcript),
            self.job.cfg.behavior.notify_task_text,
        );
        let body = match &note {
            Some(note) => format!("{summary} · {note}"),
            None => summary,
        };
        let notice = WorkerNotice::new(&title, with_warnings(body, &self.warnings));
        let err = anyhow::Error::new(failure);
        (
            notice,
            Err(match note {
                Some(note) => err.context(note),
                None => err,
            }),
        )
    }

    /// Report a committed capture, sync the Markdown brief and record perf.
    fn committed(&mut self, batch: &UndoBatch, removal: Vec<String>, transcript: &str) -> Ended {
        let WorkerJob { ctx, tw, .. } = self.job;
        for warning in removal
            .into_iter()
            .chain((!batch.undo_available()).then(|| {
                "Some changes cannot be reversed with `taskvoice undo`. Check Taskwarrior."
                    .to_string()
            }))
        {
            self.log.error(&warning);
            self.warnings.push(warning);
        }
        // Item warnings can quote Taskwarrior or a hook (a task title, say): the notification
        // shows the first one without the transcript, the log only how many there were.
        let item_warnings: Vec<&str> = batch
            .items
            .iter()
            .filter_map(|item| item.warning.as_deref())
            .collect();
        if let Some(note) = saved_with_warning_note(
            &item_warnings,
            transcript,
            self.job.cfg.behavior.notify_task_text,
        ) {
            self.log.error(&format!(
                "Taskwarrior saved {} change(s) with a warning",
                item_warnings.len()
            ));
            self.warnings.push(note);
        }
        self.metrics.items = batch.items.len();
        self.written = Some((EventKind::Committed, batch.items.len()));
        let ids: Vec<String> = batch
            .items
            .iter()
            .filter_map(|item| item.id.map(|id| format!("#{id}")))
            .collect();
        self.log.info(&format!(
            "committed {} item(s){}",
            batch.items.len(),
            if ids.is_empty() {
                String::new()
            } else {
                format!(" ({})", ids.join(", "))
            }
        ));

        let total_secs = (self.metrics.ms.total_machine_ms() as f64) / 1000.0;
        let (base_title, body) = summarize_committed_items(
            &batch.items,
            ctx.project.as_deref(),
            self.job.cfg.behavior.notify_task_text,
        );
        let notice = WorkerNotice::new(
            &format!("{base_title} · {total_secs:.1}s"),
            with_warnings(body, &self.warnings),
        );

        let sync_t0 = Instant::now();
        if let Err(err) = sync_markdown_if_configured(ctx, tw) {
            self.log
                .error(&format!("markdown brief sync failed: {}", error_fact(&err)));
        }
        self.metrics.ms.sync_md = Some(sync_t0.elapsed().as_millis() as u64);
        self.metrics.task_calls += tw.call_count();
        self.record_perf("ok");
        (notice, Ok(()))
    }
}

/// The notification's note when a write may have taken effect and the original is kept out of
/// the retry queue.
const RECONCILE_NOTE: &str = "Check Taskwarrior before manually recovering the original recording.";
