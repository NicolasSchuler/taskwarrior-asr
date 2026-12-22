//! Meeting mode (`taskvoice meeting`, alias `meet`): record or ingest a long conversation,
//! transcribe it in chunks, have the LLM summarize it and propose tasks, write a Markdown note,
//! and commit the reviewed tasks. Also `meeting list | show | reprocess | delete`.
//!
//! Each meeting is a session directory `meeting_sessions/<id>/` in the state directory, owned by
//! this module:
//! - `session.json`: the full [`MeetingRecord`], rewritten atomically after every change;
//! - `meta.json`: the [`MeetingListEntry`] summary, so listing does not parse transcripts;
//! - `transcript.txt`: the assembled transcript, once there is one;
//! - `chunks/chunk_NNNN.wav` (or `chunk_0000_<name>` for a non-WAV `--file`): chunk audio,
//!   deleted after a clean transcription unless the session keeps audio.
//!
//! Live recording runs a pipeline of the audio callback, a disk spooler and a live ASR task (see
//! `LivePipelineHandles`). Every chunk is recorded in `session.json` before it is transcribed,
//! so an interrupted meeting can be finished with `meeting reprocess`.
//!
//! [`LlmClient::analyze_meeting_with_fallback`] builds the summary prompt. Reviewed writes
//! go through [`crate::capture_commit::commit_capture`]. Session locks serialize writers
//! and stay alive until recording workers exit. Counted commits and unconfirmed writes
//! prevent automatic replay, including when Taskwarrior returned no UUID.
//!
//! The directory name determines the session ID. Symlinked sessions and chunk files
//! are refused. Reusing an exported note requires its matching meeting ID.

mod analysis;
mod live;
mod model;
mod notes;
mod queries;
mod session;
#[cfg(test)]
mod tests;
mod transcription;

use analysis::{SummaryOptions, SummaryRun};
use live::{LiveRecordingResult, run_live_meeting_recording_loop, spawn_live_chunk_pipeline};
pub use model::{
    AnalysisStatus, ChunkStatus, MeetingChunkRecord, MeetingListEntry, MeetingProgress,
    MeetingRecord, MeetingStatus, assemble_chunks_transcript, format_human_duration,
    format_offset_ts,
};
pub use notes::{
    render_meeting_markdown, resolve_meetings_output_dir, slugify_title, write_meeting_markdown,
};
use queries::{run_meeting_delete, run_meeting_list, run_meeting_show};
use session::{SessionLock, lock_selected};
pub use session::{
    delete_meeting_session, delete_meeting_session_scoped, generate_meeting_id,
    list_meeting_entries, list_meeting_sessions, load_meeting_session, load_meeting_session_scoped,
    meeting_sessions_dir, save_meeting_session, session_chunks_dir, session_dir,
};
pub(crate) use session::{lock_session, lock_session_for_drop};
use transcription::{
    finalize_chunks_and_cleanup, ingest_audio_file, read_transcript_input,
    rebuild_orphan_chunks_if_needed, transcribe_pending_or_failed_chunks,
};

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::bail;
use chrono::{Local, Utc};

use crate::application::workspace::emit_context_warning;
use crate::asr::AsrClient;
use crate::audio::ChunkedAudioCapture;
use crate::cli::{Cli, MeetingArgs, MeetingCommand, MeetingReprocessArgs};
use crate::config::Config;
use crate::context::resolve_context;
use crate::http::build_http_client;
use crate::llm::LlmClient;
use crate::perf::RunMetrics;
use crate::state::ensure_private_dir;
use crate::taskwarrior::{TaskwarriorClient, sanitize_project};
use crate::ui::input::poll_cancel_key;
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::render_meeting_transcribing_frame;
use crate::ui::{TerminalGuard, UiContext, style};

/// Context common to starting a new meeting and resuming one.
#[derive(Clone, Copy)]
struct MeetingRun<'a> {
    cfg: &'a Config,
    state_dir: &'a Path,
    cwd: &'a Path,
    cli: &'a Cli,
    ui: UiContext,
    notify_enabled: bool,
    process_start: Instant,
}

fn meeting_clients(cfg: &Config) -> anyhow::Result<(AsrClient, LlmClient)> {
    let http_timeout = cfg
        .asr
        .timeout_secs
        .max(cfg.llm.timeout_secs)
        .max(cfg.meeting.llm_timeout_secs);
    let shared_http = build_http_client(http_timeout)?;
    let asr = AsrClient::with_http_client(cfg.asr.clone(), shared_http.clone());
    let llm = LlmClient::with_http_client(cfg.llm.clone(), shared_http)
        .with_timeout_secs(cfg.meeting.llm_timeout_secs);
    Ok((asr, llm))
}

/// Entrypoint for `taskvoice meeting` (and alias `taskvoice meet`).
#[allow(clippy::too_many_arguments)]
pub async fn run_meeting_command(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &MeetingArgs,
    cli: &Cli,
    ui: UiContext,
    notify_enabled: bool,
    process_start: Instant,
) -> anyhow::Result<()> {
    let run = MeetingRun {
        cfg,
        state_dir,
        cwd,
        cli,
        ui,
        notify_enabled,
        process_start,
    };
    match &args.action {
        Some(MeetingCommand::List(list_args)) => {
            run_meeting_list(cfg, state_dir, cwd, list_args, cli, ui)
        }
        Some(MeetingCommand::Show(show_args)) => {
            run_meeting_show(cfg, state_dir, cwd, show_args, cli, ui)
        }
        Some(MeetingCommand::Reprocess(re_args)) => run_meeting_reprocess(run, re_args).await,
        Some(MeetingCommand::Delete(del_args)) => {
            run_meeting_delete(cfg, state_dir, cwd, del_args, cli, ui)
        }
        None => run_meeting_capture_flow(run, args).await,
    }
}

/// Parse repeatable/comma-separated attendee strings into a deduplicated clean list.
pub fn parse_attendees(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for entry in raw {
        for part in entry.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty()
                && !out
                    .iter()
                    .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
            {
                out.push(trimmed.to_string());
            }
        }
    }
    out
}

async fn run_meeting_capture_flow(run: MeetingRun<'_>, args: &MeetingArgs) -> anyhow::Result<()> {
    let MeetingRun {
        cfg,
        state_dir,
        cwd,
        cli,
        ui,
        process_start,
        ..
    } = run;
    let mut metrics = RunMetrics::new("meeting", process_start);
    metrics.asr_model = Some(cfg.asr.model.clone());
    metrics.llm_model = Some(cfg.llm.model.clone());

    let ctx_t0 = Instant::now();
    let ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, true);
    metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
    metrics.project = ctx.project.clone();
    ctx.ensure_query_scope(false)?;
    emit_context_warning(&ctx, cli, ui);

    let attendees = parse_attendees(&args.attendees);
    let chunk_secs = args.chunk_secs.unwrap_or(cfg.meeting.chunk_secs).max(15);
    let live_transcribe = cfg.meeting.live_transcribe && !args.no_live_transcribe;
    let keep_audio = cfg.meeting.keep_audio || args.keep_audio;

    let (asr, llm) = meeting_clients(cfg)?;

    let now = Utc::now();
    let meeting_id = generate_meeting_id(now);
    let session = SessionLock::start(state_dir, &meeting_id)?;
    let initial_title = args
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("Meeting ({})", Local::now().format("%Y-%m-%d %H:%M")));

    let source_label = if args.transcript.is_some() {
        "transcript"
    } else if args.file.is_some() {
        "file"
    } else {
        "mic"
    };

    let target_meetings_dir = resolve_meetings_output_dir(cfg, &ctx, state_dir);
    let mut record = MeetingRecord {
        id: meeting_id.clone(),
        created_at: now,
        updated_at: now,
        title: initial_title,
        project: ctx.project.clone(),
        attendees: attendees.clone(),
        duration_secs: None,
        source: source_label.to_string(),
        status: MeetingStatus::Recording,
        bookmarks: Vec::new(),
        chunks: Vec::new(),
        transcript: String::new(),
        analysis: None,
        markdown_path: None,
        committed_task_count: 0,
        progress: MeetingProgress {
            note_repository: ctx
                .meetings_dir
                .as_ref()
                .and(ctx.repo_root.as_deref())
                .map(|root| root.canonicalize().unwrap_or_else(|_| root.to_path_buf())),
            ..Default::default()
        },
        committed_uuids: Vec::new(),
        warning: None,
        keep_audio: Some(keep_audio),
        source_cwd: Some(ctx.repo_root.clone().unwrap_or_else(|| cwd.to_path_buf())),
        source_meetings_dir: Some(notes::absolutize_path(&target_meetings_dir, cwd)),
        instructions: cli
            .instructions
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
    };

    let mut renderer = InlineRenderer::new(ui);
    let mut guard = TerminalGuard::enter(ui)?;

    // Recording and transcription: obtain the transcript from --transcript, --file, or the
    // live chunked microphone.
    if let Some(ref transcript_path) = args.transcript {
        let text = read_transcript_input(transcript_path)?;
        if text.trim().is_empty() {
            renderer.clear()?;
            guard.restore();
            bail!("meeting transcript cannot be empty");
        }
        record.transcript = text.trim().to_string();
        record.status = MeetingStatus::Transcribed;
        session.save(&record)?;
    } else if let Some(ref audio_path) = args.file {
        session.save(&record)?;
        let asr_t0 = Instant::now();
        let max_dur = (cfg.meeting.max_duration_secs > 0).then_some(cfg.meeting.max_duration_secs);
        ingest_audio_file(
            audio_path,
            chunk_secs,
            cfg.audio.sample_rate,
            max_dur,
            &mut record,
            &session,
        )
        .await?;
        let cancelled = transcribe_pending_or_failed_chunks(
            &mut renderer,
            &asr,
            &session,
            &mut record,
            &ctx,
            ui,
        )
        .await?;
        if cancelled {
            renderer.clear()?;
            guard.restore();
            if !cli.json && !cli.plain {
                eprintln!(
                    "{}",
                    style::dim(
                        ui.color,
                        &format!(
                            "Cancelled. Partial session saved (`taskvoice meeting reprocess {}`).",
                            record.id
                        )
                    )
                );
            }
            return Ok(());
        }
        metrics.ms.asr = Some(asr_t0.elapsed().as_millis() as u64);
        metrics.audio_secs = record.duration_secs;
        finalize_chunks_and_cleanup(&session, &mut record, keep_audio)?;
    } else {
        // Live chunked microphone capture with concurrent disk spooling & background ASR.
        let preferred_device = args.device.as_deref().or(cfg.audio.device.as_deref());
        let max_dur = (cfg.meeting.max_duration_secs > 0)
            .then(|| Duration::from_secs(cfg.meeting.max_duration_secs));

        let mic_t0 = Instant::now();
        let (capture, mut level_rx, chunk_rx) = ChunkedAudioCapture::start(
            preferred_device,
            cfg.audio.sample_rate,
            chunk_secs,
            max_dur,
        )?;
        metrics.ms.mic_open = Some(mic_t0.elapsed().as_millis() as u64);

        session.save(&record)?;
        ensure_private_dir(&session.chunks_dir()?)?;

        let pipeline = spawn_live_chunk_pipeline(
            chunk_rx,
            asr.clone(),
            session.clone(),
            record.clone(),
            ctx.vocabulary.clone(),
            live_transcribe,
        );

        let title_for_ui = record.title.clone();
        let progress_ui = Arc::clone(&pipeline.progress);
        // Blocking loop: `block_in_place` keeps other runtime tasks (live ASR) running.
        let loop_res = tokio::task::block_in_place(|| {
            run_live_meeting_recording_loop(
                &mut renderer,
                capture,
                &mut level_rx,
                &ctx,
                &title_for_ui,
                live_transcribe,
                &progress_ui,
                ui,
            )
        });

        match loop_res {
            Err(err) => {
                pipeline.stop().await?;
                return Err(err);
            }
            Ok(LiveRecordingResult::Discarded) => {
                let _ = pipeline.stop().await;
                session.remove_directory()?;
                renderer.clear()?;
                guard.restore();
                if !cli.json && !cli.plain {
                    eprintln!("{}", style::dim(ui.color, "Meeting recording discarded."));
                }
                return Ok(());
            }
            Ok(LiveRecordingResult::Finished { capture, bookmarks }) => {
                metrics.audio_secs = Some(capture.active_secs);
                let drain_t0 = Instant::now();
                let mut tick = 0usize;
                let (finished, drain_cancelled) = pipeline
                    .finish(
                        &session,
                        capture,
                        bookmarks,
                        cfg.meeting.max_duration_secs,
                        |p| {
                            if poll_cancel_key(ui) {
                                return true;
                            }
                            if ui.animations {
                                tick = tick.wrapping_add(1);
                            }
                            let frame = render_meeting_transcribing_frame(
                                tick,
                                p.chunks_transcribed + p.chunks_silent,
                                p.chunks_saved.max(1),
                                asr.model(),
                                drain_t0.elapsed(),
                                ctx.badge_label().as_deref(),
                                ui.color,
                                ui.animations,
                            );
                            let _ = renderer.render(&frame);
                            false
                        },
                    )
                    .await?;
                record = finished;

                if drain_cancelled {
                    renderer.clear()?;
                    guard.restore();
                    if !cli.json {
                        eprintln!(
                            "{} Interrupted while transcribing. Retry available audio with `taskvoice meeting reprocess {}`.",
                            style::amber(ui.color, "⚠"),
                            record.id
                        );
                    }
                    return Ok(());
                }

                // Transcribe any Pending chunks (`--no-live-transcribe`) or retry any Failed chunks once.
                let extra_asr_t0 = Instant::now();
                let cancelled = transcribe_pending_or_failed_chunks(
                    &mut renderer,
                    &asr,
                    &session,
                    &mut record,
                    &ctx,
                    ui,
                )
                .await?;
                if cancelled {
                    renderer.clear()?;
                    guard.restore();
                    session.save(&record)?;
                    eprintln!(
                        "{} Cancelled during transcription. Resume with `taskvoice meeting reprocess {}`.",
                        style::amber(ui.color, "⚠"),
                        record.id
                    );
                    return Ok(());
                }

                let live_asr_ms = progress_ui.lock().map(|g| g.total_asr_ms).unwrap_or(0);
                let post_asr_ms = extra_asr_t0.elapsed().as_millis() as u64;
                metrics.ms.asr = Some(live_asr_ms.saturating_add(post_asr_ms));

                finalize_chunks_and_cleanup(&session, &mut record, keep_audio)?;
            }
        }
    }

    // Summary, Markdown note, Review and commit.
    let options = SummaryOptions {
        title_hint: args.title.as_deref(),
        explicit_output: args.output.as_deref(),
        no_tasks: args.no_tasks,
        log_summary: args.log_summary,
        recommit: false,
        save_on_cancel: true,
    };
    SummaryRun {
        run,
        session: &session,
        ctx: &ctx,
        llm: &llm,
        tw: TaskwarriorClient::default(),
    }
    .finish(&mut renderer, &mut guard, &mut record, options, metrics)
    .await
}

async fn run_meeting_reprocess(
    run: MeetingRun<'_>,
    args: &MeetingReprocessArgs,
) -> anyhow::Result<()> {
    let MeetingRun {
        cfg,
        state_dir,
        cwd,
        cli,
        ui,
        process_start,
        ..
    } = run;
    let mut metrics = RunMetrics::new("meeting_reprocess", process_start);
    metrics.asr_model = Some(cfg.asr.model.clone());
    metrics.llm_model = Some(cfg.llm.model.clone());

    let lookup_ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, false);
    let lookup_scope = lookup_ctx.query_scope(args.all)?.project();
    let (session, mut record) = lock_selected(state_dir, &args.id, lookup_scope)?;
    if args.recommit && record.progress.pending_retry {
        bail!(
            "meeting `{}` has tasks awaiting retry. Resolve them with `taskvoice retry` before using `--recommit`",
            record.id
        );
    }

    // Sanitize explicit `--project` override if provided.
    if cli.no_project {
        record.project = None;
    } else if let Some(ref raw_proj) = cli.project {
        let Some(clean) = sanitize_project(raw_proj) else {
            bail!("invalid project name `{raw_proj}`");
        };
        record.project = Some(clean);
    }

    // Resolve context in the originating workspace (`source_cwd`) when it still exists, so
    // reprocessing from another repository uses the meeting's own vocabulary and `meetings_dir`.
    let source_cwd = record.source_cwd.as_deref().filter(|p| p.is_dir());
    let mut origin_cfg = cfg.clone();
    if record.project.is_none() || source_cwd.is_none() {
        // A global origin stays global. A missing workspace must not borrow this repository.
        origin_cfg.behavior.auto_detect_repo = false;
    }
    let ctx = resolve_context(
        &origin_cfg,
        source_cwd.unwrap_or(cwd),
        state_dir,
        record.project.as_deref(),
        false,
        false,
    );
    ctx.ensure_query_scope(false)?;
    emit_context_warning(&ctx, cli, ui);
    metrics.project = ctx.project.clone();

    if !args.attendees.is_empty() {
        record.attendees = parse_attendees(&args.attendees);
    }
    if let Some(inst) = cli
        .instructions
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        record.instructions = Some(inst.to_string());
    }
    record.warning = record.progress.recording_warning.clone();

    // Recover orphan WAV chunks if a prior interruption wiped the chunk index.
    rebuild_orphan_chunks_if_needed(&session, &mut record)?;

    let (asr, llm) = meeting_clients(cfg)?;

    let mut renderer = InlineRenderer::new(ui);
    let mut guard = TerminalGuard::enter(ui)?;

    // Retry any Pending or Failed ASR chunks if audio chunks still exist on disk.
    let has_pending_chunks = record
        .chunks
        .iter()
        .any(|c| matches!(c.status, ChunkStatus::Pending | ChunkStatus::Failed));
    if has_pending_chunks {
        let asr_t0 = Instant::now();
        let cancelled = transcribe_pending_or_failed_chunks(
            &mut renderer,
            &asr,
            &session,
            &mut record,
            &ctx,
            ui,
        )
        .await?;
        if cancelled {
            renderer.clear()?;
            guard.restore();
            return Ok(());
        }
        metrics.ms.asr = Some(asr_t0.elapsed().as_millis() as u64);
    }
    let keep_audio = record.keep_audio.unwrap_or(true) || cfg.meeting.keep_audio;
    if has_pending_chunks
        || (!keep_audio && record.chunks.iter().any(|c| c.audio_filename.is_some()))
    {
        finalize_chunks_and_cleanup(&session, &mut record, keep_audio)?;
    }

    // Rebuild transcript from transcribed chunks if top-level transcript is empty.
    if record.transcript.trim().is_empty() {
        record.transcript = assemble_chunks_transcript(&record.chunks);
    }
    if record.transcript.trim().is_empty() {
        renderer.clear()?;
        guard.restore();
        bail!("meeting `{}` has no transcript to summarize", record.id);
    }

    let options = SummaryOptions {
        title_hint: args.title.as_deref(),
        explicit_output: args.output.as_deref(),
        no_tasks: args.no_tasks,
        log_summary: args.log_summary,
        recommit: args.recommit,
        save_on_cancel: has_pending_chunks,
    };
    SummaryRun {
        run,
        session: &session,
        ctx: &ctx,
        llm: &llm,
        tw: TaskwarriorClient::default(),
    }
    .finish(&mut renderer, &mut guard, &mut record, options, metrics)
    .await
}
