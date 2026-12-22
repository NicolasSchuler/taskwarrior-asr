//! Answer typed, recorded, and recovered questions without creating tasks.

mod presentation;

use super::capture::{
    CaptureStageOutput, StageResult, capture_microphone_loop, microphone_lost_note,
    report_nothing_heard, run_transcribing_stage,
};
use super::{CaptureOutput, CaptureRequest, FlowOutcome, capture_origin, safety_copy_note};
use crate::application::workspace::emit_context_warning;
use crate::audio::speech::heard_nothing;
use crate::audio::{AudioCapture, load_speech_file};
use crate::cli::AskArgs;
use crate::config::OverlayExit;
use crate::context::resolve_context;
use crate::perf::presentation::format_timings_waterfall;
use crate::perf::{RunMetrics, record_perf};
use crate::providers::{Providers, WarmUp};
use crate::qa;
use crate::recovery::store::{
    CaptureKind, CaptureStage, FailedCaptureMeta, save_failed_audio_with_meta,
};
use crate::taskwarrior::TaskwarriorClient;
use crate::ui::input::{ProcessingCancel, ProcessingInput, poll_cancel_key};
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{Progress, RenderEnv, render_markdown_answer, render_thinking_frame};
use crate::ui::{TerminalGuard, sanitize_display_text, style};
use presentation::{AnswerLines, render_sources};
use std::io::{self, Write};
use std::time::{Duration, Instant};

/// Answer a question about the tasks in `explicit_project` (or the project `cwd` resolves to),
/// typed, spoken, or read from `args.file`. A spoken question whose transcription fails is saved
/// under `failed/` as a question (`CaptureKind::Question`, stage `ask_asr`) for `retry`, which runs this again with the saved audio
/// as `args.file`. Ends [`FlowOutcome::Committed`] once the answer is printed.
pub(crate) async fn run_ask_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &AskArgs,
) -> anyhow::Result<FlowOutcome> {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        captured_at,
        ..
    } = request;
    let CaptureOutput {
        mode,
        ui,
        notify_enabled,
    } = output;
    // A spoken question stops with Enter: without a terminal to press it on, the microphone
    // would record until the time limit. Refused before anything opens.
    if args.question.is_empty() && args.file.is_none() && !ui.can_prompt {
        anyhow::bail!(
            "no question given, and no terminal to record a spoken one on: give it as text, `taskvoice ask \"what is due this week?\"`, or as a recording with `--file`"
        );
    }
    let mut metrics = RunMetrics::new("ask");
    metrics.asr_model = Some(crate::asr::AsrClient::model_label(&cfg.asr));
    metrics.llm_model = Some(cfg.llm.model.clone());

    let providers = Providers::new(cfg)?;
    let mut renderer = InlineRenderer::new(ui);
    let mut guard = TerminalGuard::enter(ui)?;

    let (ctx, question) = if !args.question.is_empty() {
        let ctx_t0 = Instant::now();
        let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, true);
        metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
        emit_context_warning(&ctx, mode, ui);
        (ctx, args.question.join(" "))
    } else {
        // Kept until the end of this block, after the transcription.
        let (ctx, audio_out, device_name, _warming) = if let Some(path) = args.file.as_deref() {
            let warming = providers.warm_up(WarmUp::LanguageModel);
            let ctx_t0 = Instant::now();
            let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, true);
            metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
            emit_context_warning(&ctx, mode, ui);
            let (bytes, filename) = load_speech_file(path)?;
            (
                ctx,
                CaptureStageOutput::File { bytes, filename },
                None,
                warming,
            )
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
            let device_name = capture.device_name.clone();
            let warming = providers.warm_up(WarmUp::Both);
            let ctx_t0 = Instant::now();
            let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, true);
            metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
            emit_context_warning(&ctx, mode, ui);
            // Blocking loop: `block_in_place` keeps other runtime tasks running.
            let out = tokio::task::block_in_place(|| {
                capture_microphone_loop(&mut renderer, capture, &mut level_rx, &ctx, ui, None)
            })?;
            (ctx, out, Some(device_name), warming)
        };

        let (bytes, filename, from_mic) = match audio_out {
            CaptureStageOutput::File { bytes, filename } => (bytes, filename, false),
            // A question is not a capture: stopped by a signal, it is dropped like a cancel.
            CaptureStageOutput::Cancelled
            | CaptureStageOutput::RawMic {
                stopped_by_signal: true,
                ..
            } => {
                renderer.clear()?;
                guard.restore();
                if !mode.json {
                    eprintln!("{}", style::dim(ui.color, "Cancelled."));
                }
                return Ok(FlowOutcome::Cancelled);
            }
            CaptureStageOutput::RawMic { raw, .. } => {
                let enc_t0 = Instant::now();
                let encoded =
                    match tokio::task::spawn_blocking(move || raw.into_wav_result()).await? {
                        Ok(encoded) => encoded,
                        Err(err) => {
                            let _ = renderer.clear();
                            guard.restore();
                            return Err(err.into());
                        }
                    };
                if crate::shutdown::termination_requested() {
                    let _ = renderer.clear();
                    guard.restore();
                    if !mode.json {
                        eprintln!("{}", style::dim(ui.color, "Cancelled."));
                    }
                    return Ok(FlowOutcome::Cancelled);
                }
                metrics.ms.encode = Some(enc_t0.elapsed().as_millis() as u64);
                metrics.ms.first_audio = encoded.first_audio_ms;
                metrics.audio_secs = Some(encoded.duration.as_secs_f64());

                // Without a terminal the recording loop has already said why it stopped. On
                // one, clear the frame and say it above the next one.
                if ui.is_tty
                    && !mode.json
                    && let Some(note) = microphone_lost_note(&encoded)
                {
                    renderer.clear()?;
                    // Raw mode is on: end the line with an explicit carriage return.
                    eprint!(
                        "{} {}\r\n",
                        style::amber(ui.color, "⚠"),
                        sanitize_display_text(&note)
                    );
                }

                if heard_nothing(encoded.duration, encoded.peak_rms) {
                    renderer.clear()?;
                    guard.restore();
                    record_perf(
                        state_dir,
                        cfg.behavior.record_metrics,
                        &metrics.into_record("silent"),
                    );
                    report_nothing_heard(
                        device_name.as_deref().unwrap_or("the microphone"),
                        mode,
                        ui,
                        notify_enabled,
                    );
                    return Ok(FlowOutcome::Cancelled);
                }
                (encoded.wav_bytes, "audio.wav".to_string(), true)
            }
        };

        let asr_t0 = Instant::now();
        let text = match run_transcribing_stage(
            &mut renderer,
            &providers.asr,
            bytes.clone(),
            &filename,
            &ctx,
            ui,
            &mut ProcessingCancel::new(ProcessingInput::Question),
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
                if !mode.json {
                    eprintln!("{}", style::dim(ui.color, "Cancelled."));
                }
                return Ok(FlowOutcome::Cancelled);
            }
            Err(err) => {
                let saved = if from_mic {
                    let captured_at =
                        captured_at.unwrap_or_else(|| chrono::Local::now().fixed_offset());
                    let origin = capture_origin(&ctx, cwd, None, captured_at);
                    Some(save_failed_audio_with_meta(
                        state_dir,
                        &bytes,
                        // Still at stage `ask_asr`, by which 0.1.1 knows a question.
                        Some(&FailedCaptureMeta {
                            kind: CaptureKind::Question,
                            ..origin.failed_meta(CaptureStage::AskAsr)
                        }),
                    ))
                } else {
                    None
                };
                let _ = renderer.clear();
                guard.restore();
                if let Some(saved) = saved {
                    return Err(err.context(safety_copy_note("audio", &saved, "")));
                }
                return Err(err);
            }
        };
        (ctx, text)
    };
    metrics.project = ctx.project.clone();

    let scope_project = match ctx.query_scope(args.all) {
        Ok(scope) => scope.project(),
        Err(err) => {
            let _ = renderer.clear();
            guard.restore();
            return Err(err);
        }
    };
    let scope_label = scope_project.unwrap_or("all projects").to_string();

    let tw = TaskwarriorClient::default();
    let llm = &providers.llm;
    let started = Instant::now();
    let mut tick = 0usize;

    let initial = render_thinking_frame(
        Progress::start(&cfg.llm.model),
        &question,
        &scope_label,
        RenderEnv::current(ui),
    );
    let _ = renderer.render(&initial);

    let qa_request = qa::QaRequest {
        question: &question,
        project: scope_project,
        finding_tag: &ctx.finding_tag,
        context_chars: cfg.ask.context_budget(),
        semantic: cfg
            .llm
            .embedding_model
            .as_deref()
            .map(|model| qa::SemanticSearch {
                llm,
                model,
                state_dir,
            }),
    };
    // On a terminal the answer is shown line by line as it arrives; `--json`, `--plain` and
    // piped output get it whole, as before.
    let streaming = ui.interactive_lists && !mode.json;
    let (sender, mut pieces) = tokio::sync::mpsc::unbounded_channel::<qa::AnswerEvent>();
    let mut lines = AnswerLines::new(&scope_label, ui.stdout_color);
    let mut fut = Box::pin(qa::run_qa_timed(
        &tw,
        llm,
        &qa_request,
        streaming.then_some(&sender),
        &mut metrics.ms,
    ));
    let mut interval = tokio::time::interval(Duration::from_millis(80));
    interval.tick().await;

    let result = loop {
        tokio::select! {
            res = &mut fut => break res,
            Some(piece) = pieces.recv() => show_answer_piece(&mut lines, &mut renderer, piece)?,
            _ = interval.tick() => {
                if poll_cancel_key(ui) {
                    drop(fut);
                    let shown = lines.started();
                    if shown {
                        print_raw_lines(&lines.finish())?;
                    }
                    renderer.clear()?;
                    guard.restore();
                    if !mode.json {
                        let note = if shown { "Stopped." } else { "Cancelled." };
                        eprintln!("{}", style::dim(ui.color, note));
                    }
                    return Ok(FlowOutcome::Cancelled);
                }
                if ui.animations && !lines.started() {
                    tick = tick.wrapping_add(1);
                    let frame = render_thinking_frame(Progress { tick, model: &cfg.llm.model, elapsed: started.elapsed() }, &question, &scope_label, RenderEnv::current(ui));
                    let _ = renderer.render(&frame);
                }
            }
        }
    };
    drop(fut);
    // Pieces sent just before the answer was complete, then its last line.
    while let Ok(piece) = pieces.try_recv() {
        show_answer_piece(&mut lines, &mut renderer, piece)?;
    }
    let lines_shown = lines.started();
    if lines_shown {
        print_raw_lines(&lines.finish())?;
    }
    let answer = match result {
        Ok(answer) => answer,
        Err(err) => {
            let _ = renderer.clear();
            guard.restore();
            return Err(err);
        }
    };
    metrics.task_calls = tw.call_count();
    metrics.prompt_tokens = answer.usage.as_ref().and_then(|u| u.prompt_tokens);
    metrics.completion_tokens = answer.usage.as_ref().and_then(|u| u.completion_tokens);

    renderer.clear()?;
    guard.restore();

    if mode.json {
        writeln!(
            io::stdout().lock(),
            "{}",
            serde_json::to_string_pretty(&answer)?
        )?;
    } else {
        let mut out = io::stdout().lock();
        if !lines_shown {
            writeln!(
                out,
                "{}",
                render_markdown_answer(&answer.answer_markdown, &answer.scope, ui.stdout_color)
            )?;
        }
        // A terminal gets the list of sources; piped output only when asked for.
        if args.sources || ui.interactive_lists {
            for line in render_sources(&answer, args.sources, ui.stdout_color) {
                writeln!(out, "{line}")?;
            }
        }
        if let Some(note) = &answer.retrieval_note {
            eprintln!("{} {note}", style::amber(ui.color, "⚠"));
        }
    }
    crate::shutdown::mark_work_completed();

    let perf_rec = metrics.into_record("ok");
    record_perf(state_dir, cfg.behavior.record_metrics, &perf_rec);
    if mode.timings && !mode.json {
        eprintln!("\n{}", format_timings_waterfall(&perf_rec, ui.color));
    }

    // In Kitty overlays, `ask` answers must stay readable until keypress (override `notify` flash).
    let ask_overlay_exit = match cfg.ui.overlay_exit {
        OverlayExit::Instant => OverlayExit::Instant,
        OverlayExit::Notify | OverlayExit::Pause => OverlayExit::Pause,
    };
    crate::ui::overlay::handle_overlay_exit(
        mode.overlay,
        ask_overlay_exit,
        mode.plain || mode.json,
    );
    Ok(FlowOutcome::Committed)
}

/// Show the lines of a streamed answer that `piece` completes, clearing the spinner before the
/// first one.
fn show_answer_piece(
    lines: &mut AnswerLines,
    renderer: &mut InlineRenderer,
    piece: qa::AnswerEvent,
) -> io::Result<()> {
    let was_shown = lines.started();
    let ready = lines.event(piece);
    if !was_shown && lines.started() {
        renderer.clear()?;
    }
    print_raw_lines(&ready)
}

/// Print `lines` to stdout while the terminal is in raw mode, where a line break does not return
/// the cursor to the first column.
fn print_raw_lines(lines: &[String]) -> io::Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    let mut out = io::stdout().lock();
    for line in lines {
        write!(out, "{line}\r\n")?;
    }
    out.flush()
}
