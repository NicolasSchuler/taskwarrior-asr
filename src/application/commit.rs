//! Resolve durable capture state before emitting receipts and notifications.

use super::{CaptureOutput, OutputMode, preserve_in_flight, safety_copy_note};
use crate::application::workspace::sync_markdown_warn;
use crate::capture_commit::{
    AfterCommit, CaptureCommitFailure, CaptureOrigin, CaptureReview, KeptWords, ModelUnavailable,
    Original, OriginalFate, SaveOnTotalFailure, commit_capture_saving, resolve_after_commit,
};
use crate::config::Config;
use crate::context::ResolvedContext;
use crate::domain::{CommitOptions, StructuredItem};
use crate::history::UndoBatch;
use crate::in_flight::InFlightCapture;
use crate::llm::LlmError;
use crate::meeting::store::{SessionLock, lock_session};
use crate::notify::{Event, EventKind, emit_event, send_notification, summarize_committed_items};
use crate::perf::presentation::format_timings_waterfall;
use crate::perf::{RunMetrics, record_perf};
use crate::recovery::store::{CaptureStage, FailedCapture, save_failed_transcript_with_meta};
use crate::recovery::{self, inbox_command, waiting_captures};
use crate::shutdown::{stopped_by_signal_error, termination_requested};
use crate::taskwarrior::TaskwarriorClient;
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{LeavingReview, RenderEnv, render_permanent_receipt};
use crate::ui::{sanitize_display_text, style, warning_row, wrap_for_stderr};
use serde_json::json;
use std::io::{self, Write};
use std::path::Path;
use std::time::Instant;

/// Shared by the capture workflows. Output and terminal state stay with callers.
#[derive(Clone, Copy)]
pub(super) struct CaptureExecution<'a> {
    pub(super) cfg: &'a Config,
    pub(super) ctx: &'a ResolvedContext,
    pub(super) state_dir: &'a Path,
    pub(super) origin: &'a CaptureOrigin,
    pub(super) tw: &'a TaskwarriorClient,
    pub(super) source: CaptureSource<'a>,
}

pub(super) struct ReviewedCapture<'a> {
    pub(super) items: &'a [StructuredItem],
    pub(super) review: CaptureReview,
    pub(super) annotation_transcript: Option<&'a str>,
    pub(super) fallback_transcript: Option<&'a str>,
    pub(super) in_flight: Option<InFlightCapture>,
    pub(super) source_annotation: Option<&'a str>,
    pub(super) warnings: &'a [String],
}

/// Where a capture comes from. Saved input (a retry, an inbox entry) is a durable file that must
/// be claimed before execution.
#[derive(Clone, Copy)]
pub(crate) enum CaptureSource<'a> {
    Voice,
    Text,
    Retry(&'a Path),
    Inbox(&'a Path),
}

impl<'a> CaptureSource<'a> {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Voice => "voice",
            Self::Text => "text",
            Self::Retry(_) => "retry",
            Self::Inbox(_) => "inbox",
        }
    }

    /// The last line when the capture ends without a save.
    pub(super) fn not_saved(self) -> &'static str {
        match self {
            Self::Voice | Self::Text => "Nothing was saved.",
            Self::Retry(_) | Self::Inbox(_) => {
                "Nothing was saved. It stays in the inbox: `taskvoice inbox --list` shows how to open or discard it."
            }
        }
    }

    /// What becomes of the capture when Review ends without a commit.
    pub(super) fn leaving(self) -> LeavingReview {
        match self {
            Self::Voice | Self::Text => LeavingReview::Discards,
            Self::Retry(_) | Self::Inbox(_) => LeavingReview::KeepsInInbox,
        }
    }

    /// The saved file this capture replays, which is claimed before the first write.
    pub(super) fn saved_input(self) -> Option<&'a Path> {
        match self {
            Self::Retry(path) | Self::Inbox(path) => Some(path),
            Self::Voice | Self::Text => None,
        }
    }
}

/// Tell the user's `behavior.on_event` command about this capture: the event, its project, the
/// number of changes and the source, nothing else.
pub(super) fn emit_capture_event(
    execution: &CaptureExecution<'_>,
    kind: EventKind,
    count: Option<usize>,
) {
    let event = Event::new(
        kind,
        execution.source.label(),
        execution.ctx.project.as_deref(),
    );
    let event = count.map_or(event, |n| event.with_count(n));
    emit_event(&execution.cfg.behavior.on_event, &event);
}

/// Keep the words of a capture the language model could not structure in the inbox instead of
/// committing them: an unattended capture, or one whose user chose to save it for later. The
/// in-flight copy moves to `failed/` at stage `llm`; without one, `transcript` is saved with the
/// capture's origin and its `--clipboard` text (an in-flight recording already carries it); a
/// capture opened from the inbox stays where it is. With `--json`, prints the failure document.
/// Returns the error to exit with, which for a choice of the user's is [`SavedForLater`].
pub(super) fn keep_unstructured_capture(
    error: LlmError,
    in_flight: Option<InFlightCapture>,
    execution: CaptureExecution<'_>,
    transcript: &str,
    clipboard: Option<&str>,
    output: CaptureOutput,
    metrics: RunMetrics,
) -> anyhow::Error {
    emit_capture_event(&execution, EventKind::Failed, None);
    let CaptureExecution {
        cfg,
        ctx,
        state_dir,
        origin,
        source,
        ..
    } = execution;
    let kept = match (source, in_flight) {
        (CaptureSource::Retry(path), _) => KeptWords::StillQueued(path.to_path_buf()),
        (CaptureSource::Inbox(path), _) => KeptWords::StillInInbox(path.to_path_buf()),
        (_, Some(capture)) => match capture.move_to_failed(CaptureStage::Llm) {
            Ok(saved) => KeptWords::Saved(saved.path().to_path_buf()),
            Err(err) => KeptWords::NotKept(err.to_string()),
        },
        (_, None) => {
            match save_failed_transcript_with_meta(
                state_dir,
                transcript,
                Some(&origin.failed_meta_with_clipboard(CaptureStage::Llm, clipboard)),
            ) {
                Ok(path) => KeptWords::Saved(path),
                Err(err) => KeptWords::NotKept(err.to_string()),
            }
        }
    };
    record_perf(
        state_dir,
        cfg.behavior.record_metrics,
        &metrics.into_record("llm_error"),
    );
    // Asked, the user chose to save the words: that needs a confirmation, not an error with
    // advice for captures nobody is asked about.
    if !output.mode.yes
        && let Some(notice) = kept_in_inbox(state_dir, &kept, &error)
    {
        let ui = output.ui;
        let reason = error.summary();
        // A closed terminal ends up here too, and `eprintln!` would panic on it.
        let _ = writeln!(
            io::stderr().lock(),
            "{}\n  {}",
            wrap_for_stderr(&sanitize_display_text(&notice), 0),
            style::muted(
                ui.color,
                &wrap_for_stderr(&sanitize_display_text(&reason), 2)
            )
        );
        return SavedForLater.into();
    }
    let failure = ModelUnavailable { error, kept };
    if output.mode.json
        && let Ok(doc) = failure.receipt_json(ctx.project.as_deref())
        && let Ok(text) = crate::text::to_json_pretty(&doc)
    {
        let _ = writeln!(io::stdout().lock(), "{text}");
    }
    anyhow::Error::new(failure)
}

/// The words of a capture wait for later because the user chose so, and the terminal says it: the
/// command exits with code 1, since nothing was written to Taskwarrior, but prints no error
/// ([`crate::ends_quietly`]).
#[derive(Debug, thiserror::Error)]
#[error("the capture is saved for later")]
pub(crate) struct SavedForLater;

/// What to tell a user who kept the words for later, or `None` when they could not be kept.
fn kept_in_inbox(state_dir: &Path, kept: &KeptWords, error: &LlmError) -> Option<String> {
    let (KeptWords::Saved(path) | KeptWords::StillQueued(path) | KeptWords::StillInInbox(path)) =
        kept
    else {
        return None;
    };
    // The long file name is only needed to tell it from others.
    let command = match waiting_captures(state_dir).len() {
        0 | 1 => "taskvoice inbox".to_string(),
        _ => inbox_command(path),
    };
    Some(if matches!(error, LlmError::NothingToSave) {
        format!("Kept in the inbox: `{command}` opens them.")
    } else {
        format!("Kept in the inbox: run `{command}` once the model works.")
    })
}

/// Commit a reviewed capture, then print the receipt, notify and sync.
///
/// `in_flight` (the microphone recording's on-disk copy) is deleted once the items are committed
/// or what was not committed is saved for `retry`, and moved into `failed/` otherwise. When
/// `origin` names a meeting, the committed tasks are recorded in its session.
/// `capture_warnings` (prior recording, Taskwarrior read, or LLM fallback warnings) were already
/// shown in Review or `--yes` stderr; with `--json` they are repeated in the output's `warnings`.
pub(super) fn commit_and_finalize(
    renderer: &mut InlineRenderer,
    execution: CaptureExecution<'_>,
    reviewed: ReviewedCapture<'_>,
    output: CaptureOutput,
    mut metrics: RunMetrics,
) -> anyhow::Result<()> {
    let CaptureExecution {
        cfg,
        ctx,
        state_dir,
        origin,
        tw,
        source,
    } = execution;
    let ReviewedCapture {
        items,
        review,
        annotation_transcript,
        fallback_transcript,
        in_flight,
        source_annotation,
        warnings: capture_warnings,
    } = reviewed;
    let had_in_flight = in_flight.is_some();
    let (session, original) = match begin_commit(execution, in_flight) {
        Ok(started) => started,
        Err(err) => {
            let _ = renderer.clear();
            return Err(err);
        }
    };
    let commit_opts = CommitOptions::for_capture(cfg, ctx, review, annotation_transcript)
        .with_source_annotation(source_annotation.map(ToString::to_string));
    // After Review, nothing committed keeps the items with every edit, in place of the
    // recording or saved capture they came from; unreviewed (`--yes`) keeps the words, which
    // `retry` sends to the model again, or leaves a retried capture as it was.
    let save = match fallback_transcript {
        _ if !output.mode.yes => SaveOnTotalFailure::ReviewedItems {
            transcript: annotation_transcript,
        },
        None => SaveOnTotalFailure::Nothing,
        Some(original) => SaveOnTotalFailure::Transcript(annotation_transcript.unwrap_or(original)),
    };
    tw.reset_call_count();
    let commit_t0 = Instant::now();
    let committed = commit_capture_saving(
        tw,
        state_dir,
        items,
        &commit_opts,
        source.label(),
        origin,
        save,
    );

    // Retire the input before any fallible presentation. On uncertainty or unsaved partial
    // success, keep it out of the retry queue for manual reconciliation.
    let AfterCommit {
        fate,
        mut warnings,
        pending_retry,
        uncertain,
    } = resolve_after_commit(committed.as_ref(), original);
    if let Some(session) = session {
        let items = match &committed {
            Ok(batch) => batch.items.as_slice(),
            Err(failure) => failure.committed_items(),
        };
        if let Err(err) = session.record_retry_outcome(items, pending_retry, uncertain) {
            warnings.push(format!(
                "could not update the meeting after the task write ({err:#}). Check the meeting before reprocessing it"
            ));
        }
    }
    metrics.ms.commit = Some(commit_t0.elapsed().as_millis() as u64);

    match committed {
        Ok(batch) => {
            let receipt = Delivery {
                batch: &batch,
                capture_warnings,
                warnings,
            };
            deliver_receipt(renderer, execution, output, receipt, metrics)
        }
        Err(failure) => {
            let _ = renderer.clear();
            let failed = FailedCommit {
                failure,
                fate,
                had_in_flight,
                capture_warnings,
                warnings,
            };
            Err(report_commit_failure(execution, output, failed, metrics))
        }
    }
}

/// Everything that must hold before the first Taskwarrior write: no stop signal yet, the
/// meeting's session locked (the global retry lock is already held for saved items), the
/// recording's write-started marker set, and a capture retried from the queue claimed. On failure
/// the recording is kept in `failed/` and the error says where.
fn begin_commit<'a>(
    execution: CaptureExecution<'a>,
    in_flight: Option<InFlightCapture>,
) -> anyhow::Result<(Option<SessionLock>, Original<'a>)> {
    if termination_requested() {
        return Err(preserve_in_flight(
            in_flight,
            CaptureStage::Interrupted,
            None,
            stopped_by_signal_error(),
        ));
    }
    // A meeting lock is taken only after Review, before entering the Taskwarrior journal.
    let session = match execution
        .origin
        .meeting_id
        .as_deref()
        .map(|id| lock_session(execution.state_dir, id))
        .transpose()
    {
        Ok(session) => session,
        Err(err) => {
            return Err(preserve_in_flight(
                in_flight,
                CaptureStage::Commit,
                None,
                err,
            ));
        }
    };
    if let Some(recording) = &in_flight
        && let Err(err) = recording.begin_commit()
    {
        return Err(preserve_in_flight(
            in_flight,
            CaptureStage::Commit,
            None,
            err.into(),
        ));
    }
    let original = match execution.source.saved_input() {
        Some(path) => match recovery::RetryClaim::begin(path) {
            Ok(claim) => Original::Claimed(claim),
            Err(err) => {
                if let Some(ref recording) = in_flight {
                    recording.clear_commit_marker();
                }
                return Err(preserve_in_flight(
                    in_flight,
                    CaptureStage::Commit,
                    None,
                    err.into(),
                ));
            }
        },
        None => Original::InFlight(in_flight),
    };
    Ok((session, original))
}

/// A commit that failed, with what became of the capture's own copy.
struct FailedCommit<'a> {
    failure: CaptureCommitFailure,
    fate: OriginalFate,
    had_in_flight: bool,
    capture_warnings: &'a [String],
    warnings: Vec<String>,
}

/// Print what was saved and the warnings, sync the brief when something was saved, record the
/// run, and return the error to exit with, noting where the recording went.
fn report_commit_failure(
    execution: CaptureExecution<'_>,
    output: CaptureOutput,
    failed: FailedCommit<'_>,
    mut metrics: RunMetrics,
) -> anyhow::Error {
    emit_capture_event(&execution, EventKind::Failed, None);
    let CaptureExecution {
        cfg,
        ctx,
        state_dir,
        tw,
        ..
    } = execution;
    let CaptureOutput { mode, ui, .. } = output;
    let FailedCommit {
        failure,
        fate,
        had_in_flight,
        capture_warnings,
        warnings,
    } = failed;
    let outcome = if failure.committed.is_some() {
        "commit_partial_error"
    } else {
        "commit_error"
    };
    // What was saved gets its normal receipt (or the one `--json` document) before the error says
    // what failed and where the rest went.
    print_failure_receipt(&failure, ctx, mode, ui, capture_warnings, &warnings);
    if !failure.committed_items().is_empty() {
        sync_markdown_warn(ctx, tw, mode, ui);
    }
    let failure = anyhow::Error::from(failure);
    let failure = match fate {
        OriginalFate::Requeued(Some(saved)) => {
            let what = match saved {
                FailedCapture::Transcript(_) => "transcript",
                _ => "audio",
            };
            failure.context(safety_copy_note(what, &Ok(saved.path().to_path_buf())))
        }
        OriginalFate::NotRequeued(err) if had_in_flight => {
            let what = match execution.source {
                CaptureSource::Text => "typed text",
                _ => "recording",
            };
            failure.context(safety_copy_note(what, &Err(err)))
        }
        _ => failure,
    };
    for warning in warnings {
        let _ = writeln!(io::stderr().lock(), "{}", warning_row(&warning, ui.color));
    }
    metrics.task_calls += tw.call_count();
    record_perf(
        state_dir,
        cfg.behavior.record_metrics,
        &metrics.into_record(outcome),
    );
    failure
}

/// A committed batch and the warnings to show with its receipt.
struct Delivery<'a> {
    batch: &'a UndoBatch,
    /// Shown in Review or on stderr already; repeated in the `--json` output.
    capture_warnings: &'a [String],
    warnings: Vec<String>,
}

/// Print the receipt (or the `--json` document) and the warnings, notify, sync the brief, record
/// the run, and handle the overlay's exit.
fn deliver_receipt(
    renderer: &mut InlineRenderer,
    execution: CaptureExecution<'_>,
    output: CaptureOutput,
    delivery: Delivery<'_>,
    mut metrics: RunMetrics,
) -> anyhow::Result<()> {
    let CaptureExecution {
        cfg,
        ctx,
        state_dir,
        tw,
        ..
    } = execution;
    let CaptureOutput {
        mode,
        ui,
        notify_enabled,
    } = output;
    let Delivery {
        batch,
        capture_warnings,
        mut warnings,
    } = delivery;
    metrics.items = batch.items.len();

    if let Err(error) = renderer.clear() {
        warnings.push(format!("could not clear the Review display ({error})"));
    }
    let receipt = if mode.json {
        let mut output = batch.receipt_json()?;
        let json_warnings: Vec<_> = capture_warnings.iter().chain(&warnings).collect();
        if !json_warnings.is_empty() {
            output["warnings"] = json!(json_warnings);
        }
        crate::text::to_json_pretty(&output)?
    } else {
        render_permanent_receipt(
            &batch.items,
            &ctx.finding_tag,
            metrics.llm_fallback,
            RenderEnv::stdout(ui),
        )
    };
    let delivered = writeln!(io::stdout().lock(), "{receipt}");
    for warning in warnings {
        let _ = writeln!(io::stderr().lock(), "{}", warning_row(&warning, ui.color));
    }

    let (title, body) = summarize_committed_items(
        &batch.items,
        ctx.project.as_deref(),
        cfg.behavior.notify_task_text,
    );
    send_notification(notify_enabled, &title, &body);
    emit_capture_event(&execution, EventKind::Committed, Some(batch.items.len()));

    // The Markdown brief sync runs after the receipt is printed, so it never delays it.
    let sync_t0 = Instant::now();
    sync_markdown_warn(ctx, tw, mode, ui);
    metrics.ms.sync_md = Some(sync_t0.elapsed().as_millis() as u64);
    metrics.task_calls += tw.call_count();

    let final_record = metrics.into_record(if delivered.is_ok() {
        "ok"
    } else {
        "receipt_error"
    });
    record_perf(state_dir, cfg.behavior.record_metrics, &final_record);
    delivered.map_err(|error|anyhow::anyhow!(
        "Taskwarrior change applied. Receipt could not be written ({error}). Do not repeat the change."
    ))?;
    crate::shutdown::mark_work_completed();
    if mode.timings && !mode.json {
        eprintln!("\n{}", format_timings_waterfall(&final_record, ui.color));
    }

    crate::ui::overlay::handle_overlay_exit(
        mode.overlay,
        cfg.ui.overlay_exit,
        mode.plain || mode.json,
    );
    Ok(())
}

/// Print what a failed commit did save: its receipt on stdout, or with `--json` the one failure
/// document (saved items, the rest, the reason and the retry path). Best effort: the error that
/// follows on stderr says the same.
fn print_failure_receipt(
    failure: &CaptureCommitFailure,
    ctx: &ResolvedContext,
    mode: OutputMode,
    ui: crate::ui::UiContext,
    capture_warnings: &[String],
    warnings: &[String],
) {
    let text = if mode.json {
        let Ok(mut doc) = failure.receipt_json(ctx.project.as_deref()) else {
            return;
        };
        let all: Vec<_> = capture_warnings.iter().chain(warnings).collect();
        if !all.is_empty() {
            doc["warnings"] = json!(all);
        }
        match crate::text::to_json_pretty(&doc) {
            Ok(text) => text,
            Err(_) => return,
        }
    } else if failure.committed_items().is_empty() {
        return;
    } else {
        render_permanent_receipt(
            failure.committed_items(),
            &ctx.finding_tag,
            false,
            RenderEnv::stdout(ui),
        )
    };
    let _ = writeln!(io::stdout().lock(), "{text}");
}
