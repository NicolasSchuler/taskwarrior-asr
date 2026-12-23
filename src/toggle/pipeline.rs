//! What the worker does with a recording once it stopped: keep a copy, transcribe, structure,
//! then save what is new and queue the rest for `taskvoice inbox` (see [`HotkeyMode`]).
//!
//! Every step that ends the capture early returns the notification and the result it ends with
//! ([`Ended`]), after keeping the words where it can. Separate from the microphone
//! half, so it runs in tests against mock endpoints and an isolated Taskwarrior.

use std::path::{Path, PathBuf};
use std::time::Instant;

use super::HotkeyMode;
use crate::application::capture::{NOTHING_HEARD_TITLE, mic_warning, nothing_heard_message};
use crate::application::capture_clock;
use crate::application::inbox::QueueRequest;
use crate::application::workspace::{PrefetchedWorkspace, spawn_workspace_prefetch_at};
use crate::audio::AudioCaptureResult;
use crate::audio::speech::heard_nothing;
use crate::capture_commit::{
    CaptureCommitFailure, CaptureOrigin, CaptureReview, KeptWords, ModelUnavailable, Original,
    OriginalAfterFailure, OriginalFate, SaveOnTotalFailure, commit_capture_saving,
    resolve_after_commit,
};
use crate::config::Config;
use crate::context::{ResolvedContext, sync_markdown_if_configured};
use crate::domain::{CommitOptions, ItemKind, LeftOut, LeftOutReason, StructuredItem};
use crate::history::UndoBatch;
use crate::in_flight::InFlightCapture;
use crate::llm::{LlmClient, LlmError, StructureOutcome, Validated};
use crate::notify::{
    Event, EventKind, emit_event, saved_with_warning_note, summarize_commit_failure,
    summarize_committed_items,
};
use crate::perf::{RunMetrics, record_perf};
use crate::providers::{Providers, Warming};
use crate::recovery::inbox::InboxSource;
use crate::recovery::store::{
    CaptureStage, acquire_retry_lock, delete_failed_capture, save_failed_transcript_with_meta,
};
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

/// How the notification names what waits in the inbox for a person: `1 change waits in
/// `taskvoice inbox``, or items when some of them cannot be saved as they are.
fn waiting_phrase(waiting: &Validated) -> String {
    let count = waiting.items.len() + waiting.left_out.len();
    let what = if waiting.left_out.is_empty() {
        count_noun(count, "change waits", "changes wait")
    } else {
        count_noun(count, "item waits", "items wait")
    };
    format!("{what} in `taskvoice inbox`")
}

/// Words the model could not sort: why, and the one task that holds them all. `LlmError` never
/// quotes provider bodies or model text, so the error may be logged.
struct Unsorted {
    error: LlmError,
    as_one_task: Vec<StructuredItem>,
}

/// Where a capture that ended early is: with its path for the log, without it for people.
struct Kept {
    logged: String,
    shown: &'static str,
}

/// What a notification says first about a recording or words that are safe, and about ones that
/// are not. `doctor` quotes the worker's log, where the reason and the paths are.
const KEPT: &str = "Nothing is lost: `taskvoice inbox` opens it";
const NOT_KEPT: &str = "The capture could NOT be kept: `taskvoice doctor` shows why";

/// The notification's note when the recording of a saved capture is still there.
const NOT_DELETED: &str = "the finished recording could not be deleted";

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
    /// What is saved without a Review and what waits in the inbox.
    pub(crate) mode: HotkeyMode,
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
        let proposals = self.propose(&llm, &transcript, &workspace).await;
        if self.job.mode == HotkeyMode::QueueAll {
            return Ok(self.queue(proposals, &transcript, &workspace));
        }
        let Validated { items, left_out } = match proposals {
            Ok(valid) => valid,
            Err(words) if self.job.allow_fallback => {
                self.log
                    .error(&format!("structuring fell back: {}", words.error));
                self.warnings.push(format!(
                    "{}: saved your words as one task",
                    words.error.brief()
                ));
                Validated {
                    items: words.as_one_task,
                    left_out: Vec::new(),
                }
            }
            // Nobody reviews a hotkey capture, so its words are kept instead of becoming a task.
            Err(words) => return Err(self.keep_unsorted(words.error, &transcript)),
        };
        // What cannot be saved as it is waits for a person in either mode.
        let (now, changes): (Vec<_>, Vec<_>) = items
            .into_iter()
            .partition(|item| self.job.mode == HotkeyMode::SaveAll || item.kind.creates_task());
        let waiting = Validated {
            items: changes,
            left_out,
        };
        if now.is_empty() {
            return Ok(self.queue(Ok(waiting), &transcript, &workspace));
        }
        // From the marker on, a crash puts nothing back: neither a queued change nor a saved
        // task is proposed again. The changes are queued first, so they cannot be lost either.
        self.mark_commit()?;
        if waiting.items.is_empty() && waiting.left_out.is_empty() {
            return Ok(self.commit(&now, &transcript, None));
        }
        let phrase = waiting_phrase(&waiting);
        let entry = self.queue_entry(Some(waiting), &transcript, &workspace)?;
        Ok(self.commit(&now, &transcript, Some((&entry, &phrase))))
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
    /// Nothing else can open it while this worker owns it.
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
                let logged = format!("the recording has no safety copy ({err})");
                self.log.error(&logged);
                self.warnings
                    .push("the recording has no safety copy".to_string());
                self.no_safety_copy = Some(logged);
            }
        }
    }

    /// Move the in-flight copy into `failed/` at `stage` and say where it is.
    fn keep_for_retry(&mut self, stage: CaptureStage) -> Kept {
        match self.copy.take() {
            Some(copy) => match copy.move_to_failed(stage) {
                Ok(saved) => Kept {
                    logged: format!(
                        "{} saved to {} (run `taskvoice inbox`)",
                        saved.kind_label(),
                        saved.path().display()
                    ),
                    shown: KEPT,
                },
                Err(err) => Kept {
                    logged: format!("the capture could NOT be kept: {err}"),
                    shown: NOT_KEPT,
                },
            },
            None => Kept {
                logged: self.no_safety_copy_note().to_string(),
                shown: NOT_KEPT,
            },
        }
    }

    /// End a capture that failed before anything was saved: keep it, log `what` with its cause,
    /// and notify that it is safe, then why it failed (`shown`, without an address or a path).
    fn give_up(
        &mut self,
        stage: CaptureStage,
        title: &str,
        what: &str,
        shown: &str,
        err: anyhow::Error,
    ) -> Ended {
        let kept = self.keep_for_retry(stage);
        self.log
            .error(&format!("{what}: {err:#} — {}", kept.logged));
        (
            WorkerNotice::new(title, format!("{}. {shown}.", kept.shown)),
            Err(err.context(kept.logged)),
        )
    }

    /// Mark the in-flight copy before the first write to the inbox or Taskwarrior, so that a
    /// crash after it never replays the capture.
    fn mark_commit(&mut self) -> Result<(), Ended> {
        let Some(Err(err)) = self.copy.as_ref().map(InFlightCapture::begin_commit) else {
            return Ok(());
        };
        let ended = self.give_up(
            CaptureStage::Error,
            NOT_SAVED,
            "could not mark the capture before saving; nothing was saved",
            "The state directory could not be written",
            err.into(),
        );
        self.record_perf("commit_error");
        Err(ended)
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
                return Err(self.give_up(
                    CaptureStage::Asr,
                    NOT_TRANSCRIBED,
                    "could not set up the HTTP client",
                    "The connection to the servers could not be set up",
                    err.into(),
                ));
            }
        };
        // The same clock a later try of this capture uses.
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
                self.record_perf("asr_error");
                let shown = err.brief();
                return Err(self.give_up(
                    CaptureStage::Asr,
                    NOT_TRANSCRIBED,
                    "transcription failed",
                    &shown,
                    err.into(),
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
            self.log
                .error(&format!("the transcript has no safety copy ({err})"));
            self.warnings
                .push("the transcript has no safety copy".to_string());
        }

        let wait_started = Instant::now();
        let workspace = match prefetch.await {
            Ok(workspace) => workspace,
            Err(err) => {
                return Err(self.give_up(
                    CaptureStage::Error,
                    NOT_SAVED,
                    "reading Taskwarrior crashed",
                    "Taskwarrior could not be read",
                    err.into(),
                ));
            }
        };
        self.metrics.ms.snapshot = Some(
            workspace
                .elapsed_ms
                .min(wait_started.elapsed().as_millis() as u64),
        );
        self.metrics.task_calls += workspace.task_calls;
        if workspace.warning.is_some() {
            self.log
                .error(workspace.log_warning.as_deref().unwrap_or_default());
            self.warnings.push(
                "your open tasks could not be read, so a change to one of them may be missing"
                    .to_string(),
            );
        }
        Ok((transcript, llm, workspace))
    }

    /// Have the model sort the transcript into items. A request it understood but that cannot be
    /// saved (a delete, say) is a result too: no items, and what was left out.
    async fn propose(
        &mut self,
        llm: &LlmClient,
        transcript: &str,
        workspace: &PrefetchedWorkspace,
    ) -> Result<Validated, Unsorted> {
        let llm_t0 = Instant::now();
        let outcome = llm
            .structure_with_fallback(transcript, &workspace.snapshot)
            .await;
        self.metrics.ms.llm = Some(llm_t0.elapsed().as_millis() as u64);
        let (valid, usage) = match outcome {
            StructureOutcome::Structured {
                items,
                left_out,
                repaired,
                usage,
            } => {
                self.metrics.llm_repaired = repaired;
                (Ok(Validated { items, left_out }), usage)
            }
            StructureOutcome::Fallback {
                left_out, usage, ..
            } if !left_out.is_empty() => (
                Ok(Validated {
                    items: Vec::new(),
                    left_out,
                }),
                usage,
            ),
            StructureOutcome::Fallback {
                items,
                usage,
                error,
                ..
            } => {
                self.metrics.llm_fallback = true;
                let words = Unsorted {
                    error,
                    as_one_task: items,
                };
                (Err(words), usage)
            }
        };
        self.metrics.prompt_tokens = usage.prompt_tokens;
        self.metrics.completion_tokens = usage.completion_tokens;
        if let Ok(valid) = &valid {
            self.log_proposals(valid);
        }
        valid
    }

    /// Log how many items the model proposed and why any were left out, never their words, which
    /// are redacted from every later line.
    fn log_proposals(&mut self, valid: &Validated) {
        let proposed = valid.items.iter().map(|item| &item.description);
        for words in proposed.chain(valid.left_out.iter().map(|left| &left.words)) {
            self.log.redact(words);
        }
        self.log
            .info(&format!("structured {} item(s)", valid.items.len()));
        for left in &valid.left_out {
            self.log.info(&left_out_note(left.reason));
        }
    }

    /// Write an inbox entry with `proposals`, or with the words alone when the model could not
    /// structure them. Nothing reaches Taskwarrior. When it cannot be written, the whole capture
    /// is kept instead.
    fn queue_entry(
        &mut self,
        proposals: Option<Validated>,
        transcript: &str,
        workspace: &PrefetchedWorkspace,
    ) -> Result<PathBuf, Ended> {
        let (items, left_out) = match proposals {
            Some(Validated { items, left_out }) if items.is_empty() => {
                // Nothing to review but what was left out: its words, as new tasks to change.
                (Some(as_new_tasks(&left_out, transcript)), left_out)
            }
            Some(Validated { items, left_out }) => (Some(items), left_out),
            None => (None, Vec::new()),
        };
        let count = items.as_ref().map_or(0, Vec::len);
        let queued = crate::application::inbox::queue(QueueRequest {
            state_dir: self.job.state_dir,
            origin: self.job.origin,
            source: InboxSource::Hotkey,
            transcript,
            items,
            left_out,
            open_tasks: &workspace.snapshot.open_tasks,
            source_file: None,
        });
        match queued {
            Ok(path) => {
                self.log.info(&format!(
                    "queued {count} item(s) in the inbox at {}",
                    path.display()
                ));
                Ok(path)
            }
            Err(err) => {
                if let Some(copy) = &self.copy {
                    copy.clear_commit_marker();
                }
                self.record_perf("queue_error");
                Err(self.give_up(
                    CaptureStage::Error,
                    NOT_SAVED,
                    "could not queue the capture in the inbox",
                    "The inbox could not be written",
                    err.into(),
                ))
            }
        }
    }

    /// Queue the proposals (or the words alone) for Review and retire the recording. Nothing
    /// reaches Taskwarrior, a spoken "done" included.
    fn queue(
        &mut self,
        proposals: Result<Validated, Unsorted>,
        transcript: &str,
        workspace: &PrefetchedWorkspace,
    ) -> Ended {
        // Marked like a commit: should the worker die after queueing, the recording is not
        // replayed next to its inbox entry.
        if let Err(ended) = self.mark_commit() {
            return ended;
        }
        let (proposals, unstructured) = match proposals {
            Ok(valid) => (Some(valid), None),
            Err(words) => {
                self.log
                    .error(&format!("structuring failed: {}", words.error));
                (None, Some(words.error.brief()))
            }
        };
        let count = proposals
            .as_ref()
            .map_or(0, |valid| valid.items.len() + valid.left_out.len());
        if let Err(ended) = self.queue_entry(proposals, transcript, workspace) {
            return ended;
        }
        if let Some(copy) = self.copy.take()
            && let Err(err) = copy.remove()
        {
            self.log
                .error(&format!("could not delete the processed recording ({err})"));
            self.warnings.push(NOT_DELETED.to_string());
        }
        self.metrics.items = count;
        self.written = Some((EventKind::Queued, count));
        self.record_perf("queued");
        let scope = self
            .job
            .ctx
            .project
            .as_deref()
            .map_or_else(String::new, |project| format!(" ({project})"));
        let waits = match &unstructured {
            None => count_noun(count, "item waits", "items wait"),
            Some(_) => "your words wait".to_string(),
        };
        let mut body = "Open it with `taskvoice inbox`. Your tasks are unchanged".to_string();
        if let Some(summary) = unstructured {
            body.push_str(&format!(". {summary}"));
        }
        (
            WorkerNotice::new(
                &format!("taskvoice · {waits} for you{scope}"),
                with_warnings(body, &self.warnings),
            ),
            Ok(()),
        )
    }

    /// Keep words the model could not sort (the in-flight copy at stage `llm`, or the transcript
    /// when there is no copy), log it, record perf and say so in the notification. Ends with
    /// [`ModelUnavailable`], so the worker exits non-zero.
    fn keep_unsorted(&mut self, error: LlmError, transcript: &str) -> Ended {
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
                KeptWords::NotKept(why) => format!("could NOT be kept ({why})"),
                _ => format!("kept for `taskvoice inbox` at {kept_at}"),
            }
        ));
        self.record_perf("llm_error");
        let title = match &failure.kept {
            KeptWords::NotKept(_) => "taskvoice · not saved, words NOT kept",
            _ => NOT_SAVED,
        };
        let notice = WorkerNotice::new(title, failure.notice_body());
        (notice, Err(anyhow::Error::new(failure)))
    }

    /// Save the items without Review (every hotkey capture is unreviewed), then retire or keep
    /// the capture as every capture surface does ([`resolve_after_commit`]). The copy is marked
    /// already ([`Self::mark_commit`]). `queued` is the inbox entry with the rest of the capture
    /// and how the notification names it.
    fn commit(
        &mut self,
        items: &[StructuredItem],
        transcript: &str,
        queued: Option<(&Path, &str)>,
    ) -> Ended {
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
        // With changes in the inbox, only the items themselves may be tried again: the words
        // would propose the queued changes a second time.
        let save = match queued {
            Some(_) => SaveOnTotalFailure::ReviewedItems {
                transcript: Some(transcript),
            },
            None => SaveOnTotalFailure::Transcript(transcript),
        };
        tw.reset_call_count();
        let commit_t0 = Instant::now();
        let committed =
            commit_capture_saving(tw, state_dir, items, &commit_opts, "toggle", origin, save);
        self.metrics.ms.commit = Some(commit_t0.elapsed().as_millis() as u64);
        match committed {
            Ok(batch) => {
                let after = resolve_after_commit(Ok(&batch), Original::InFlight(self.copy.take()));
                self.committed(&batch, after.warnings, transcript, queued)
            }
            Err(failure) => {
                // When another part of the capture was already published in `failed/`, requeuing
                // the full original must coordinate under `retry.lock` so a concurrent `inbox`
                // cannot race or consume the entry while we also put the whole transcript back.
                let (after_fate, after_warnings, entry_removed) = if let Some((entry, _)) = queued
                    && failure.original_after_failure() == OriginalAfterFailure::Keep
                {
                    self.rollback_with_queued_entry(entry)
                } else {
                    let after =
                        resolve_after_commit(Err(&failure), Original::InFlight(self.copy.take()));
                    (after.fate, after.warnings, false)
                };
                let original_requeued = matches!(after_fate, OriginalFate::Requeued(Some(_)));
                let note = match after_fate {
                    OriginalFate::HeldForCheck => Some(RECONCILE_NOTE.to_string()),
                    OriginalFate::Retired => after_warnings.first().map(|warning| {
                        self.log.error(warning);
                        NOT_DELETED.to_string()
                    }),
                    OriginalFate::Requeued(Some(_)) => Some(KEPT.to_string()),
                    OriginalFate::Requeued(None) => None,
                    OriginalFate::NotRequeued(err) => {
                        self.log
                            .error(&format!("the capture could NOT be kept: {err}"));
                        Some(NOT_KEPT.to_string())
                    }
                    // There was no in-flight copy.
                    OriginalFate::Untouched => match failure.original_after_failure() {
                        OriginalAfterFailure::Reconcile => Some(RECONCILE_NOTE.to_string()),
                        OriginalAfterFailure::Superseded => None,
                        OriginalAfterFailure::Keep => Some(NOT_KEPT.to_string()),
                    },
                };
                let still_queued = queued.filter(|_| !entry_removed);
                self.commit_failed(failure, note, transcript, still_queued, original_requeued)
            }
        }
    }

    /// Requeue the in-flight copy when a split-mode commit failed totally and its remainder could
    /// not be saved: take `retry.lock`, check that the published inbox entry is still untouched,
    /// move the full capture to `failed/` without clearing `commit-started` on failure, and delete
    /// the superseded inbox entry under the same lock.
    fn rollback_with_queued_entry(&mut self, entry: &Path) -> (OriginalFate, Vec<String>, bool) {
        let Some(copy) = self.copy.take() else {
            return (OriginalFate::Untouched, Vec::new(), false);
        };
        let Ok(_lock) = acquire_retry_lock(self.job.state_dir) else {
            drop(copy);
            return (OriginalFate::HeldForCheck, Vec::new(), false);
        };
        if !entry.exists() {
            // Another taskvoice already opened or consumed the inbox entry: keep the in-flight
            // copy marked for manual reconciliation rather than proposing it a second time.
            drop(copy);
            return (OriginalFate::HeldForCheck, Vec::new(), false);
        }
        // Keep `commit-started` intact until `move_to_failed` succeeds: if moving fails, the
        // inbox entry remains in `failed/` and orphan promotion must not duplicate it.
        match copy.move_to_failed(CaptureStage::Commit) {
            Ok(saved) => {
                let removed = match delete_failed_capture(entry) {
                    Ok(()) => true,
                    Err(err) => {
                        self.log
                            .error(&format!("could not remove the inbox entry ({err})"));
                        false
                    }
                };
                (OriginalFate::Requeued(Some(saved)), Vec::new(), removed)
            }
            Err(err) => (OriginalFate::NotRequeued(err), Vec::new(), false),
        }
    }

    /// Report a commit that did not complete: what was saved, where the rest went.
    fn commit_failed(
        &mut self,
        failure: CaptureCommitFailure,
        note: Option<String>,
        transcript: &str,
        queued: Option<(&Path, &str)>,
        original_requeued: bool,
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
        let (title, mut summary) = summarize_commit_failure(
            &failure,
            ctx.project.as_deref(),
            Some(transcript),
            self.job.cfg.behavior.notify_task_text,
        );
        if original_requeued {
            // The original recording/transcript was put back in the inbox, so the remainder is
            // not lost; let `note` (`KEPT`) say so without contradicting it.
            let unsaved_note = format!(
                "{} could NOT be kept",
                count_noun(failure.not_committed.len(), "item", "items")
            );
            summary = summary
                .split(" · ")
                .filter(|part| *part != unsaved_note)
                .collect::<Vec<_>>()
                .join(" · ");
        }
        if let Some((_, waits)) = queued {
            summary = if summary.is_empty() {
                waits.to_string()
            } else {
                format!("{waits} · {summary}")
            };
        }
        let body = match &note {
            Some(note) if summary.is_empty() => note.clone(),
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
    fn committed(
        &mut self,
        batch: &UndoBatch,
        removal: Vec<String>,
        transcript: &str,
        queued: Option<(&Path, &str)>,
    ) -> Ended {
        let WorkerJob { ctx, tw, .. } = self.job;
        for problem in removal {
            self.log.error(&problem);
            self.warnings.push(NOT_DELETED.to_string());
        }
        if !batch.undo_available() {
            let warning =
                "Some changes cannot be reversed with `taskvoice undo`. Check Taskwarrior.";
            self.log.error(warning);
            self.warnings.push(warning.to_string());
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

        let (title, mut body) = summarize_committed_items(
            &batch.items,
            ctx.project.as_deref(),
            self.job.cfg.behavior.notify_task_text,
        );
        if let Some((_, waits)) = queued {
            body = format!("{waits} · {body}");
        }
        let notice = WorkerNotice::new(&title, with_warnings(body, &self.warnings));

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

/// What was left out, for the log and a notification: the reason, never the words.
fn left_out_note(reason: LeftOutReason) -> String {
    let why = match reason {
        LeftOutReason::NoOpenTask => "no open task matches",
        LeftOutReason::DeleteUnsupported => "taskvoice does not delete by voice",
        LeftOutReason::InvalidValue => "a value could not be read",
    };
    format!("left out 1 item: {why}")
}

/// The words of what was left out as new tasks, for a Review that has nothing else to show. A
/// change without words of its own shows the whole capture once.
fn as_new_tasks(left_out: &[LeftOut], transcript: &str) -> Vec<StructuredItem> {
    let mut words: Vec<&str> = left_out.iter().map(|left| left.words.trim()).collect();
    if words.iter().any(|words| words.is_empty()) {
        words.retain(|words| !words.is_empty());
        words.push(transcript.trim());
    }
    words
        .into_iter()
        .map(|words| StructuredItem {
            kind: ItemKind::Todo,
            description: words.to_string(),
            target: None,
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: Vec::new(),
        })
        .collect()
}

/// Titles of the notification for a capture that ended before anything was saved.
const NOT_TRANSCRIBED: &str = "taskvoice · not transcribed yet";
const NOT_SAVED: &str = "taskvoice · not saved yet";

/// The notification's note when a write may have taken effect and the original is kept out of
/// the waiting captures.
const RECONCILE_NOTE: &str = "Check Taskwarrior before manually recovering the original recording.";
