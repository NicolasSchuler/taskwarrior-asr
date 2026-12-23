//! Record or load audio, transcribe it, and route text through structuring and Review.

use super::advice::{Setup, llm_problem_and_advice};
use super::clipboard;
use super::commit::{
    CaptureExecution, CaptureSource, ReviewedCapture, commit_and_finalize, emit_capture_event,
    keep_unstructured_capture,
};
use super::review::{
    Fallback, ReviewDecision, ReviewExtras, ReviewRequest, left_out_lines, print_left_out,
    review_items_interactive,
};
use super::workspace::{PrefetchedWorkspace, spawn_workspace_prefetch_at};
use super::{
    CaptureOutput, CaptureRequest, FlowOutcome, capture_clock, capture_origin, preserve_in_flight,
    remove_in_flight, require_confirmation_possible,
};
use crate::application::OutputMode;
use crate::application::workspace::emit_context_warning;
use crate::asr::AsrClient;
use crate::audio;
use crate::audio::endpoint::{SilenceState, SilenceStop};
use crate::audio::speech::{MIN_SPEECH_DURATION_MS, heard_nothing};
use crate::audio::{AudioCapture, AudioCaptureResult, RawCapturedAudio, load_speech_file};
use crate::capture_commit::CaptureReview;
use crate::cli::TextArgs;
use crate::config::Config;
use crate::context::{ResolvedContext, merge_instructions, resolve_context};
use crate::domain::{CommitOptions, LeftOut};
use crate::in_flight::InFlightCapture;
use crate::llm::{LlmClient, LlmError, StructureOutcome};
use crate::notify::{self, EventKind, emit_event, send_notification};
use crate::perf::{RunMetrics, record_perf};
use crate::providers::{Providers, WarmUp, Warming};
use crate::recovery::store::{CaptureStage, FailedCaptureMeta};
use crate::shutdown::{stopped_by_signal_error, termination_requested};
use crate::taskwarrior::TaskwarriorClient;
use crate::tty;
use crate::ui::input::{
    DiscardKey, LastCancelKey, ProcessingCancel, ProcessingInput, ProcessingPoll, discard_key,
    drain_pending_key_events, is_discard_key, recording_discard_key,
};
use crate::ui::input::{poll_prompt_line, read_prompt_line};
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{
    AfterRecording, CaptureInput, Progress, RecordingStatus, RenderEnv, UnstructuredWords,
    render_recording_frame, render_structuring_frame, render_transcribing_frame,
    render_unstructured_choice_frame, responsive_waveform_width,
};
use crate::ui::waveform::WaveformMeter;
use crate::ui::{
    TerminalGuard, UiContext, sanitize_display_text, style, usable_size, warning_row,
    wrap_for_stderr,
};
use anyhow::bail;
use chrono::{DateTime, FixedOffset, Local};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use std::io::{self, IsTerminal, Read};
use std::path::Path;
use std::time::{Duration, Instant};

/// Notification title for a recording that held no speech.
pub(crate) const NOTHING_HEARD_TITLE: &str = "taskvoice · nothing heard";

/// What to tell the user when a recording from `device` held no speech: nothing was saved, and
/// where to look (a muted or wrong input device, or on macOS a missing microphone permission).
pub(crate) fn nothing_heard_message(device: &str) -> String {
    nothing_heard_message_for(device, cfg!(target_os = "macos"))
}

pub(super) fn nothing_heard_message_for(device: &str, macos: bool) -> String {
    let mut message = format!(
        "Nothing heard from \"{device}\" (silent or shorter than {:.2}s) — nothing was saved. Check the input device and its level",
        MIN_SPEECH_DURATION_MS as f64 / 1000.0
    );
    if macos {
        message.push_str("; on macOS also System Settings → Privacy & Security → Microphone");
    }
    message.push('.');
    message
}

/// Tell the user a recording held no speech. Under `--overlay` the overlay would otherwise close
/// just as it does after a saved capture, so it also sends a notification and stays open until a
/// key is pressed, the way it does after an error.
pub(super) fn report_nothing_heard(
    device: &str,
    mode: OutputMode,
    ui: UiContext,
    notify_enabled: bool,
) {
    let message = nothing_heard_message(device);
    if !mode.json {
        eprintln!("{}", warning_row(&message, ui.color));
    }
    if mode.overlay && !termination_requested() {
        send_notification(notify_enabled, NOTHING_HEARD_TITLE, &message);
        crate::ui::overlay::hold_overlay_open(
            true,
            mode.plain || mode.json,
            "Nothing saved — press any key to close",
        );
    }
}

pub(super) enum CaptureStageOutput {
    RawMic {
        raw: RawCapturedAudio,
        /// Recording stopped because a termination signal arrived or the terminal hung up, not
        /// because the user finished.
        stopped_by_signal: bool,
    },
    File {
        bytes: Vec<u8>,
        filename: String,
    },
    Cancelled,
}

pub(super) enum StageResult<T> {
    Ready(T),
    Cancelled,
}

/// How long the check before a first recording waits for the built-in speech-to-text address.
const SETUP_PROBE_WAIT: Duration = Duration::from_millis(500);

/// No speech-to-text server is set up and none answers at the built-in address, so a recording
/// was not started.
#[derive(Debug, thiserror::Error)]
#[error("no speech server is set up, so taskvoice did not start recording")]
pub struct VoiceNotSetUp;

/// Before the microphone opens for a new recording, refuse when neither the config file
/// nor a `TASKVOICE_ASR_*` variable set up a speech-to-text server (`asr_configured`), no
/// `asr.command` is set, and nothing accepts a connection at the built-in local address: such a
/// recording could only fail ([`VoiceNotSetUp`]). The same goes for an address nothing can be
/// sent to. Any other server someone set up is not checked here, since a recording it cannot take
/// waits for `taskvoice inbox`.
pub(crate) fn check_speech_to_text_is_set_up(
    cfg: &Config,
    asr_configured: bool,
) -> anyhow::Result<()> {
    if !cfg.asr.command.is_empty() {
        return Ok(());
    }
    if crate::config::check_base_url(&cfg.asr.base_url).is_err() {
        let invalid = crate::asr::AsrError::ConnectionFailed {
            url: crate::http::diagnostic_origin(&cfg.asr.base_url),
            failure: crate::http::ConnectFailure::InvalidAddress,
            details: "it is not an http:// or https:// address with a host".to_string(),
            attempts: 1,
        };
        return Err(anyhow::Error::new(invalid).context(
            "the address of the speech server is not usable, so taskvoice did not start recording",
        ));
    }
    if asr_configured {
        return Ok(());
    }
    let Ok(url) = reqwest::Url::parse(&cfg.asr.base_url) else {
        return Ok(());
    };
    let addrs = url.socket_addrs(|| None).unwrap_or_default();
    if addrs
        .iter()
        .any(|addr| std::net::TcpStream::connect_timeout(addr, SETUP_PROBE_WAIT).is_ok())
    {
        return Ok(());
    }
    Err(VoiceNotSetUp.into())
}

pub(crate) async fn run_voice_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    audio_file: Option<&Path>,
    source: CaptureSource<'_>,
) -> anyhow::Result<FlowOutcome> {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_instructions,
        allow_fallback,
        clipboard,
        captured_at,
        llm_set_up,
        ..
    } = request;
    let CaptureOutput {
        mode,
        ui,
        notify_enabled,
    } = output;
    let tw = TaskwarriorClient::default();
    let providers = Providers::new(cfg)?;
    let run = VoiceRun {
        request,
        output,
        providers: &providers,
        tw: &tw,
        source,
        audio_file,
    };

    loop {
        // A retry keeps the time the words were first spoken; a new recording starts now.
        let captured_at = captured_at.unwrap_or_else(|| Local::now().fixed_offset());
        let mut metrics = RunMetrics::new(source.label());
        metrics.asr_model = Some(crate::asr::AsrClient::model_label(&cfg.asr));
        metrics.llm_model = Some(cfg.llm.model.clone());

        let mut renderer = InlineRenderer::new(ui);
        // One terminal guard spans recording, transcription, structuring and Review.
        let mut guard = TerminalGuard::enter(ui)?;

        let (
            Captured {
                ctx,
                prefetch,
                device_name,
                warming,
            },
            input,
        ) = run.record_or_load(&mut renderer, captured_at, &mut metrics)?;
        metrics.project = ctx.project.clone();
        let origin = capture_origin(&ctx, cwd, explicit_instructions, captured_at);

        let recording = match input {
            // The user still has the file, so it is not copied into the in-flight spool.
            CaptureStageOutput::File { bytes, filename } => Recording {
                bytes,
                filename,
                in_flight: None,
                no_safety_copy: None,
                warning: None,
                input: ProcessingInput::File,
            },
            CaptureStageOutput::Cancelled => {
                end_before_transcription(&mut renderer, &mut guard, &prefetch);
                if !mode.json && !mode.plain {
                    eprintln!("{}", style::muted(ui.color, "Recording discarded."));
                }
                return Ok(FlowOutcome::Cancelled);
            }
            CaptureStageOutput::RawMic {
                raw,
                stopped_by_signal,
            } => {
                // The transcribing frame comes first; the encoding runs on the blocking pool.
                let initial = render_transcribing_frame(
                    Progress::start(&cfg.asr.model),
                    ctx.badge_label().as_deref(),
                    CaptureInput::Microphone,
                    RenderEnv::current(ui),
                );
                let _ = renderer.render(&initial);
                let secured = secure_recording(
                    cfg,
                    state_dir,
                    &origin.failed_meta_with_clipboard(CaptureStage::Processing, clipboard),
                    raw,
                    stopped_by_signal,
                    !mode.dry_run,
                    &mut metrics,
                )
                .await;
                match secured {
                    Ok(Secured::Ready(recording)) => recording,
                    Ok(Secured::NothingHeard) => {
                        end_before_transcription(&mut renderer, &mut guard, &prefetch);
                        if !mode.dry_run {
                            record_perf(
                                state_dir,
                                cfg.behavior.record_metrics,
                                &metrics.into_record("silent"),
                            );
                        }
                        report_nothing_heard(
                            device_name.as_deref().unwrap_or("the microphone"),
                            mode,
                            ui,
                            notify_enabled,
                        );
                        if stopped_by_signal || termination_requested() {
                            return Err(stopped_by_signal_error());
                        }
                        return Ok(FlowOutcome::Cancelled);
                    }
                    Ok(Secured::Interrupted(err)) | Err(err) => {
                        end_before_transcription(&mut renderer, &mut guard, &prefetch);
                        return Err(err);
                    }
                }
            }
        };

        // Transcription, structuring, Review and commit.
        let outcome = process_recording(
            &mut renderer,
            &mut guard,
            CaptureExecution {
                cfg,
                ctx: &ctx,
                state_dir,
                origin: &origin,
                tw: &tw,
                source,
            },
            RecordingInput {
                providers: &providers,
                warming,
                prefetch_handle: prefetch,
                recording,
                allow_rerecord: audio_file.is_none(),
                allow_fallback,
                llm_set_up,
                clipboard,
            },
            metrics,
            output,
        )
        .await?;
        match outcome {
            RecordingOutcome::Committed => return Ok(FlowOutcome::Committed),
            RecordingOutcome::Cancelled => return Ok(FlowOutcome::Cancelled),
            RecordingOutcome::ReRecord => continue,
        }
    }
}

/// What a voice capture keeps between re-recordings.
#[derive(Clone, Copy)]
struct VoiceRun<'a> {
    request: CaptureRequest<'a>,
    output: CaptureOutput,
    providers: &'a Providers,
    tw: &'a TaskwarriorClient,
    source: CaptureSource<'a>,
    /// `--file`: transcribe this instead of recording.
    audio_file: Option<&'a Path>,
}

/// What was started while recording (or loading the file): the resolved context, the workspace
/// fetch for Review and the server connections.
struct Captured {
    ctx: ResolvedContext,
    prefetch: tokio::task::JoinHandle<PrefetchedWorkspace>,
    /// The microphone's name, for "Nothing heard"; `None` for a file.
    device_name: Option<String>,
    warming: Warming,
}

impl VoiceRun<'_> {
    /// Record from the microphone, or load `--file`. The microphone opens before context
    /// resolution (`git rev-parse`), and the Taskwarrior workspace is fetched while the user
    /// speaks.
    fn record_or_load(
        &self,
        renderer: &mut InlineRenderer,
        captured_at: DateTime<FixedOffset>,
        metrics: &mut RunMetrics,
    ) -> anyhow::Result<(Captured, CaptureStageOutput)> {
        let cfg = self.request.cfg;
        let ui = self.output.ui;
        if let Some(path) = self.audio_file {
            // The file's transcription starts at once; the language model comes next.
            let warming = self.providers.warm_up(WarmUp::LanguageModel);
            let (ctx, prefetch) =
                resolve_and_prefetch(&self.request, self.output, self.tw, captured_at, metrics);
            let (bytes, filename) = load_speech_file(path)?;
            let captured = Captured {
                ctx,
                prefetch,
                device_name: None,
                warming,
            };
            return Ok((captured, CaptureStageOutput::File { bytes, filename }));
        }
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
        // Connections to both servers open while the user speaks.
        let warming = self.providers.warm_up(WarmUp::Both);

        // Fetched during the recording, so structuring waits for Taskwarrior only if the fetch
        // outlasts the recording and transcription.
        let (ctx, prefetch) =
            resolve_and_prefetch(&self.request, self.output, self.tw, captured_at, metrics);
        let event = |kind| notify::Event::new(kind, self.source.label(), ctx.project.as_deref());
        emit_event(&cfg.behavior.on_event, &event(EventKind::RecordingStarted));

        // Blocking loop: `block_in_place` keeps other runtime tasks (the prefetch) running.
        let silence = SilenceStop::from_setting(cfg.audio.stop_after_silence_secs);
        let out = tokio::task::block_in_place(|| {
            let then = if self.output.mode.yes {
                AfterRecording::Save
            } else {
                AfterRecording::Review
            };
            capture_microphone_loop(renderer, capture, &mut level_rx, &ctx, ui, then, silence)
        });
        emit_event(&cfg.behavior.on_event, &event(EventKind::RecordingStopped));
        let captured = Captured {
            ctx,
            prefetch,
            device_name: Some(device_name),
            warming,
        };
        match out {
            Ok(out) => Ok((captured, out)),
            Err(err) => {
                captured.prefetch.abort();
                Err(err)
            }
        }
    }
}

/// What became of a microphone recording before transcription.
pub(super) enum Secured {
    /// Encoded and, when possible, kept on disk: ready to transcribe.
    Ready(Recording),
    /// Too short or too quiet to hold speech; nothing was kept.
    NothingHeard,
    /// A stop arrived; the recording was moved into `failed/`, and this is the error to end with.
    Interrupted(anyhow::Error),
}

/// Encode a microphone recording on the blocking pool and keep it on disk, with `meta`, before
/// transcription and before anything touches the terminal again, so closing the terminal, a kill
/// or an error from here on cannot lose it.
pub(super) async fn secure_recording(
    cfg: &Config,
    state_dir: &Path,
    meta: &FailedCaptureMeta,
    raw: RawCapturedAudio,
    stopped_by_signal: bool,
    save_safety_copy: bool,
    metrics: &mut RunMetrics,
) -> anyhow::Result<Secured> {
    let microphone_lost = raw.microphone_lost;
    let enc_t0 = Instant::now();
    let encoded: AudioCaptureResult =
        tokio::task::spawn_blocking(move || raw.into_wav_result()).await??;
    metrics.ms.encode = Some(enc_t0.elapsed().as_millis() as u64);
    metrics.ms.first_audio = encoded.first_audio_ms;
    metrics.audio_secs = Some(encoded.duration.as_secs_f64());
    if heard_nothing(encoded.duration, encoded.peak_rms) {
        return Ok(Secured::NothingHeard);
    }

    let (in_flight, no_safety_copy) = if save_safety_copy {
        match InFlightCapture::begin_with_audio(state_dir, &encoded.wav_bytes, meta) {
            Ok(capture) => (Some(capture), None),
            Err(err) => (
                None,
                Some(format!("the recording has no safety copy ({err})")),
            ),
        }
    } else {
        (None, None)
    };
    if stopped_by_signal || termination_requested() {
        return Ok(Secured::Interrupted(if save_safety_copy {
            preserve_in_flight(
                in_flight,
                CaptureStage::Interrupted,
                no_safety_copy,
                stopped_by_signal_error(),
            )
        } else {
            stopped_by_signal_error()
        }));
    }

    let mut warns = Vec::new();
    if encoded.truncated_by_limit {
        warns.push(format!(
            "recording stopped at {}s safety limit",
            cfg.audio.max_duration_secs
        ));
    }
    warns.extend(mic_warning(
        encoded.stream_error.as_deref(),
        microphone_lost,
        encoded.duration,
    ));
    warns.extend(no_safety_copy.clone());
    Ok(Secured::Ready(Recording {
        bytes: encoded.wav_bytes,
        filename: "audio.wav".to_string(),
        in_flight,
        no_safety_copy,
        warning: (!warns.is_empty()).then(|| warns.join("; ")),
        input: ProcessingInput::Microphone(encoded.duration),
    }))
}

/// Stop the workspace fetch and give the terminal back, for a capture that ends before
/// transcription.
fn end_before_transcription(
    renderer: &mut InlineRenderer,
    guard: &mut TerminalGuard,
    prefetch: &tokio::task::JoinHandle<PrefetchedWorkspace>,
) {
    prefetch.abort();
    let _ = renderer.clear();
    guard.restore();
}

/// Resolve the repository context (with this capture's instructions merged in), show its warning,
/// and start fetching the Taskwarrior workspace for Review.
fn resolve_and_prefetch(
    request: &CaptureRequest<'_>,
    output: CaptureOutput,
    tw: &TaskwarriorClient,
    captured_at: DateTime<FixedOffset>,
    metrics: &mut RunMetrics,
) -> (
    ResolvedContext,
    tokio::task::JoinHandle<PrefetchedWorkspace>,
) {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        explicit_instructions,
        ..
    } = *request;
    let CaptureOutput { mode, ui, .. } = output;
    let ctx_t0 = Instant::now();
    // A dry run does not move the hotkey's fallback repository (`last_repo`).
    let mut ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, !mode.dry_run);
    ctx.instructions = merge_instructions(&[ctx.instructions.as_deref(), explicit_instructions]);
    metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
    emit_context_warning(&ctx, mode, ui);
    let handle = spawn_workspace_prefetch_at(
        tw.clone(),
        ctx.clone(),
        cfg.behavior.default_due_time.clone(),
        capture_clock(captured_at),
        ui.is_tty && !mode.yes,
    );
    (ctx, handle)
}

/// An encoded recording on its way through transcription, Review and commit.
pub(super) struct Recording {
    pub(super) bytes: Vec<u8>,
    pub(super) filename: String,
    /// The microphone recording's on-disk copy; `None` for `--file` captures and when the copy
    /// could not be written (`no_safety_copy` then says why).
    pub(super) in_flight: Option<InFlightCapture>,
    pub(super) no_safety_copy: Option<String>,
    /// Shown in Review: recording limits, mic warnings, a missing safety copy.
    pub(super) warning: Option<String>,
    /// Where the audio came from, for what the cancel keys do while it is processed.
    pub(super) input: ProcessingInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RecordingOutcome {
    Committed,
    Cancelled,
    ReRecord,
}

/// Transcribe a recording, structure and review it, and commit it. The in-flight copy is
/// deleted when the capture is committed or the user cancels, and moved into `failed/` (with the
/// transcript, once there is one) when anything fails or a termination signal arrives.
pub(super) struct RecordingInput<'a> {
    pub(super) providers: &'a Providers,
    /// Stopped once the transcription is done.
    pub(super) warming: Warming,
    pub(super) prefetch_handle: tokio::task::JoinHandle<PrefetchedWorkspace>,
    pub(super) recording: Recording,
    pub(super) allow_rerecord: bool,
    /// `--allow-fallback`, see [`CaptureRequest::allow_fallback`].
    pub(super) allow_fallback: bool,
    /// See [`CaptureRequest::llm_set_up`].
    pub(super) llm_set_up: bool,
    /// `--clipboard`, see [`CaptureRequest::clipboard`].
    pub(super) clipboard: Option<&'a str>,
}

pub(super) async fn process_recording(
    renderer: &mut InlineRenderer,
    guard: &mut TerminalGuard,
    execution: CaptureExecution<'_>,
    input: RecordingInput<'_>,
    mut metrics: RunMetrics,
    output: CaptureOutput,
) -> anyhow::Result<RecordingOutcome> {
    let CaptureExecution {
        cfg,
        ctx,
        state_dir,
        source,
        ..
    } = execution;
    let CaptureOutput { mode, ui, .. } = output;
    let RecordingInput {
        providers,
        warming,
        prefetch_handle,
        recording,
        allow_rerecord,
        allow_fallback,
        llm_set_up,
        clipboard,
    } = input;
    let Recording {
        bytes,
        filename,
        in_flight,
        no_safety_copy,
        mut warning,
        input,
    } = recording;
    let mut cancel = ProcessingCancel::new(input).leaving(source.leaving());

    let asr_t0 = Instant::now();
    let transcribed = run_transcribing_stage(
        renderer,
        &providers.asr,
        bytes,
        &filename,
        ctx,
        ui,
        &mut cancel,
    )
    .await;
    drop(warming);
    let transcript = match transcribed {
        Ok(StageResult::Ready(text)) => {
            metrics.ms.asr = Some(asr_t0.elapsed().as_millis() as u64);
            text
        }
        Ok(StageResult::Cancelled) => {
            prefetch_handle.abort();
            return end_before_commit(renderer, guard, in_flight, no_safety_copy, source, mode, ui);
        }
        Err(err) => {
            prefetch_handle.abort();
            if !mode.dry_run {
                emit_capture_event(&execution, EventKind::Failed, None);
            }
            let failure = if mode.dry_run {
                err
            } else {
                preserve_in_flight(in_flight, CaptureStage::Asr, no_safety_copy, err)
            };
            let _ = renderer.clear();
            guard.restore();
            metrics.ms.asr = Some(asr_t0.elapsed().as_millis() as u64);
            if !mode.dry_run {
                record_perf(
                    state_dir,
                    cfg.behavior.record_metrics,
                    &metrics.into_record("asr_error"),
                );
            }
            return Err(failure);
        }
    };
    if let Some(capture) = &in_flight
        && let Err(err) = capture.save_transcript(&transcript)
    {
        let note = format!("the transcript has no safety copy ({err})");
        warning = Some(match warning {
            Some(prev) => format!("{prev}; {note}"),
            None => note,
        });
    }

    let reviewed = run_structure_and_review(
        renderer,
        guard,
        StructureRequest {
            cfg,
            llm: &providers.llm,
            prefetch_handle,
            state_dir,
            ctx,
            transcript: &transcript,
            prior_warning: warning.as_deref(),
            allow_rerecord,
            audio_stages: true,
            allow_fallback,
            llm_set_up,
            clipboard,
            source,
        },
        output,
        &mut metrics,
        &mut cancel,
    )
    .await;

    match reviewed {
        Ok(StructureStep::ModelUnavailable(error)) => {
            let _ = renderer.clear();
            guard.restore();
            Err(keep_unstructured_capture(
                error,
                in_flight,
                execution,
                &transcript,
                clipboard,
                output,
                metrics,
            ))
        }
        Ok(StructureStep::Reviewed(
            ReviewDecision::Commit {
                items,
                transcript: edited_transcript,
                review,
            },
            capture_warnings,
        )) => {
            guard.restore();
            commit_and_finalize(
                renderer,
                execution,
                ReviewedCapture {
                    items: &items,
                    review,
                    annotation_transcript: edited_transcript.as_deref(),
                    fallback_transcript: Some(&transcript),
                    in_flight,
                    source_annotation: clipboard.map(clipboard::annotation).as_deref(),
                    warnings: &capture_warnings,
                },
                output,
                metrics,
            )?;
            Ok(RecordingOutcome::Committed)
        }
        Ok(StructureStep::Reviewed(ReviewDecision::ReRecord, _)) => {
            let removal_warning = remove_in_flight(in_flight);
            renderer.clear()?;
            guard.restore();
            warn_unless_json(removal_warning, mode, ui);
            Ok(RecordingOutcome::ReRecord)
        }
        Ok(StructureStep::Reviewed(ReviewDecision::Cancel, _)) => {
            end_before_commit(renderer, guard, in_flight, no_safety_copy, source, mode, ui)
        }
        Err(err) => {
            let failure = preserve_in_flight(in_flight, CaptureStage::Review, no_safety_copy, err);
            let _ = renderer.clear();
            guard.restore();
            Err(failure)
        }
    }
}

/// A capture stopped before commit: by a termination signal, which moves its in-flight copy into
/// `failed/` and ends with an error, or by the user, which discards it as before.
fn end_before_commit(
    renderer: &mut InlineRenderer,
    guard: &mut TerminalGuard,
    in_flight: Option<InFlightCapture>,
    no_safety_copy: Option<String>,
    source: CaptureSource<'_>,
    mode: OutputMode,
    ui: UiContext,
) -> anyhow::Result<RecordingOutcome> {
    if termination_requested() {
        let failure = preserve_in_flight(
            in_flight,
            CaptureStage::Interrupted,
            no_safety_copy,
            stopped_by_signal_error(),
        );
        let _ = renderer.clear();
        guard.restore();
        return Err(failure);
    }
    let removal_warning = remove_in_flight(in_flight);
    renderer.clear()?;
    guard.restore();
    warn_unless_json(removal_warning, mode, ui);
    // A dry run ends here after printing its preview.
    if !mode.json && !mode.dry_run {
        eprintln!(
            "{}",
            style::muted(ui.color, &wrap_for_stderr(source.not_saved(), 0))
        );
    }
    Ok(RecordingOutcome::Cancelled)
}

fn warn_unless_json(warning: Option<String>, mode: OutputMode, ui: UiContext) {
    if let Some(warning) = warning
        && !mode.json
    {
        eprintln!("{}", warning_row(&warning, ui.color));
    }
}

pub(crate) async fn run_text_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &TextArgs,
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
    // Without any text there is nothing to confirm, so that problem is named first.
    if !input.trim().is_empty() {
        require_confirmation_possible(output.mode, output.ui, "sort the text into tasks")?;
    }

    run_text_string_flow(request, output, &input, CaptureSource::Text).await
}

pub(super) async fn run_text_string_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    input: &str,
    source: CaptureSource<'_>,
) -> anyhow::Result<FlowOutcome> {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        explicit_instructions,
        allow_fallback,
        captured_at,
        clipboard,
        llm_set_up,
        ..
    } = request;
    let CaptureOutput { mode, ui, .. } = output;
    let captured_at = captured_at.unwrap_or_else(|| Local::now().fixed_offset());
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(anyhow::anyhow!("text input cannot be empty"));
    }

    let mut metrics = RunMetrics::new(source.label());
    metrics.llm_model = Some(cfg.llm.model.clone());

    let ctx_t0 = Instant::now();
    let mut ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, !mode.dry_run);
    ctx.instructions = merge_instructions(&[ctx.instructions.as_deref(), explicit_instructions]);
    metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
    metrics.project = ctx.project.clone();
    emit_context_warning(&ctx, mode, ui);

    let tw = TaskwarriorClient::default();
    let prefetch_handle = spawn_workspace_prefetch_at(
        tw.clone(),
        ctx.clone(),
        cfg.behavior.default_due_time.clone(),
        capture_clock(captured_at),
        ui.is_tty && !mode.yes,
    );
    let providers = Providers::new(cfg)?;
    let origin = capture_origin(&ctx, cwd, explicit_instructions, captured_at);
    // Typed words are kept on disk like a recording, so closing the window cannot lose them; a
    // saved capture that is opened again still has its own copy.
    let keep_copy = matches!(source, CaptureSource::Text) && !mode.dry_run;
    let (in_flight, no_safety_copy) = match keep_copy.then(|| {
        let meta = origin.failed_meta_with_clipboard(CaptureStage::Processing, clipboard);
        InFlightCapture::begin_with_transcript(state_dir, trimmed, &meta)
    }) {
        None => (None, None),
        Some(Ok(capture)) => (Some(capture), None),
        Some(Err(err)) => (
            None,
            Some(format!("the typed text has no safety copy ({err})")),
        ),
    };

    let mut renderer = InlineRenderer::new(ui);
    let mut guard = TerminalGuard::enter(ui)?;

    let reviewed = run_structure_and_review(
        &mut renderer,
        &mut guard,
        StructureRequest {
            cfg,
            llm: &providers.llm,
            prefetch_handle,
            state_dir,
            ctx: &ctx,
            transcript: trimmed,
            prior_warning: no_safety_copy.as_deref(),
            allow_rerecord: false,
            audio_stages: false,
            allow_fallback,
            llm_set_up,
            clipboard,
            source,
        },
        output,
        &mut metrics,
        &mut ProcessingCancel::new(ProcessingInput::Text).leaving(source.leaving()),
    )
    .await;

    let execution = CaptureExecution {
        cfg,
        ctx: &ctx,
        state_dir,
        origin: &origin,
        tw: &tw,
        source,
    };
    match reviewed {
        Ok(StructureStep::ModelUnavailable(error)) => {
            // A terminal that just closed refuses the write; the words are kept all the same.
            let _ = renderer.clear();
            guard.restore();
            Err(keep_unstructured_capture(
                error, in_flight, execution, trimmed, clipboard, output, metrics,
            ))
        }
        Ok(StructureStep::Reviewed(
            ReviewDecision::Commit {
                items,
                transcript: edited_transcript,
                review,
            },
            capture_warnings,
        )) => {
            guard.restore();
            commit_and_finalize(
                &mut renderer,
                execution,
                ReviewedCapture {
                    items: &items,
                    review,
                    annotation_transcript: edited_transcript.as_deref(),
                    fallback_transcript: matches!(source, CaptureSource::Text).then_some(trimmed),
                    in_flight,
                    source_annotation: clipboard.map(clipboard::annotation).as_deref(),
                    warnings: &capture_warnings,
                },
                output,
                metrics,
            )?;
            Ok(FlowOutcome::Committed)
        }
        Ok(StructureStep::Reviewed(ReviewDecision::Cancel | ReviewDecision::ReRecord, _)) => {
            end_before_commit(
                &mut renderer,
                &mut guard,
                in_flight,
                no_safety_copy,
                source,
                mode,
                ui,
            )?;
            Ok(FlowOutcome::Cancelled)
        }
        Err(err) => {
            let failure = preserve_in_flight(in_flight, CaptureStage::Review, no_safety_copy, err);
            let _ = renderer.clear();
            guard.restore();
            Err(failure)
        }
    }
}

/// Why a microphone recording ends without the user pressing a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnaskedStop {
    /// SIGTERM / SIGHUP: the recording stops but is kept, like meeting mode does.
    Signal,
    /// The configured maximum recording length was reached.
    Limit,
    /// The microphone stopped working; the flow continues with what was captured.
    MicrophoneLost,
}

fn unasked_stop(capture: &AudioCapture) -> Option<UnaskedStop> {
    if termination_requested() {
        Some(UnaskedStop::Signal)
    } else if capture.is_limit_hit() {
        Some(UnaskedStop::Limit)
    } else if capture.microphone_lost() {
        Some(UnaskedStop::MicrophoneLost)
    } else {
        None
    }
}

/// The warning for a microphone stream error, saying so when it ended the recording. Shown in
/// Review, after a voice question, and in the hotkey worker's notification.
pub(crate) fn mic_warning(
    stream_error: Option<&str>,
    microphone_lost: bool,
    recorded: Duration,
) -> Option<String> {
    let err = stream_error?;
    Some(if microphone_lost {
        format!(
            "recording stopped early because the microphone stopped working ({err}); continuing with the {:.1}s recorded until then",
            recorded.as_secs_f64()
        )
    } else {
        format!("mic warning: {err}")
    })
}

/// Why a recording ended early, when the microphone stopped working during it.
pub(super) fn microphone_lost_note(audio: &AudioCaptureResult) -> Option<String> {
    if !audio.microphone_lost {
        return None;
    }
    mic_warning(audio.stream_error.as_deref(), true, audio.duration)
}

/// Record until Enter, a cancel key, a signal, the length cap, a lost microphone or, with
/// `silence` (`audio.stop_after_silence_secs`), enough quiet after speech, which the frame counts
/// down before it stops.
pub(super) fn capture_microphone_loop(
    renderer: &mut InlineRenderer,
    capture: AudioCapture,
    level_rx: &mut tokio::sync::mpsc::UnboundedReceiver<audio::AudioLevel>,
    ctx: &ResolvedContext,
    ui: UiContext,
    then: AfterRecording,
    mut silence: Option<SilenceStop>,
) -> anyhow::Result<CaptureStageOutput> {
    let (mut cols, _) = ui.current_size();
    let mut meter = WaveformMeter::new(responsive_waveform_width(cols));
    let repo_badge = ctx.badge_label();
    let started_at = Instant::now();
    let mut paused_duration = Duration::ZERO;
    let mut pause_started: Option<Instant> = None;

    if !ui.is_tty {
        eprintln!("Recording… press Enter to stop, or Ctrl+C to discard it.");
        if silence.is_none() {
            level_rx.close();
        }
        let stdin_is_tty = io::stdin().is_terminal();
        let mut stdin_open = true;
        loop {
            if let Some(stop) = &mut silence {
                while let Ok(level) = level_rx.try_recv() {
                    if stop.observe(&level) == SilenceState::Stop {
                        eprintln!("Recording stopped: quiet after speech.");
                        return Ok(CaptureStageOutput::RawMic {
                            raw: capture.stop_raw()?,
                            stopped_by_signal: false,
                        });
                    }
                }
            }
            if let Some(reason) = unasked_stop(&capture) {
                if reason == UnaskedStop::MicrophoneLost {
                    eprintln!("Recording stopped: the microphone stopped working.");
                }
                return Ok(CaptureStageOutput::RawMic {
                    raw: capture.stop_raw()?,
                    stopped_by_signal: reason == UnaskedStop::Signal,
                });
            }
            if !stdin_open {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            if poll_prompt_line()? {
                let line = read_prompt_line()?;
                if termination_requested() {
                    return Ok(CaptureStageOutput::RawMic {
                        raw: capture.stop_raw()?,
                        stopped_by_signal: true,
                    });
                }
                if line.is_empty() {
                    if stdin_is_tty {
                        capture.cancel();
                        return Ok(CaptureStageOutput::Cancelled);
                    }
                    // Non-TTY EOF (e.g., `/dev/null`): keep recording until signal or duration limit.
                    stdin_open = false;
                    continue;
                }
                return Ok(CaptureStageOutput::RawMic {
                    raw: capture.stop_raw()?,
                    stopped_by_signal: false,
                });
            }
        }
    }

    let mut rendered_static = false;
    let mut confirm_discard = false;
    let mut last_cancel_key = LastCancelKey::default();
    let mut stopping_in: Option<u64> = None;
    loop {
        if let Some(reason) = unasked_stop(&capture) {
            return Ok(CaptureStageOutput::RawMic {
                raw: capture.stop_raw()?,
                stopped_by_signal: reason == UnaskedStop::Signal,
            });
        }

        while let Ok(level) = level_rx.try_recv() {
            meter.push(level.rms, level.peak, level.paused);
            let Some(stop) = &mut silence else {
                continue;
            };
            let shown = match stop.observe(&level) {
                SilenceState::Stop => {
                    return Ok(CaptureStageOutput::RawMic {
                        raw: capture.stop_raw()?,
                        stopped_by_signal: false,
                    });
                }
                SilenceState::StoppingIn(left) => Some(left.as_secs_f32().ceil() as u64),
                SilenceState::Listening => None,
            };
            if shown != stopping_in {
                stopping_in = shown;
                rendered_static = false;
            }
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
                &RecordingStatus {
                    elapsed: active_elapsed,
                    paused,
                    microphone: &capture.device_name,
                    stream_warning: stream_warn.as_deref(),
                    confirm_discard,
                    stopping_in_secs: stopping_in,
                    then,
                },
                repo_badge.as_deref(),
                RenderEnv::new(ui, cols),
            );
            renderer.render(&frame)?;
            rendered_static = true;
        }

        if !tty::poll_event(Duration::from_millis(33))? {
            continue;
        }
        let key = match tty::read_event()? {
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                key
            }
            Event::Resize(new_cols, new_rows) => {
                cols = usable_size(new_cols, new_rows).0;
                meter.set_width(responsive_waveform_width(cols));
                rendered_static = false;
                continue;
            }
            _ => continue,
        };
        let since_previous = last_cancel_key.since_previous(is_discard_key(&key), Instant::now());
        match recording_discard_key(&key, confirm_discard, active_elapsed, since_previous) {
            DiscardKey::Discard => {
                capture.cancel();
                return Ok(CaptureStageOutput::Cancelled);
            }
            step @ (DiscardKey::Ask | DiscardKey::Keep) => {
                confirm_discard = step == DiscardKey::Ask;
                rendered_static = false;
                continue;
            }
            DiscardKey::Ignore => continue,
            DiscardKey::Other => {}
        }
        match key.code {
            KeyCode::Enter => {
                return Ok(CaptureStageOutput::RawMic {
                    raw: capture.stop_raw()?,
                    stopped_by_signal: false,
                });
            }
            KeyCode::Char(' ') => {
                let now_paused = capture.toggle_pause();
                rendered_static = false;
                if now_paused {
                    pause_started = Some(Instant::now());
                } else if let Some(ps) = pause_started.take() {
                    paused_duration += ps.elapsed();
                }
            }
            _ => {}
        }
    }
}

/// Transcribe `audio_bytes` behind the transcription progress frame; `cancel` decides what the
/// cancel keys do meanwhile.
pub(super) async fn run_transcribing_stage(
    renderer: &mut InlineRenderer,
    asr: &AsrClient,
    audio_bytes: Vec<u8>,
    filename: &str,
    ctx: &ResolvedContext,
    ui: UiContext,
    cancel: &mut ProcessingCancel,
) -> anyhow::Result<StageResult<String>> {
    let model = asr.model();
    let repo_badge = ctx.badge_label();
    let started = Instant::now();
    let mut tick = 0usize;

    let input = CaptureInput::from(cancel.input());
    let initial = render_transcribing_frame(
        Progress::start(model),
        repo_badge.as_deref(),
        input,
        RenderEnv::current(ui),
    );
    let _ = renderer.render(&cancel.with_keys(initial, ui));

    if cancel.poll(ui) == ProcessingPoll::Cancel {
        return Ok(StageResult::Cancelled);
    }

    let mut fut = Box::pin(asr.transcribe(audio_bytes, filename, &ctx.vocabulary));
    let mut interval = tokio::time::interval(Duration::from_millis(80));
    interval.tick().await;

    loop {
        tokio::select! {
            res = &mut fut => {
                return Ok(StageResult::Ready(res?));
            }
            _ = interval.tick() => {
                let polled = cancel.poll(ui);
                if polled == ProcessingPoll::Cancel {
                    return Ok(StageResult::Cancelled);
                }
                if ui.animations || polled == ProcessingPoll::NoticeChanged {
                    if ui.animations {
                        tick = tick.wrapping_add(1);
                    }
                    let frame = render_transcribing_frame(Progress { tick, model, elapsed: started.elapsed() }, repo_badge.as_deref(), input, RenderEnv::current(ui));
                    let _ = renderer.render(&cancel.with_keys(frame, ui));
                }
            }
        }
    }
}

/// The transcript and its corresponding workspace must go through Review together.
struct StructureRequest<'a> {
    cfg: &'a Config,
    llm: &'a LlmClient,
    prefetch_handle: tokio::task::JoinHandle<PrefetchedWorkspace>,
    state_dir: &'a Path,
    ctx: &'a ResolvedContext,
    transcript: &'a str,
    prior_warning: Option<&'a str>,
    allow_rerecord: bool,
    audio_stages: bool,
    /// `--allow-fallback`: with `--yes`, save words the model could not structure as one task.
    allow_fallback: bool,
    /// Someone set up a language model ([`CaptureRequest::llm_set_up`]).
    llm_set_up: bool,
    /// `--clipboard`: shown in Review and attached to the new tasks.
    clipboard: Option<&'a str>,
    source: CaptureSource<'a>,
}

/// How structuring a capture ended.
enum StructureStep {
    /// Review (or `--yes`) decided; the warnings shown so far, for `--json`.
    Reviewed(ReviewDecision, Vec<String>),
    /// Unattended (`--yes` without `--allow-fallback`), and the model could not structure the
    /// words: keep them for `taskvoice inbox`.
    ModelUnavailable(LlmError),
}

async fn run_structure_and_review(
    renderer: &mut InlineRenderer,
    guard: &mut TerminalGuard,
    request: StructureRequest<'_>,
    output: CaptureOutput,
    metrics: &mut RunMetrics,
    cancel: &mut ProcessingCancel,
) -> anyhow::Result<StructureStep> {
    let StructureRequest {
        cfg,
        llm,
        prefetch_handle,
        state_dir,
        ctx,
        transcript,
        prior_warning,
        allow_rerecord,
        audio_stages,
        allow_fallback,
        llm_set_up,
        clipboard,
        source,
    } = request;
    let CaptureOutput { mode, ui, .. } = output;
    let repo_badge = ctx.badge_label();
    let started = Instant::now();
    let input = CaptureInput::from(cancel.input());

    // Immediately show the raw transcript in dimmed text while awaiting prefetched snapshot + LLM.
    let initial_frame = render_structuring_frame(
        Progress::start(&cfg.llm.model),
        transcript,
        repo_badge.as_deref(),
        input,
        RenderEnv::current(ui),
    );
    let _ = renderer.render(&cancel.with_keys(initial_frame, ui));

    let wait_snap_t0 = Instant::now();
    let mut interval = tokio::time::interval(Duration::from_millis(80));
    interval.tick().await;
    let mut tick = 0usize;
    let mut prefetch_handle = prefetch_handle;

    let prefetched = loop {
        tokio::select! {
            res = &mut prefetch_handle => break res?,
            _ = interval.tick() => {
                let polled = cancel.poll(ui);
                if polled == ProcessingPoll::Cancel {
                    prefetch_handle.abort();
                    return Ok(StructureStep::Reviewed(ReviewDecision::Cancel, Vec::new()));
                }
                if ui.animations || polled == ProcessingPoll::NoticeChanged {
                    if ui.animations {
                        tick = tick.wrapping_add(1);
                    }
                    let frame = render_structuring_frame(Progress { tick, model: &cfg.llm.model, elapsed: started.elapsed() }, transcript, repo_badge.as_deref(), input, RenderEnv::current(ui));
                    let _ = renderer.render(&cancel.with_keys(frame, ui));
                }
            }
        }
    };
    // The smaller of the wait here and the fetch's own duration: when the fetch finished during
    // recording or transcription, only the wait (near zero) delayed the capture.
    metrics.ms.snapshot = Some(
        wait_snap_t0
            .elapsed()
            .as_millis()
            .min(prefetched.elapsed_ms as u128) as u64,
    );
    metrics.task_calls += prefetched.task_calls;
    let snapshot = prefetched.snapshot;
    let recent_findings = prefetched.recent_findings;
    let workspace_warning = prefetched.warning;

    if cancel.poll(ui) == ProcessingPoll::Cancel {
        return Ok(StructureStep::Reviewed(
            ReviewDecision::Cancel,
            workspace_warning.into_iter().collect(),
        ));
    }

    let mut started = started;
    let mut answers_ms = 0;
    let mut asked = false;
    // Until the model's reply can be used, or the user stops trying again.
    let outcome = loop {
        let llm_t0 = Instant::now();
        let mut fut = Box::pin(llm.structure_with_fallback(transcript, &snapshot));
        let outcome = loop {
            tokio::select! {
                res = &mut fut => break res,
                _ = interval.tick() => {
                    let polled = cancel.poll(ui);
                    if polled == ProcessingPoll::Cancel {
                        return Ok(StructureStep::Reviewed(
                            ReviewDecision::Cancel,
                            workspace_warning.into_iter().collect(),
                        ));
                    }
                    if ui.animations || polled == ProcessingPoll::NoticeChanged {
                        if ui.animations {
                            tick = tick.wrapping_add(1);
                        }
                        let frame = render_structuring_frame(Progress { tick, model: &cfg.llm.model, elapsed: started.elapsed() }, transcript, repo_badge.as_deref(), input, RenderEnv::current(ui));
                        let _ = renderer.render(&cancel.with_keys(frame, ui));
                    }
                }
            }
        };
        drop(fut);
        answers_ms += llm_t0.elapsed().as_millis() as u64;
        metrics.ms.llm = Some(answers_ms);
        let (error, left_out) = match &outcome {
            StructureOutcome::Fallback {
                error, left_out, ..
            } if !allow_fallback && !mode.dry_run && !mode.yes => (error, left_out),
            _ => break outcome,
        };
        let setup = Setup {
            not_set_up: !llm_set_up,
            llm: Some(&cfg.llm),
        };
        let nothing_to_save = matches!(error, LlmError::NothingToSave);
        let (problem, advice) = llm_problem_and_advice(error, setup);
        let problem = if nothing_to_save {
            format!("{problem}.")
        } else {
            format!("{problem}. Your words are kept.")
        };
        let details: Vec<String> = if left_out.is_empty() {
            vec![advice]
        } else {
            left_out.iter().map(LeftOut::line).collect()
        };
        let words = UnstructuredWords {
            transcript,
            problem: &problem,
            details: &details,
            can_ask_again: !nothing_to_save,
            leaving: source.leaving(),
            input,
        };
        match ask_about_unstructured_words(renderer, &words, repo_badge.as_deref(), mode, ui)? {
            UnstructuredChoice::TryAgain => {
                cancel.clear_notice();
                started = Instant::now();
                // Drawn at once, so the key is seen to work also when the server fails at once.
                let frame = render_structuring_frame(
                    Progress::start(&cfg.llm.model),
                    transcript,
                    repo_badge.as_deref(),
                    input,
                    RenderEnv::current(ui),
                );
                let _ = renderer.render(&cancel.with_keys(frame, ui));
            }
            UnstructuredChoice::ReviewAsOneTask => {
                asked = true;
                break outcome;
            }
            UnstructuredChoice::SaveForLater => {
                let StructureOutcome::Fallback { error, .. } = outcome else {
                    unreachable!("asked only about a fallback");
                };
                metrics.llm_fallback = true;
                return Ok(StructureStep::ModelUnavailable(error));
            }
            UnstructuredChoice::Discard => {
                return Ok(StructureStep::Reviewed(
                    ReviewDecision::Cancel,
                    workspace_warning.into_iter().collect(),
                ));
            }
        }
    };

    // A fallback keeps the detailed warning for `--json` and shows one line to people.
    let mut fallback = None;
    let (items, left_out, llm_warning, llm_notice) = match outcome {
        StructureOutcome::Structured {
            items,
            left_out,
            repaired,
            usage,
        } => {
            metrics.llm_repaired = repaired;
            metrics.prompt_tokens = usage.prompt_tokens;
            metrics.completion_tokens = usage.completion_tokens;
            (items, left_out, None, None)
        }
        StructureOutcome::Fallback {
            items,
            left_out,
            warning,
            usage,
            error,
        } => {
            metrics.llm_fallback = true;
            metrics.prompt_tokens = usage.prompt_tokens;
            metrics.completion_tokens = usage.completion_tokens;
            if mode.dry_run && !allow_fallback {
                let reasons = left_out_lines(&left_out).join(" ");
                let error = anyhow::Error::new(error);
                return Err(match reasons.is_empty() {
                    true => error,
                    false => error.context(reasons),
                });
            }
            if mode.yes && !allow_fallback {
                if !mode.json {
                    print_left_out(renderer, guard, left_out_lines(&left_out), ui)?;
                }
                return Ok(StructureStep::ModelUnavailable(error));
            }
            let notice = if asked {
                // The screen before said what failed and what helps.
                AS_ONE_TASK_NOTICE.to_string()
            } else {
                fallback_notice(&error, mode, ui)
            };
            fallback = (!asked).then_some(error);
            (items, left_out, Some(warning), Some(notice))
        }
    };

    // LLM fallback output is the raw transcript kept as a todo: it stays unreviewed (and gets the
    // inbox tag) even when confirmed, because nobody has structured it yet.
    let llm_fell_back = llm_warning.is_some();
    let prior_warning = prior_warning.map(ToString::to_string);
    let combined_warning = [&prior_warning, &workspace_warning, &llm_notice]
        .into_iter()
        .flatten()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("; ");
    let combined_warning = (!combined_warning.is_empty()).then_some(combined_warning);
    let capture_warnings: Vec<String> = [prior_warning, workspace_warning, llm_warning]
        .into_iter()
        .flatten()
        .chain(left_out_lines(&left_out))
        .collect();

    let preview_review = if llm_fell_back {
        CaptureReview::Unreviewed
    } else {
        CaptureReview::Confirmed
    };
    let commit_opts = CommitOptions::for_capture(cfg, ctx, preview_review, Some(transcript))
        .with_source_annotation(clipboard.map(clipboard::annotation));

    let mut decision = review_items_interactive(
        renderer,
        guard,
        items,
        ReviewRequest {
            cfg,
            state_dir,
            ctx,
            commit_opts: &commit_opts,
            open_tasks: &snapshot.open_tasks,
            recent_findings: &recent_findings,
            transcript_preview: Some(transcript),
            combined_warning: combined_warning.as_deref(),
            mode,
            ui,
            allow_rerecord,
            audio_stages,
            extras: ReviewExtras {
                fallback: fallback.as_ref().map(|error| Fallback {
                    error,
                    not_set_up: !llm_set_up,
                }),
                from_file: input == CaptureInput::File,
                clipboard,
                leaving: source.leaving(),
                left_out: &left_out,
                ..ReviewExtras::default()
            },
        },
    )?;
    if llm_fell_back && let ReviewDecision::Commit { review, .. } = &mut decision {
        *review = CaptureReview::Unreviewed;
    }
    Ok(StructureStep::Reviewed(decision, capture_warnings))
}

/// What to do with words the language model could not structure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnstructuredChoice {
    /// Ask the model once more (r).
    TryAgain,
    /// Go on to Review with the words as one task (Enter).
    ReviewAsOneTask,
    /// Keep the transcript for `taskvoice inbox`, which starts again at structuring (s). Also
    /// what a closed terminal or a stop signal chooses, so the words are never lost.
    SaveForLater,
    /// Drop the words (Esc or q).
    Discard,
}

/// Ask what to do with words the language model could not structure: on a terminal one key
/// (r, Enter, s, Esc/q), with `--plain` a line (`r`, empty, `s` or `d`/`l`).
fn ask_about_unstructured_words(
    renderer: &mut InlineRenderer,
    words: &UnstructuredWords<'_>,
    repo_badge: Option<&str>,
    mode: OutputMode,
    ui: UiContext,
) -> anyhow::Result<UnstructuredChoice> {
    let in_inbox = words.leaving == crate::ui::views::LeavingReview::KeepsInInbox;
    let can_save_for_later = words.can_ask_again && !in_inbox;
    if mode.plain || !ui.is_tty {
        let _ = renderer.clear();
        let problem = format!("{} {}", words.problem, words.details.join(" "));
        eprintln!("{}", wrap_for_stderr(&sanitize_display_text(&problem), 0));
        let prompt = match (words.can_ask_again, in_inbox) {
            (true, false) => {
                "[r] try again, [Enter] review them as one task, [s] keep them in the inbox, [d] discard: "
            }
            (true, true) => {
                "[r] try again, [Enter] review them as one task, [l] leave in the inbox: "
            }
            (false, false) => "[Enter] review them as one task, [d] discard: ",
            (false, true) => "[Enter] review them as one task, [l] leave in the inbox: ",
        };
        loop {
            eprint!("{prompt}");
            let _ = io::Write::flush(&mut io::stderr());
            let Ok(line) = read_prompt_line() else {
                return Ok(if in_inbox {
                    UnstructuredChoice::Discard
                } else {
                    UnstructuredChoice::SaveForLater
                });
            };
            if line.is_empty() || termination_requested() {
                if line.is_empty() {
                    eprintln!();
                }
                return Ok(if in_inbox {
                    UnstructuredChoice::Discard
                } else {
                    UnstructuredChoice::SaveForLater
                });
            }
            match line.trim().to_ascii_lowercase().as_str() {
                "r" | "retry" if words.can_ask_again => return Ok(UnstructuredChoice::TryAgain),
                "" | "y" | "yes" => return Ok(UnstructuredChoice::ReviewAsOneTask),
                "s" | "save" | "inbox" if can_save_for_later => {
                    return Ok(UnstructuredChoice::SaveForLater);
                }
                "d" | "discard" | "n" | "no" | "l" | "leave" | "q" => {
                    return Ok(UnstructuredChoice::Discard);
                }
                _ => {
                    let choices = match (words.can_ask_again, in_inbox) {
                        (true, false) => "Answer r, Enter, s or d.",
                        (true, true) => "Answer r, Enter or l.",
                        (false, false) => "Answer Enter or d.",
                        (false, true) => "Answer Enter or l.",
                    };
                    eprintln!("{choices}");
                }
            }
        }
    }
    // Keys pressed while the words were being structured must not answer the question.
    drain_pending_key_events(ui);
    let mut rendered = false;
    let mut asks_to_discard = false;
    let mut last_cancel = LastCancelKey::default();
    let confirm_discard = words.can_ask_again && !in_inbox;
    loop {
        if termination_requested() {
            return Ok(UnstructuredChoice::SaveForLater);
        }
        if !rendered {
            let env = RenderEnv::new(ui, ui.current_size().0);
            let frame = render_unstructured_choice_frame(words, repo_badge, asks_to_discard, env);
            if renderer.render(&frame).is_err() {
                return Ok(UnstructuredChoice::SaveForLater);
            }
            rendered = true;
        }
        // A terminal that went away keeps the words, as a stop signal does.
        match tty::poll_event(Duration::from_millis(100)) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) => return Ok(UnstructuredChoice::SaveForLater),
        }
        let Ok(event) = tty::read_event() else {
            return Ok(UnstructuredChoice::SaveForLater);
        };
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                // Words the screen says are kept go only after a question; there is nothing to
                // lose where the model found no task in them or the capture already stays in the
                // inbox.
                let since = last_cancel.since_previous(is_discard_key(&key), Instant::now());
                match discard_key(&key, asks_to_discard, confirm_discard, since) {
                    DiscardKey::Discard => return Ok(UnstructuredChoice::Discard),
                    answer @ (DiscardKey::Ask | DiscardKey::Keep) => {
                        asks_to_discard = answer == DiscardKey::Ask;
                        rendered = false;
                        continue;
                    }
                    DiscardKey::Ignore => continue,
                    DiscardKey::Other => {}
                }
                if key.modifiers.contains(KeyModifiers::CONTROL) {
                    continue;
                }
                match key.code {
                    KeyCode::Char('r' | 'R') if words.can_ask_again => {
                        return Ok(UnstructuredChoice::TryAgain);
                    }
                    KeyCode::Enter => return Ok(UnstructuredChoice::ReviewAsOneTask),
                    KeyCode::Char('s' | 'S') if can_save_for_later => {
                        return Ok(UnstructuredChoice::SaveForLater);
                    }
                    _ => {}
                }
            }
            Event::Resize(..) => rendered = false,
            _ => {}
        }
    }
}

/// What Review says about words nobody sorted into tasks.
const AS_ONE_TASK_NOTICE: &str =
    "Your words are here as one task, without a date: press e to change it.";

/// The one line shown when the LLM could not structure a capture and its words are offered as
/// one task: in Review (with its edit key), at the plain `[Y/n]` prompt, or on stderr when
/// `--yes --allow-fallback` saves them unasked.
fn fallback_notice(error: &LlmError, mode: OutputMode, ui: UiContext) -> String {
    let summary = error.summary();
    if mode.yes {
        format!("{summary}. Your words were saved as one task.")
    } else if ui.is_tty {
        format!("{summary}. {AS_ONE_TASK_NOTICE}")
    } else {
        format!("{summary}. Your words are here as one task.")
    }
}
