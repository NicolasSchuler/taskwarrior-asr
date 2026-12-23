//! Meeting mode (`taskvoice meeting`, alias `meet`): record or ingest a long conversation,
//! transcribe it in chunks, have the LLM summarize it and propose tasks, write a Markdown note,
//! and commit the reviewed tasks. Also `meeting list | show | reprocess | share | delete`.
//!
//! Each meeting is a session directory `meeting_sessions/<id>/` in the state directory, owned by
//! the [`store`] submodule, which sits below the workflows so commit, retry, MCP and the views
//! read sessions without depending on meeting mode:
//! - `session.json`: the full [`MeetingRecord`], rewritten atomically after every change;
//! - `meta.json`: the [`store::MeetingListEntry`] summary, so listing does not parse transcripts;
//! - `transcript.txt`: the assembled transcript, once there is one;
//! - `chunks/chunk_NNNN.wav` (or `chunk_0000_<name>` for a non-WAV `--file`): chunk audio,
//!   deleted after a clean transcription unless the session keeps audio.
//!
//! Live recording runs a pipeline of the audio callback, a disk spooler and a live ASR task (see
//! `LivePipelineHandles`). Every chunk is recorded in `session.json` before it is transcribed,
//! so an interrupted meeting can be finished with `meeting reprocess`. Live recording, `--file`
//! and reprocess send chunks through one runner (`asr_queue`), up to `meeting.asr_concurrency`
//! at a time.
//!
//! [`LlmClient::analyze_meeting_with_fallback`] builds the summary prompt. Reviewed writes
//! go through [`crate::capture_commit::commit_capture`]. Session locks serialize writers
//! and stay alive until recording workers exit. Counted commits and unconfirmed writes
//! prevent automatic replay, including when Taskwarrior returned no UUID.
//!
//! The directory name determines the session ID. Symlinked sessions and chunk files
//! are refused. Reusing an exported note requires its matching meeting ID.

mod analysis;
mod asr_queue;
#[cfg(test)]
mod doc_frames;
mod live;
mod notes;
mod presentation;
mod queries;
mod sections;
mod speakers;
pub(crate) mod store;
#[cfg(test)]
mod tests;
mod timestamps;
mod transcription;

use analysis::{SummaryOptions, SummaryRun};
use asr_queue::ChunkAsr;
use live::{
    LiveRecordingResult, LiveScreen, run_live_meeting_recording_loop, spawn_live_chunk_pipeline,
};
pub use notes::render_meeting_markdown;
use queries::{run_meeting_delete, run_meeting_list, run_meeting_share, run_meeting_show};
use sections::NoteSection;
use store::{
    AnalysisStatus, ChunkStatus, MeetingChunkRecord, MeetingProgress, MeetingRecord, MeetingStatus,
    SessionLock, assemble_chunks_transcript, format_human_duration, format_offset_ts,
    generate_meeting_id, load_meeting_session_scoped, lock_selected,
};
use transcription::{
    finalize_chunks_and_cleanup, ingest_audio_file, read_transcript_input,
    rebuild_orphan_chunks_if_needed, transcribe_chunks, transcribe_pending_or_failed_chunks,
};

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::bail;
use chrono::{Local, Utc};

use crate::application::workspace::emit_context_warning;
use crate::application::{CaptureOutput, CaptureRequest, OutputMode};
use crate::asr::AsrClient;
use crate::audio::ChunkedAudioCapture;
use crate::cli::{MeetingArgs, MeetingCommand, MeetingReprocessArgs};
use crate::config::{Config, SpeakerLabels};
use crate::context::{ResolvedContext, resolve_context};
use crate::domain::sanitize_project;
use crate::llm::LlmClient;
use crate::perf::RunMetrics;
use crate::providers::Providers;
use crate::state::ensure_private_dir;
use crate::taskwarrior::TaskwarriorClient;
use crate::ui::input::poll_cancel_key;
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{CaptureInput, Progress, RenderEnv};
use crate::ui::{TerminalGuard, UiContext, style};
use presentation::render_meeting_transcribing_frame;

fn meeting_clients(cfg: &Config) -> anyhow::Result<(AsrClient, LlmClient)> {
    let Providers { asr, llm, .. } = Providers::for_meeting(cfg)?;
    Ok((asr, llm))
}

/// Entrypoint for `taskvoice meeting` (and alias `taskvoice meet`).
pub async fn run_meeting_command(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &MeetingArgs,
) -> anyhow::Result<()> {
    match &args.action {
        Some(MeetingCommand::List(list_args)) => run_meeting_list(request, output, list_args),
        Some(MeetingCommand::Show(show_args)) => run_meeting_show(request, output, show_args),
        Some(MeetingCommand::Reprocess(re_args)) => {
            run_meeting_reprocess(request, output, re_args).await
        }
        Some(MeetingCommand::Share(share_args)) => run_meeting_share(request, output, share_args),
        Some(MeetingCommand::Delete(del_args)) => run_meeting_delete(request, output, del_args),
        None => run_meeting_capture_flow(request, output, args).await,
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

async fn run_meeting_capture_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &MeetingArgs,
) -> anyhow::Result<()> {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        ..
    } = request;
    let CaptureOutput { mode, ui, .. } = output;
    let mut metrics = RunMetrics::new("meeting");
    metrics.asr_model = Some(crate::asr::AsrClient::model_label(&cfg.asr));
    metrics.llm_model = Some(cfg.llm.model.clone());

    let ctx_t0 = Instant::now();
    let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, true);
    metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
    metrics.project = ctx.project.clone();
    ctx.ensure_query_scope(false)?;
    emit_context_warning(&ctx, mode, ui);

    let chunk_secs = args.chunk_secs.unwrap_or(cfg.meeting.chunk_secs).max(15);
    let live_transcribe = cfg.meeting.live_transcribe && !args.no_live_transcribe;
    let keep_audio = cfg.meeting.keep_audio || args.keep_audio;
    let speakers = args.speakers.unwrap_or(cfg.meeting.speakers);

    let (asr, llm) = meeting_clients(cfg)?;

    let mut record = new_meeting_record(request, args, &ctx, keep_audio, speakers);
    let session = SessionLock::start(state_dir, &record.id)?;

    if args.system_audio {
        // Before raw mode, so the reminder stays on the screen as printed.
        eprintln!("{}", system_audio_reminder(ui.color));
    }
    let mut renderer = InlineRenderer::new(ui);
    let mut guard = TerminalGuard::enter(ui)?;

    // Recording and transcription: obtain the transcript from --transcript, --file, or the
    // live chunked microphone.
    let transcribing = Transcribing {
        cfg,
        args,
        ctx: &ctx,
        asr: &asr,
        session: &session,
        mode,
        ui,
        chunk_secs,
        live_transcribe,
        keep_audio,
        speakers,
    };
    let obtained = if let Some(ref transcript_path) = args.transcript {
        transcribing.read_transcript(transcript_path, &mut renderer, &mut guard, &mut record)?
    } else if let Some(ref audio_path) = args.file {
        transcribing
            .transcribe_file(
                audio_path,
                &mut renderer,
                &mut guard,
                &mut record,
                &mut metrics,
            )
            .await?
    } else {
        transcribing
            .record_live(&mut renderer, &mut guard, &mut record, &mut metrics)
            .await?
    };
    if obtained == Transcript::Ended {
        return Ok(());
    }

    // Summary, Markdown note, Review and commit.
    let options = SummaryOptions {
        explicit_output: args.output.as_deref(),
        no_tasks: args.no_tasks,
        log_summary: args.log_summary,
        recommit: false,
        save_on_cancel: true,
    };
    SummaryRun {
        request,
        output,
        session: &session,
        ctx: &ctx,
        llm: &llm,
        tw: TaskwarriorClient::default(),
    }
    .finish(&mut renderer, &mut guard, &mut record, options, metrics)
    .await
}

/// A new meeting's record before anything is recorded: a fresh ID, the title from `--title` (or a
/// dated placeholder), and where it was started and its note goes.
fn new_meeting_record(
    request: CaptureRequest<'_>,
    args: &MeetingArgs,
    ctx: &ResolvedContext,
    keep_audio: bool,
    speakers: SpeakerLabels,
) -> MeetingRecord {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_instructions,
        ..
    } = request;
    let now = Utc::now();
    let meeting_id = generate_meeting_id(now);
    let explicit_title = args
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let initial_title = explicit_title
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("Meeting ({})", Local::now().format("%Y-%m-%d %H:%M")));

    let source_label = if args.transcript.is_some() {
        "transcript"
    } else if args.file.is_some() {
        "file"
    } else {
        "mic"
    };

    let note = notes::NotePlace::of_new_meeting(cfg, ctx, state_dir, cwd);
    MeetingRecord {
        id: meeting_id,
        created_at: now,
        updated_at: now,
        title: initial_title,
        project: ctx.project.clone(),
        attendees: parse_attendees(&args.attendees),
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
            note_repository: note.repository,
            explicit_title: explicit_title.is_some(),
            ..Default::default()
        },
        committed_uuids: Vec::new(),
        warning: None,
        keep_audio: Some(keep_audio),
        speakers: Some(speakers),
        source_cwd: Some(ctx.repo_root.clone().unwrap_or_else(|| cwd.to_path_buf())),
        source_meetings_dir: Some(note.dir),
        instructions: explicit_instructions
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
        saved_tasks: Vec::new(),
    }
}

/// Whether a new meeting has its transcript, or ended before it (cancelled or discarded, with
/// the user told what happened to the session).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transcript {
    Ready,
    Ended,
}

/// What a new meeting's transcript is obtained with: from `--transcript`, `--file`, or the live
/// chunked microphone.
struct Transcribing<'a> {
    cfg: &'a Config,
    args: &'a MeetingArgs,
    ctx: &'a ResolvedContext,
    asr: &'a AsrClient,
    session: &'a SessionLock,
    mode: OutputMode,
    ui: UiContext,
    chunk_secs: u64,
    live_transcribe: bool,
    keep_audio: bool,
    /// `meeting.speakers`, or `--speakers` for this meeting.
    speakers: SpeakerLabels,
}

impl Transcribing<'_> {
    /// How this meeting's chunks reach the speech-to-text side.
    fn chunk_asr(&self) -> ChunkAsr<'_> {
        ChunkAsr {
            speakers: self.speakers,
            ..ChunkAsr::new(self.cfg, self.asr)
        }
    }

    /// `--transcript`: the text is the transcript.
    fn read_transcript(
        &self,
        transcript_path: &Path,
        renderer: &mut InlineRenderer,
        guard: &mut TerminalGuard,
        record: &mut MeetingRecord,
    ) -> anyhow::Result<Transcript> {
        let session = self.session;
        let text = read_transcript_input(transcript_path)?;
        if text.trim().is_empty() {
            renderer.clear()?;
            guard.restore();
            bail!("meeting transcript cannot be empty");
        }
        record.transcript = text.trim().to_string();
        record.status = MeetingStatus::Transcribed;
        session.save(record)?;
        Ok(Transcript::Ready)
    }

    /// `--file`: split the audio into chunks and transcribe them.
    async fn transcribe_file(
        &self,
        audio_path: &Path,
        renderer: &mut InlineRenderer,
        guard: &mut TerminalGuard,
        record: &mut MeetingRecord,
        metrics: &mut RunMetrics,
    ) -> anyhow::Result<Transcript> {
        let Self {
            cfg,
            ctx,
            session,
            mode,
            ui,
            chunk_secs,
            keep_audio,
            ..
        } = *self;
        session.save(record)?;
        let asr_t0 = Instant::now();
        let max_dur = (cfg.meeting.max_duration_secs > 0).then_some(cfg.meeting.max_duration_secs);
        let feed = ingest_audio_file(
            audio_path,
            chunk_secs,
            cfg.audio.sample_rate,
            max_dur,
            record,
            session,
        )?;
        let cancelled =
            transcribe_chunks(renderer, self.chunk_asr(), session, record, ctx, ui, feed).await?;
        if cancelled {
            renderer.clear()?;
            guard.restore();
            if !mode.json && !mode.plain {
                eprintln!(
                    "{}",
                    style::muted(
                        ui.color,
                        &format!(
                            "Cancelled. Partial session saved (`taskvoice meeting reprocess {}`).",
                            record.id
                        )
                    )
                );
            }
            return Ok(Transcript::Ended);
        }
        metrics.ms.asr = Some(asr_t0.elapsed().as_millis() as u64);
        metrics.audio_secs = record.duration_secs;
        finalize_chunks_and_cleanup(session, record, keep_audio)?;
        Ok(Transcript::Ready)
    }

    /// The live microphone: record in chunks while a disk spooler and live ASR work behind it,
    /// then transcribe what is left.
    async fn record_live(
        &self,
        renderer: &mut InlineRenderer,
        guard: &mut TerminalGuard,
        record: &mut MeetingRecord,
        metrics: &mut RunMetrics,
    ) -> anyhow::Result<Transcript> {
        let Self {
            cfg,
            args,
            ctx,
            session,
            mode,
            ui,
            chunk_secs,
            live_transcribe,
            keep_audio,
            ..
        } = *self;
        // Live chunked microphone capture with concurrent disk spooling & background ASR.
        let preferred_device = args.device.as_deref().or(cfg.audio.device.as_deref());
        let max_dur = (cfg.meeting.max_duration_secs > 0)
            .then(|| Duration::from_secs(cfg.meeting.max_duration_secs));

        let mic_t0 = Instant::now();
        let (capture, mut level_rx, chunk_rx) = if args.system_audio {
            ChunkedAudioCapture::start_with_system_audio(
                preferred_device,
                cfg.meeting.system_audio_device.as_deref(),
                cfg.audio.sample_rate,
                chunk_secs,
                max_dur,
            )?
        } else {
            ChunkedAudioCapture::start(
                preferred_device,
                cfg.audio.sample_rate,
                chunk_secs,
                max_dur,
            )?
        };
        metrics.ms.mic_open = Some(mic_t0.elapsed().as_millis() as u64);

        session.save(record)?;
        ensure_private_dir(&session.chunks_dir()?)?;

        let pipeline = spawn_live_chunk_pipeline(
            chunk_rx,
            self.chunk_asr(),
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
                renderer,
                capture,
                &mut level_rx,
                LiveScreen {
                    ctx,
                    title: &title_for_ui,
                    live_transcribe,
                    progress: &progress_ui,
                },
                ui,
            )
        });

        match loop_res {
            Err(err) => {
                pipeline.stop().await?;
                Err(err)
            }
            Ok(LiveRecordingResult::Discarded) => {
                let _ = pipeline.stop().await;
                session.remove_directory()?;
                renderer.clear()?;
                guard.restore();
                if !mode.json && !mode.plain {
                    eprintln!("{}", style::muted(ui.color, "Meeting recording discarded."));
                }
                Ok(Transcript::Ended)
            }
            Ok(LiveRecordingResult::Finished { capture, bookmarks }) => {
                metrics.audio_secs = Some(capture.active_secs);
                let drain_t0 = Instant::now();
                let mut tick = 0usize;
                let (finished, drain_cancelled) = pipeline
                    .finish(
                        session,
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
                                Progress {
                                    tick,
                                    model: self.asr.model(),
                                    elapsed: drain_t0.elapsed(),
                                },
                                p.chunks_transcribed + p.chunks_silent,
                                p.chunks_saved.max(1),
                                CaptureInput::Microphone,
                                ctx.badge_label().as_deref(),
                                RenderEnv::current(ui),
                            );
                            let _ = renderer.render(&frame);
                            false
                        },
                    )
                    .await?;
                *record = finished;

                if drain_cancelled {
                    renderer.clear()?;
                    guard.restore();
                    if !mode.json {
                        eprintln!(
                            "{} Interrupted while transcribing. Retry available audio with `taskvoice meeting reprocess {}`.",
                            style::amber(ui.color, "⚠"),
                            record.id
                        );
                    }
                    return Ok(Transcript::Ended);
                }

                // Transcribe any Pending chunks (`--no-live-transcribe`) or retry any Failed chunks once.
                let extra_asr_t0 = Instant::now();
                let cancelled = transcribe_pending_or_failed_chunks(
                    renderer,
                    self.chunk_asr(),
                    session,
                    record,
                    ctx,
                    ui,
                )
                .await?;
                if cancelled {
                    renderer.clear()?;
                    guard.restore();
                    session.save(record)?;
                    eprintln!(
                        "{} Cancelled during transcription. Resume with `taskvoice meeting reprocess {}`.",
                        style::amber(ui.color, "⚠"),
                        record.id
                    );
                    return Ok(Transcript::Ended);
                }

                let live_asr_ms = progress_ui.lock().map(|g| g.total_asr_ms).unwrap_or(0);
                let post_asr_ms = extra_asr_t0.elapsed().as_millis() as u64;
                metrics.ms.asr = Some(live_asr_ms.saturating_add(post_asr_ms));

                finalize_chunks_and_cleanup(session, record, keep_audio)?;
                Ok(Transcript::Ready)
            }
        }
    }
}

/// What `meeting --system-audio` says before it opens anything: the others in a call will be in
/// the recording, so they should know and agree.
fn system_audio_reminder(color: bool) -> String {
    format!(
        "{} Recording what this computer plays as well as your microphone: the other people in the call will be in the recording. Tell them, and record only with their consent.",
        style::amber(color, "⚠")
    )
}

/// The context of the workspace a meeting was recorded in (`source_cwd`) when it still exists, so
/// reprocessing from another repository uses the meeting's own vocabulary and `meetings_dir`.
fn origin_context(
    cfg: &Config,
    cwd: &Path,
    state_dir: &Path,
    record: &MeetingRecord,
) -> ResolvedContext {
    let source_cwd = record.source_cwd.as_deref().filter(|p| p.is_dir());
    let mut origin_cfg = cfg.clone();
    if record.project.is_none() || source_cwd.is_none() {
        // A global origin stays global. A missing workspace must not borrow this repository.
        origin_cfg.behavior.auto_detect_repo = false;
    }
    resolve_context(
        &origin_cfg,
        source_cwd.unwrap_or(cwd),
        state_dir,
        record.project.as_deref(),
        false,
        false,
    )
}

/// Why `meeting reprocess --section` cannot run on `record`: the other sections would no longer
/// match a changed transcript or header, and there must be a summary to change.
fn check_section_reprocess(record: &MeetingRecord, changes_project: bool) -> anyhow::Result<()> {
    let id = &record.id;
    if changes_project {
        bail!(
            "`--project` and `--no-project` change the note's header, which `--section` keeps; run `taskvoice meeting reprocess {id}` without `--section`"
        );
    }
    if record
        .chunks
        .iter()
        .any(|c| matches!(c.status, ChunkStatus::Pending | ChunkStatus::Failed))
    {
        bail!(
            "meeting `{id}` has audio that is not transcribed yet, which would change every section; run `taskvoice meeting reprocess {id}` without `--section` first"
        );
    }
    if !analysis::has_prior_good_summary(record) {
        bail!(
            "meeting `{id}` has no summary to change; run `taskvoice meeting reprocess {id}` without `--section` first"
        );
    }
    Ok(())
}

async fn run_meeting_reprocess(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &MeetingReprocessArgs,
) -> anyhow::Result<()> {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        no_project,
        explicit_instructions,
        ..
    } = request;
    let CaptureOutput { mode, ui, .. } = output;
    let mut metrics = RunMetrics::new("meeting_reprocess");
    metrics.asr_model = Some(crate::asr::AsrClient::model_label(&cfg.asr));
    metrics.llm_model = Some(cfg.llm.model.clone());

    let lookup_ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, false);
    let lookup_scope = lookup_ctx.query_scope(args.all)?.project();
    let (session, mut record) = lock_selected(state_dir, &args.id, lookup_scope)?;
    if let Some(section) = args.section {
        check_section_reprocess(&record, explicit_project.is_some() || no_project)?;
        let section = NoteSection::from(section);
        let ctx = origin_context(cfg, cwd, state_dir, &record);
        ctx.ensure_query_scope(false)?;
        emit_context_warning(&ctx, mode, ui);
        metrics.project = ctx.project.clone();
        if let Some(inst) = explicit_instructions
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            record.instructions = Some(inst.to_string());
        }
        let (_, llm) = meeting_clients(cfg)?;
        let mut renderer = InlineRenderer::new(ui);
        let mut guard = TerminalGuard::enter(ui)?;
        return SummaryRun {
            request,
            output,
            session: &session,
            ctx: &ctx,
            llm: &llm,
            tw: TaskwarriorClient::default(),
        }
        .regenerate_section(&mut renderer, &mut guard, &mut record, section, metrics)
        .await;
    }
    if args.recommit && record.progress.pending_retry {
        bail!(
            "meeting `{}` has tasks awaiting retry. Resolve them with `taskvoice retry` before using `--recommit`",
            record.id
        );
    }

    // Sanitize explicit `--project` override if provided.
    if no_project {
        record.project = None;
    } else if let Some(raw_proj) = explicit_project {
        let Some(clean) = sanitize_project(raw_proj) else {
            bail!("invalid project name `{raw_proj}`");
        };
        record.project = Some(clean);
    }

    let ctx = origin_context(cfg, cwd, state_dir, &record);
    ctx.ensure_query_scope(false)?;
    emit_context_warning(&ctx, mode, ui);
    metrics.project = ctx.project.clone();

    if !args.attendees.is_empty() {
        record.attendees = parse_attendees(&args.attendees);
    }
    if let Some(inst) = explicit_instructions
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
        let speakers = args
            .speakers
            .or(record.speakers)
            .unwrap_or(cfg.meeting.speakers);
        record.speakers = Some(speakers);
        let mut chunk_asr = ChunkAsr::new(cfg, &asr);
        chunk_asr.speakers = speakers;
        let cancelled = transcribe_pending_or_failed_chunks(
            &mut renderer,
            chunk_asr,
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

    if let Some(title) = &args.title {
        // An empty one lets the model choose again.
        record.progress.explicit_title = !title.trim().is_empty();
        if record.progress.explicit_title {
            record.title = title.trim().to_string();
        }
    }

    let options = SummaryOptions {
        explicit_output: args.output.as_deref(),
        no_tasks: args.no_tasks,
        log_summary: args.log_summary,
        recommit: args.recommit,
        save_on_cancel: has_pending_chunks,
    };
    SummaryRun {
        request,
        output,
        session: &session,
        ctx: &ctx,
        llm: &llm,
        tw: TaskwarriorClient::default(),
    }
    .finish(&mut renderer, &mut guard, &mut record, options, metrics)
    .await
}
