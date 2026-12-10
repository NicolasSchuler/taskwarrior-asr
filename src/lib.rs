pub mod asr;
pub mod audio;
pub mod cli;
pub mod commands;
pub mod config;
pub mod context;
pub mod doctor;
pub mod init;
pub mod install;
pub mod kitty;
pub mod llm;
pub mod mcp;
pub mod meeting;
pub mod notify;
pub mod perf;
pub mod qa;
pub mod taskwarrior;
pub mod toggle;
pub mod ui;

use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::bail;
use chrono::{DateTime, Local, Utc};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::asr::{AsrClient, build_http_client};
use crate::audio::{AudioCapture, AudioCaptureResult, RawCapturedAudio, load_audio_file};
use crate::cli::{AskArgs, Cli, Command, RetryArgs, TextArgs};
use crate::commands::{emit_context_warning, sync_markdown_warn};
use crate::config::{
    Config, OverlayExit, ensure_private_dir, state_dir, write_private_file_atomic,
};
use crate::context::{ResolvedContext, merge_instructions, resolve_context};
use crate::doctor::DoctorOptions;
use crate::llm::{LlmClient, StructureOutcome, WorkspaceSnapshot, tokenize_lower};
use crate::mcp::McpServer;
use crate::notify::{send_notification, summarize_committed_items};
use crate::perf::{
    RunMetrics, format_receipt_perf_badge, format_timings_waterfall, load_perf_records, record_perf,
};
use crate::taskwarrior::{
    CommitOptions, DEFAULT_WAIT_TIME, ItemKind, Priority, StructuredItem, TaskwarriorClient,
    TaskwarriorError, TwTask, normalize_due, sanitize_tag, validate_task_identifier,
};
use crate::toggle::{
    FailedCapture, FailedCaptureMeta, acquire_retry_lock, find_latest_failed_capture,
    list_failed_captures, read_failed_items, read_failed_meta, remove_failed_capture,
    save_failed_audio_with_meta, save_failed_items_with_meta, save_failed_transcript_with_meta,
};
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{
    ReviewViewState, render_markdown_answer, render_permanent_receipt, render_recording_frame,
    render_review_frame, render_structuring_frame, render_thinking_frame,
    render_transcribing_frame, responsive_waveform_width,
};
use crate::ui::waveform::WaveformMeter;
use crate::ui::{TerminalGuard, UiContext, sanitize_display_text, style};

pub(crate) const MIN_SPEECH_DURATION_MS: u64 = 250;
pub(crate) const MIN_SPEECH_PEAK_RMS: f32 = 0.0015;

static SIGTERM_RECEIVED: AtomicBool = AtomicBool::new(false);

pub async fn run(cli: Cli) -> anyhow::Result<()> {
    run_with_start(cli, Instant::now()).await
}

pub async fn run_with_start(cli: Cli, process_start: Instant) -> anyhow::Result<()> {
    let mut notify_enabled = !cli.no_notify;
    run_with_start_and_notify(cli, process_start, &mut notify_enabled).await
}

pub async fn run_with_start_and_notify(
    cli: Cli,
    process_start: Instant,
    notify_out: &mut bool,
) -> anyhow::Result<()> {
    // Handle `taskvoice init` BEFORE strict `Config::load` so a broken/missing `--config`
    // never prevents the onboarding wizard from launching.
    if matches!(cli.command, Some(Command::Init)) {
        let ui = UiContext::detect(cli.plain, cli.json, false);
        return init::run_init(cli.config.as_deref(), ui.color);
    }

    let mut cfg = Config::load(cli.config.as_deref())?;
    if cli.no_project {
        cfg.behavior.auto_detect_repo = false;
    }
    let state = state_dir()?;
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let ui = UiContext::detect(cli.plain, cli.json, cfg.ui.animations);
    let notify_enabled = cfg.behavior.notify && !cli.no_notify;
    *notify_out = notify_enabled;

    // Install foreground SIGTERM hook only for interactive / long-running commands so raw
    // terminal mode and stdio servers shut down cleanly without interfering with short-lived
    // commands or background toggle workers (which install their own signal handlers).
    let sigterm_rx = if matches!(
        cli.command,
        None | Some(
            Command::Record(_)
                | Command::Meeting(_)
                | Command::Ask(_)
                | Command::Today(_)
                | Command::Triage(_)
                | Command::Doctor(_)
                | Command::Mcp
        )
    ) {
        Some(install_sigterm_watcher())
    } else {
        None
    };

    match &cli.command {
        None => {
            let _ = run_voice_flow(
                &cfg,
                &state,
                &cwd,
                cli.file.as_deref(),
                cli.project.as_deref(),
                cli.instructions.as_deref(),
                &cli,
                ui,
                notify_enabled,
                "voice",
                process_start,
            )
            .await
            .map_err(|e| e.err)?;
            Ok(())
        }
        Some(Command::Record(args)) => {
            let file = args.file.as_deref().or(cli.file.as_deref());
            let _ = run_voice_flow(
                &cfg,
                &state,
                &cwd,
                file,
                cli.project.as_deref(),
                cli.instructions.as_deref(),
                &cli,
                ui,
                notify_enabled,
                "voice",
                process_start,
            )
            .await
            .map_err(|e| e.err)?;
            Ok(())
        }
        Some(Command::Meeting(args)) => {
            meeting::run_meeting_command(
                &cfg,
                &state,
                &cwd,
                args,
                &cli,
                ui,
                notify_enabled,
                process_start,
            )
            .await
        }
        Some(Command::Text(args)) => {
            let _ = run_text_flow(
                &cfg,
                &state,
                &cwd,
                args,
                &cli,
                ui,
                notify_enabled,
                process_start,
            )
            .await?;
            Ok(())
        }
        Some(Command::Add(args)) => {
            commands::run_quick_add_flow(&cfg, &state, &cwd, args, &cli, ui, notify_enabled)
        }
        Some(Command::Note(args)) => {
            commands::run_quick_note_flow(&cfg, &state, &cwd, args, &cli, ui, notify_enabled)
        }
        Some(Command::Today(args)) => commands::run_today_flow(&cfg, &state, &cwd, args, &cli, ui),
        Some(Command::Triage(args)) => {
            commands::run_triage_flow(&cfg, &state, &cwd, args, &cli, ui)
        }
        Some(Command::Done(args)) => {
            commands::run_done_flow(&cfg, &state, &cwd, args, &cli, ui, notify_enabled)
        }
        Some(Command::Toggle(args)) => {
            let effective_cwd = args.cwd.as_deref().unwrap_or(&cwd);
            let outcome = toggle::run_toggle(
                &cfg,
                &state,
                effective_cwd,
                cli.project.as_deref(),
                cli.config.as_deref(),
                notify_enabled,
            )?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&outcome)?);
            } else {
                println!("taskvoice toggle: {} (pid {})", outcome.action, outcome.pid);
            }
            Ok(())
        }
        Some(Command::CaptureWorker(args)) => {
            let effective_cwd = args.cwd.as_deref().unwrap_or(&cwd);
            toggle::run_capture_worker(
                &cfg,
                &state,
                effective_cwd,
                cli.project.as_deref(),
                args.pid_file.as_deref(),
                notify_enabled,
            )
            .await
        }
        Some(Command::Ask(args)) => {
            run_ask_flow(&cfg, &state, &cwd, args, &cli, ui, process_start).await
        }
        Some(Command::Findings(args)) => {
            commands::run_findings_flow(&cfg, &state, &cwd, args, &cli, ui)
        }
        Some(Command::Status(args)) => {
            commands::run_status_flow(&cfg, &state, &cwd, args, &cli, ui)
        }
        Some(Command::Digest(args)) => {
            commands::run_digest_flow(&cfg, &state, &cwd, args, &cli, ui).await
        }
        Some(Command::Perf(args)) => commands::run_perf_flow(&state, args, &cli, ui),
        Some(Command::Undo(args)) => commands::run_undo_flow(&cfg, &state, &cwd, args, &cli, ui),
        Some(Command::Retry(args)) => {
            run_retry_flow(
                &cfg,
                &state,
                &cwd,
                args,
                &cli,
                ui,
                notify_enabled,
                process_start,
            )
            .await
        }
        Some(Command::Context(args)) => {
            commands::run_context_flow(&cfg, &state, &cwd, args, &cli, ui)
        }
        Some(Command::Mcp) => {
            let tw = TaskwarriorClient::default();
            let server = McpServer::new(cfg, state, cwd, cli.project.clone(), tw);
            if let Some(rx) = sigterm_rx {
                server.run_stdio_with_shutdown(rx).await
            } else {
                server.run_stdio().await
            }
        }
        Some(Command::Init) => unreachable!("handled before Config::load"),
        Some(Command::Doctor(args)) => {
            let report = doctor::run_doctor_with_options(
                &cfg,
                ui,
                cli.json,
                DoctorOptions {
                    skip_mic: args.skip_mic,
                    taskwarrior: None,
                },
            )
            .await?;
            if !report.all_passed {
                std::process::exit(1);
            }
            Ok(())
        }
        Some(Command::Install(args)) => {
            let output = install::run_install(args.target, args.apply)?;
            print!("{output}");
            Ok(())
        }
    }
}

fn install_sigterm_watcher() -> tokio::sync::watch::Receiver<bool> {
    let (tx, rx) = tokio::sync::watch::channel(false);
    SIGTERM_RECEIVED.store(false, Ordering::Relaxed);
    #[cfg(unix)]
    {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::spawn(async move {
                sig.recv().await;
                SIGTERM_RECEIVED.store(true, Ordering::Relaxed);
                let _ = tx.send(true);
            });
        }
    }
    rx
}

pub(crate) fn sigterm_triggered() -> bool {
    SIGTERM_RECEIVED.load(Ordering::Relaxed)
}

#[derive(Debug)]
struct FlowAttemptError {
    err: anyhow::Error,
    saved_capture: Option<PathBuf>,
}

impl<E: Into<anyhow::Error>> From<E> for FlowAttemptError {
    fn from(err: E) -> Self {
        Self {
            err: err.into(),
            saved_capture: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlowOutcome {
    Committed,
    Cancelled,
}

enum CaptureStageOutput {
    RawMic(RawCapturedAudio),
    File { bytes: Vec<u8>, filename: String },
    Cancelled,
}

enum StageResult<T> {
    Ready(T),
    Cancelled,
}

pub(crate) enum ReviewDecision {
    Commit {
        items: Vec<StructuredItem>,
        transcript: Option<String>,
    },
    ReRecord,
    Cancel,
}

pub(crate) struct PrefetchedWorkspace {
    pub(crate) snapshot: WorkspaceSnapshot,
    pub(crate) recent_findings: Vec<TwTask>,
    pub(crate) elapsed_ms: u64,
    pub(crate) task_calls: usize,
}

/// Poll keyboard events briefly during async stages so `Esc` / `Ctrl+C` (or `SIGTERM`) cancels cleanly.
pub(crate) fn poll_cancel_key(ui: UiContext) -> bool {
    if sigterm_triggered() {
        return true;
    }
    if !ui.is_tty {
        return false;
    }
    while let Ok(true) = event::poll(Duration::ZERO) {
        if let Ok(Event::Key(key)) = event::read()
            && matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
            && matches!(
                (key.code, key.modifiers),
                (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL)
            )
        {
            return true;
        }
    }
    false
}

/// Drain any queued key events before entering interactive Review or after mutations so
/// accidental type-ahead can never auto-commit or trigger extra actions.
pub(crate) fn drain_pending_key_events(ui: UiContext) {
    if !ui.is_tty {
        return;
    }
    while let Ok(true) = event::poll(Duration::ZERO) {
        let _ = event::read();
    }
}

/// Spawn background Taskwarrior workspace fetch (open tasks + recent findings + projects/tags)
/// so snapshot collection overlaps completely with mic recording or ASR network RTT.
pub(crate) fn spawn_workspace_prefetch(
    tw: TaskwarriorClient,
    ctx: ResolvedContext,
    default_due_time: String,
) -> tokio::task::JoinHandle<PrefetchedWorkspace> {
    spawn_workspace_prefetch_at(tw, ctx, default_due_time, Local::now())
}

/// Like [`spawn_workspace_prefetch`], but anchors the workspace snapshot's `now` clock
/// (used by `meeting reprocess` so relative dates stay anchored to the original meeting date).
pub(crate) fn spawn_workspace_prefetch_at(
    tw: TaskwarriorClient,
    ctx: ResolvedContext,
    default_due_time: String,
    now: DateTime<Local>,
) -> tokio::task::JoinHandle<PrefetchedWorkspace> {
    tokio::task::spawn_blocking(move || {
        tw.reset_call_count();
        let t0 = Instant::now();
        let open_tasks = tw
            .export_tasks(ctx.project.as_deref(), Some("pending"), None)
            .unwrap_or_default();
        let recent_findings = tw
            .export_tasks(
                ctx.project.as_deref(),
                Some("completed"),
                Some(&ctx.finding_tag),
            )
            .unwrap_or_default();
        let snapshot = WorkspaceSnapshot {
            now,
            active_project: ctx.project.clone(),
            default_tags: ctx.default_tags.clone(),
            finding_tag: ctx.finding_tag.clone(),
            default_due_time,
            vocabulary: ctx.vocabulary.clone(),
            existing_projects: tw.list_projects(),
            existing_tags: tw.list_tags(),
            open_tasks,
            custom_instructions: ctx.instructions.clone(),
        };
        PrefetchedWorkspace {
            snapshot,
            recent_findings,
            elapsed_ms: t0.elapsed().as_millis() as u64,
            task_calls: tw.call_count(),
        }
    })
}

/// Compute instant local duplicate / related task hints (<0.5ms) for Review cards.
pub fn compute_related_hints(
    items: &[StructuredItem],
    open_tasks: &[TwTask],
    recent_findings: &[TwTask],
) -> Vec<Option<String>> {
    items
        .iter()
        .map(|item| {
            if !matches!(item.kind, ItemKind::Todo | ItemKind::Finding) {
                return None;
            }
            let item_tokens: HashSet<String> =
                tokenize_lower(&item.description).into_iter().collect();
            if item_tokens.len() < 2 {
                return None;
            }
            let mut best: Option<(f64, String)> = None;
            let candidates = open_tasks.iter().chain(recent_findings.iter().take(50));
            for task in candidates {
                let task_tokens: HashSet<String> =
                    tokenize_lower(&task.description).into_iter().collect();
                if task_tokens.is_empty() {
                    continue;
                }
                let overlap = item_tokens.intersection(&task_tokens).count();
                if overlap < 2 {
                    continue;
                }
                let union = item_tokens.union(&task_tokens).count().max(1);
                let jaccard = (overlap as f64) / (union as f64);
                let containment =
                    (overlap as f64) / (item_tokens.len().min(task_tokens.len()) as f64);
                let score = jaccard.max(containment * 0.75);
                if score >= 0.45 && best.as_ref().is_none_or(|(b, _)| score > *b) {
                    let prefix = if task.status == "completed" {
                        "logged finding".to_string()
                    } else if let Some(id) = task.id {
                        format!("open #{id}")
                    } else {
                        "open task".to_string()
                    };
                    let snippet = sanitize_display_text(&task.description);
                    let short: String = if snippet.chars().count() > 54 {
                        format!("{}…", snippet.chars().take(54).collect::<String>())
                    } else {
                        snippet
                    };
                    best = Some((score, format!("similar to {prefix}: \"{short}\"")));
                }
            }
            best.map(|(_, hint)| hint)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn run_voice_flow(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    audio_file: Option<&Path>,
    explicit_project: Option<&str>,
    explicit_instructions: Option<&str>,
    cli: &Cli,
    ui: UiContext,
    notify_enabled: bool,
    source_tag: &str,
    process_start: Instant,
) -> Result<FlowOutcome, FlowAttemptError> {
    let tw = TaskwarriorClient::default();
    let shared_http = build_http_client(cfg.asr.timeout_secs.max(cfg.llm.timeout_secs))?;

    loop {
        let mut metrics = RunMetrics::new(source_tag, process_start);
        metrics.asr_model = Some(cfg.asr.model.clone());
        metrics.llm_model = Some(cfg.llm.model.clone());

        let mut renderer = InlineRenderer::new(ui);
        // Hold ONE TerminalGuard seamlessly across Recording -> Transcribing -> Structuring -> Review.
        let mut guard = TerminalGuard::enter(ui)?;

        // Stage 1: Recording — start mic BEFORE running `git rev-parse`, and prefetch
        // Taskwarrior workspace snapshot in parallel while the user speaks!
        let (ctx, audio_output, prefetch_handle) = if let Some(path) = audio_file {
            let ctx_t0 = Instant::now();
            let mut ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, true);
            ctx.instructions =
                merge_instructions(&[ctx.instructions.as_deref(), explicit_instructions]);
            metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
            emit_context_warning(&ctx, cli, ui);
            let handle = spawn_workspace_prefetch(
                tw.clone(),
                ctx.clone(),
                cfg.behavior.default_due_time.clone(),
            );
            let (bytes, filename) = load_audio_file(path)?;
            (ctx, CaptureStageOutput::File { bytes, filename }, handle)
        } else {
            let max_dur = (cfg.audio.max_duration_secs > 0)
                .then(|| Duration::from_secs(cfg.audio.max_duration_secs));
            let mic_t0 = Instant::now();
            let (capture, mut level_rx) = AudioCapture::start_with_limit(
                cfg.audio.device.as_deref(),
                cfg.audio.sample_rate,
                max_dur,
            )?;
            metrics.ms.mic_open = Some(mic_t0.elapsed().as_millis() as u64);

            let ctx_t0 = Instant::now();
            let mut ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, true);
            ctx.instructions =
                merge_instructions(&[ctx.instructions.as_deref(), explicit_instructions]);
            metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
            emit_context_warning(&ctx, cli, ui);

            // Prefetch workspace snapshot while recording is active (0ms overhead after Enter!).
            let handle = spawn_workspace_prefetch(
                tw.clone(),
                ctx.clone(),
                cfg.behavior.default_due_time.clone(),
            );

            let out = capture_microphone_loop(&mut renderer, capture, &mut level_rx, &ctx, ui)?;
            (ctx, out, handle)
        };
        metrics.project = ctx.project.clone();

        // Prepare WAV bytes — if from live mic, show Transcribing frame immediately and
        // encode WAV off the UI thread (`spawn_blocking`)!
        let (audio_bytes, filename, from_mic, capture_warning): (
            Vec<u8>,
            String,
            bool,
            Option<String>,
        ) = match audio_output {
            CaptureStageOutput::File { bytes, filename } => (bytes, filename, false, None),
            CaptureStageOutput::Cancelled => {
                prefetch_handle.abort();
                renderer.clear()?;
                guard.restore();
                if !cli.json && !cli.plain {
                    eprintln!("{}", style::dim(ui.color, "Cancelled."));
                }
                return Ok(FlowOutcome::Cancelled);
            }
            CaptureStageOutput::RawMic(raw) => {
                let repo_badge = ctx.badge_label();
                let initial = render_transcribing_frame(
                    0,
                    &cfg.asr.model,
                    Duration::ZERO,
                    repo_badge.as_deref(),
                    ui.color,
                    ui.animations,
                );
                let _ = renderer.render(&initial);

                let enc_t0 = Instant::now();
                let encoded: AudioCaptureResult =
                    tokio::task::spawn_blocking(move || raw.into_wav_result()).await??;
                metrics.ms.encode = Some(enc_t0.elapsed().as_millis() as u64);
                metrics.ms.first_audio = encoded.first_audio_ms;
                metrics.audio_secs = Some(encoded.duration.as_secs_f64());

                if encoded.duration < Duration::from_millis(MIN_SPEECH_DURATION_MS)
                    || encoded.peak_rms < MIN_SPEECH_PEAK_RMS
                {
                    prefetch_handle.abort();
                    renderer.clear()?;
                    guard.restore();
                    record_perf(
                        state_dir,
                        cfg.behavior.record_metrics,
                        &metrics.into_record("silent"),
                    );
                    if !cli.json {
                        eprintln!(
                            "{} Nothing heard (recording was silent or <0.25s).",
                            style::amber(ui.color, "⚠")
                        );
                    }
                    return Ok(FlowOutcome::Cancelled);
                }

                let mut warns = Vec::new();
                if encoded.truncated_by_limit {
                    warns.push(format!(
                        "recording stopped at {}s safety limit",
                        cfg.audio.max_duration_secs
                    ));
                }
                if let Some(se) = encoded.stream_error {
                    warns.push(format!("mic warning: {se}"));
                }
                let warn = (!warns.is_empty()).then(|| warns.join("; "));
                (encoded.wav_bytes, "audio.wav".to_string(), true, warn)
            }
        };

        // Stage 2: Transcribing
        let asr = AsrClient::with_http_client(cfg.asr.clone(), shared_http.clone());
        let asr_t0 = Instant::now();
        let transcript = match run_transcribing_stage(
            &mut renderer,
            &asr,
            audio_bytes.clone(),
            &filename,
            &ctx,
            &cfg.asr.model,
            ui,
        )
        .await
        {
            Ok(StageResult::Ready(text)) => {
                metrics.ms.asr = Some(asr_t0.elapsed().as_millis() as u64);
                text
            }
            Ok(StageResult::Cancelled) => {
                prefetch_handle.abort();
                renderer.clear()?;
                guard.restore();
                if !cli.json && !cli.plain {
                    eprintln!("{}", style::dim(ui.color, "Cancelled."));
                }
                return Ok(FlowOutcome::Cancelled);
            }
            Err(err) => {
                prefetch_handle.abort();
                renderer.clear()?;
                guard.restore();
                metrics.ms.asr = Some(asr_t0.elapsed().as_millis() as u64);
                record_perf(
                    state_dir,
                    cfg.behavior.record_metrics,
                    &metrics.into_record("asr_error"),
                );
                if from_mic {
                    let meta = FailedCaptureMeta {
                        project: ctx.project.clone(),
                        cwd: ctx.repo_root.as_deref().unwrap_or(cwd).to_path_buf(),
                        stage: "asr".to_string(),
                        created_at: Utc::now(),
                        instructions: explicit_instructions
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string),
                    };
                    if let Ok(saved) =
                        save_failed_audio_with_meta(state_dir, &audio_bytes, Some(&meta))
                    {
                        return Err(FlowAttemptError {
                            err: err.context(format!(
                                "audio preserved at {} (recover with `taskvoice retry`)",
                                saved.display()
                            )),
                            saved_capture: Some(saved),
                        });
                    }
                }
                return Err(err.into());
            }
        };

        // Stage 3 & 4: Structuring + Review + Commit
        let llm = LlmClient::with_http_client(cfg.llm.clone(), shared_http.clone());
        let decision = run_structure_and_review(
            &mut renderer,
            &mut guard,
            cfg,
            &llm,
            prefetch_handle,
            state_dir,
            &ctx,
            &transcript,
            capture_warning.as_deref(),
            &mut metrics,
            cli,
            ui,
            audio_file.is_none(),
        )
        .await;

        match decision {
            Ok(ReviewDecision::Commit {
                items,
                transcript: edited_transcript,
            }) => {
                guard.restore();
                commit_and_finalize(
                    &mut renderer,
                    &tw,
                    cfg,
                    &ctx,
                    state_dir,
                    cwd,
                    &items,
                    edited_transcript.as_deref(),
                    Some(&transcript),
                    true,
                    metrics,
                    cli,
                    ui,
                    notify_enabled,
                    source_tag,
                )?;
                return Ok(FlowOutcome::Committed);
            }
            Ok(ReviewDecision::ReRecord) => {
                renderer.clear()?;
                guard.restore();
                continue;
            }
            Ok(ReviewDecision::Cancel) => {
                renderer.clear()?;
                guard.restore();
                if !cli.json && !cli.plain {
                    eprintln!("{}", style::dim(ui.color, "Cancelled."));
                }
                return Ok(FlowOutcome::Cancelled);
            }
            Err(err) => {
                renderer.clear()?;
                guard.restore();
                return Err(err.into());
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_text_flow(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &TextArgs,
    cli: &Cli,
    ui: UiContext,
    notify_enabled: bool,
    process_start: Instant,
) -> anyhow::Result<FlowOutcome> {
    let input = if !args.input.is_empty() {
        args.input.join(" ")
    } else if !io::stdin().is_terminal() {
        let mut buf = String::new();
        io::stdin().read_to_string(&mut buf)?;
        buf
    } else {
        bail!("provide text input (e.g. `taskvoice text \"fix bug by Friday\"`) or pipe via stdin");
    };

    run_text_string_flow(
        cfg,
        state_dir,
        cwd,
        &input,
        cli.project.as_deref(),
        cli.instructions.as_deref(),
        cli,
        ui,
        notify_enabled,
        "text",
        process_start,
        true,
    )
    .await
    .map_err(|e| e.err)
}

#[allow(clippy::too_many_arguments)]
async fn run_text_string_flow(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    input: &str,
    explicit_project: Option<&str>,
    explicit_instructions: Option<&str>,
    cli: &Cli,
    ui: UiContext,
    notify_enabled: bool,
    source_tag: &str,
    process_start: Instant,
    preserve_transcript_on_total_failure: bool,
) -> Result<FlowOutcome, FlowAttemptError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(anyhow::anyhow!("text input cannot be empty").into());
    }

    let mut metrics = RunMetrics::new(source_tag, process_start);
    metrics.llm_model = Some(cfg.llm.model.clone());

    let ctx_t0 = Instant::now();
    let mut ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, true);
    ctx.instructions = merge_instructions(&[ctx.instructions.as_deref(), explicit_instructions]);
    metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
    metrics.project = ctx.project.clone();
    emit_context_warning(&ctx, cli, ui);

    let tw = TaskwarriorClient::default();
    let prefetch_handle = spawn_workspace_prefetch(
        tw.clone(),
        ctx.clone(),
        cfg.behavior.default_due_time.clone(),
    );
    let llm = LlmClient::new(cfg.llm.clone())?;

    let mut renderer = InlineRenderer::new(ui);
    let mut guard = TerminalGuard::enter(ui)?;

    let decision = run_structure_and_review(
        &mut renderer,
        &mut guard,
        cfg,
        &llm,
        prefetch_handle,
        state_dir,
        &ctx,
        trimmed,
        None,
        &mut metrics,
        cli,
        ui,
        false,
    )
    .await;

    match decision {
        Ok(ReviewDecision::Commit {
            items,
            transcript: edited_transcript,
        }) => {
            guard.restore();
            commit_and_finalize(
                &mut renderer,
                &tw,
                cfg,
                &ctx,
                state_dir,
                cwd,
                &items,
                edited_transcript.as_deref(),
                Some(trimmed),
                preserve_transcript_on_total_failure,
                metrics,
                cli,
                ui,
                notify_enabled,
                source_tag,
            )?;
            Ok(FlowOutcome::Committed)
        }
        Ok(ReviewDecision::Cancel | ReviewDecision::ReRecord) => {
            renderer.clear()?;
            guard.restore();
            if !cli.json {
                eprintln!("{}", style::dim(ui.color, "Cancelled."));
            }
            Ok(FlowOutcome::Cancelled)
        }
        Err(err) => {
            renderer.clear()?;
            guard.restore();
            Err(err.into())
        }
    }
}

fn capture_microphone_loop(
    renderer: &mut InlineRenderer,
    capture: AudioCapture,
    level_rx: &mut tokio::sync::mpsc::UnboundedReceiver<audio::AudioLevel>,
    ctx: &ResolvedContext,
    ui: UiContext,
) -> anyhow::Result<CaptureStageOutput> {
    let wave_width = responsive_waveform_width(ui.current_width());
    let mut meter = WaveformMeter::new(wave_width);
    let repo_badge = ctx.badge_label();
    let started_at = Instant::now();
    let mut paused_duration = Duration::ZERO;
    let mut pause_started: Option<Instant> = None;

    if !ui.is_tty {
        eprintln!("Recording… press Ctrl+C to cancel or Enter to stop.");
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = io::stdin().read_line(&mut line);
            let _ = tx.send(());
        });
        loop {
            if sigterm_triggered() {
                capture.cancel();
                return Ok(CaptureStageOutput::Cancelled);
            }
            if capture.is_limit_hit() {
                let raw = capture.stop_raw()?;
                return Ok(CaptureStageOutput::RawMic(raw));
            }
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    let raw = capture.stop_raw()?;
                    return Ok(CaptureStageOutput::RawMic(raw));
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    let mut rendered_static = false;
    loop {
        if sigterm_triggered() {
            capture.cancel();
            return Ok(CaptureStageOutput::Cancelled);
        }
        if capture.is_limit_hit() {
            let raw = capture.stop_raw()?;
            return Ok(CaptureStageOutput::RawMic(raw));
        }

        while let Ok(level) = level_rx.try_recv() {
            meter.push(level.rms, level.paused);
        }

        let paused = capture.is_paused();
        let active_elapsed = if let Some(ps) = pause_started {
            ps.saturating_duration_since(started_at)
                .saturating_sub(paused_duration)
        } else {
            started_at.elapsed().saturating_sub(paused_duration)
        };
        let stream_warn = capture.stream_error();

        if ui.animations || !rendered_static {
            let frame = render_recording_frame(
                &meter,
                active_elapsed,
                paused,
                repo_badge.as_deref(),
                stream_warn.as_deref(),
                ui.color,
            );
            renderer.render(&frame)?;
            rendered_static = true;
        }

        if event::poll(Duration::from_millis(33))?
            && let Event::Key(key) = event::read()?
            && matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
        {
            match (key.code, key.modifiers) {
                (KeyCode::Enter, _) => {
                    let raw = capture.stop_raw()?;
                    return Ok(CaptureStageOutput::RawMic(raw));
                }
                (KeyCode::Char(' '), _) => {
                    let now_paused = capture.toggle_pause();
                    rendered_static = false;
                    if now_paused {
                        pause_started = Some(Instant::now());
                    } else if let Some(ps) = pause_started.take() {
                        paused_duration += ps.elapsed();
                    }
                }
                (KeyCode::Esc, _)
                | (KeyCode::Char('c'), KeyModifiers::CONTROL)
                | (KeyCode::Char('q'), _) => {
                    capture.cancel();
                    return Ok(CaptureStageOutput::Cancelled);
                }
                _ => {}
            }
        }
    }
}

async fn run_transcribing_stage(
    renderer: &mut InlineRenderer,
    asr: &AsrClient,
    audio_bytes: Vec<u8>,
    filename: &str,
    ctx: &ResolvedContext,
    model: &str,
    ui: UiContext,
) -> anyhow::Result<StageResult<String>> {
    let repo_badge = ctx.badge_label();
    let started = Instant::now();
    let mut tick = 0usize;

    let initial = render_transcribing_frame(
        0,
        model,
        Duration::ZERO,
        repo_badge.as_deref(),
        ui.color,
        ui.animations,
    );
    let _ = renderer.render(&initial);

    let mut fut = Box::pin(asr.transcribe(audio_bytes, filename, &ctx.vocabulary));
    let mut interval = tokio::time::interval(Duration::from_millis(80));
    interval.tick().await;

    loop {
        tokio::select! {
            res = &mut fut => {
                return Ok(StageResult::Ready(res?));
            }
            _ = interval.tick() => {
                if poll_cancel_key(ui) {
                    return Ok(StageResult::Cancelled);
                }
                if ui.animations {
                    tick = tick.wrapping_add(1);
                    let frame = render_transcribing_frame(
                        tick,
                        model,
                        started.elapsed(),
                        repo_badge.as_deref(),
                        ui.color,
                        true,
                    );
                    let _ = renderer.render(&frame);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_structure_and_review(
    renderer: &mut InlineRenderer,
    guard: &mut TerminalGuard,
    cfg: &Config,
    llm: &LlmClient,
    prefetch_handle: tokio::task::JoinHandle<PrefetchedWorkspace>,
    state_dir: &Path,
    ctx: &ResolvedContext,
    transcript: &str,
    prior_warning: Option<&str>,
    metrics: &mut RunMetrics,
    cli: &Cli,
    ui: UiContext,
    allow_rerecord: bool,
) -> anyhow::Result<ReviewDecision> {
    let repo_badge = ctx.badge_label();
    let started = Instant::now();

    // Immediately show the raw transcript in dimmed text while awaiting prefetched snapshot + LLM.
    let initial_frame = render_structuring_frame(
        0,
        transcript,
        &cfg.llm.model,
        Duration::ZERO,
        repo_badge.as_deref(),
        ui.color,
        ui.animations,
    );
    let _ = renderer.render(&initial_frame);

    let wait_snap_t0 = Instant::now();
    let mut interval = tokio::time::interval(Duration::from_millis(80));
    interval.tick().await;
    let mut tick = 0usize;
    let mut prefetch_handle = prefetch_handle;

    let prefetched = loop {
        tokio::select! {
            res = &mut prefetch_handle => break res?,
            _ = interval.tick() => {
                if poll_cancel_key(ui) {
                    prefetch_handle.abort();
                    return Ok(ReviewDecision::Cancel);
                }
                if ui.animations {
                    tick = tick.wrapping_add(1);
                    let frame = render_structuring_frame(
                        tick,
                        transcript,
                        &cfg.llm.model,
                        started.elapsed(),
                        repo_badge.as_deref(),
                        ui.color,
                        true,
                    );
                    let _ = renderer.render(&frame);
                }
            }
        }
    };
    // Record whichever was observed on the critical path (usually ~0ms when overlapped with mic/ASR).
    metrics.ms.snapshot = Some(
        wait_snap_t0
            .elapsed()
            .as_millis()
            .min(prefetched.elapsed_ms as u128) as u64,
    );
    metrics.task_calls += prefetched.task_calls;
    let snapshot = prefetched.snapshot;
    let recent_findings = prefetched.recent_findings;

    let llm_t0 = Instant::now();
    let mut fut = Box::pin(llm.structure_with_fallback(transcript, &snapshot));

    let outcome = loop {
        tokio::select! {
            res = &mut fut => break res,
            _ = interval.tick() => {
                if poll_cancel_key(ui) {
                    return Ok(ReviewDecision::Cancel);
                }
                if ui.animations {
                    tick = tick.wrapping_add(1);
                    let frame = render_structuring_frame(
                        tick,
                        transcript,
                        &cfg.llm.model,
                        started.elapsed(),
                        repo_badge.as_deref(),
                        ui.color,
                        true,
                    );
                    let _ = renderer.render(&frame);
                }
            }
        }
    };
    metrics.ms.llm = Some(llm_t0.elapsed().as_millis() as u64);

    let (items, llm_warning) = match outcome {
        StructureOutcome::Structured {
            items,
            repaired,
            usage,
        } => {
            metrics.llm_repaired = repaired;
            metrics.prompt_tokens = usage.prompt_tokens;
            metrics.completion_tokens = usage.completion_tokens;
            (items, None)
        }
        StructureOutcome::Fallback {
            items,
            warning,
            usage,
        } => {
            metrics.llm_fallback = true;
            metrics.prompt_tokens = usage.prompt_tokens;
            metrics.completion_tokens = usage.completion_tokens;
            (items, Some(warning))
        }
    };

    let combined_warning = match (prior_warning, llm_warning) {
        (Some(a), Some(b)) => Some(format!("{a}; {b}")),
        (Some(a), None) => Some(a.to_string()),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    let commit_opts = CommitOptions {
        default_project: ctx.project.clone(),
        default_tags: ctx.default_tags.clone(),
        default_due_time: cfg.behavior.default_due_time.clone(),
        finding_tag: ctx.finding_tag.clone(),
        raw_transcript: cfg
            .behavior
            .annotate_transcript
            .then(|| transcript.to_string()),
        source_annotation: None,
        git_ref: cfg
            .behavior
            .attach_git_context
            .then(|| ctx.git_ref.clone())
            .flatten(),
        extra_tag: cfg.behavior.inbox_tag.clone(),
    };

    review_items_interactive(
        renderer,
        guard,
        cfg,
        state_dir,
        ctx,
        items,
        &commit_opts,
        &snapshot.open_tasks,
        &recent_findings,
        Some(transcript),
        combined_warning.as_deref(),
        cli,
        ui,
        allow_rerecord,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn review_items_interactive(
    renderer: &mut InlineRenderer,
    guard: &mut TerminalGuard,
    cfg: &Config,
    state_dir: &Path,
    ctx: &ResolvedContext,
    mut items: Vec<StructuredItem>,
    commit_opts: &CommitOptions,
    open_tasks: &[TwTask],
    recent_findings: &[TwTask],
    transcript_preview: Option<&str>,
    combined_warning: Option<&str>,
    cli: &Cli,
    ui: UiContext,
    allow_rerecord: bool,
) -> anyhow::Result<ReviewDecision> {
    let repo_badge = ctx.badge_label();
    let mut current_transcript = transcript_preview.map(ToString::to_string);
    let mut active_commit_opts = commit_opts.clone();

    if cli.yes {
        if let Some(w) = combined_warning
            && !cli.json
        {
            eprintln!("{} {w}", style::amber(ui.color, "⚠"));
        }
        return Ok(ReviewDecision::Commit {
            items,
            transcript: current_transcript,
        });
    }

    // Decoupled confirmation safety:
    // - Full TUI (`ui.is_tty`) → interactive review cards.
    // - `--plain` on an interactive TTY (`ui.can_prompt && !cli.json`) → explicit `[Y/n]` prompt!
    // - Non-TTY / `--json` without `--yes` → refuse silent commit with an actionable error!
    if !ui.is_tty {
        if ui.can_prompt && !cli.json {
            return confirm_plain_commit(
                &items,
                current_transcript,
                &active_commit_opts,
                combined_warning,
            );
        }
        bail!(
            "refusing to commit {} item(s) without confirmation in non-interactive mode (pass --yes to commit automatically)",
            items.len()
        );
    }

    // Prevent queued keystrokes pressed during ASR/LLM from accidentally committing Review.
    drain_pending_key_events(ui);

    let mut view_state =
        ReviewViewState::new(items.len(), cfg.ui.show_raw_commands, allow_rerecord);
    view_state.related_hints = compute_related_hints(&items, open_tasks, recent_findings);
    let max_cards = ui.current_height().saturating_sub(9) / 3;
    view_state.max_visible_cards = Some(max_cards.max(2));
    let mut inline_notice: Option<String> = None;

    loop {
        if sigterm_triggered() {
            return Ok(ReviewDecision::Cancel);
        }
        let banner = inline_notice.as_deref().or(combined_warning);
        let frame = render_review_frame(
            current_transcript.as_deref(),
            &items,
            &active_commit_opts,
            repo_badge.as_deref(),
            &view_state,
            banner,
            Local::now(),
            ui.color,
        );
        renderer.render(&frame)?;

        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        if let Event::Key(key) = event::read()? {
            let is_press = key.kind == KeyEventKind::Press;
            let is_nav = matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat);
            match (key.code, key.modifiers) {
                (KeyCode::Enter, _) if is_press => {
                    let selected_items: Vec<StructuredItem> = items
                        .iter()
                        .enumerate()
                        .filter(|(idx, _)| !view_state.skipped.get(*idx).copied().unwrap_or(false))
                        .map(|(_, item)| item.clone())
                        .collect();
                    if selected_items.is_empty() {
                        inline_notice = Some(
                            "All items skipped — unskip one with [x] or press [Esc] to cancel."
                                .to_string(),
                        );
                        continue;
                    }
                    return Ok(ReviewDecision::Commit {
                        items: selected_items,
                        transcript: current_transcript,
                    });
                }
                (KeyCode::Up, _) | (KeyCode::Char('k'), _) if is_nav && items.len() > 1 => {
                    view_state.select_prev(items.len());
                    inline_notice = None;
                }
                (KeyCode::Down, _) | (KeyCode::Char('j'), _) if is_nav && items.len() > 1 => {
                    view_state.select_next(items.len());
                    inline_notice = None;
                }
                (KeyCode::Char('x') | KeyCode::Char('X') | KeyCode::Char(' '), _)
                    if is_press && items.len() > 1 =>
                {
                    view_state.toggle_skip_selected();
                    inline_notice = None;
                }
                (KeyCode::Char('t') | KeyCode::Char('T'), _) if is_press => {
                    if let Some(item) = items.get_mut(view_state.selected) {
                        match item.kind {
                            ItemKind::Todo => {
                                item.kind = ItemKind::Finding;
                                inline_notice = None;
                            }
                            ItemKind::Finding => {
                                item.kind = ItemKind::Todo;
                                inline_notice = None;
                            }
                            _ => {
                                inline_notice =
                                    Some("Use [e] edit to change action-type items.".to_string());
                            }
                        }
                    }
                }
                (KeyCode::Char('g') | KeyCode::Char('G'), _) if is_press => {
                    if let Some(item) = items.get_mut(view_state.selected)
                        && matches!(item.kind, ItemKind::Todo | ItemKind::Finding)
                    {
                        if item.project.as_deref() == Some("") {
                            item.project = None;
                        } else {
                            item.project = Some(String::new());
                        }
                        inline_notice = None;
                    }
                }
                (KeyCode::Char('p') | KeyCode::Char('P'), _) if is_press => {
                    if let Some(item) = items.get_mut(view_state.selected)
                        && matches!(item.kind, ItemKind::Todo | ItemKind::Update)
                    {
                        item.priority = match item.priority {
                            None => Some(Priority::H),
                            Some(Priority::H) => Some(Priority::M),
                            Some(Priority::M) => Some(Priority::L),
                            Some(Priority::L) => None,
                        };
                        inline_notice = None;
                    }
                }
                (KeyCode::Char('d') | KeyCode::Char('D'), _) if is_press => {
                    view_state.show_raw_commands = !view_state.show_raw_commands;
                }
                (KeyCode::Char('e') | KeyCode::Char('E'), _) if is_press => {
                    renderer.clear()?;
                    guard.restore();
                    match edit_items_in_editor(
                        state_dir,
                        &items,
                        current_transcript.as_deref(),
                        cfg.behavior.annotate_transcript,
                        &cfg.behavior.default_due_time,
                    ) {
                        Ok(edited) => {
                            items = edited.items;
                            current_transcript = edited.transcript;
                            active_commit_opts.raw_transcript = cfg
                                .behavior
                                .annotate_transcript
                                .then(|| current_transcript.clone())
                                .flatten();
                            view_state.sync_after_edit(items.len());
                            view_state.related_hints =
                                compute_related_hints(&items, open_tasks, recent_findings);
                            inline_notice = None;
                        }
                        Err(e) => {
                            inline_notice = Some(format!("Edit error: {e}"));
                        }
                    }
                    *guard = TerminalGuard::enter(ui)?;
                    drain_pending_key_events(ui);
                }
                (KeyCode::Char('r') | KeyCode::Char('R'), _) if is_press && allow_rerecord => {
                    return Ok(ReviewDecision::ReRecord);
                }
                (KeyCode::Esc, _)
                | (KeyCode::Char('c'), KeyModifiers::CONTROL)
                | (KeyCode::Char('q'), _)
                    if is_press =>
                {
                    return Ok(ReviewDecision::Cancel);
                }
                _ => {}
            }
        }
    }
}

fn confirm_plain_commit(
    items: &[StructuredItem],
    transcript: Option<String>,
    commit_opts: &CommitOptions,
    warning: Option<&str>,
) -> anyhow::Result<ReviewDecision> {
    if let Some(w) = warning {
        eprintln!("warning: {}", sanitize_display_text(w));
    }
    eprintln!("Proposed {} item(s):", items.len());
    for (idx, item) in items.iter().enumerate() {
        let proj = match item.project.as_deref() {
            Some("") => "global",
            Some(p) => p,
            None => commit_opts.default_project.as_deref().unwrap_or("global"),
        };
        let mut details = vec![format!("proj:{}", sanitize_display_text(proj))];
        if let Some(ref target) = item.target {
            details.push(format!("target:{}", sanitize_display_text(target)));
        }
        if let Some(ref due) = item.due {
            details.push(format!("due:{}", sanitize_display_text(due)));
        }
        if let Some(ref wait) = item.wait {
            details.push(format!("wait:{}", sanitize_display_text(wait)));
        }
        if let Some(prio) = item.priority {
            details.push(format!("P:{}", prio.as_str()));
        }
        if !item.tags.is_empty() {
            let safe_tags: Vec<String> = item
                .tags
                .iter()
                .map(|t| format!("+{}", sanitize_display_text(t)))
                .collect();
            details.push(safe_tags.join(" "));
        }
        eprintln!(
            "  {}. [{:?}] {} ({})",
            idx + 1,
            item.kind,
            sanitize_display_text(&item.description),
            details.join(" · ")
        );
    }
    eprint!("Commit? [Y/n]: ");
    let _ = io::stderr().flush();
    let mut answer = String::new();
    let bytes = io::stdin().read_line(&mut answer)?;
    if bytes == 0 {
        return Ok(ReviewDecision::Cancel);
    }
    let trimmed = answer.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "y" || trimmed == "yes" {
        Ok(ReviewDecision::Commit {
            items: items.to_vec(),
            transcript,
        })
    } else {
        Ok(ReviewDecision::Cancel)
    }
}

#[allow(clippy::too_many_arguments)]
fn commit_and_finalize(
    renderer: &mut InlineRenderer,
    tw: &TaskwarriorClient,
    cfg: &Config,
    ctx: &ResolvedContext,
    state_dir: &Path,
    cwd: &Path,
    items: &[StructuredItem],
    annotation_transcript: Option<&str>,
    fallback_transcript: Option<&str>,
    preserve_transcript_on_total_failure: bool,
    mut metrics: RunMetrics,
    cli: &Cli,
    ui: UiContext,
    notify_enabled: bool,
    source_tag: &str,
) -> Result<(), FlowAttemptError> {
    let commit_opts = CommitOptions {
        default_project: ctx.project.clone(),
        default_tags: ctx.default_tags.clone(),
        default_due_time: cfg.behavior.default_due_time.clone(),
        finding_tag: ctx.finding_tag.clone(),
        raw_transcript: cfg
            .behavior
            .annotate_transcript
            .then(|| annotation_transcript.map(ToString::to_string))
            .flatten(),
        source_annotation: None,
        git_ref: cfg
            .behavior
            .attach_git_context
            .then(|| ctx.git_ref.clone())
            .flatten(),
        extra_tag: cfg.behavior.inbox_tag.clone(),
    };

    tw.reset_call_count();
    let commit_t0 = Instant::now();
    let batch = match tw.commit_batch_with_source(items, &commit_opts, state_dir, Some(source_tag))
    {
        Ok(b) => b,
        Err(TaskwarriorError::PartialBatch {
            committed,
            remaining,
            history_warning,
            reason,
        }) => {
            renderer.clear()?;
            metrics.ms.commit = Some(commit_t0.elapsed().as_millis() as u64);
            metrics.task_calls += tw.call_count();
            record_perf(
                state_dir,
                cfg.behavior.record_metrics,
                &metrics.into_record("commit_partial_error"),
            );
            if let Some(ref warn) = history_warning
                && !cli.json
            {
                eprintln!(
                    "{} {}",
                    style::amber(ui.color, "⚠"),
                    sanitize_display_text(warn)
                );
            }
            let meta = FailedCaptureMeta {
                project: ctx.project.clone(),
                cwd: ctx.repo_root.as_deref().unwrap_or(cwd).to_path_buf(),
                stage: "commit_partial".to_string(),
                created_at: Utc::now(),
                instructions: None,
            };
            let base_err = anyhow::anyhow!(
                "committed {committed} item(s), {} remaining failed: {reason}",
                remaining.len()
            );
            if let Ok(saved) = save_failed_items_with_meta(state_dir, &remaining, Some(&meta)) {
                return Err(FlowAttemptError {
                    err: base_err.context(format!(
                        "remaining {} uncommitted item(s) saved at {} (recover with `taskvoice retry` without duplicating committed tasks)",
                        remaining.len(),
                        saved.display()
                    )),
                    saved_capture: Some(saved),
                });
            }
            return Err(base_err.into());
        }
        Err(err) => {
            renderer.clear()?;
            metrics.ms.commit = Some(commit_t0.elapsed().as_millis() as u64);
            metrics.task_calls += tw.call_count();
            record_perf(
                state_dir,
                cfg.behavior.record_metrics,
                &metrics.into_record("commit_error"),
            );
            if preserve_transcript_on_total_failure
                && let Some(txt) = annotation_transcript.or(fallback_transcript)
            {
                let meta = FailedCaptureMeta {
                    project: ctx.project.clone(),
                    cwd: ctx.repo_root.as_deref().unwrap_or(cwd).to_path_buf(),
                    stage: "commit".to_string(),
                    created_at: Utc::now(),
                    instructions: cli
                        .instructions
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string),
                };
                if let Ok(saved) = save_failed_transcript_with_meta(state_dir, txt, Some(&meta)) {
                    return Err(FlowAttemptError {
                        err: anyhow::Error::from(err).context(format!(
                            "failed to commit items to Taskwarrior; transcript preserved at {} (recover with `taskvoice retry`)",
                            saved.display()
                        )),
                        saved_capture: Some(saved),
                    });
                }
            }
            return Err(anyhow::Error::from(err)
                .context("failed to commit items to Taskwarrior")
                .into());
        }
    };
    metrics.ms.commit = Some(commit_t0.elapsed().as_millis() as u64);
    metrics.task_calls += tw.call_count();
    metrics.items = batch.items.len();

    // Compute compact receipt perf badge BEFORE clearing & printing receipt so user sees instant confirmation!
    let recent_perf = load_perf_records(state_dir);
    let preview_record = metrics.clone().into_record("ok");
    let perf_badge = format_receipt_perf_badge(&preview_record, &recent_perf, ui.color);

    renderer.clear()?;

    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&batch).map_err(anyhow::Error::from)?
        );
    } else {
        let receipt = render_permanent_receipt(
            &batch.items,
            &ctx.finding_tag,
            Some(&perf_badge),
            Local::now(),
            ui.color,
        );
        println!("{receipt}");
    }

    let (title, body) = summarize_committed_items(&batch.items, ctx.project.as_deref());
    send_notification(notify_enabled, &title, &body);

    // Run optional markdown brief sync AFTER printing the receipt so it never blocks confirmation.
    let sync_t0 = Instant::now();
    sync_markdown_warn(ctx, tw, cli, ui);
    metrics.ms.sync_md = Some(sync_t0.elapsed().as_millis() as u64);

    let final_record = metrics.into_record("ok");
    record_perf(state_dir, cfg.behavior.record_metrics, &final_record);
    if cli.timings && !cli.json {
        eprintln!("\n{}", format_timings_waterfall(&final_record, ui.color));
    }

    kitty::handle_overlay_exit(cli.overlay, cfg.ui.overlay_exit, cli.plain);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_items_retry_flow(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    items: Vec<StructuredItem>,
    explicit_project: Option<&str>,
    cli: &Cli,
    ui: UiContext,
    notify_enabled: bool,
    process_start: Instant,
) -> Result<FlowOutcome, FlowAttemptError> {
    let mut metrics = RunMetrics::new("retry", process_start);
    let ctx_t0 = Instant::now();
    let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, true);
    metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
    metrics.project = ctx.project.clone();
    emit_context_warning(&ctx, cli, ui);

    let tw = TaskwarriorClient::default();
    let open_tasks = tw
        .export_tasks(ctx.project.as_deref(), Some("pending"), None)
        .unwrap_or_default();
    let recent_findings = tw
        .export_tasks(
            ctx.project.as_deref(),
            Some("completed"),
            Some(&ctx.finding_tag),
        )
        .unwrap_or_default();

    let commit_opts = CommitOptions {
        default_project: ctx.project.clone(),
        default_tags: ctx.default_tags.clone(),
        default_due_time: cfg.behavior.default_due_time.clone(),
        finding_tag: ctx.finding_tag.clone(),
        raw_transcript: None,
        source_annotation: None,
        git_ref: cfg
            .behavior
            .attach_git_context
            .then(|| ctx.git_ref.clone())
            .flatten(),
        extra_tag: cfg.behavior.inbox_tag.clone(),
    };

    let mut renderer = InlineRenderer::new(ui);
    let mut guard = TerminalGuard::enter(ui)?;
    let decision = review_items_interactive(
        &mut renderer,
        &mut guard,
        cfg,
        state_dir,
        &ctx,
        items,
        &commit_opts,
        &open_tasks,
        &recent_findings,
        None,
        None,
        cli,
        ui,
        false,
    );

    match decision {
        Ok(ReviewDecision::Commit {
            items: selected,
            transcript: edited_transcript,
        }) => {
            guard.restore();
            commit_and_finalize(
                &mut renderer,
                &tw,
                cfg,
                &ctx,
                state_dir,
                cwd,
                &selected,
                edited_transcript.as_deref(),
                None,
                false,
                metrics,
                cli,
                ui,
                notify_enabled,
                "retry",
            )?;
            Ok(FlowOutcome::Committed)
        }
        Ok(ReviewDecision::Cancel | ReviewDecision::ReRecord) => {
            renderer.clear()?;
            guard.restore();
            if !cli.json {
                eprintln!("{}", style::dim(ui.color, "Cancelled."));
            }
            Ok(FlowOutcome::Cancelled)
        }
        Err(err) => {
            renderer.clear()?;
            guard.restore();
            Err(err.into())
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

#[allow(clippy::too_many_arguments)]
async fn run_retry_flow(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &RetryArgs,
    cli: &Cli,
    ui: UiContext,
    notify_enabled: bool,
    process_start: Instant,
) -> anyhow::Result<()> {
    if args.list {
        let captures = list_failed_captures(state_dir);
        if cli.json {
            let entries: Vec<_> = captures
                .iter()
                .map(|c| {
                    let meta = read_failed_meta(c.path());
                    json!({
                        "kind": c.kind_label(),
                        "path": c.path(),
                        "meta": meta,
                    })
                })
                .collect();
            println!("{}", serde_json::to_string_pretty(&entries)?);
        } else if captures.is_empty() {
            println!("No failed captures saved.");
        } else {
            println!(
                "{} ({} saved)",
                style::cyan_bold(ui.color, "◆ Saved failed captures"),
                captures.len()
            );
            for c in captures {
                let meta = read_failed_meta(c.path());
                let detail = meta
                    .map(|m| {
                        format!(
                            "stage:{} · proj:{}",
                            m.stage,
                            m.project.as_deref().unwrap_or("global")
                        )
                    })
                    .unwrap_or_else(|| "no metadata".to_string());
                println!(
                    "  [{}] {}  {}",
                    c.kind_label(),
                    c.path().display(),
                    style::dim(ui.color, &detail)
                );
            }
        }
        return Ok(());
    }

    let _retry_lock = acquire_retry_lock(state_dir)?;
    let Some(capture) = select_failed_capture(state_dir, args.id.as_deref())? else {
        if cli.json {
            println!("{{\"retried\": null}}");
        } else {
            println!("No failed captures to retry.");
        }
        return Ok(());
    };

    if args.drop {
        remove_failed_capture(capture.path());
        if cli.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "dropped": capture.path(),
                    "kind": capture.kind_label(),
                }))?
            );
        } else {
            println!(
                "{} Dropped saved capture {}",
                style::green(ui.color, "✓"),
                capture.path().display()
            );
        }
        return Ok(());
    }

    let meta = read_failed_meta(capture.path());
    let retry_project = cli
        .project
        .as_deref()
        .or_else(|| meta.as_ref().and_then(|m| m.project.as_deref()));
    let retry_instructions = cli
        .instructions
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| meta.as_ref().and_then(|m| m.instructions.as_deref()));
    let retry_cwd = meta
        .as_ref()
        .map(|m| m.cwd.as_path())
        .filter(|p| p.is_dir())
        .unwrap_or(cwd);

    if !cli.json {
        eprintln!(
            "{} Retrying {}{}",
            style::cyan(ui.color, "↻"),
            capture.path().display(),
            retry_project
                .map(|p| format!(" [proj:{p}]"))
                .unwrap_or_default()
        );
    }

    let result = match &capture {
        FailedCapture::AudioWav(path) => {
            run_voice_flow(
                cfg,
                state_dir,
                retry_cwd,
                Some(path.as_path()),
                retry_project,
                retry_instructions,
                cli,
                ui,
                notify_enabled,
                "retry",
                process_start,
            )
            .await
        }
        FailedCapture::Transcript(path) => {
            let text = fs::read_to_string(path)?;
            run_text_string_flow(
                cfg,
                state_dir,
                retry_cwd,
                &text,
                retry_project,
                retry_instructions,
                cli,
                ui,
                notify_enabled,
                "retry",
                process_start,
                false,
            )
            .await
        }
        FailedCapture::Items(path) => {
            let items = read_failed_items(path)?;
            run_items_retry_flow(
                cfg,
                state_dir,
                retry_cwd,
                items,
                retry_project,
                cli,
                ui,
                notify_enabled,
                process_start,
            )
        }
    };

    match result {
        Ok(FlowOutcome::Committed) => {
            remove_failed_capture(capture.path());
            Ok(())
        }
        Ok(FlowOutcome::Cancelled) => {
            // Preserve the failed capture intact when user cancels Review!
            if !cli.json {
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
        Err(attempt_err) => {
            // Remove the consumed capture ONLY when THIS retry attempt persisted a newer
            // durable successor (e.g. `.wav` -> `.txt`/`.items.json`, or partial commit -> `.items.json`).
            if let Some(ref successor) = attempt_err.saved_capture
                && successor != capture.path()
            {
                remove_failed_capture(capture.path());
            }
            Err(attempt_err.err)
        }
    }
}

async fn run_ask_flow(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &AskArgs,
    cli: &Cli,
    ui: UiContext,
    process_start: Instant,
) -> anyhow::Result<()> {
    let mut metrics = RunMetrics::new("ask", process_start);
    metrics.asr_model = Some(cfg.asr.model.clone());
    metrics.llm_model = Some(cfg.llm.model.clone());

    let shared_http = build_http_client(cfg.asr.timeout_secs.max(cfg.llm.timeout_secs))?;
    let mut renderer = InlineRenderer::new(ui);
    let mut guard = TerminalGuard::enter(ui)?;

    let (ctx, question) = if !args.question.is_empty() {
        let ctx_t0 = Instant::now();
        let ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, true);
        metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
        emit_context_warning(&ctx, cli, ui);
        (ctx, args.question.join(" "))
    } else {
        let (ctx, audio_out) = if let Some(path) = args.file.as_deref() {
            let ctx_t0 = Instant::now();
            let ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, true);
            metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
            emit_context_warning(&ctx, cli, ui);
            let (bytes, filename) = load_audio_file(path)?;
            (ctx, CaptureStageOutput::File { bytes, filename })
        } else {
            let max_dur = (cfg.audio.max_duration_secs > 0)
                .then(|| Duration::from_secs(cfg.audio.max_duration_secs));
            let mic_t0 = Instant::now();
            let (capture, mut level_rx) = AudioCapture::start_with_limit(
                cfg.audio.device.as_deref(),
                cfg.audio.sample_rate,
                max_dur,
            )?;
            metrics.ms.mic_open = Some(mic_t0.elapsed().as_millis() as u64);
            let ctx_t0 = Instant::now();
            let ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, true);
            metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
            emit_context_warning(&ctx, cli, ui);
            let out = capture_microphone_loop(&mut renderer, capture, &mut level_rx, &ctx, ui)?;
            (ctx, out)
        };

        let (bytes, filename, from_mic) = match audio_out {
            CaptureStageOutput::File { bytes, filename } => (bytes, filename, false),
            CaptureStageOutput::RawMic(raw) => {
                let enc_t0 = Instant::now();
                let encoded = tokio::task::spawn_blocking(move || raw.into_wav_result()).await??;
                metrics.ms.encode = Some(enc_t0.elapsed().as_millis() as u64);
                metrics.ms.first_audio = encoded.first_audio_ms;
                metrics.audio_secs = Some(encoded.duration.as_secs_f64());

                if encoded.duration < Duration::from_millis(MIN_SPEECH_DURATION_MS)
                    || encoded.peak_rms < MIN_SPEECH_PEAK_RMS
                {
                    renderer.clear()?;
                    guard.restore();
                    record_perf(
                        state_dir,
                        cfg.behavior.record_metrics,
                        &metrics.into_record("silent"),
                    );
                    if !cli.json {
                        eprintln!(
                            "{} Nothing heard (recording was silent or <0.25s).",
                            style::amber(ui.color, "⚠")
                        );
                    }
                    return Ok(());
                }
                (encoded.wav_bytes, "audio.wav".to_string(), true)
            }
            CaptureStageOutput::Cancelled => {
                renderer.clear()?;
                guard.restore();
                if !cli.json {
                    eprintln!("{}", style::dim(ui.color, "Cancelled."));
                }
                return Ok(());
            }
        };

        let asr = AsrClient::with_http_client(cfg.asr.clone(), shared_http.clone());
        let asr_t0 = Instant::now();
        let text = match run_transcribing_stage(
            &mut renderer,
            &asr,
            bytes.clone(),
            &filename,
            &ctx,
            &cfg.asr.model,
            ui,
        )
        .await
        {
            Ok(StageResult::Ready(t)) => {
                metrics.ms.asr = Some(asr_t0.elapsed().as_millis() as u64);
                t
            }
            Ok(StageResult::Cancelled) => {
                renderer.clear()?;
                guard.restore();
                if !cli.json {
                    eprintln!("{}", style::dim(ui.color, "Cancelled."));
                }
                return Ok(());
            }
            Err(err) => {
                renderer.clear()?;
                guard.restore();
                if from_mic {
                    let meta = FailedCaptureMeta {
                        project: ctx.project.clone(),
                        cwd: ctx.repo_root.as_deref().unwrap_or(cwd).to_path_buf(),
                        stage: "ask_asr".to_string(),
                        created_at: Utc::now(),
                        instructions: None,
                    };
                    if let Ok(saved) = save_failed_audio_with_meta(state_dir, &bytes, Some(&meta)) {
                        return Err(err.context(format!("audio preserved at {}", saved.display())));
                    }
                }
                return Err(err);
            }
        };
        (ctx, text)
    };
    metrics.project = ctx.project.clone();

    if !args.all && ctx.repo_project_unresolved {
        renderer.clear()?;
        guard.restore();
        bail!(
            "cannot auto-derive a Taskwarrior project name from this repository path; configure `project = \"...\"` in .taskvoice.toml, pass `-p <project>`, or pass `--all` to query across all projects"
        );
    }

    let scope_project = if args.all {
        None
    } else {
        ctx.project.as_deref()
    };
    let scope_label = scope_project.unwrap_or("all projects").to_string();

    let tw = TaskwarriorClient::default();
    let llm = LlmClient::with_http_client(cfg.llm.clone(), shared_http);
    let started = Instant::now();
    let mut tick = 0usize;

    let initial = render_thinking_frame(
        0,
        &question,
        &cfg.llm.model,
        Duration::ZERO,
        &scope_label,
        ui.color,
        ui.animations,
    );
    let _ = renderer.render(&initial);

    let llm_t0 = Instant::now();
    let mut fut = Box::pin(qa::run_qa(
        &tw,
        &llm,
        &question,
        scope_project,
        &ctx.finding_tag,
    ));
    let mut interval = tokio::time::interval(Duration::from_millis(80));
    interval.tick().await;

    let answer = loop {
        tokio::select! {
            res = &mut fut => match res {
                Ok(ans) => break ans,
                Err(err) => {
                    renderer.clear()?;
                    guard.restore();
                    return Err(err);
                }
            },
            _ = interval.tick() => {
                if poll_cancel_key(ui) {
                    renderer.clear()?;
                    guard.restore();
                    if !cli.json {
                        eprintln!("{}", style::dim(ui.color, "Cancelled."));
                    }
                    return Ok(());
                }
                if ui.animations {
                    tick = tick.wrapping_add(1);
                    let frame = render_thinking_frame(
                        tick,
                        &question,
                        &cfg.llm.model,
                        started.elapsed(),
                        &scope_label,
                        ui.color,
                        true,
                    );
                    let _ = renderer.render(&frame);
                }
            }
        }
    };
    metrics.ms.llm = Some(llm_t0.elapsed().as_millis() as u64);
    metrics.task_calls = tw.call_count();
    metrics.prompt_tokens = answer.usage.as_ref().and_then(|u| u.prompt_tokens);
    metrics.completion_tokens = answer.usage.as_ref().and_then(|u| u.completion_tokens);

    renderer.clear()?;
    guard.restore();

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&answer)?);
    } else {
        println!(
            "{}",
            render_markdown_answer(&answer.answer_markdown, &answer.scope, ui.color)
        );
    }

    let perf_rec = metrics.into_record("ok");
    record_perf(state_dir, cfg.behavior.record_metrics, &perf_rec);
    if cli.timings && !cli.json {
        eprintln!("\n{}", format_timings_waterfall(&perf_rec, ui.color));
    }

    // In Kitty overlays, `ask` answers must stay readable until keypress (override `notify` flash).
    let ask_overlay_exit = match cfg.ui.overlay_exit {
        OverlayExit::Instant => OverlayExit::Instant,
        OverlayExit::Notify | OverlayExit::Pause => OverlayExit::Pause,
    };
    kitty::handle_overlay_exit(cli.overlay, ask_overlay_exit, cli.plain);
    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
struct EditableDocument {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transcript: Option<String>,
    items: Vec<StructuredItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditedReviewDraft {
    pub transcript: Option<String>,
    pub items: Vec<StructuredItem>,
}

/// Split an `$EDITOR` / `$VISUAL` string respecting single/double quotes and backslash escapes.
pub fn split_editor_command(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = raw.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '\\' if !in_single => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            c if c.is_whitespace() && !in_single && !in_double => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn format_editable_draft(
    items: &[StructuredItem],
    transcript: Option<&str>,
    annotate_transcript: bool,
) -> anyhow::Result<String> {
    let doc = EditableDocument {
        transcript: transcript
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
        items: items.to_vec(),
    };
    let transcript_note = if doc.transcript.is_some() {
        if annotate_transcript {
            "# `transcript` is attached as a Taskwarrior annotation (edit it, or clear/delete it to skip).\n"
        } else {
            "# `transcript` is shown for reference (set `behavior.annotate_transcript = true` to attach it).\n"
        }
    } else {
        ""
    };
    let header = format!(
        "# Edit proposed Taskwarrior items below (TOML or JSON accepted).\n\
         # kind = \"todo\" | \"finding\" | \"complete\" | \"update\" | \"annotate\" | \"start\" | \"stop\"\n\
         # priority = \"H\" | \"M\" | \"L\" | due = \"YYYY-MM-DD\" | wait = \"YYYY-MM-DD\" | project = \"\" (global)\n\
         {transcript_note}\n"
    );
    Ok(format!("{header}{}", toml::to_string_pretty(&doc)?))
}

/// Open proposed items (and optional raw transcript) in `$EDITOR` as cleanly formatted TOML
/// (accepting TOML or JSON on save). Uses a `0600` temp file inside `state_dir/tmp/` and
/// preserves the file on parse error so user edits are never lost.
fn edit_items_in_editor(
    state_dir: &Path,
    items: &[StructuredItem],
    transcript: Option<&str>,
    annotate_transcript: bool,
    default_due_time: &str,
) -> anyhow::Result<EditedReviewDraft> {
    let body = format_editable_draft(items, transcript, annotate_transcript)?;

    let tmp_dir = state_dir.join("tmp");
    ensure_private_dir(&tmp_dir)?;
    let tmp_path = tmp_dir.join(format!("edit-{}.toml", Uuid::new_v4()));
    write_private_file_atomic(&tmp_path, body.as_bytes(), true)?;

    let editor = env::var("VISUAL")
        .or_else(|_| env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".to_string());
    let parts = split_editor_command(&editor);
    let bin = parts.first().map(String::as_str).unwrap_or("vi");
    let mut cmd = ProcessCommand::new(bin);
    for arg in parts.iter().skip(1) {
        cmd.arg(arg);
    }
    let status = match cmd.arg(&tmp_path).status() {
        Ok(s) => s,
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(anyhow::Error::from(e).context(format!("failed to launch editor `{bin}`")));
        }
    };

    let edited = fs::read_to_string(&tmp_path).unwrap_or_default();
    if !status.success() {
        let _ = fs::remove_file(&tmp_path);
        bail!("editor exited with non-zero status");
    }

    match parse_edited_document(&edited, default_due_time) {
        Ok(parsed) => {
            let _ = fs::remove_file(&tmp_path);
            Ok(parsed)
        }
        Err(err) => {
            // Preserve the edited file so the user does not lose their edits on a syntax typo!
            Err(err.context(format!("edited draft kept at {}", tmp_path.display())))
        }
    }
}

pub fn parse_edited_items(
    raw: &str,
    default_due_time: &str,
) -> anyhow::Result<Vec<StructuredItem>> {
    Ok(parse_edited_document(raw, default_due_time)?.items)
}

pub fn parse_edited_document(
    raw: &str,
    default_due_time: &str,
) -> anyhow::Result<EditedReviewDraft> {
    let trimmed = raw.trim();
    let parsed: EditableDocument = if trimmed.starts_with('{') {
        serde_json::from_str(trimmed)?
    } else {
        toml::from_str(trimmed)?
    };
    if parsed.items.is_empty() {
        bail!("items list cannot be empty");
    }

    let transcript = parsed
        .transcript
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut out = Vec::with_capacity(parsed.items.len());
    for mut item in parsed.items {
        item.description = item.description.trim().to_string();
        let needs_desc = matches!(
            item.kind,
            ItemKind::Todo | ItemKind::Finding | ItemKind::Annotate
        );
        if needs_desc && item.description.is_empty() {
            bail!("item description cannot be empty");
        }
        let needs_target = matches!(
            item.kind,
            ItemKind::Complete
                | ItemKind::Update
                | ItemKind::Annotate
                | ItemKind::Start
                | ItemKind::Stop
        );
        if needs_target {
            let raw_target = item
                .target
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("target ID/UUID is required for {:?}", item.kind))?;
            item.target = Some(validate_task_identifier(raw_target)?);
        }
        if let Some(due) = item.due.as_deref().filter(|s| !s.trim().is_empty()) {
            item.due = Some(normalize_due(due, default_due_time)?);
        } else {
            item.due = None;
        }
        if let Some(wait) = item.wait.as_deref().filter(|s| !s.trim().is_empty()) {
            item.wait = Some(normalize_due(wait, DEFAULT_WAIT_TIME)?);
        } else {
            item.wait = None;
        }
        item.tags = item
            .tags
            .into_iter()
            .filter_map(|t| sanitize_tag(&t))
            .collect();
        out.push(item);
    }
    Ok(EditedReviewDraft {
        transcript,
        items: out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_parser_accepts_toml_json_wait_and_action_kinds() {
        let toml_doc = r#"
[[items]]
kind = "todo"
description = "Run final eval"
due = "2026-12-12"
wait = "2026-12-08"
priority = "H"
tags = ["eval"]

[[items]]
kind = "complete"
target = "42"
description = ""
"#;
        let items = parse_edited_items(toml_doc, "23:59:59").unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].kind, ItemKind::Todo);
        assert_eq!(items[0].due.as_deref(), Some("2026-12-12T23:59:59"));
        assert_eq!(items[0].wait.as_deref(), Some("2026-12-08T09:00:00"));
        assert_eq!(items[0].priority, Some(Priority::H));
        assert_eq!(items[1].kind, ItemKind::Complete);
        assert_eq!(items[1].target.as_deref(), Some("42"));

        let json_doc = r#"{"transcript":"LoRA rank 16 matched full finetuning","items":[{"kind":"finding","description":"LoRA r=16 matched full FT","tags":["lora"]}]}"#;
        let draft = parse_edited_document(json_doc, "23:59:59").unwrap();
        assert_eq!(
            draft.transcript.as_deref(),
            Some("LoRA rank 16 matched full finetuning")
        );
        assert_eq!(draft.items.len(), 1);
        assert_eq!(draft.items[0].kind, ItemKind::Finding);
    }

    #[test]
    fn editable_draft_includes_and_roundtrips_raw_transcript() {
        let items = vec![StructuredItem {
            kind: ItemKind::Todo,
            description: "Run final eval".into(),
            target: None,
            project: None,
            due: Some("2026-12-12T23:59:59".into()),
            wait: None,
            priority: Some(Priority::H),
            tags: vec!["eval".into()],
        }];

        let rendered = format_editable_draft(
            &items,
            Some("Remember to run the final eval by Saturday"),
            true,
        )
        .unwrap();
        assert!(rendered.contains("transcript = \"Remember to run the final eval by Saturday\""));
        assert!(rendered.contains("[[items]]"));

        let parsed = parse_edited_document(&rendered, "23:59:59").unwrap();
        assert_eq!(
            parsed.transcript.as_deref(),
            Some("Remember to run the final eval by Saturday")
        );
        assert_eq!(parsed.items.len(), 1);

        // Clearing transcript to "" suppresses it cleanly.
        let cleared = rendered.replace(
            "transcript = \"Remember to run the final eval by Saturday\"",
            "transcript = \"\"",
        );
        let parsed_cleared = parse_edited_document(&cleared, "23:59:59").unwrap();
        assert_eq!(parsed_cleared.transcript, None);

        // When no transcript exists (e.g. meeting review), `transcript` is omitted.
        let no_tx = format_editable_draft(&items, None, true).unwrap();
        assert!(!no_tx.contains("transcript ="));
    }

    #[test]
    fn split_editor_command_handles_quotes_and_spaces() {
        assert_eq!(
            split_editor_command("\"/Applications/Visual Studio Code.app/code\" --wait"),
            vec![
                "/Applications/Visual Studio Code.app/code".to_string(),
                "--wait".to_string()
            ]
        );
        assert_eq!(
            split_editor_command("nvim -c 'set ft=toml'"),
            vec!["nvim", "-c", "set ft=toml"]
        );
    }

    #[test]
    fn related_hints_detect_duplicate_open_tasks_and_findings() {
        let open = vec![TwTask {
            id: Some(11),
            uuid: "11111111-1111-4111-8111-111111111111".into(),
            description: "Benchmark RoPE attention kernels".into(),
            status: "pending".into(),
            project: Some("paper".into()),
            due: None,
            wait: None,
            scheduled: None,
            start: None,
            entry: None,
            end: None,
            modified: None,
            priority: None,
            tags: vec![],
            annotations: vec![],
            depends: vec![],
            urgency: None,
        }];
        let items = vec![
            StructuredItem {
                kind: ItemKind::Todo,
                description: "Benchmark RoPE kernels on H100".into(),
                target: None,
                project: None,
                due: None,
                wait: None,
                priority: None,
                tags: vec![],
            },
            StructuredItem {
                kind: ItemKind::Todo,
                description: "Buy coffee beans".into(),
                target: None,
                project: None,
                due: None,
                wait: None,
                priority: None,
                tags: vec![],
            },
        ];
        let hints = compute_related_hints(&items, &open, &[]);
        assert!(hints[0].as_deref().is_some_and(|h| h.contains("open #11")));
        assert!(hints[1].is_none());
    }
}
