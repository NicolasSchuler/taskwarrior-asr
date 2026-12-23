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
use crate::context::{ResolvedContext, resolve_context};
use crate::perf::presentation::format_timings_waterfall;
use crate::perf::{RunMetrics, record_perf};
use crate::providers::{Providers, WarmUp};
use crate::qa::{self, QaAnswer};
use crate::recovery::store::{
    CaptureKind, CaptureStage, FailedCaptureMeta, save_failed_audio_with_meta,
};
use crate::taskwarrior::TaskwarriorClient;
use crate::ui::input::{ProcessingCancel, ProcessingInput, poll_cancel_key};
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{
    AfterRecording, Progress, RenderEnv, render_markdown_answer, render_spoken_question,
    render_thinking_frame,
};
use crate::ui::{TerminalGuard, style, warning_row};
use presentation::{AnswerLines, render_sources};
use std::io::{self, Write};
use std::time::{Duration, Instant};

/// Answer a question about the tasks in `explicit_project` (or the project `cwd` resolves to),
/// typed, spoken, or read from `args.file`. A spoken question whose transcription fails is saved
/// under `failed/` as a question (`CaptureKind::Question`, stage `ask_asr`) for `retry`, which
/// runs this again with the saved audio as `args.file`. Ends [`FlowOutcome::Committed`] once the
/// answer is printed.
pub(crate) async fn run_ask_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &AskArgs,
) -> anyhow::Result<FlowOutcome> {
    // A spoken question stops with Enter: without a terminal to press it on, the microphone
    // would record until the time limit. Refused before anything opens.
    if args.question.is_empty() && args.file.is_none() && !output.ui.can_prompt {
        anyhow::bail!(
            "no question given, and no terminal to record a spoken one on: give it as text, `taskvoice ask \"what is due this week?\"`, or as a recording with `--file`"
        );
    }
    let cfg = request.cfg;
    let mut metrics = RunMetrics::new("ask");
    metrics.asr_model = Some(crate::asr::AsrClient::model_label(&cfg.asr));
    metrics.llm_model = Some(cfg.llm.model.clone());
    let providers = Providers::new(cfg)?;
    let mut ask = Ask {
        request,
        output,
        renderer: InlineRenderer::new(output.ui),
        guard: TerminalGuard::enter(output.ui)?,
        metrics,
        providers,
        question_shown: false,
    };

    let Some((ctx, question)) = ask.question(args).await? else {
        return Ok(FlowOutcome::Cancelled);
    };
    ask.metrics.project = ctx.project.clone();
    let scope_project = match ctx.query_scope(args.all) {
        Ok(scope) => scope.project(),
        Err(err) => return Err(ask.failed(err)),
    };
    let tw = TaskwarriorClient::default();
    let Some((answer, lines_shown)) = ask.answer(&tw, &ctx, &question, scope_project).await? else {
        return Ok(FlowOutcome::Cancelled);
    };
    ask.metrics.task_calls = tw.call_count();
    ask.metrics.prompt_tokens = answer.usage.as_ref().and_then(|u| u.prompt_tokens);
    ask.metrics.completion_tokens = answer.usage.as_ref().and_then(|u| u.completion_tokens);

    ask.renderer.clear()?;
    ask.guard.restore();
    print_answer(&answer, lines_shown, args, output)?;
    crate::shutdown::mark_work_completed();
    ask.finish();
    Ok(FlowOutcome::Committed)
}

/// One `ask` while it runs: the terminal it draws on and what it measures.
struct Ask<'a> {
    request: CaptureRequest<'a>,
    output: CaptureOutput,
    renderer: InlineRenderer,
    guard: TerminalGuard,
    metrics: RunMetrics,
    providers: Providers,
    /// A spoken question is on the screen already, above the frames.
    question_shown: bool,
}

/// A spoken question's audio, ready for speech-to-text.
struct QuestionAudio {
    bytes: Vec<u8>,
    filename: String,
    /// Recorded now (and saved for `retry` if speech-to-text fails), not read from a file.
    from_mic: bool,
}

impl Ask<'_> {
    /// Clear the frame and give the terminal back, then say the question was dropped (`note`).
    /// A frame that cannot be cleared (the terminal closed) does not turn that into an error.
    fn cancelled(&mut self, note: &str) {
        let _ = self.renderer.clear();
        self.guard.restore();
        if !self.output.mode.json {
            eprintln!("{}", style::muted(self.output.ui.color, note));
        }
    }

    /// Clear the frame and give the terminal back before `err` is reported.
    fn failed(&mut self, err: impl Into<anyhow::Error>) -> anyhow::Error {
        let _ = self.renderer.clear();
        self.guard.restore();
        err.into()
    }

    /// The project context of the question, timed, with its warning shown.
    fn context(&mut self) -> ResolvedContext {
        let CaptureRequest {
            cfg,
            state_dir,
            cwd,
            explicit_project,
            ..
        } = self.request;
        let started = Instant::now();
        let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, true);
        self.metrics.ms.context = Some(started.elapsed().as_millis() as u64);
        emit_context_warning(&ctx, self.output.mode, self.output.ui);
        ctx
    }

    /// The question and its context: typed, or transcribed from `args.file` or the microphone.
    /// `None` when it was dropped (cancelled, stopped or silent), which has been said.
    async fn question(
        &mut self,
        args: &AskArgs,
    ) -> anyhow::Result<Option<(ResolvedContext, String)>> {
        if !args.question.is_empty() {
            let ctx = self.context();
            return Ok(Some((ctx, args.question.join(" "))));
        }
        // The warm-up runs until the end of this function, after the transcription.
        let (ctx, audio, device_name, _warming) = if let Some(path) = args.file.as_deref() {
            let warming = self.providers.warm_up(WarmUp::LanguageModel);
            let ctx = self.context();
            let (bytes, filename) = load_speech_file(path)?;
            (
                ctx,
                CaptureStageOutput::File { bytes, filename },
                None,
                warming,
            )
        } else {
            let cfg = self.request.cfg;
            let max_dur = (cfg.audio.max_duration_secs > 0)
                .then(|| Duration::from_secs(cfg.audio.max_duration_secs));
            let mic_t0 = Instant::now();
            let (capture, mut level_rx) = AudioCapture::start_with_limit(
                cfg.audio.device.as_deref(),
                cfg.audio.sample_rate,
                max_dur,
            )?;
            self.metrics.ms.mic_open = Some(mic_t0.elapsed().as_millis() as u64);
            let device_name = capture.device_name.clone();
            let warming = self.providers.warm_up(WarmUp::Both);
            let ctx = self.context();
            let ui = self.output.ui;
            // Blocking loop: `block_in_place` keeps other runtime tasks running.
            let out = tokio::task::block_in_place(|| {
                capture_microphone_loop(
                    &mut self.renderer,
                    capture,
                    &mut level_rx,
                    &ctx,
                    ui,
                    AfterRecording::Answer,
                    None,
                )
            })?;
            (ctx, out, Some(device_name), warming)
        };
        let Some(audio) = self
            .audio_to_transcribe(audio, device_name.as_deref())
            .await?
        else {
            return Ok(None);
        };
        let Some(text) = self.transcribe(&ctx, audio).await? else {
            return Ok(None);
        };
        Ok(Some((ctx, text)))
    }

    /// The audio to transcribe: the file as read, or the recording encoded. `None` when the
    /// question was dropped: cancelled, stopped by a signal (a question is not a capture, so it
    /// is not kept), or silent.
    async fn audio_to_transcribe(
        &mut self,
        audio: CaptureStageOutput,
        device_name: Option<&str>,
    ) -> anyhow::Result<Option<QuestionAudio>> {
        let raw = match audio {
            CaptureStageOutput::File { bytes, filename } => {
                return Ok(Some(QuestionAudio {
                    bytes,
                    filename,
                    from_mic: false,
                }));
            }
            CaptureStageOutput::Cancelled
            | CaptureStageOutput::RawMic {
                stopped_by_signal: true,
                ..
            } => {
                self.cancelled("Stopped before the question was asked.");
                return Ok(None);
            }
            CaptureStageOutput::RawMic { raw, .. } => raw,
        };
        let enc_t0 = Instant::now();
        let encoded = match tokio::task::spawn_blocking(move || raw.into_wav_result()).await? {
            Ok(encoded) => encoded,
            Err(err) => return Err(self.failed(err)),
        };
        if crate::shutdown::termination_requested() {
            self.cancelled("Stopped before the question was asked.");
            return Ok(None);
        }
        self.metrics.ms.encode = Some(enc_t0.elapsed().as_millis() as u64);
        self.metrics.ms.first_audio = encoded.first_audio_ms;
        self.metrics.audio_secs = Some(encoded.duration.as_secs_f64());

        let CaptureOutput {
            mode,
            ui,
            notify_enabled,
        } = self.output;
        // Without a terminal the recording loop has already said why it stopped. On one, clear
        // the frame and say it above the next one.
        if ui.is_tty
            && !mode.json
            && let Some(note) = microphone_lost_note(&encoded)
        {
            self.renderer.clear()?;
            // Raw mode is on: end the line with an explicit carriage return.
            let row = warning_row(&note, ui.color).replace('\n', "\r\n");
            eprint!("{row}\r\n");
        }

        if heard_nothing(encoded.duration, encoded.peak_rms) {
            self.renderer.clear()?;
            self.guard.restore();
            let CaptureRequest { cfg, state_dir, .. } = self.request;
            record_perf(
                state_dir,
                cfg.behavior.record_metrics,
                &self.metrics.clone().into_record("silent"),
            );
            report_nothing_heard(
                device_name.unwrap_or("the microphone"),
                mode,
                ui,
                notify_enabled,
            );
            return Ok(None);
        }
        Ok(Some(QuestionAudio {
            bytes: encoded.wav_bytes,
            filename: "audio.wav".to_string(),
            from_mic: true,
        }))
    }

    /// The spoken question as text. `None` when it was cancelled, which has been said.
    async fn transcribe(
        &mut self,
        ctx: &ResolvedContext,
        audio: QuestionAudio,
    ) -> anyhow::Result<Option<String>> {
        let asr_t0 = Instant::now();
        let stage = run_transcribing_stage(
            &mut self.renderer,
            &self.providers.asr,
            audio.bytes.clone(),
            &audio.filename,
            ctx,
            self.output.ui,
            &mut ProcessingCancel::new(ProcessingInput::Question),
        )
        .await;
        match stage {
            Ok(StageResult::Ready(text)) => {
                self.metrics.ms.asr = Some(asr_t0.elapsed().as_millis() as u64);
                self.show_question(&text)?;
                Ok(Some(text))
            }
            Ok(StageResult::Cancelled) => {
                self.cancelled("Stopped before the question was asked.");
                Ok(None)
            }
            Err(err) => Err(self.transcription_failed(ctx, &audio, err)),
        }
    }

    /// On a terminal, where the answer replaces every frame, leave a spoken question above it as
    /// speech-to-text understood it.
    fn show_question(&mut self, question: &str) -> anyhow::Result<()> {
        let CaptureOutput { mode, ui, .. } = self.output;
        if mode.json || !ui.is_tty {
            return Ok(());
        }
        self.renderer.clear()?;
        self.guard.without_raw_mode(|| {
            for row in render_spoken_question(question, RenderEnv::current(ui)) {
                eprintln!("{row}");
            }
        });
        self.question_shown = true;
        Ok(())
    }

    /// Speech-to-text failed: a question recorded now is saved under `failed/` for
    /// `taskvoice inbox`, and the error says where.
    fn transcription_failed(
        &mut self,
        ctx: &ResolvedContext,
        audio: &QuestionAudio,
        err: anyhow::Error,
    ) -> anyhow::Error {
        let CaptureRequest {
            state_dir,
            cwd,
            captured_at,
            ..
        } = self.request;
        let saved = audio.from_mic.then(|| {
            let captured_at = captured_at.unwrap_or_else(|| chrono::Local::now().fixed_offset());
            let origin = capture_origin(ctx, cwd, None, captured_at);
            save_failed_audio_with_meta(
                state_dir,
                &audio.bytes,
                // Still at stage `ask_asr`, by which 0.1.1 knows a question.
                Some(&FailedCaptureMeta {
                    kind: CaptureKind::Question,
                    ..origin.failed_meta(CaptureStage::AskAsr)
                }),
            )
        });
        let err = self.failed(err);
        match saved {
            Some(saved) => err.context(safety_copy_note("audio", &saved)),
            None => err,
        }
    }

    /// Ask the language model, showing the answer line by line as it arrives on a terminal.
    /// Returns it and whether its lines were shown; `None` when the user stopped it, which has
    /// been said.
    async fn answer(
        &mut self,
        tw: &TaskwarriorClient,
        ctx: &ResolvedContext,
        question: &str,
        scope_project: Option<&str>,
    ) -> anyhow::Result<Option<(QaAnswer, bool)>> {
        let CaptureRequest { cfg, state_dir, .. } = self.request;
        let CaptureOutput { mode, ui, .. } = self.output;
        let scope_label = scope_project.unwrap_or("all projects").to_string();
        let started = Instant::now();
        let mut tick = 0usize;

        let asked = (!self.question_shown).then_some(question);
        let initial = render_thinking_frame(
            Progress::start(&cfg.llm.model),
            asked,
            &scope_label,
            RenderEnv::current(ui),
        );
        let _ = self.renderer.render(&initial);

        let llm = &self.providers.llm;
        let qa_request = qa::QaRequest {
            question,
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
        let mut lines = AnswerLines::new(&scope_label, RenderEnv::stdout(ui));
        let mut fut = Box::pin(qa::run_qa_timed(
            tw,
            llm,
            &qa_request,
            streaming.then_some(&sender),
            &mut self.metrics.ms,
        ));
        let mut interval = tokio::time::interval(Duration::from_millis(80));
        interval.tick().await;

        let result = loop {
            tokio::select! {
                res = &mut fut => break res,
                Some(piece) = pieces.recv() => show_answer_piece(&mut lines, &mut self.renderer, piece)?,
                _ = interval.tick() => {
                    if poll_cancel_key(ui) {
                        drop(fut);
                        let shown = lines.started();
                        if shown {
                            print_raw_lines(&lines.finish())?;
                        }
                        self.cancelled(if shown { "Stopped." } else { "Stopped before the answer." });
                        return Ok(None);
                    }
                    if ui.animations && !lines.started() {
                        tick = tick.wrapping_add(1);
                        let frame = render_thinking_frame(Progress { tick, model: &cfg.llm.model, elapsed: started.elapsed() }, asked, &scope_label, RenderEnv::current(ui));
                        let _ = self.renderer.render(&frame);
                    }
                }
            }
        };
        drop(fut);
        // Pieces sent just before the answer was complete, then its last line.
        while let Ok(piece) = pieces.try_recv() {
            show_answer_piece(&mut lines, &mut self.renderer, piece)?;
        }
        let lines_shown = lines.started();
        if lines_shown {
            print_raw_lines(&lines.finish())?;
        }
        match result {
            Ok(answer) => Ok(Some((answer, lines_shown))),
            Err(err) => Err(self.failed(err)),
        }
    }

    /// Record the run's timings (and show them with `--timings`), then close a Kitty overlay.
    fn finish(self) {
        let CaptureRequest { cfg, state_dir, .. } = self.request;
        let mode = self.output.mode;
        let perf_rec = self.metrics.into_record("ok");
        record_perf(state_dir, cfg.behavior.record_metrics, &perf_rec);
        if mode.timings && !mode.json {
            eprintln!(
                "\n{}",
                format_timings_waterfall(&perf_rec, self.output.ui.color)
            );
        }

        // In Kitty overlays, `ask` answers must stay readable until keypress (override `notify`
        // flash).
        let ask_overlay_exit = match cfg.ui.overlay_exit {
            OverlayExit::Instant => OverlayExit::Instant,
            OverlayExit::Notify | OverlayExit::Pause => OverlayExit::Pause,
        };
        crate::ui::overlay::handle_overlay_exit(
            mode.overlay,
            ask_overlay_exit,
            mode.plain || mode.json,
        );
    }
}

/// Print the answer on stdout: as JSON, or as Markdown unless its lines were already shown as
/// they arrived, then its sources (on a terminal, or with `--sources`) and any note about how
/// it was found.
fn print_answer(
    answer: &QaAnswer,
    lines_shown: bool,
    args: &AskArgs,
    output: CaptureOutput,
) -> anyhow::Result<()> {
    let CaptureOutput { mode, ui, .. } = output;
    if mode.json {
        writeln!(
            io::stdout().lock(),
            "{}",
            crate::text::to_json_pretty(answer)?
        )?;
        return Ok(());
    }
    let mut out = io::stdout().lock();
    if !lines_shown {
        writeln!(
            out,
            "{}",
            render_markdown_answer(
                &answer.answer_markdown,
                &answer.scope,
                RenderEnv::stdout(ui)
            )
        )?;
    }
    // A terminal gets the list of sources; piped output only when asked for.
    if args.sources || ui.interactive_lists {
        for line in render_sources(answer, args.sources, RenderEnv::stdout(ui)) {
            writeln!(out, "{line}")?;
        }
    }
    if let Some(note) = &answer.retrieval_note {
        eprintln!("{}", warning_row(note, ui.color));
    }
    Ok(())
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
