//! Select and recover a saved input in its original workspace.
//!
//! `taskvoice inbox` opens the captures saved after a failure with [`replay_failed_capture`] and
//! discards them with [`discard_failed_capture`]. `retry` is the older command for the same
//! captures: hidden from the help, kept for scripts with its own `--json` and order.

use super::capture::{run_text_string_flow, run_voice_flow};
use super::commit::{CaptureExecution, CaptureSource, ReviewedCapture, commit_and_finalize};
use super::questions::run_ask_flow;
use super::review::{ReviewDecision, ReviewExtras, ReviewRequest, review_items_interactive};
use super::workspace::{export_open_tasks_and_findings, workspace_warning};
use super::{CaptureOutput, CaptureRequest, FlowOutcome, capture_origin};
use crate::application::workspace::emit_context_warning;
use crate::application::{ConfirmationRequired, OutputMode, require_confirmation_possible};
use crate::capture_commit::{CaptureOrigin, CaptureReview};
use crate::cli::{AskArgs, RetryArgs};
use crate::config::Config;
use crate::context::resolve_context;
use crate::domain::{CommitOptions, LeftOut};
use crate::in_flight::promote_orphaned_captures;
use crate::meeting::store::lock_session_for_drop;
use crate::perf::RunMetrics;
use crate::recovery::inbox::{SOURCE_NOTE, entry_name};
use crate::recovery::store::{
    CaptureKind, FailedCapture, FailedCaptureMeta, FailedItemsPayload, RetryLockGuard,
    acquire_retry_lock, delete_failed_capture, failed_capture_preview, failed_dir,
    find_latest_failed_capture, list_failed_captures, load_metadata, meta_path_for, metadata_error,
    newer_format, read_failed_items_payload, saved_capture_time, try_retry_lock,
};
use crate::recovery::{self, inbox_command};
use crate::state::format::NewerFormat;
use crate::taskwarrior::TaskwarriorClient;
use crate::ui::input::read_prompt_line;
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{RenderEnv, Run, fit_width, flow, quote_rows};
use crate::ui::{TerminalGuard, sanitize_display_text, style, warning_row, wrap_for_stderr};
use anyhow::bail;
use chrono::{DateTime, FixedOffset, Local};
use serde_json::json;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::time::Instant;

/// Context passed when reopening saved items in Review: sidecar metadata, an optional
/// changed-targets notice, and any proposals left out when the capture was structured.
#[derive(Default)]
pub(crate) struct SavedReviewExtras<'a> {
    pub(crate) meta: Option<&'a FailedCaptureMeta>,
    pub(crate) notice: Option<String>,
    pub(crate) left_out: &'a [LeftOut],
}

/// Reopen saved items in Review and commit what is confirmed: a retried `.items.json`, or an
/// inbox entry the model already structured. `source` names the claimed file.
pub(crate) fn run_saved_items_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    saved: FailedItemsPayload,
    source: CaptureSource<'_>,
    extras: SavedReviewExtras<'_>,
) -> anyhow::Result<FlowOutcome> {
    let SavedReviewExtras {
        meta,
        notice,
        left_out,
    } = extras;
    let FailedItemsPayload { items, transcript } = saved;
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        explicit_instructions,
        captured_at,
        ..
    } = request;
    let CaptureOutput { mode, ui, .. } = output;
    let meeting_id = meta.and_then(|m| m.meeting_id.as_deref());
    let source_annotation = meta.and_then(|m| m.source_annotation.as_deref());
    let mut metrics = RunMetrics::new(source.label());
    let ctx_t0 = Instant::now();
    let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, !mode.dry_run);
    metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
    metrics.project = ctx.project.clone();
    emit_context_warning(&ctx, mode, ui);

    let tw = TaskwarriorClient::default();
    let mut failures = Vec::new();
    let snapshot_start = Instant::now();
    let (open_tasks, recent_findings) =
        export_open_tasks_and_findings(&tw, &ctx, ui.is_tty && !mode.yes, &mut failures);
    metrics.ms.snapshot = Some(snapshot_start.elapsed().as_millis() as u64);
    metrics.task_calls += tw.call_count();
    let workspace_warning = match (notice, workspace_warning(&failures)) {
        (Some(notice), Some(warning)) => Some(format!("{notice} · {warning}")),
        (notice, warning) => notice.or(warning),
    };

    // Items saved after Review carry the transcript their tasks would have been annotated with.
    let commit_opts =
        CommitOptions::for_capture(cfg, &ctx, CaptureReview::Confirmed, transcript.as_deref())
            .with_source_annotation(source_annotation.map(ToString::to_string));
    let origin = CaptureOrigin {
        meeting_id: meeting_id.map(ToString::to_string),
        ..capture_origin(
            &ctx,
            cwd,
            explicit_instructions,
            captured_at.unwrap_or_else(|| Local::now().fixed_offset()),
        )
    };

    let mut renderer = InlineRenderer::new(ui);
    let mut guard = TerminalGuard::enter(ui)?;
    let decision = review_items_interactive(
        &mut renderer,
        &mut guard,
        items,
        ReviewRequest {
            cfg,
            state_dir,
            ctx: &ctx,
            commit_opts: &commit_opts,
            open_tasks: &open_tasks,
            recent_findings: &recent_findings,
            transcript_preview: transcript.as_deref(),
            combined_warning: workspace_warning.as_deref(),
            mode,
            ui,
            allow_rerecord: false,
            audio_stages: false,
            extras: ReviewExtras {
                proposed_from: source_annotation.and_then(|note| note.strip_prefix(SOURCE_NOTE)),
                clipboard: source_annotation
                    .and_then(|note| note.strip_prefix(super::clipboard::PREFIX)),
                leaving: source.leaving(),
                left_out,
                ..ReviewExtras::default()
            },
        },
    );

    match decision {
        Ok(ReviewDecision::Commit {
            items: selected,
            transcript: edited_transcript,
            review,
        }) => {
            guard.restore();
            let capture_warnings: Vec<String> = workspace_warning.into_iter().collect();
            commit_and_finalize(
                &mut renderer,
                CaptureExecution {
                    cfg,
                    ctx: &ctx,
                    state_dir,
                    origin: &origin,
                    tw: &tw,
                    source,
                },
                ReviewedCapture {
                    items: &selected,
                    review,
                    annotation_transcript: edited_transcript.as_deref(),
                    fallback_transcript: None,
                    in_flight: None,
                    source_annotation,
                    warnings: &capture_warnings,
                },
                output,
                metrics,
            )?;
            Ok(FlowOutcome::Committed)
        }
        Ok(ReviewDecision::Cancel | ReviewDecision::ReRecord) => {
            renderer.clear()?;
            guard.restore();
            if !mode.json && !mode.dry_run {
                eprintln!(
                    "{}",
                    style::muted(ui.color, &wrap_for_stderr(source.not_saved(), 0))
                );
            }
            Ok(FlowOutcome::Cancelled)
        }
        Err(err) => {
            renderer.clear()?;
            guard.restore();
            Err(err)
        }
    }
}

fn select_failed_capture(
    state_dir: &Path,
    selector: Option<&str>,
) -> anyhow::Result<Option<FailedCapture>> {
    let Some(raw) = selector.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(find_latest_failed_capture(state_dir));
    };
    let captures = list_failed_captures(state_dir);
    let mut matches = Vec::new();
    for cap in captures {
        if entry_name(cap.path()).starts_with(raw) {
            matches.push(cap);
        }
    }
    match matches.len() {
        0 => bail!("no saved failed capture matching `{raw}` (run `taskvoice inbox --list`)"),
        1 => Ok(matches.into_iter().next()),
        n => bail!(
            "ambiguous failed capture selector `{raw}` matched {n} files; pass a longer prefix"
        ),
    }
}

/// Whether a saved capture is a spoken `ask` question rather than a capture for tasks.
pub(super) fn is_saved_question(capture: &FailedCapture, meta: Option<&FailedCaptureMeta>) -> bool {
    matches!(capture, FailedCapture::AudioWav(_))
        && meta.is_some_and(FailedCaptureMeta::is_question)
}

/// What `retry --list` calls a saved capture: `question` for a spoken `ask` question, else its
/// kind (`audio`, `transcript`, `items`).
fn retry_label(capture: &FailedCapture, meta: Option<&FailedCaptureMeta>) -> &'static str {
    if is_saved_question(capture, meta) {
        "question"
    } else {
        capture.kind_label()
    }
}

/// `taskvoice retry`: list, drop, or replay a saved failed capture.
///
/// Steps: take `retry.lock` and surface captures needing attention ([`prepare_retry`]), then
/// either [`list_saved_captures`], or select one, read its sidecar ([`load_retry_meta`]) and
/// [`drop_saved_capture`] or [`replay_failed_capture`].
pub(crate) async fn run_retry_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &RetryArgs,
) -> anyhow::Result<()> {
    let CaptureOutput { mode, ui, .. } = output;
    let _lock = prepare_retry(request.state_dir, output, args.list)?;
    if args.list {
        return list_saved_captures(request.state_dir, output);
    }

    let Some(capture) = select_failed_capture(request.state_dir, args.id.as_deref())? else {
        let mut out = io::stdout().lock();
        if mode.json {
            writeln!(out, "{{\"retried\": null}}")?;
        } else {
            writeln!(out, "No failed captures to retry.")?;
        }
        return Ok(());
    };
    let meta = load_retry_meta(&capture, args.drop, output)?;
    if args.drop {
        return drop_saved_capture(request.state_dir, &capture, meta.as_ref(), args, output);
    }
    let name = sanitize_display_text(&entry_name(capture.path()));
    let doing = if is_saved_question(&capture, meta.as_ref()) {
        "Asking saved question"
    } else {
        "Retrying"
    };
    replay_failed_capture(request, output, &capture, meta.as_ref(), |project| {
        eprintln!(
            "{} {doing} {name}{}",
            style::cyan(ui.color, "↻"),
            project.map(|p| format!(" [{p}]")).unwrap_or_default()
        );
    })
    .await
    .map(|_| ())
}

/// Send a capture saved after a failure through the steps it still needs, in the scope it was
/// captured in, and end in Review (or, for a spoken question, in its answer). The caller holds
/// `retry.lock` and read `meta` with [`load_retry_meta`].
///
/// `announce` says what is opened, with the project it is replayed for, once nothing stands in the
/// way any more; `--json` stays silent. The capture is claimed before the first write and leaves
/// the queue only when it was saved; leaving Review keeps it.
pub(super) async fn replay_failed_capture(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    capture: &FailedCapture,
    meta: Option<&FailedCaptureMeta>,
    announce: impl FnOnce(Option<&str>),
) -> anyhow::Result<FlowOutcome> {
    let CaptureOutput { mode, ui, .. } = output;
    let question = is_saved_question(capture, meta);
    if question && mode.dry_run {
        bail!(
            "`retry --dry-run` previews the items a saved capture proposes, and `{}` is a spoken question, which proposes none; run `{}` to ask it",
            sanitize_display_text(&entry_name(capture.path())),
            sanitize_display_text(&inbox_command(capture.path()))
        );
    }
    // Answering a question commits nothing, so only captures need a way to confirm.
    if !question {
        require_confirmation_possible(mode, ui, "open the saved capture")?;
    }
    let clipboard = if question {
        None
    } else {
        saved_clipboard(capture, meta, mode)?
    };
    let scope = retry_scope(&request, meta);
    if !mode.json {
        announce(scope.project);
    }
    let retry_cfg = scope.config(request.cfg);
    let mut saved = scope.request(
        &request,
        &retry_cfg,
        saved_capture_time(capture.path(), meta),
    );
    saved.clipboard = clipboard;
    let outcome = match capture {
        FailedCapture::AudioWav(path) if question => {
            let ask = AskArgs {
                question: Vec::new(),
                all: false,
                file: Some(path.clone()),
                sources: false,
            };
            run_ask_flow(saved, output, &ask).await
        }
        FailedCapture::AudioWav(path) => {
            run_voice_flow(saved, output, Some(path), CaptureSource::Retry(path)).await
        }
        FailedCapture::Transcript(path) => {
            let text = fs::read_to_string(path)?;
            run_text_string_flow(saved, output, &text, CaptureSource::Retry(path)).await
        }
        FailedCapture::Items(path) => run_saved_items_flow(
            saved,
            output,
            read_failed_items_payload(path)?,
            CaptureSource::Retry(path),
            SavedReviewExtras {
                meta,
                ..SavedReviewExtras::default()
            },
        ),
    }?;
    match outcome {
        // Only a spoken question has no mutation and therefore no claim.
        FlowOutcome::Committed if question => delete_failed_capture(capture.path())?,
        FlowOutcome::Committed => {}
        // Review said that the capture stays; a question before its answer did not.
        FlowOutcome::Cancelled if question && !mode.json => eprintln!(
            "{}",
            style::muted(ui.color, "The question stays in the inbox.")
        ),
        FlowOutcome::Cancelled => {}
    }
    Ok(outcome)
}

/// Take `retry.lock` for a command that changes a waiting capture. Another taskvoice may hold it
/// for as long as its Review is open, so this says what it waits for.
pub(super) fn lock_waiting_captures(
    state_dir: &Path,
    output: CaptureOutput,
) -> anyhow::Result<RetryLockGuard> {
    let lock = match try_retry_lock(state_dir)? {
        Some(lock) => lock,
        None => {
            if !output.mode.json {
                let waiting = "Another taskvoice has a waiting capture open. This command goes on when that one is done; Ctrl-C stops it.";
                eprintln!(
                    "{}",
                    style::muted(output.ui.color, &wrap_for_stderr(waiting, 0))
                );
            }
            acquire_retry_lock(state_dir)?
        }
    };
    if crate::shutdown::termination_requested() {
        return Err(crate::shutdown::stopped_by_signal_error());
    }
    Ok(lock)
}

/// Take `retry.lock` (waiting for it, or only if free for `--list`), name captures that need a
/// Taskwarrior check, and make captures whose process died retryable. Captures still being
/// processed stay invisible. `None` when `--list` found the lock taken: claims in progress are
/// then not reported as needing a check.
pub(super) fn prepare_retry(
    state_dir: &Path,
    output: CaptureOutput,
    list_only: bool,
) -> anyhow::Result<Option<RetryLockGuard>> {
    let lock = if list_only {
        try_retry_lock(state_dir)?
    } else {
        Some(lock_waiting_captures(state_dir, output)?)
    };
    for path in recovery::pending_checks(state_dir) {
        if lock.is_none() && path.extension().is_some_and(|ext| ext == "committing") {
            continue;
        }
        let check = format!(
            "A save was interrupted: check in Taskwarrior what of it is there. The words are in {}; the inbox leaves it out, so that nothing is saved twice.",
            path.display()
        );
        eprintln!("{}", warning_row(&check, output.ui.color));
    }
    // A dry run leaves interrupted captures where they are: it writes nothing.
    let promoted = if output.mode.dry_run {
        Vec::new()
    } else {
        promote_orphaned_captures(state_dir)
    };
    for promoted in promoted {
        match promoted {
            Ok(capture) if !output.mode.json => {
                let recovered = format!(
                    "Recovered interrupted capture {}",
                    sanitize_display_text(&entry_name(capture.path()))
                );
                eprintln!(
                    "{} {}",
                    style::cyan(output.ui.color, "↻"),
                    wrap_for_stderr(&recovered, 2)
                );
            }
            Ok(_) => {}
            Err(err) => eprintln!("{}", warning_row(&err.to_string(), output.ui.color)),
        }
    }
    Ok(lock)
}

/// `retry --list`: every saved capture with its kind, stage and project, or why its sidecar
/// cannot be read.
fn list_saved_captures(state_dir: &Path, output: CaptureOutput) -> anyhow::Result<()> {
    let CaptureOutput { mode, ui, .. } = output;
    let mut out = io::stdout().lock();
    let captures = list_failed_captures(state_dir);
    if mode.json {
        let entries: Vec<_> = captures
            .iter()
            .map(|c| {
                let mut entry = match load_metadata(&meta_path_for(c.path())) {
                    Ok(meta) => json!({
                        "kind": c.kind_label(),
                        "path": c.path(),
                        "step": meta.as_ref().map(|m| m.stage.failed_step()),
                        "meta": meta,
                    }),
                    Err(err) => json!({
                        "kind": c.kind_label(),
                        "path": c.path(),
                        "meta": serde_json::Value::Null,
                        "meta_error": err.to_string(),
                    }),
                };
                entry["name"] = json!(entry_name(c.path()));
                entry["preview"] = json!(failed_capture_preview(c));
                entry
            })
            .collect();
        writeln!(out, "{}", crate::text::to_json_pretty(&entries)?)?;
        return Ok(());
    }
    if captures.is_empty() {
        writeln!(out, "No failed captures saved.")?;
        return Ok(());
    }
    writeln!(
        out,
        "{} ({} saved in {})",
        style::cyan(ui.stdout_color, "◆ Saved failed captures"),
        captures.len(),
        failed_dir(state_dir).display()
    )?;
    let width = RenderEnv::stdout(ui).width;
    for c in captures {
        let (label, detail) = list_entry(&c);
        let lead = format!(
            "  [{label}] {}  ",
            sanitize_display_text(&entry_name(c.path()))
        );
        let detail = sanitize_display_text(&detail);
        let runs = [Run::words(&detail, style::muted).gap(0)];
        for row in flow(&lead, &runs, 6, width, ui.stdout_color) {
            writeln!(out, "{row}")?;
        }
        if let Some(preview) = failed_capture_preview(&c) {
            let preview = sanitize_display_text(&preview);
            writeln!(
                out,
                "      {}",
                fit_width(&preview, width.saturating_sub(6).max(12))
            )?;
        }
    }
    writeln!(
        out,
        "{}",
        style::muted(
            ui.stdout_color,
            "  `taskvoice inbox NAME` opens one, `taskvoice inbox` the oldest"
        )
    )?;
    Ok(())
}

/// The label and detail `retry --list` prints for one saved capture.
fn list_entry(capture: &FailedCapture) -> (&'static str, String) {
    match load_metadata(&meta_path_for(capture.path())) {
        Ok(meta) => {
            let label = retry_label(capture, meta.as_ref());
            let detail = meta
                .map(|m| {
                    format!(
                        "{} · {}",
                        m.stage.failed_step(),
                        m.project
                            .as_deref()
                            .map_or_else(|| "no project".to_string(), |p| format!("proj:{p}"))
                    )
                })
                .unwrap_or_else(|| "no metadata".to_string());
            (label, detail)
        }
        Err(err) if newer_format(&err).is_some() => (
            capture.kind_label(),
            "saved by a newer taskvoice".to_string(),
        ),
        Err(_) => (capture.kind_label(), "invalid metadata".to_string()),
    }
}

/// The selected capture's sidecar. A sidecar that cannot be read, or a capture kind only a newer
/// taskvoice knows, stops a replay; `--drop` warns and goes on, so such a capture can still be
/// removed.
pub(super) fn load_retry_meta(
    capture: &FailedCapture,
    dropping: bool,
    output: CaptureOutput,
) -> anyhow::Result<Option<FailedCaptureMeta>> {
    let meta = match load_metadata(&meta_path_for(capture.path())) {
        Ok(meta) => meta,
        Err(err) if dropping => {
            eprintln!("{}", warning_row(&err.to_string(), output.ui.color));
            None
        }
        Err(err) => return Err(metadata_error(err)),
    };
    if let Some(newer) = newer_kind(capture, meta.as_ref()).filter(|_| !dropping) {
        return Err(newer.into());
    }
    Ok(meta)
}

/// Why a capture of a kind only a newer taskvoice knows cannot be opened, or `None` for the kinds
/// this one knows.
pub(super) fn newer_kind(
    capture: &FailedCapture,
    meta: Option<&FailedCaptureMeta>,
) -> Option<NewerFormat> {
    let CaptureKind::Other(kind) = &meta?.kind else {
        return None;
    };
    Some(NewerFormat {
        file: capture.path().to_path_buf(),
        what: "the saved capture".into(),
        detail: format!("capture kind `{}`", sanitize_display_text(kind)),
    })
}

/// `retry --drop`: confirm when no name was given, then [`discard_failed_capture`].
fn drop_saved_capture(
    state_dir: &Path,
    capture: &FailedCapture,
    meta: Option<&FailedCaptureMeta>,
    args: &RetryArgs,
    output: CaptureOutput,
) -> anyhow::Result<()> {
    let CaptureOutput { mode, ui, .. } = output;
    let explicit_selector = args
        .id
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    if !explicit_selector && !mode.yes && !confirm_drop(capture, meta, output)? {
        eprintln!("{}", style::muted(ui.color, "Nothing was discarded."));
        return Ok(());
    }
    discard_failed_capture(state_dir, capture, meta)?;
    let mut out = io::stdout().lock();
    if mode.json {
        writeln!(
            out,
            "{}",
            crate::text::to_json_pretty(&json!({
                "dropped": capture.path(),
                "kind": capture.kind_label(),
            }))?
        )?;
    } else {
        writeln!(
            out,
            "{} Dropped saved {} {}",
            style::green(ui.stdout_color, "✓"),
            if is_saved_question(capture, meta) {
                "question"
            } else {
                "capture"
            },
            capture.path().display()
        )?;
    }
    Ok(())
}

/// Delete a capture saved after a failure for good, with its sidecar, and clear its meeting's
/// pending retry. The caller holds `retry.lock`.
pub(super) fn discard_failed_capture(
    state_dir: &Path,
    capture: &FailedCapture,
    meta: Option<&FailedCaptureMeta>,
) -> anyhow::Result<()> {
    let session = meta
        .and_then(|m| m.meeting_id.as_deref())
        .map(|id| lock_session_for_drop(state_dir, id))
        .transpose()?
        .flatten();
    if crate::shutdown::termination_requested() {
        return Err(crate::shutdown::stopped_by_signal_error());
    }
    // Remove the retryable capture file first, immediately clear the meeting's pending_retry
    // flag so a sidecar unlink error cannot strand the meeting, then remove `.meta.json`.
    fs::remove_file(capture.path())?;
    if let Some(session) = session {
        session.record_committed(&[], false)?;
    }
    if let Err(err) = fs::remove_file(meta_path_for(capture.path()))
        && err.kind() != io::ErrorKind::NotFound
    {
        return Err(err.into());
    }
    Ok(())
}

/// Ask before dropping the newest capture when no name was given. Refuses with
/// [`ConfirmationRequired`] when it cannot ask (no terminal, or `--json`).
fn confirm_drop(
    capture: &FailedCapture,
    meta: Option<&FailedCaptureMeta>,
    output: CaptureOutput,
) -> anyhow::Result<bool> {
    let summary = drop_summary(capture, meta);
    if !output.ui.can_prompt || output.mode.json {
        return Err(ConfirmationRequired(format!(
            "refusing to drop newest {summary} without a name or confirmation (name it with `{} --drop`, or pass `--yes`)",
            sanitize_display_text(&inbox_command(capture.path()))
        ))
        .into());
    }
    if let Some(words) = failed_capture_preview(capture) {
        let words = sanitize_display_text(&words);
        for row in quote_rows(&words, usize::MAX, output.ui.width, output.ui.color) {
            eprintln!("{row}");
        }
    }
    eprint!("Drop newest {summary}? [y/N]: ");
    let _ = io::stderr().flush();
    let answer = read_prompt_line()?;
    let trimmed = answer.trim().to_ascii_lowercase();
    Ok(!answer.is_empty() && (trimmed == "y" || trimmed == "yes"))
}

/// How the drop prompt names a capture: what it is, its file name, kind, stage and project, all
/// passed through [`sanitize_display_text`].
fn drop_summary(capture: &FailedCapture, meta: Option<&FailedCaptureMeta>) -> String {
    let what = if is_saved_question(capture, meta) {
        "question"
    } else {
        "capture"
    };
    let name = capture
        .path()
        .file_name()
        .and_then(|s| s.to_str())
        .map(sanitize_display_text)
        .unwrap_or_else(|| capture.path().display().to_string());
    let mut details = vec![capture.kind_label().to_string()];
    if let Some(m) = meta {
        details.push(sanitize_display_text(m.stage.failed_step()));
        if let Some(ref p) = m.project {
            details.push(format!("proj:{}", sanitize_display_text(p)));
        }
    }
    format!("saved {what} `{name}` ({})", details.join(", "))
}

/// The `--clipboard` text a capture was kept with before its commit, for Review to show and the
/// new tasks to get. `--yes` skips Review, so such a capture is refused and stays queued:
/// committing it without the text would lose the text with the saved capture.
fn saved_clipboard<'a>(
    capture: &FailedCapture,
    meta: Option<&'a FailedCaptureMeta>,
    mode: OutputMode,
) -> anyhow::Result<Option<&'a str>> {
    let clipboard = meta.and_then(|meta| meta.clipboard.as_deref());
    if clipboard.is_some() && mode.yes {
        bail!(
            "`{}` was saved with clipboard text, which only Review can attach, so `--yes` left it where it is: run `{}` without `--yes`",
            sanitize_display_text(&entry_name(capture.path())),
            sanitize_display_text(&inbox_command(capture.path()))
        );
    }
    Ok(clipboard)
}

/// Where and for which project a saved capture is replayed.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct RetryScope<'a> {
    /// `--project`, else the project the capture was saved with.
    pub(super) project: Option<&'a str>,
    /// Stay global: `--no-project`, or the capture was saved without a project and no
    /// `--project` was given, so retrying inside a Git repository does not bind it to one.
    pub(super) global: bool,
    /// `-i/--instructions`, else the instructions the capture was saved with.
    pub(super) instructions: Option<&'a str>,
    /// The directory the capture was started from while it still exists, else the current one.
    pub(super) cwd: &'a Path,
}

impl<'a> RetryScope<'a> {
    /// The config to replay with: repository detection off for a global capture.
    pub(super) fn config(&self, cfg: &Config) -> Config {
        let mut replay = cfg.clone();
        if self.global {
            replay.behavior.auto_detect_repo = false;
        }
        replay
    }

    /// `request` in this scope, with `cfg` from [`Self::config`], dated `captured_at`: relative
    /// dates resolve from when the words were spoken, not from now.
    pub(super) fn request<'r>(
        &self,
        request: &CaptureRequest<'r>,
        cfg: &'r Config,
        captured_at: DateTime<FixedOffset>,
    ) -> CaptureRequest<'r>
    where
        'a: 'r,
    {
        CaptureRequest {
            cfg,
            cwd: self.cwd,
            explicit_project: self.project,
            explicit_instructions: self.instructions,
            captured_at: Some(captured_at),
            ..*request
        }
    }
}

pub(super) fn retry_scope<'a>(
    request: &CaptureRequest<'a>,
    meta: Option<&'a FailedCaptureMeta>,
) -> RetryScope<'a> {
    let project = if request.no_project {
        None
    } else {
        request
            .explicit_project
            .or_else(|| meta.and_then(|m| m.project.as_deref()))
    };
    let global = request.no_project
        || (request.explicit_project.is_none() && meta.is_some_and(|m| m.project.is_none()));
    let instructions = request
        .explicit_instructions
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| meta.and_then(|m| m.instructions.as_deref()));
    let cwd = meta
        .map(|m| m.cwd.as_path())
        .filter(|p| p.is_dir())
        .unwrap_or(request.cwd);
    RetryScope {
        project,
        global,
        instructions,
        cwd,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::recovery::store::CaptureStage;
    use chrono::Utc;
    use std::path::PathBuf;

    fn meta(project: Option<&str>, cwd: &Path, instructions: Option<&str>) -> FailedCaptureMeta {
        FailedCaptureMeta {
            project: project.map(str::to_string),
            cwd: cwd.to_path_buf(),
            stage: CaptureStage::Llm,
            created_at: Utc::now(),
            instructions: instructions.map(str::to_string),
            meeting_id: None,
            source_annotation: None,
            clipboard: None,
            captured_at: None,
            kind: CaptureKind::Tasks,
        }
    }

    fn request<'a>(cfg: &'a Config, cwd: &'a Path) -> CaptureRequest<'a> {
        CaptureRequest {
            cfg,
            state_dir: cwd,
            cwd,
            explicit_project: None,
            no_project: false,
            explicit_instructions: None,
            allow_fallback: false,
            llm_set_up: true,
            captured_at: None,
            clipboard: None,
        }
    }

    #[test]
    fn a_retry_runs_where_and_for_whom_the_capture_was_saved_unless_told_otherwise() {
        let cfg = Config::default();
        let here = tempfile::TempDir::new().unwrap();
        let there = tempfile::TempDir::new().unwrap();
        let saved = meta(Some("paper"), there.path(), Some("saved words"));

        let scope = retry_scope(&request(&cfg, here.path()), Some(&saved));
        assert_eq!(
            scope,
            RetryScope {
                project: Some("paper"),
                global: false,
                instructions: Some("saved words"),
                cwd: there.path(),
            }
        );

        // Flags win; blank instructions fall back to the saved ones.
        let flags = CaptureRequest {
            explicit_project: Some("thesis"),
            explicit_instructions: Some("  "),
            ..request(&cfg, here.path())
        };
        let scope = retry_scope(&flags, Some(&saved));
        assert_eq!(scope.project, Some("thesis"));
        assert_eq!(scope.instructions, Some("saved words"));

        // `--no-project` drops both the flag and the saved project.
        let global = CaptureRequest {
            no_project: true,
            ..flags
        };
        let scope = retry_scope(&global, Some(&saved));
        assert_eq!((scope.project, scope.global), (None, true));
    }

    #[test]
    fn a_capture_saved_without_a_project_stays_global_and_a_vanished_directory_falls_back() {
        let cfg = Config::default();
        let here = tempfile::TempDir::new().unwrap();
        let gone = PathBuf::from("/nonexistent/taskvoice/retry/cwd");
        let saved = meta(None, &gone, None);

        let scope = retry_scope(&request(&cfg, here.path()), Some(&saved));
        assert_eq!(
            scope,
            RetryScope {
                project: None,
                global: true,
                instructions: None,
                cwd: here.path(),
            }
        );
        // `--project` binds it again; no sidecar means the current directory and repository.
        let bound = CaptureRequest {
            explicit_project: Some("paper"),
            ..request(&cfg, here.path())
        };
        assert!(!retry_scope(&bound, Some(&saved)).global);
        let scope = retry_scope(&request(&cfg, here.path()), None);
        assert_eq!((scope.project, scope.global), (None, false));
    }

    #[test]
    fn the_drop_prompt_neutralizes_control_characters_from_the_sidecar() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("20261222-120000.wav");
        let capture = FailedCapture::AudioWav(path);
        let saved_meta = FailedCaptureMeta {
            stage: CaptureStage::from("asr\u{1b}[2J"),
            ..meta(Some("paper\u{7}"), dir.path(), None)
        };
        let summary = drop_summary(&capture, Some(&saved_meta));
        assert!(
            summary.starts_with("saved capture `20261222-120000.wav` (audio"),
            "{summary}"
        );
        assert!(
            !summary.contains('\u{1b}') && !summary.contains('\u{7}'),
            "{summary}"
        );
    }
}
