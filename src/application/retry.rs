//! Select and recover a saved input in its original workspace.

use super::capture::{run_text_string_flow, run_voice_flow};
use super::commit::{CaptureExecution, CaptureSource, ReviewedCapture, commit_and_finalize};
use super::questions::run_ask_flow;
use super::review::{ReviewDecision, ReviewRequest, review_items_interactive};
use super::workspace::{export_open_tasks_and_findings, workspace_warning};
use super::{CaptureOutput, CaptureRequest, FlowOutcome, capture_origin};
use crate::application::workspace::emit_context_warning;
use crate::application::{ConfirmationRequired, require_confirmation_possible};
use crate::capture_commit::{CaptureOrigin, CaptureReview};
use crate::cli::{AskArgs, RetryArgs};
use crate::context::resolve_context;
use crate::domain::{CommitOptions, StructuredItem};
use crate::in_flight::promote_orphaned_captures;
use crate::meeting::store::lock_session_for_drop;
use crate::perf::RunMetrics;
use crate::recovery;
use crate::recovery::store::{
    CaptureKind, FailedCapture, FailedCaptureMeta, acquire_retry_lock, delete_failed_capture,
    find_latest_failed_capture, list_failed_captures, load_metadata, meta_path_for, metadata_error,
    newer_format, read_failed_items, saved_capture_time, try_retry_lock,
};
use crate::state::format::NewerFormat;
use crate::taskwarrior::TaskwarriorClient;
use crate::ui::input::read_prompt_line;
use crate::ui::renderer::InlineRenderer;
use crate::ui::{TerminalGuard, sanitize_display_text, style};
use anyhow::bail;
use chrono::Local;
use serde_json::json;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::time::Instant;

fn run_items_retry_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    items: Vec<StructuredItem>,
    path: &Path,
    meta: Option<&FailedCaptureMeta>,
) -> anyhow::Result<FlowOutcome> {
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
    let mut metrics = RunMetrics::new("retry");
    let ctx_t0 = Instant::now();
    let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, true);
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
    let workspace_warning = workspace_warning(&failures);

    let commit_opts = CommitOptions::for_capture(cfg, &ctx, CaptureReview::Confirmed, None)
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
            transcript_preview: None,
            combined_warning: workspace_warning.as_deref(),
            mode,
            ui,
            allow_rerecord: false,
            audio_stages: false,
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
                    source: CaptureSource::Retry(path),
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
            if !mode.json {
                eprintln!("{}", style::dim(ui.color, "Cancelled."));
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
        let fname = cap
            .path()
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if fname == raw || fname.starts_with(raw) {
            matches.push(cap);
        }
    }
    match matches.len() {
        0 => bail!("no saved failed capture matching `{raw}` (run `taskvoice retry --list`)"),
        1 => Ok(matches.into_iter().next()),
        n => bail!(
            "ambiguous failed capture selector `{raw}` matched {n} files; pass a longer prefix"
        ),
    }
}

/// Whether a saved capture is a spoken `ask` question rather than a capture for tasks.
fn is_saved_question(capture: &FailedCapture, meta: Option<&FailedCaptureMeta>) -> bool {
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

pub(crate) async fn run_retry_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &RetryArgs,
) -> anyhow::Result<()> {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        no_project,
        explicit_instructions,
        allow_fallback,
        ..
    } = request;
    let CaptureOutput { mode, ui, .. } = output;
    let lock = if args.list {
        try_retry_lock(state_dir)?
    } else {
        Some(acquire_retry_lock(state_dir)?)
    };
    if crate::shutdown::termination_requested() {
        return Err(crate::shutdown::stopped_by_signal_error());
    }
    for path in recovery::pending_checks(state_dir) {
        if lock.is_none() && path.extension().is_some_and(|ext| ext == "committing") {
            continue;
        }
        eprintln!(
            "Check Taskwarrior before manually recovering {}. It is excluded from automatic retry.",
            path.display()
        );
    }
    // Captures whose process died while handling them become retryable; captures still being
    // processed stay invisible.
    for promoted in promote_orphaned_captures(state_dir) {
        match promoted {
            Ok(capture) if !mode.json => eprintln!(
                "{} Recovered interrupted capture {}",
                style::cyan(ui.color, "↻"),
                capture.path().display()
            ),
            Ok(_) => {}
            Err(err) => eprintln!("{} {err}", style::amber(ui.color, "⚠")),
        }
    }

    if args.list {
        let mut out = io::stdout().lock();
        let captures = list_failed_captures(state_dir);
        if mode.json {
            let entries: Vec<_> = captures
                .iter()
                .map(|c| match load_metadata(&meta_path_for(c.path())) {
                    Ok(meta) => json!({
                        "kind": c.kind_label(),
                        "path": c.path(),
                        "meta": meta,
                    }),
                    Err(err) => json!({
                        "kind": c.kind_label(),
                        "path": c.path(),
                        "meta": serde_json::Value::Null,
                        "meta_error": err.to_string(),
                    }),
                })
                .collect();
            writeln!(out, "{}", serde_json::to_string_pretty(&entries)?)?;
        } else if captures.is_empty() {
            writeln!(out, "No failed captures saved.")?;
        } else {
            writeln!(
                out,
                "{} ({} saved)",
                style::cyan_bold(ui.stdout_color, "◆ Saved failed captures"),
                captures.len()
            )?;
            for c in captures {
                let (label, detail) = match load_metadata(&meta_path_for(c.path())) {
                    Ok(meta) => {
                        let label = retry_label(&c, meta.as_ref());
                        let detail = meta
                            .map(|m| {
                                format!(
                                    "stage:{} · proj:{}",
                                    m.stage,
                                    m.project.as_deref().unwrap_or("global")
                                )
                            })
                            .unwrap_or_else(|| "no metadata".to_string());
                        (label, detail)
                    }
                    Err(err) if newer_format(&err).is_some() => {
                        (c.kind_label(), "saved by a newer taskvoice".to_string())
                    }
                    Err(_) => (c.kind_label(), "invalid metadata".to_string()),
                };
                writeln!(
                    out,
                    "  [{label}] {}  {}",
                    c.path().display(),
                    style::dim(ui.stdout_color, &sanitize_display_text(&detail))
                )?;
            }
        }
        return Ok(());
    }

    let Some(capture) = select_failed_capture(state_dir, args.id.as_deref())? else {
        let mut out = io::stdout().lock();
        if mode.json {
            writeln!(out, "{{\"retried\": null}}")?;
        } else {
            writeln!(out, "No failed captures to retry.")?;
        }
        return Ok(());
    };

    let meta = match load_metadata(&meta_path_for(capture.path())) {
        Ok(meta) => meta,
        Err(err) if args.drop => {
            eprintln!("{} {err}", style::amber(ui.color, "⚠"));
            None
        }
        Err(err) => return Err(metadata_error(err)),
    };
    // A capture kind a newer taskvoice saved: only that version knows how to retry it.
    if let Some(CaptureKind::Other(kind)) = meta.as_ref().map(|m| &m.kind)
        && !args.drop
    {
        return Err(NewerFormat {
            file: capture.path().to_path_buf(),
            what: "the saved capture".into(),
            detail: format!("capture kind `{}`", sanitize_display_text(kind)),
        }
        .into());
    }
    let question = is_saved_question(&capture, meta.as_ref());

    if args.drop {
        let explicit_selector = args
            .id
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        if !explicit_selector && !mode.yes {
            let what = if question { "question" } else { "capture" };
            let name = capture
                .path()
                .file_name()
                .and_then(|s| s.to_str())
                .map(sanitize_display_text)
                .unwrap_or_else(|| capture.path().display().to_string());
            let mut details = vec![capture.kind_label().to_string()];
            if let Some(ref m) = meta {
                details.push(format!("stage:{}", sanitize_display_text(m.stage.as_str())));
                if let Some(ref p) = m.project {
                    details.push(format!("proj:{}", sanitize_display_text(p)));
                }
            }
            let summary = format!("saved {what} `{name}` ({})", details.join(", "));
            if !ui.can_prompt || mode.json {
                return Err(ConfirmationRequired(format!(
                    "refusing to drop newest {summary} without a name or confirmation (pass a NAME from `taskvoice retry --list`, or `--yes`)"
                ))
                .into());
            }
            eprint!("Drop newest {summary}? [y/N]: ");
            let _ = io::stderr().flush();
            let answer = read_prompt_line()?;
            let trimmed = answer.trim().to_ascii_lowercase();
            if answer.is_empty() || (trimmed != "y" && trimmed != "yes") {
                eprintln!("{}", style::dim(ui.color, "Cancelled."));
                return Ok(());
            }
        }
        let session = meta
            .as_ref()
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
        let mut out = io::stdout().lock();
        if mode.json {
            writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&json!({
                    "dropped": capture.path(),
                    "kind": capture.kind_label(),
                }))?
            )?;
        } else {
            writeln!(
                out,
                "{} Dropped saved {} {}",
                style::green(ui.stdout_color, "✓"),
                if question { "question" } else { "capture" },
                capture.path().display()
            )?;
        }
        return Ok(());
    }

    // Answering a question commits nothing, so only captures need a way to confirm.
    if !question {
        require_confirmation_possible(mode, ui, "retry the saved capture")?;
    }

    let retry_project = if no_project {
        None
    } else {
        explicit_project.or_else(|| meta.as_ref().and_then(|m| m.project.as_deref()))
    };
    // Preserve global scope when `--no-project` is passed or when the original capture explicitly
    // recorded `project: None`, so retrying inside a Git repo does not silently re-bind it.
    let mut retry_cfg = cfg.clone();
    if no_project
        || (explicit_project.is_none() && meta.as_ref().is_some_and(|m| m.project.is_none()))
    {
        retry_cfg.behavior.auto_detect_repo = false;
    }
    let retry_instructions = explicit_instructions
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| meta.as_ref().and_then(|m| m.instructions.as_deref()));
    let retry_cwd = meta
        .as_ref()
        .map(|m| m.cwd.as_path())
        .filter(|p| p.is_dir())
        .unwrap_or(cwd);

    if !mode.json {
        eprintln!(
            "{} {} {}{}",
            style::cyan(ui.color, "↻"),
            if question {
                "Asking saved question"
            } else {
                "Retrying"
            },
            capture.path().display(),
            retry_project
                .map(|p| format!(" [proj:{p}]"))
                .unwrap_or_default()
        );
    }

    let saved = CaptureRequest {
        cfg: &retry_cfg,
        state_dir,
        cwd: retry_cwd,
        explicit_project: retry_project,
        no_project,
        explicit_instructions: retry_instructions,
        allow_fallback,
        // Relative dates resolve from when the words were spoken, not from now.
        captured_at: Some(saved_capture_time(capture.path(), meta.as_ref())),
    };
    let result = match &capture {
        FailedCapture::AudioWav(path) if question => {
            let ask = AskArgs {
                question: Vec::new(),
                all: false,
                file: Some(path.clone()),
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
        FailedCapture::Items(path) => {
            run_items_retry_flow(saved, output, read_failed_items(path)?, path, meta.as_ref())
        }
    };

    match result? {
        FlowOutcome::Committed => {
            // Only a spoken question has no mutation and therefore no claim.
            if question {
                delete_failed_capture(capture.path())?;
            }
            Ok(())
        }
        FlowOutcome::Cancelled => {
            // Cancelling Review, or a saved question before its answer, keeps the capture.
            if !mode.json {
                eprintln!(
                    "  {}",
                    style::dim(
                        ui.color,
                        "Kept saved capture intact (run `taskvoice retry` again anytime)."
                    )
                );
            }
            Ok(())
        }
    }
}
