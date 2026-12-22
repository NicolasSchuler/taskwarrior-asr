//! Resolve durable capture state before emitting receipts and notifications.

use super::{CaptureOutput, OutputMode, preserve_in_flight, remove_in_flight};
use crate::application::workspace::sync_markdown_warn;
use crate::capture_commit::{
    CaptureCommitFailure, CaptureOrigin, CaptureReview, KeptWords, ModelUnavailable,
    OriginalAfterFailure, commit_capture,
};
use crate::config::Config;
use crate::context::ResolvedContext;
use crate::domain::{CommitOptions, StructuredItem};
use crate::in_flight::{INTERRUPTED_STAGE, InFlightCapture};
use crate::llm::LlmError;
use crate::notify::{send_notification, summarize_committed_items};
use crate::perf::presentation::format_timings_waterfall;
use crate::perf::presentation::receipt_badge;
use crate::perf::{RunMetrics, record_perf};
use crate::recovery::store::save_failed_transcript_with_meta;
use crate::shutdown::{stopped_by_signal_error, termination_requested};
use crate::taskwarrior::TaskwarriorClient;
use crate::ui::renderer::InlineRenderer;
use crate::ui::style;
use crate::ui::views::render_permanent_receipt;
use crate::{meeting, recovery};
use chrono::Local;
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

/// Retried writes have a durable input that must be claimed before execution.
#[derive(Clone, Copy)]
pub(crate) enum CaptureSource<'a> {
    Voice,
    Text,
    Retry(&'a Path),
}

impl CaptureSource<'_> {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Voice => "voice",
            Self::Text => "text",
            Self::Retry(_) => "retry",
        }
    }
}

/// Decision D3: keep the words of an unattended capture the language model could not structure
/// for `taskvoice retry` instead of committing them. The in-flight copy moves to `failed/` at
/// stage `llm`; without one, `transcript` is saved with the capture's origin; a capture retried
/// from the queue stays where it is. With `--json`, prints the failure document. Returns the
/// error to exit with.
pub(super) fn keep_unstructured_capture(
    error: LlmError,
    in_flight: Option<InFlightCapture>,
    execution: CaptureExecution<'_>,
    transcript: &str,
    output: CaptureOutput,
    metrics: RunMetrics,
) -> anyhow::Error {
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
        (_, Some(capture)) => match capture.move_to_failed("llm") {
            Ok(saved) => KeptWords::Saved(saved.path().to_path_buf()),
            Err(err) => KeptWords::NotKept(err.to_string()),
        },
        (_, None) => {
            match save_failed_transcript_with_meta(
                state_dir,
                transcript,
                Some(&origin.failed_meta("llm")),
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
    let failure = ModelUnavailable { error, kept };
    if output.mode.json
        && let Ok(doc) = failure.receipt_json(ctx.project.as_deref())
        && let Ok(text) = serde_json::to_string_pretty(&doc)
    {
        let _ = writeln!(io::stdout().lock(), "{text}");
    }
    anyhow::Error::new(failure)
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
    let CaptureOutput {
        mode,
        ui,
        notify_enabled,
    } = output;
    let ReviewedCapture {
        items,
        review,
        annotation_transcript,
        fallback_transcript,
        in_flight,
        source_annotation,
        warnings: capture_warnings,
    } = reviewed;
    if termination_requested() {
        let _ = renderer.clear();
        return Err(preserve_in_flight(
            in_flight,
            INTERRUPTED_STAGE,
            None,
            stopped_by_signal_error(),
        ));
    }
    let commit_opts = CommitOptions::for_capture(cfg, ctx, review, annotation_transcript)
        .with_source_annotation(source_annotation.map(ToString::to_string));
    let transcript_to_save =
        fallback_transcript.map(|original| annotation_transcript.unwrap_or(original));

    // The global retry lock is already held for saved items. Take a meeting
    // lock only after Review, before entering the Taskwarrior journal.
    let session = match origin
        .meeting_id
        .as_deref()
        .map(|id| meeting::lock_session(state_dir, id))
        .transpose()
    {
        Ok(session) => session,
        Err(err) => {
            let _ = renderer.clear();
            return Err(preserve_in_flight(in_flight, "commit", None, err));
        }
    };
    if let Some(recording) = &in_flight
        && let Err(err) = recording.begin_commit()
    {
        let _ = renderer.clear();
        return Err(preserve_in_flight(in_flight, "commit", None, err.into()));
    }
    let claim = match source {
        CaptureSource::Retry(path) => match recovery::RetryClaim::begin(path) {
            Ok(claim) => Some(claim),
            Err(err) => {
                if let Some(ref recording) = in_flight {
                    recording.clear_commit_marker();
                }
                let _ = renderer.clear();
                return Err(preserve_in_flight(in_flight, "commit", None, err.into()));
            }
        },
        _ => None,
    };
    tw.reset_call_count();
    let commit_t0 = Instant::now();
    let committed = commit_capture(
        tw,
        state_dir,
        items,
        &commit_opts,
        source.label(),
        origin,
        transcript_to_save,
    );

    let mut warnings = Vec::new();
    // Retire the input before any fallible presentation. On uncertainty or
    // unsaved partial success, retain the claim for manual reconciliation.
    let mut claim_restore_failed = false;
    if let Some(claim) = claim {
        let transition = match committed.as_ref().map_err(|f| f.original_after_failure()) {
            Err(OriginalAfterFailure::Reconcile) => None,
            Err(OriginalAfterFailure::Keep) => {
                let res = claim.restore();
                if res.is_err() {
                    claim_restore_failed = true;
                }
                Some(res)
            }
            Ok(_) | Err(OriginalAfterFailure::Superseded) => Some(claim.finish()),
        };
        match transition {
            Some(Ok(())) => {}
            Some(Err(err)) => warnings.push(format!(
                "could not finalize saved capture ({err}). Check the failed directory"
            )),
            None => warnings.push(
                "Original input retained outside the retry queue. Check Taskwarrior before recovering it manually."
                    .into(),
            ),
        }
    }

    if let Some(session) = session {
        let items = match &committed {
            Ok(batch) => batch.items.as_slice(),
            Err(failure) => failure.committed_items(),
        };
        let uncertain = committed
            .as_ref()
            .is_err_and(|failure| failure.needs_reconciliation())
            || claim_restore_failed;
        let pending = committed.as_ref().is_err_and(|failure| {
            failure.saved_path().is_some()
                || (!failure.needs_reconciliation() && failure.committed.is_none())
        });
        if let Err(err) = session.record_retry_outcome(items, pending, uncertain) {
            warnings.push(format!(
                "could not update the meeting after the task write ({err:#}). Check the meeting before reprocessing it"
            ));
        }
    }

    let batch = match committed {
        Ok(b) => {
            warnings.extend(remove_in_flight(in_flight));
            b
        }
        Err(failure) => {
            let outcome = if failure.committed.is_some() {
                "commit_partial_error"
            } else {
                "commit_error"
            };
            let _ = renderer.clear();
            // What was saved gets its normal receipt (or the one `--json` document) before the
            // error says what failed and where the rest went.
            print_failure_receipt(&failure, ctx, mode, ui, capture_warnings, &warnings);
            if !failure.committed_items().is_empty() {
                sync_markdown_warn(ctx, tw, mode, ui);
            }
            let failure = match failure.original_after_failure() {
                OriginalAfterFailure::Reconcile => {
                    // Drop leaves a recording with its commit marker for inspection.
                    drop(in_flight);
                    failure.into()
                }
                OriginalAfterFailure::Superseded => {
                    warnings.extend(remove_in_flight(in_flight));
                    failure.into()
                }
                OriginalAfterFailure::Keep => {
                    if let Some(ref recording) = in_flight {
                        recording.clear_commit_marker();
                    }
                    preserve_in_flight(in_flight, "commit", None, failure.into())
                }
            };
            for warning in warnings {
                let _ = writeln!(
                    io::stderr().lock(),
                    "{} {warning}",
                    style::amber(ui.color, "⚠")
                );
            }
            metrics.ms.commit = Some(commit_t0.elapsed().as_millis() as u64);
            metrics.task_calls += tw.call_count();
            record_perf(
                state_dir,
                cfg.behavior.record_metrics,
                &metrics.into_record(outcome),
            );
            return Err(failure);
        }
    };
    metrics.ms.commit = Some(commit_t0.elapsed().as_millis() as u64);
    metrics.items = batch.items.len();

    // The perf badge (which reads `perf.jsonl`) is computed before the frame is cleared, so the
    // receipt replaces it without a gap.
    let perf_badge = (!mode.json).then(|| receipt_badge(state_dir, &metrics, ui.stdout_color));

    if let Err(error) = renderer.clear() {
        warnings.push(format!("could not clear the Review display ({error})"));
    }
    let receipt = if mode.json {
        let mut output = batch.receipt_json()?;
        let json_warnings: Vec<_> = capture_warnings.iter().chain(&warnings).collect();
        if !json_warnings.is_empty() {
            output["warnings"] = json!(json_warnings);
        }
        serde_json::to_string_pretty(&output)?
    } else {
        render_permanent_receipt(
            &batch.items,
            &ctx.finding_tag,
            perf_badge.as_deref(),
            Local::now(),
            ui.stdout_color,
        )
    };
    let delivery = writeln!(io::stdout().lock(), "{receipt}");
    for warning in warnings {
        let _ = writeln!(
            io::stderr().lock(),
            "{} {warning}",
            style::amber(ui.color, "⚠")
        );
    }

    let (title, body) = summarize_committed_items(&batch.items, ctx.project.as_deref());
    send_notification(notify_enabled, &title, &body);

    // The Markdown brief sync runs after the receipt is printed, so it never delays it.
    let sync_t0 = Instant::now();
    sync_markdown_warn(ctx, tw, mode, ui);
    metrics.ms.sync_md = Some(sync_t0.elapsed().as_millis() as u64);
    metrics.task_calls += tw.call_count();

    let final_record = metrics.into_record(if delivery.is_ok() {
        "ok"
    } else {
        "receipt_error"
    });
    record_perf(state_dir, cfg.behavior.record_metrics, &final_record);
    delivery.map_err(|error|anyhow::anyhow!(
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
        match serde_json::to_string_pretty(&doc) {
            Ok(text) => text,
            Err(_) => return,
        }
    } else if failure.committed_items().is_empty() {
        return;
    } else {
        render_permanent_receipt(
            failure.committed_items(),
            &ctx.finding_tag,
            None,
            Local::now(),
            ui.stdout_color,
        )
    };
    let _ = writeln!(io::stdout().lock(), "{text}");
}
