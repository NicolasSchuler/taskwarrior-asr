//! taskvoice turns speech or typed text into Taskwarrior tasks. It is a CLI and a stdio MCP
//! server; speech recognition and structuring are delegated to an OpenAI-compatible ASR endpoint
//! and chat-completions LLM configured in [`config`].
//!
//! # Capture pipeline
//!
//! 1. Recording: the microphone ([`audio`]) is captured and encoded as a mono 16-bit WAV.
//! 2. Transcription: the WAV is sent to the ASR endpoint ([`asr`]).
//! 3. Structuring: the transcript plus a snapshot of the user's open tasks, projects and tags
//!    goes to the LLM ([`llm`]), which proposes [`taskwarrior::StructuredItem`]s. When it
//!    returns nothing usable, the transcript is kept as one unreviewed todo.
//! 4. Review: the items are shown for confirmation and editing ([`ui`]), or as a `[Y/n]`
//!    prompt with `--plain`. In interactive flows only `--yes` skips it, and without a terminal
//!    to review on a capture is refused before anything is recorded. The hotkey worker commits
//!    without Review.
//! 5. Commit: the items become `task` invocations through [`taskwarrior::TaskwarriorClient`]
//!    and are recorded for `taskvoice undo`.
//!
//! # Entry flows
//!
//! - Interactive capture (`record`, `text`, `ask`, `retry`): this file. Interactive UI goes to
//!   stderr; results (receipts, `--json` output, answers) go to stdout.
//! - The hotkey worker (`toggle` / `_capture-worker`): [`toggle`]. Detached, no Review, reports
//!   through notifications and [`worker_log`].
//! - Meeting mode (`meeting`): [`meeting`]. Chunked recording, live transcription, a summary
//!   and task extraction.
//! - The MCP server (`mcp`): [`mcp`]. Reads and changes tasks for an MCP client; never records.
//!
//! The capture flows commit through [`capture_commit::commit_capture`], which also saves what
//! could not be committed for `retry`. Direct commands without ASR or LLM (`add`, `note`,
//! `done`, `today`, `triage`, `undo`, ...) live in [`commands`].
//!
//! # Durable state
//!
//! Everything taskvoice keeps lives in the state directory ([`config::state_dir`]), private to
//! the user (`0700` directories, `0600` files). Each file has one owning module:
//! - `history.jsonl` / `history.lock`: the undo journal ([`taskwarrior`]).
//! - `failed/`: captures waiting for `taskvoice retry`, with `.meta.json` sidecars ([`toggle`]).
//! - `processing/`: captures still in flight, each locked by its owning process ([`in_flight`]).
//! - `capture.pid`, `capture.lock`, `toggle.lock`, `retry.lock`: hotkey worker and retry
//!   coordination ([`toggle`]).
//! - `worker.log`: the hotkey worker's event log ([`worker_log`]).
//! - `meeting_sessions/`, and `meetings/` when no other notes directory is configured: meeting
//!   records and Markdown notes ([`meeting`]).
//! - `perf.jsonl` / `perf.lock`: timing records ([`perf`]).
//! - `last_repo`: the last repository a capture ran in ([`context`]).
//! - `status_cooldown/`: per-project stamps for `status --cooldown` ([`commands`]).
//! - `tmp/`: `$EDITOR` drafts from Review, deleted after use, or after a week when kept because
//!   they did not parse (this file).

pub mod asr;
pub mod audio;
pub mod capture_commit;
pub mod cli;
pub mod commands;
pub mod config;
pub mod context;
pub mod doctor;
pub mod http;
pub mod in_flight;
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
pub mod worker_log;

use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use anyhow::bail;
use chrono::{DateTime, Local};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::asr::{AsrClient, build_http_client};
use crate::audio::{AudioCapture, AudioCaptureResult, RawCapturedAudio, load_audio_file};
use crate::capture_commit::{CaptureOrigin, CaptureReview, commit_capture};
use crate::cli::{AskArgs, Cli, Command, RetryArgs, TextArgs};
use crate::commands::{emit_context_warning, sync_markdown_warn};
use crate::config::{
    Config, OverlayExit, ensure_private_dir, state_dir, write_private_file_atomic,
};
use crate::context::{
    ResolvedContext, merge_instructions, recent_findings_cutoff, resolve_context,
};
use crate::doctor::DoctorOptions;
use crate::in_flight::{INTERRUPTED_STAGE, InFlightCapture, promote_orphaned_captures};
use crate::llm::{LlmClient, StructureOutcome, WorkspaceSnapshot, tokenize_lower};
use crate::mcp::McpServer;
use crate::notify::{send_notification, summarize_committed_items};
use crate::perf::{
    RunMetrics, format_receipt_perf_badge, format_timings_waterfall, load_perf_records, record_perf,
};
use crate::taskwarrior::{
    CommitOptions, DEFAULT_WAIT_TIME, ItemKind, Priority, StructuredItem, TaskwarriorClient,
    TwTask, normalize_due, sanitize_tag, short_id, validate_task_identifier,
};
use crate::toggle::{
    ASK_ASR_STAGE, FailedCapture, FailedCaptureMeta, acquire_retry_lock, delete_failed_capture,
    find_latest_failed_capture, list_failed_captures, read_failed_items, read_failed_meta,
    remove_failed_capture, save_failed_audio_with_meta,
};
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{
    ReviewViewState, render_markdown_answer, render_permanent_receipt,
    render_processing_discard_notice, render_recording_frame, render_review_frame,
    render_structuring_frame, render_thinking_frame, render_transcribing_frame,
    resolve_review_targets, responsive_waveform_width, review_visible_cards,
};
use crate::ui::waveform::WaveformMeter;
use crate::ui::{TerminalGuard, UiContext, sanitize_display_text, style, usable_size};

/// Shortest recording, and lowest peak level, that can hold speech. Shorter or quieter
/// recordings are dropped before transcription as "nothing heard".
pub(crate) const MIN_SPEECH_DURATION_MS: u64 = 250;
/// Peak RMS level, on the 0.0–1.0 scale of normalized samples.
pub(crate) const MIN_SPEECH_PEAK_RMS: f32 = 0.0015;

/// Notification title for a recording that held no speech.
pub(crate) const NOTHING_HEARD_TITLE: &str = "taskvoice · nothing heard";

/// Whether a recording is too short or too quiet to hold speech.
pub(crate) fn heard_nothing(duration: Duration, peak_rms: f32) -> bool {
    duration < Duration::from_millis(MIN_SPEECH_DURATION_MS) || peak_rms < MIN_SPEECH_PEAK_RMS
}

/// What to tell the user when a recording from `device` held no speech: nothing was saved, and
/// where to look (a muted or wrong input device, or on macOS a missing microphone permission).
pub(crate) fn nothing_heard_message(device: &str) -> String {
    nothing_heard_message_for(device, cfg!(target_os = "macos"))
}

fn nothing_heard_message_for(device: &str, macos: bool) -> String {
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
fn report_nothing_heard(device: &str, cli: &Cli, ui: UiContext, notify_enabled: bool) {
    let message = nothing_heard_message(device);
    if !cli.json {
        eprintln!(
            "{} {}",
            style::amber(ui.color, "⚠"),
            sanitize_display_text(&message)
        );
    }
    if cli.overlay && !termination_requested() {
        send_notification(notify_enabled, NOTHING_HEARD_TITLE, &message);
        kitty::hold_overlay_open(true, cli.plain, "Nothing saved — press any key to close");
    }
}

/// The termination signal received while a watched command ran: 0 for none, else one of the
/// codes below. See [`install_termination_watcher`].
static TERMINATION_SIGNAL: AtomicU8 = AtomicU8::new(0);
const RECEIVED_SIGTERM: u8 = 1;
const RECEIVED_SIGHUP: u8 = 2;

#[cfg(test)]
thread_local! {
    /// Lets a test act as if a termination signal arrived, without signalling the process.
    static TEST_TERMINATION_REQUESTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A command refused to act without a confirmation it could not ask for (no terminal, or
/// `--json`). The message says what was refused and to pass `--yes`.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ConfirmationRequired(pub String);

/// `Err` when a capture run (`what` it would do) would end in Review without any way to confirm
/// it: no `--yes`, and either `--json` or no terminal to ask on. Checked before the microphone,
/// ASR or LLM are used, so nothing is spent on a result that would be refused; Review keeps
/// the same check as a backstop.
fn require_confirmation_possible(
    cli: &Cli,
    ui: UiContext,
    what: &str,
) -> Result<(), ConfirmationRequired> {
    if cli.yes {
        return Ok(());
    }
    let reason = if cli.json {
        "`--json` output has no interactive review"
    } else if !ui.can_prompt {
        "there is no terminal to review on (stdin or stderr is not a terminal)"
    } else {
        return Ok(());
    };
    Err(ConfirmationRequired(format!(
        "refusing to {what}: {reason}, so the proposed items could not be confirmed (pass --yes to commit them without review)"
    )))
}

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
        return init::run_init(cli.config.as_deref(), ui.stdout_color);
    }

    let loaded = Config::load(cli.config.as_deref())?;
    let mut cfg = loaded.config;
    if cli.no_project {
        cfg.behavior.auto_detect_repo = false;
    }
    let state = state_dir()?;
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let ui = UiContext::detect(cli.plain, cli.json, cfg.ui.animations);
    report_config_warnings(&loaded.warnings, &cli, &state, ui);
    let notify_enabled = cfg.behavior.notify && !cli.no_notify;
    *notify_out = notify_enabled;

    let sigterm_rx = if installs_termination_watcher(cli.command.as_ref()) {
        Some(install_termination_watcher())
    } else {
        None
    };

    let result = match &cli.command {
        None => {
            require_confirmation_possible(&cli, ui, "record")?;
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
            require_confirmation_possible(&cli, ui, "record")?;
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
            require_confirmation_possible(&cli, ui, "structure the text")?;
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
                cli.instructions.as_deref(),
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
            // `toggle` forwards its `--instructions` in the environment (see
            // `toggle::capture_worker_command`), never on the command line.
            let forwarded_instructions = env::var(toggle::WORKER_INSTRUCTIONS_ENV).ok();
            toggle::run_capture_worker(
                &cfg,
                &state,
                effective_cwd,
                cli.project.as_deref(),
                cli.instructions
                    .as_deref()
                    .or(forwarded_instructions.as_deref()),
                args.pid_file.as_deref(),
                notify_enabled,
            )
            .await
        }
        Some(Command::Ask(args)) => run_ask_flow(
            &cfg,
            &state,
            &cwd,
            args,
            cli.project.as_deref(),
            &cli,
            ui,
            notify_enabled,
            process_start,
        )
        .await
        .map(|_| ()),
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
            // The repository's `.taskvoice.toml` warning joins the config warnings in the
            // configuration row (and is not printed on its own).
            let ctx = resolve_context(&cfg, &cwd, &state, cli.project.as_deref(), false, false);
            let mut config_warnings = loaded.warnings.clone();
            config_warnings.extend(ctx.config_warning);
            let report = doctor::run_doctor_with_options(
                &cfg,
                ui,
                cli.json,
                DoctorOptions {
                    skip_mic: args.skip_mic,
                    taskwarrior: None,
                    config_source: loaded.source.clone(),
                    config_warnings,
                    env_overrides: doctor::taskvoice_env_overrides(env::vars_os()),
                    state_dir: state.clone(),
                },
            )
            .await?;
            if report.all_passed {
                Ok(())
            } else {
                let failed = report.checks.iter().filter(|c| c.status == "fail").count();
                bail!("{failed} doctor check(s) failed")
            }
        }
        Some(Command::Install(args)) => {
            let output = install::run_install(args.target, args.apply)?;
            print!("{output}");
            Ok(())
        }
    };

    // A command stopped by a signal did not finish what it was asked to do. `mcp` is the
    // exception: SIGTERM is how its client normally shuts it down.
    match termination_signal() {
        Some(signal) if result.is_ok() && !matches!(cli.command, Some(Command::Mcp)) => {
            bail!("stopped by {signal}")
        }
        _ => result,
    }
}

/// Show the warnings from loading the config once per invocation, on stderr, except where
/// stderr output does harm: JSON output, `status --oneline` (a shell hook that runs on every
/// directory change) and the hotkey worker, whose stderr goes nowhere and which writes them to
/// its log instead; and except for `doctor`, which shows them in its configuration row.
fn report_config_warnings(warnings: &[String], cli: &Cli, state_dir: &Path, ui: UiContext) {
    if warnings.is_empty() {
        return;
    }
    match config_warning_destination(cli) {
        ConfigWarningDestination::WorkerLog => {
            let log = worker_log::WorkerLog::new(state_dir);
            for warning in warnings {
                log.info(&format!("config warning: {warning}"));
            }
        }
        ConfigWarningDestination::Stderr => {
            for warning in warnings {
                eprintln!(
                    "{} {}",
                    style::amber(ui.color, "⚠"),
                    sanitize_display_text(warning)
                );
            }
        }
        ConfigWarningDestination::NotPrinted => {}
    }
}

/// Where [`report_config_warnings`] sends the warnings for `cli`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigWarningDestination {
    Stderr,
    WorkerLog,
    /// Left out (JSON output, the shell hook), or shown by the command itself (`doctor`).
    NotPrinted,
}

fn config_warning_destination(cli: &Cli) -> ConfigWarningDestination {
    match &cli.command {
        Some(Command::CaptureWorker(_)) => ConfigWarningDestination::WorkerLog,
        Some(Command::Status(args)) if args.oneline => ConfigWarningDestination::NotPrinted,
        Some(Command::Doctor(_)) => ConfigWarningDestination::NotPrinted,
        _ if cli.json => ConfigWarningDestination::NotPrinted,
        _ => ConfigWarningDestination::Stderr,
    }
}

/// Whether `command` gets the SIGTERM/SIGHUP watcher: every command that puts the terminal in raw
/// mode or holds a capture, plus the stdio MCP server, so a signal ends them through their normal
/// exit path (terminal restored, capture preserved) instead of killing the process. The hotkey
/// worker installs its own handlers; short commands keep the default signal behaviour.
fn installs_termination_watcher(command: Option<&Command>) -> bool {
    matches!(
        command,
        None | Some(
            Command::Record(_)
                | Command::Text(_)
                | Command::Retry(_)
                | Command::Meeting(_)
                | Command::Ask(_)
                | Command::Today(_)
                | Command::Triage(_)
                | Command::Doctor(_)
                | Command::Mcp
        )
    )
}

/// Catch SIGTERM and SIGHUP (closing the terminal or Kitty overlay) instead of dying: the flows
/// poll [`termination_requested`] and end the way they end on an error. The receiver fires on the
/// first of them, for servers that wait instead of polling.
fn install_termination_watcher() -> tokio::sync::watch::Receiver<bool> {
    let (tx, rx) = tokio::sync::watch::channel(false);
    TERMINATION_SIGNAL.store(0, Ordering::Relaxed);
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        for (kind, code) in [
            (SignalKind::terminate(), RECEIVED_SIGTERM),
            (SignalKind::hangup(), RECEIVED_SIGHUP),
        ] {
            if let Ok(mut sig) = signal(kind) {
                let tx = tx.clone();
                tokio::spawn(async move {
                    sig.recv().await;
                    let _ = TERMINATION_SIGNAL.compare_exchange(
                        0,
                        code,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    );
                    let _ = tx.send(true);
                });
            }
        }
    }
    rx
}

/// The termination signal (`SIGTERM` or `SIGHUP`) this process received, if any.
pub fn termination_signal() -> Option<&'static str> {
    match TERMINATION_SIGNAL.load(Ordering::Relaxed) {
        RECEIVED_SIGTERM => Some("SIGTERM"),
        RECEIVED_SIGHUP => Some("SIGHUP"),
        _ => None,
    }
}

/// True once SIGTERM or SIGHUP arrived: the running flow should stop and preserve its capture.
pub(crate) fn termination_requested() -> bool {
    #[cfg(test)]
    if TEST_TERMINATION_REQUESTED.with(std::cell::Cell::get) {
        return true;
    }
    termination_signal().is_some()
}

/// The error a flow ends with when a termination signal stopped it.
fn stopped_by_signal_error() -> anyhow::Error {
    anyhow::anyhow!(
        "stopped by {}",
        termination_signal().unwrap_or("a termination signal")
    )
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

/// Where a capture in `ctx` was made, for anything saved for `taskvoice retry`. Only the
/// instructions given for this capture are stored; `retry` resolves config and repo ones again.
pub(crate) fn capture_origin(
    ctx: &ResolvedContext,
    cwd: &Path,
    explicit_instructions: Option<&str>,
) -> CaptureOrigin {
    CaptureOrigin {
        project: ctx.project.clone(),
        cwd: ctx.repo_root.as_deref().unwrap_or(cwd).to_path_buf(),
        instructions: explicit_instructions
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
        meeting_id: None,
    }
}

/// Tell the user where the safety copy of `what` was saved, or why it could not be.
fn safety_copy_note(what: &str, saved: &io::Result<PathBuf>, recovery_hint: &str) -> String {
    match saved {
        Ok(path) => format!("{what} preserved at {}{recovery_hint}", path.display()),
        Err(err) => format!("{what} could NOT be saved: {err}"),
    }
}

/// How an interactive flow ended when it did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlowOutcome {
    /// The capture reached Taskwarrior, or for `ask`, the question was answered: nothing of it
    /// is left for `retry`.
    Committed,
    /// The user stopped it (or there was nothing to process).
    Cancelled,
}

enum CaptureStageOutput {
    RawMic {
        raw: RawCapturedAudio,
        /// Recording stopped because SIGTERM or SIGHUP arrived, not because the user finished.
        stopped_by_signal: bool,
    },
    File {
        bytes: Vec<u8>,
        filename: String,
    },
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
        review: CaptureReview,
    },
    ReRecord,
    Cancel,
}

pub(crate) struct PrefetchedWorkspace {
    pub(crate) snapshot: WorkspaceSnapshot,
    pub(crate) recent_findings: Vec<TwTask>,
    pub(crate) elapsed_ms: u64,
    pub(crate) task_calls: usize,
    /// Set when Taskwarrior could not be read: what failed is missing from the snapshot, so the
    /// LLM cannot match a request to an existing task. Shown wherever the user sees the result.
    pub(crate) warning: Option<String>,
}

/// The warning for the Taskwarrior reads (`what`, error) that failed while gathering the
/// workspace, or `None` when all succeeded.
pub(crate) fn workspace_warning(
    failures: &[(&str, taskwarrior::TaskwarriorError)],
) -> Option<String> {
    let (_, first) = failures.first()?;
    let what: Vec<&str> = failures.iter().map(|(what, _)| *what).collect();
    Some(format!(
        "could not read your Taskwarrior {} ({first}); this capture was handled without your existing tasks, so a request about one of them may not match it",
        what.join(", ")
    ))
}

/// Open tasks and recently logged findings (newest first, within
/// [`context::RECENT_FINDINGS_WINDOW_DAYS`]) in `ctx`'s project, for Review hints. Failures are
/// recorded in `failures` and yield empty lists.
fn export_open_tasks_and_findings(
    tw: &TaskwarriorClient,
    ctx: &ResolvedContext,
    failures: &mut Vec<(&'static str, taskwarrior::TaskwarriorError)>,
) -> (Vec<TwTask>, Vec<TwTask>) {
    let open_tasks = tw
        .export_tasks(ctx.project.as_deref(), Some("pending"), None)
        .unwrap_or_else(|err| {
            failures.push(("open tasks", err));
            Vec::new()
        });
    let recent_findings = tw
        .export_completed_since(
            ctx.project.as_deref(),
            Some(&ctx.finding_tag),
            recent_findings_cutoff(chrono::Utc::now()),
        )
        .unwrap_or_else(|err| {
            failures.push(("findings", err));
            Vec::new()
        });
    (open_tasks, recent_findings)
}

/// Poll keyboard events briefly during async stages so `Esc` / `Ctrl+C` (or SIGTERM / SIGHUP)
/// cancels cleanly. Callers that must tell the two apart check [`termination_requested`].
pub(crate) fn poll_cancel_key(ui: UiContext) -> bool {
    if termination_requested() {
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

/// Fetch the Taskwarrior workspace (open tasks, recent findings, projects, tags) on the blocking
/// pool, so it runs while the user records or ASR transcribes. Read failures become the
/// snapshot's `warning`, never an error.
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
        let mut failures = Vec::new();
        let (open_tasks, recent_findings) =
            export_open_tasks_and_findings(&tw, &ctx, &mut failures);
        let existing_projects = tw.list_projects().unwrap_or_else(|err| {
            failures.push(("projects", err));
            Vec::new()
        });
        let existing_tags = tw.list_tags().unwrap_or_else(|err| {
            failures.push(("tags", err));
            Vec::new()
        });
        let snapshot = WorkspaceSnapshot {
            now,
            active_project: ctx.project.clone(),
            default_tags: ctx.default_tags.clone(),
            finding_tag: ctx.finding_tag.clone(),
            default_due_time,
            vocabulary: ctx.vocabulary.clone(),
            existing_projects,
            existing_tags,
            open_tasks,
            custom_instructions: ctx.instructions.clone(),
        };
        PrefetchedWorkspace {
            snapshot,
            recent_findings,
            elapsed_ms: t0.elapsed().as_millis() as u64,
            task_calls: tw.call_count(),
            warning: workspace_warning(&failures),
        }
    })
}

/// How many logged findings Review compares new items against: the most recently completed.
const RELATED_HINT_FINDINGS: usize = 50;

/// What Review compares new items against: every open task, and the
/// [`RELATED_HINT_FINDINGS`] most recently completed of `findings` (in any order).
fn related_hint_candidates<'a>(
    open_tasks: &'a [TwTask],
    findings: &'a [TwTask],
) -> Vec<&'a TwTask> {
    let mut newest: Vec<&TwTask> = findings.iter().collect();
    newest.sort_by(|a, b| b.completed_at().cmp(a.completed_at()));
    newest.truncate(RELATED_HINT_FINDINGS);
    open_tasks.iter().chain(newest).collect()
}

/// One "similar to …" hint per item for the Review cards (todos and findings only), computed
/// locally from word overlap with open tasks and recent findings; no Taskwarrior or LLM call.
pub fn compute_related_hints(
    items: &[StructuredItem],
    open_tasks: &[TwTask],
    recent_findings: &[TwTask],
) -> Vec<Option<String>> {
    let candidates = related_hint_candidates(open_tasks, recent_findings);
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
            for task in candidates.iter().copied() {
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
        // One terminal guard spans recording, transcription, structuring and Review.
        let mut guard = TerminalGuard::enter(ui)?;

        // Recording. The microphone opens before context resolution (`git rev-parse`), and the
        // Taskwarrior workspace is fetched while the user speaks.
        let (ctx, audio_output, prefetch_handle, device_name) = if let Some(path) = audio_file {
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
            (
                ctx,
                CaptureStageOutput::File { bytes, filename },
                handle,
                None,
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

            let ctx_t0 = Instant::now();
            let mut ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, true);
            ctx.instructions =
                merge_instructions(&[ctx.instructions.as_deref(), explicit_instructions]);
            metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
            emit_context_warning(&ctx, cli, ui);

            // Fetched during the recording, so structuring waits for Taskwarrior only if the fetch
            // outlasts the recording and transcription.
            let handle = spawn_workspace_prefetch(
                tw.clone(),
                ctx.clone(),
                cfg.behavior.default_due_time.clone(),
            );

            // Blocking loop: `block_in_place` keeps other runtime tasks (the prefetch) running.
            let out = tokio::task::block_in_place(|| {
                capture_microphone_loop(&mut renderer, capture, &mut level_rx, &ctx, ui)
            })?;
            (ctx, out, handle, Some(device_name))
        };
        metrics.project = ctx.project.clone();
        let origin = capture_origin(&ctx, cwd, explicit_instructions);

        // WAV bytes. For a microphone recording the transcribing frame is shown first and the
        // encoding runs on the blocking pool (`spawn_blocking`).
        let recording = match audio_output {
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
                prefetch_handle.abort();
                renderer.clear()?;
                guard.restore();
                if !cli.json && !cli.plain {
                    eprintln!("{}", style::dim(ui.color, "Cancelled."));
                }
                return Ok(FlowOutcome::Cancelled);
            }
            CaptureStageOutput::RawMic {
                raw,
                stopped_by_signal,
            } => {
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

                let microphone_lost = raw.microphone_lost;
                let enc_t0 = Instant::now();
                let encoded: AudioCaptureResult =
                    tokio::task::spawn_blocking(move || raw.into_wav_result()).await??;
                metrics.ms.encode = Some(enc_t0.elapsed().as_millis() as u64);
                metrics.ms.first_audio = encoded.first_audio_ms;
                metrics.audio_secs = Some(encoded.duration.as_secs_f64());

                if heard_nothing(encoded.duration, encoded.peak_rms) {
                    prefetch_handle.abort();
                    renderer.clear()?;
                    guard.restore();
                    record_perf(
                        state_dir,
                        cfg.behavior.record_metrics,
                        &metrics.into_record("silent"),
                    );
                    report_nothing_heard(
                        device_name.as_deref().unwrap_or("the microphone"),
                        cli,
                        ui,
                        notify_enabled,
                    );
                    if stopped_by_signal {
                        return Err(stopped_by_signal_error().into());
                    }
                    return Ok(FlowOutcome::Cancelled);
                }

                // Keep the recording on disk before ASR and before anything touches the terminal
                // again, so closing the terminal, a kill or an error from here on cannot lose it.
                let (in_flight, no_safety_copy) = match InFlightCapture::begin_with_audio(
                    state_dir,
                    &encoded.wav_bytes,
                    &origin.failed_meta("processing"),
                ) {
                    Ok(capture) => (Some(capture), None),
                    Err(err) => (
                        None,
                        Some(format!("the recording has no safety copy ({err})")),
                    ),
                };
                if stopped_by_signal {
                    prefetch_handle.abort();
                    let failure = preserve_in_flight(
                        in_flight,
                        INTERRUPTED_STAGE,
                        no_safety_copy,
                        stopped_by_signal_error(),
                    );
                    let _ = renderer.clear();
                    guard.restore();
                    return Err(failure);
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
                Recording {
                    bytes: encoded.wav_bytes,
                    filename: "audio.wav".to_string(),
                    in_flight,
                    no_safety_copy,
                    warning: (!warns.is_empty()).then(|| warns.join("; ")),
                    input: ProcessingInput::Microphone(encoded.duration),
                }
            }
        };

        // Transcription, structuring, Review and commit.
        let outcome = process_recording(
            &mut renderer,
            &mut guard,
            cfg,
            state_dir,
            &ctx,
            &origin,
            &tw,
            &shared_http,
            prefetch_handle,
            recording,
            metrics,
            cli,
            ui,
            notify_enabled,
            source_tag,
            audio_file.is_none(),
        )
        .await?;
        match outcome {
            RecordingOutcome::Committed => return Ok(FlowOutcome::Committed),
            RecordingOutcome::Cancelled => return Ok(FlowOutcome::Cancelled),
            RecordingOutcome::ReRecord => continue,
        }
    }
}

/// An encoded recording on its way through transcription, Review and commit.
struct Recording {
    bytes: Vec<u8>,
    filename: String,
    /// The microphone recording's on-disk copy; `None` for `--file` captures and when the copy
    /// could not be written (`no_safety_copy` then says why).
    in_flight: Option<InFlightCapture>,
    no_safety_copy: Option<String>,
    /// Shown in Review: recording limits, mic warnings, a missing safety copy.
    warning: Option<String>,
    /// Where the audio came from, for what the cancel keys do while it is processed.
    input: ProcessingInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordingOutcome {
    Committed,
    Cancelled,
    ReRecord,
}

/// Transcribe a recording, structure and review it, and commit it. The in-flight copy is
/// deleted when the capture is committed or the user cancels, and moved into `failed/` (with the
/// transcript, once there is one) when anything fails or a termination signal arrives.
#[allow(clippy::too_many_arguments)]
async fn process_recording(
    renderer: &mut InlineRenderer,
    guard: &mut TerminalGuard,
    cfg: &Config,
    state_dir: &Path,
    ctx: &ResolvedContext,
    origin: &CaptureOrigin,
    tw: &TaskwarriorClient,
    shared_http: &reqwest::Client,
    prefetch_handle: tokio::task::JoinHandle<PrefetchedWorkspace>,
    recording: Recording,
    mut metrics: RunMetrics,
    cli: &Cli,
    ui: UiContext,
    notify_enabled: bool,
    source_tag: &str,
    allow_rerecord: bool,
) -> Result<RecordingOutcome, FlowAttemptError> {
    let Recording {
        bytes,
        filename,
        in_flight,
        no_safety_copy,
        mut warning,
        input,
    } = recording;
    let mut cancel = ProcessingCancel::new(input);

    let asr = AsrClient::with_http_client(cfg.asr.clone(), shared_http.clone());
    let asr_t0 = Instant::now();
    let transcribed = run_transcribing_stage(
        renderer,
        &asr,
        bytes,
        &filename,
        ctx,
        &cfg.asr.model,
        ui,
        &mut cancel,
    )
    .await;
    let transcript = match transcribed {
        Ok(StageResult::Ready(text)) => {
            metrics.ms.asr = Some(asr_t0.elapsed().as_millis() as u64);
            text
        }
        Ok(StageResult::Cancelled) => {
            prefetch_handle.abort();
            return end_before_commit(renderer, guard, in_flight, no_safety_copy, cli, ui);
        }
        Err(err) => {
            prefetch_handle.abort();
            let failure = preserve_in_flight(in_flight, "asr", no_safety_copy, err);
            let _ = renderer.clear();
            guard.restore();
            metrics.ms.asr = Some(asr_t0.elapsed().as_millis() as u64);
            record_perf(
                state_dir,
                cfg.behavior.record_metrics,
                &metrics.into_record("asr_error"),
            );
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

    let llm = LlmClient::with_http_client(cfg.llm.clone(), shared_http.clone());
    let reviewed = run_structure_and_review(
        renderer,
        guard,
        cfg,
        &llm,
        prefetch_handle,
        state_dir,
        ctx,
        &transcript,
        warning.as_deref(),
        &mut metrics,
        cli,
        ui,
        allow_rerecord,
        true,
        &mut cancel,
    )
    .await;

    match reviewed {
        Ok((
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
                tw,
                cfg,
                ctx,
                state_dir,
                origin,
                &items,
                review,
                edited_transcript.as_deref(),
                Some(&transcript),
                true,
                in_flight,
                None,
                &capture_warnings,
                metrics,
                cli,
                ui,
                notify_enabled,
                source_tag,
            )?;
            Ok(RecordingOutcome::Committed)
        }
        Ok((ReviewDecision::ReRecord, _)) => {
            let removal_warning = remove_in_flight(in_flight);
            renderer.clear()?;
            guard.restore();
            warn_unless_json(removal_warning, cli, ui);
            Ok(RecordingOutcome::ReRecord)
        }
        Ok((ReviewDecision::Cancel, _)) => {
            end_before_commit(renderer, guard, in_flight, no_safety_copy, cli, ui)
        }
        Err(err) => {
            let failure = preserve_in_flight(in_flight, "review", no_safety_copy, err);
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
    cli: &Cli,
    ui: UiContext,
) -> Result<RecordingOutcome, FlowAttemptError> {
    if termination_requested() {
        let failure = preserve_in_flight(
            in_flight,
            INTERRUPTED_STAGE,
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
    warn_unless_json(removal_warning, cli, ui);
    if !cli.json && !cli.plain {
        eprintln!("{}", style::dim(ui.color, "Cancelled."));
    }
    Ok(RecordingOutcome::Cancelled)
}

/// Move a capture's in-flight copy into `failed/` at `stage` and add to `err` where it went (or
/// that the recording has no copy).
fn preserve_in_flight(
    in_flight: Option<InFlightCapture>,
    stage: &str,
    no_safety_copy: Option<String>,
    err: anyhow::Error,
) -> FlowAttemptError {
    match (in_flight, no_safety_copy) {
        (Some(capture), _) => {
            let moved = capture.move_to_failed(stage);
            let what = moved.as_ref().map_or("recording", |c| match c {
                FailedCapture::Transcript(_) => "transcript",
                _ => "audio",
            });
            let saved = moved.map(|c| c.path().to_path_buf());
            let note = safety_copy_note(what, &saved, " (recover with `taskvoice retry`)");
            FlowAttemptError {
                err: err.context(note),
                saved_capture: saved.ok(),
            }
        }
        (None, Some(no_copy)) => FlowAttemptError {
            err: err.context(no_copy),
            saved_capture: None,
        },
        (None, None) => err.into(),
    }
}

/// Delete an in-flight copy that is no longer needed (committed, or discarded by the user).
/// Returns a warning when it could not be deleted.
fn remove_in_flight(in_flight: Option<InFlightCapture>) -> Option<String> {
    let capture = in_flight?;
    let dir = capture.path().to_path_buf();
    capture.remove().err().map(|err| {
        format!(
            "could not delete the processed copy at {} ({err}); `taskvoice retry` may offer it again",
            dir.display()
        )
    })
}

fn warn_unless_json(warning: Option<String>, cli: &Cli, ui: UiContext) {
    if let Some(warning) = warning
        && !cli.json
    {
        eprintln!("{} {warning}", style::amber(ui.color, "⚠"));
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

    let reviewed = run_structure_and_review(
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
        false,
        &mut ProcessingCancel::new(ProcessingInput::Text),
    )
    .await;

    match reviewed {
        Ok((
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
                &tw,
                cfg,
                &ctx,
                state_dir,
                &capture_origin(&ctx, cwd, explicit_instructions),
                &items,
                review,
                edited_transcript.as_deref(),
                Some(trimmed),
                preserve_transcript_on_total_failure,
                None,
                None,
                &capture_warnings,
                metrics,
                cli,
                ui,
                notify_enabled,
                source_tag,
            )?;
            Ok(FlowOutcome::Committed)
        }
        Ok((ReviewDecision::Cancel | ReviewDecision::ReRecord, _)) => {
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

/// Recordings longer than this ask for a second Esc / q before they are discarded; shorter ones,
/// most likely started by accident, are discarded at once.
const RECORDING_DISCARD_CONFIRM_AFTER: Duration = Duration::from_secs(5);

/// Two cancel-key presses count as separate presses only when more than this apart.
///
/// Without the keyboard protocol's event types (which taskvoice does not request), terminals
/// deliver a held key's auto-repeats as ordinary presses, so "pressed twice" and "held down" look
/// the same except for timing. A held key repeats first after the keyboard's initial repeat
/// delay and then every few tens of milliseconds. Initial repeat delays are typically well under
/// a second, so one second stays above them, while a deliberate second press after reading the
/// notice still comes naturally. A keyboard set to an initial delay longer than this could still
/// confirm by holding.
pub(crate) const HELD_KEY_GAP: Duration = Duration::from_secs(1);

/// When the last cancel-key event arrived, so a held key can be told from a new press.
#[derive(Debug, Default)]
pub(crate) struct LastCancelKey(Option<Instant>);

impl LastCancelKey {
    /// Time since the previous cancel-key event (`None` before the first one); when `cancel_key`
    /// is true, remember `now` as the latest such event.
    pub(crate) fn since_previous(&mut self, cancel_key: bool, now: Instant) -> Option<Duration> {
        let since = self.0.map(|at| now.saturating_duration_since(at));
        if cancel_key {
            self.0 = Some(now);
        }
        since
    }
}

/// When a held key's presses arrive, from the first: the first auto-repeat after `initial_delay`,
/// then one every `interval`, for `held` in total. Terminals without key event types report every
/// one of them as a press.
#[cfg(test)]
pub(crate) fn held_key_press_times(
    initial_delay: Duration,
    interval: Duration,
    held: Duration,
) -> Vec<Duration> {
    let mut times = vec![Duration::ZERO];
    let mut at = initial_delay;
    while at <= held {
        times.push(at);
        at += interval;
    }
    times
}

/// Key repeat timings to test against: (initial delay, interval), held for five seconds.
#[cfg(test)]
pub(crate) const HELD_KEY_TIMINGS: [(u64, u64); 4] = [(400, 30), (500, 50), (600, 100), (900, 33)];

/// Whether `key` is Esc or q (the keys that ask before discarding), other than its release.
pub(crate) fn is_discard_key(key: &KeyEvent) -> bool {
    key.kind != KeyEventKind::Release && matches!(key.code, KeyCode::Esc | KeyCode::Char('q'))
}

/// Whether a cancel-key press `since_previous` the last cancel-key event is a separate press
/// rather than the auto-repeat of a held key (see [`HELD_KEY_GAP`]).
pub(crate) fn is_separate_press(since_previous: Option<Duration>) -> bool {
    since_previous.is_none_or(|gap| gap > HELD_KEY_GAP)
}

/// What a key means for discarding a recording or a capture in Review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiscardKey {
    /// Discard now.
    Discard,
    /// Show the "press again to discard" notice, or keep it showing.
    AskAgain,
    /// The notice was showing and this key dismissed it; the key does nothing else.
    Dismiss,
    /// Nothing to do with discarding: the view handles the key as usual.
    Other,
}

/// Decide what `key` does about discarding; `since_previous_cancel_key` is the time since the
/// previous Esc / q event ([`LastCancelKey`]).
///
/// - Ctrl-C discards at once.
/// - Esc and q discard at once when `confirm` is false. Otherwise the first press shows the
///   notice, and a press while it shows discards only when it is a separate press, more than
///   [`HELD_KEY_GAP`] after the previous Esc / q event. A press inside that gap is taken for the
///   same key held down and keeps the notice showing. Holding Esc or q therefore never confirms
///   as long as the keyboard's initial repeat delay is below [`HELD_KEY_GAP`]. Auto-repeats
///   reported as such (`KeyEventKind::Repeat`) neither show nor confirm the notice.
/// - Any other key dismisses a showing notice.
pub(crate) fn discard_key(
    key: &KeyEvent,
    notice_showing: bool,
    confirm: bool,
    since_previous_cancel_key: Option<Duration>,
) -> DiscardKey {
    if key.kind == KeyEventKind::Release {
        return DiscardKey::Other;
    }
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return DiscardKey::Discard;
    }
    if is_discard_key(key) {
        return match key.kind {
            KeyEventKind::Press if !confirm => DiscardKey::Discard,
            KeyEventKind::Press
                if notice_showing && is_separate_press(since_previous_cancel_key) =>
            {
                DiscardKey::Discard
            }
            KeyEventKind::Press => DiscardKey::AskAgain,
            _ => DiscardKey::Other,
        };
    }
    if notice_showing {
        DiscardKey::Dismiss
    } else {
        DiscardKey::Other
    }
}

/// [`discard_key`] for the recording view: only a recording longer than
/// [`RECORDING_DISCARD_CONFIRM_AFTER`] asks first, and Enter still sends the recording while the
/// notice shows (as in meeting recording).
pub(crate) fn recording_discard_key(
    key: &KeyEvent,
    notice_showing: bool,
    recorded: Duration,
    since_previous_cancel_key: Option<Duration>,
) -> DiscardKey {
    match discard_key(
        key,
        notice_showing,
        recorded > RECORDING_DISCARD_CONFIRM_AFTER,
        since_previous_cancel_key,
    ) {
        DiscardKey::Dismiss if key.code == KeyCode::Enter => DiscardKey::Other,
        step => step,
    }
}

/// What is being transcribed or structured, which decides whether cancelling asks first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcessingInput {
    /// A microphone recording of this length. Its only copy is the in-flight spool (or memory,
    /// when the spool could not be written), so cancelling deletes it for good.
    Microphone(Duration),
    /// An audio file passed with `--file`, or a saved capture `retry` runs again; the file stays
    /// where it is when processing is cancelled.
    File,
    /// Typed or piped text (`taskvoice text`), still on the user's screen or in their shell.
    Text,
    /// A question for `taskvoice ask`; nothing is saved from it on cancel.
    Question,
}

impl ProcessingInput {
    /// Whether cancelling asks for a second, separate Esc first: only for a microphone recording
    /// longer than [`RECORDING_DISCARD_CONFIRM_AFTER`], as during the recording itself.
    fn asks_before_discard(self) -> bool {
        matches!(self, Self::Microphone(recorded) if recorded > RECORDING_DISCARD_CONFIRM_AFTER)
    }
}

/// [`discard_key`] while a capture is transcribed or structured. The cancel keys are Esc and
/// Ctrl-C; q is an ordinary key here and only dismisses a showing notice. Ctrl-C discards at once.
/// Esc discards at once unless `input` [asks first](ProcessingInput::asks_before_discard), in
/// which case it follows the recording rule: the first press shows the notice and a second,
/// separate press (more than [`HELD_KEY_GAP`] after the previous Esc) discards.
/// `since_previous_esc` is the time since the previous Esc event ([`LastCancelKey`]).
pub(crate) fn processing_discard_key(
    key: &KeyEvent,
    notice_showing: bool,
    input: ProcessingInput,
    since_previous_esc: Option<Duration>,
) -> DiscardKey {
    if key.code == KeyCode::Char('q') {
        return if notice_showing && key.kind != KeyEventKind::Release {
            DiscardKey::Dismiss
        } else {
            DiscardKey::Other
        };
    }
    let confirm = input.asks_before_discard();
    // Without the notice, an Esc reported as an auto-repeat cancels like a press.
    if !confirm && key.code == KeyCode::Esc && key.kind == KeyEventKind::Repeat {
        return DiscardKey::Discard;
    }
    discard_key(key, notice_showing, confirm, since_previous_esc)
}

/// The cancel keys while a capture is transcribed or structured (see
/// [`processing_discard_key`]): whether the "press Esc again" notice shows and when the last Esc
/// arrived. One value spans transcription and structuring, so a notice shown during one stage
/// can be confirmed or dismissed in the next.
#[derive(Debug)]
pub(crate) struct ProcessingCancel {
    input: ProcessingInput,
    notice_showing: bool,
    last_esc: LastCancelKey,
}

/// What [`ProcessingCancel::poll`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcessingPoll {
    /// Keep processing; the frame is unchanged.
    Continue,
    /// Keep processing; the notice appeared or went away, so the frame must be drawn again.
    NoticeChanged,
    /// Stop: the user discarded the capture, or a termination signal arrived (callers tell the
    /// two apart with [`termination_requested`]).
    Cancel,
}

impl ProcessingCancel {
    pub(crate) fn new(input: ProcessingInput) -> Self {
        Self {
            input,
            notice_showing: false,
            last_esc: LastCancelKey::default(),
        }
    }

    /// Apply one key event that arrived at `now`, updating the notice.
    fn on_key(&mut self, key: &KeyEvent, now: Instant) -> DiscardKey {
        let is_esc = key.code == KeyCode::Esc && key.kind != KeyEventKind::Release;
        let since_previous = self.last_esc.since_previous(is_esc, now);
        let step = processing_discard_key(key, self.notice_showing, self.input, since_previous);
        match step {
            DiscardKey::AskAgain => self.notice_showing = true,
            DiscardKey::Dismiss => self.notice_showing = false,
            DiscardKey::Discard | DiscardKey::Other => {}
        }
        step
    }

    /// Check for a termination signal and read the queued key events (only on a terminal), as
    /// [`poll_cancel_key`] does for flows without the notice.
    fn poll(&mut self, ui: UiContext) -> ProcessingPoll {
        if termination_requested() {
            return ProcessingPoll::Cancel;
        }
        if !ui.is_tty {
            return ProcessingPoll::Continue;
        }
        let showing_before = self.notice_showing;
        while let Ok(true) = event::poll(Duration::ZERO) {
            let Ok(Event::Key(key)) = event::read() else {
                continue;
            };
            if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                continue;
            }
            if self.on_key(&key, Instant::now()) == DiscardKey::Discard {
                return ProcessingPoll::Cancel;
            }
        }
        if self.notice_showing == showing_before {
            ProcessingPoll::Continue
        } else {
            ProcessingPoll::NoticeChanged
        }
    }

    /// `frame` with the discard notice below it while the notice shows, fitted to the terminal.
    fn with_notice(&self, mut frame: Vec<String>, ui: UiContext) -> Vec<String> {
        if self.notice_showing {
            frame.push(render_processing_discard_notice(
                ui.current_size().0,
                ui.color,
            ));
        }
        frame
    }
}

/// Why a recording ended early, when the microphone stopped working during it.
fn microphone_lost_note(audio: &AudioCaptureResult) -> Option<String> {
    if !audio.microphone_lost {
        return None;
    }
    mic_warning(audio.stream_error.as_deref(), true, audio.duration)
}

fn capture_microphone_loop(
    renderer: &mut InlineRenderer,
    capture: AudioCapture,
    level_rx: &mut tokio::sync::mpsc::UnboundedReceiver<audio::AudioLevel>,
    ctx: &ResolvedContext,
    ui: UiContext,
) -> anyhow::Result<CaptureStageOutput> {
    let (mut cols, _) = ui.current_size();
    let mut meter = WaveformMeter::new(responsive_waveform_width(cols));
    let repo_badge = ctx.badge_label();
    let started_at = Instant::now();
    let mut paused_duration = Duration::ZERO;
    let mut pause_started: Option<Instant> = None;

    if !ui.is_tty {
        eprintln!("Recording… press Ctrl+C to cancel or Enter to stop.");
        let mut enter_rx = None;
        loop {
            if let Some(reason) = unasked_stop(&capture) {
                if reason == UnaskedStop::MicrophoneLost {
                    eprintln!("Recording stopped: the microphone stopped working.");
                }
                return Ok(CaptureStageOutput::RawMic {
                    raw: capture.stop_raw()?,
                    stopped_by_signal: reason == UnaskedStop::Signal,
                });
            }
            let rx = enter_rx.get_or_insert_with(|| {
                let (tx, rx) = std::sync::mpsc::channel::<()>();
                std::thread::spawn(move || {
                    let mut line = String::new();
                    let _ = io::stdin().read_line(&mut line);
                    let _ = tx.send(());
                });
                rx
            });
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Ok(CaptureStageOutput::RawMic {
                        raw: capture.stop_raw()?,
                        stopped_by_signal: false,
                    });
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    let mut rendered_static = false;
    let mut confirm_discard = false;
    let mut last_cancel_key = LastCancelKey::default();
    loop {
        if let Some(reason) = unasked_stop(&capture) {
            return Ok(CaptureStageOutput::RawMic {
                raw: capture.stop_raw()?,
                stopped_by_signal: reason == UnaskedStop::Signal,
            });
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
                confirm_discard,
                cols,
                ui.color,
            );
            renderer.render(&frame)?;
            rendered_static = true;
        }

        if !event::poll(Duration::from_millis(33))? {
            continue;
        }
        let key = match event::read()? {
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
            step @ (DiscardKey::AskAgain | DiscardKey::Dismiss) => {
                confirm_discard = step == DiscardKey::AskAgain;
                rendered_static = false;
                continue;
            }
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
#[allow(clippy::too_many_arguments)]
async fn run_transcribing_stage(
    renderer: &mut InlineRenderer,
    asr: &AsrClient,
    audio_bytes: Vec<u8>,
    filename: &str,
    ctx: &ResolvedContext,
    model: &str,
    ui: UiContext,
    cancel: &mut ProcessingCancel,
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
    let _ = renderer.render(&cancel.with_notice(initial, ui));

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
                    let frame = render_transcribing_frame(
                        tick,
                        model,
                        started.elapsed(),
                        repo_badge.as_deref(),
                        ui.color,
                        ui.animations,
                    );
                    let _ = renderer.render(&cancel.with_notice(frame, ui));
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
    audio_stages: bool,
    cancel: &mut ProcessingCancel,
) -> anyhow::Result<(ReviewDecision, Vec<String>)> {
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
        audio_stages,
    );
    let _ = renderer.render(&cancel.with_notice(initial_frame, ui));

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
                    return Ok((ReviewDecision::Cancel, Vec::new()));
                }
                if ui.animations || polled == ProcessingPoll::NoticeChanged {
                    if ui.animations {
                        tick = tick.wrapping_add(1);
                    }
                    let frame = render_structuring_frame(
                        tick,
                        transcript,
                        &cfg.llm.model,
                        started.elapsed(),
                        repo_badge.as_deref(),
                        ui.color,
                        ui.animations,
                        audio_stages,
                    );
                    let _ = renderer.render(&cancel.with_notice(frame, ui));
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

    let llm_t0 = Instant::now();
    let mut fut = Box::pin(llm.structure_with_fallback(transcript, &snapshot));

    let outcome = loop {
        tokio::select! {
            res = &mut fut => break res,
            _ = interval.tick() => {
                let polled = cancel.poll(ui);
                if polled == ProcessingPoll::Cancel {
                    return Ok((
                        ReviewDecision::Cancel,
                        workspace_warning.into_iter().collect(),
                    ));
                }
                if ui.animations || polled == ProcessingPoll::NoticeChanged {
                    if ui.animations {
                        tick = tick.wrapping_add(1);
                    }
                    let frame = render_structuring_frame(
                        tick,
                        transcript,
                        &cfg.llm.model,
                        started.elapsed(),
                        repo_badge.as_deref(),
                        ui.color,
                        ui.animations,
                        audio_stages,
                    );
                    let _ = renderer.render(&cancel.with_notice(frame, ui));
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

    // LLM fallback output is the raw transcript kept as a todo: it stays unreviewed (and gets the
    // inbox tag) even when confirmed, because nobody has structured it yet.
    let llm_fell_back = llm_warning.is_some();
    let capture_warnings: Vec<String> = [
        prior_warning.map(ToString::to_string),
        workspace_warning,
        llm_warning,
    ]
    .into_iter()
    .flatten()
    .collect();
    let combined_warning = (!capture_warnings.is_empty()).then(|| capture_warnings.join("; "));

    let preview_review = if llm_fell_back {
        CaptureReview::Unreviewed
    } else {
        CaptureReview::Confirmed
    };
    let commit_opts = CommitOptions::for_capture(cfg, ctx, preview_review, Some(transcript));

    let mut decision = review_items_interactive(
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
        audio_stages,
    )?;
    if llm_fell_back && let ReviewDecision::Commit { review, .. } = &mut decision {
        *review = CaptureReview::Unreviewed;
    }
    Ok((decision, capture_warnings))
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
    audio_stages: bool,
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
            review: CaptureReview::Unreviewed,
        });
    }

    // How confirmation is asked for:
    // - Full TUI (`ui.is_tty`) → interactive review cards.
    // - `--plain` on an interactive terminal (`ui.can_prompt && !cli.json`) → `[Y/n]` prompt.
    // - No terminal, or `--json`, without `--yes` → refuse to commit, with an actionable error.
    if !ui.is_tty {
        if ui.can_prompt && !cli.json {
            return confirm_plain_commit(
                &items,
                open_tasks,
                current_transcript,
                &active_commit_opts,
                combined_warning,
            );
        }
        return Err(ConfirmationRequired(format!(
            "refusing to commit {} item(s) without confirmation in non-interactive mode (pass --yes to commit automatically)",
            items.len()
        ))
        .into());
    }

    // Prevent queued keystrokes pressed during ASR/LLM from accidentally committing Review.
    drain_pending_key_events(ui);

    let mut view_state =
        ReviewViewState::new(items.len(), cfg.ui.show_raw_commands, allow_rerecord);
    view_state.audio_stages = audio_stages;
    view_state.related_hints = compute_related_hints(&items, open_tasks, recent_findings);
    view_state.target_tasks = resolve_review_targets(&items, open_tasks);
    let (mut cols, rows) = ui.current_size();
    view_state.max_visible_cards = Some(review_visible_cards(rows));
    let mut inline_notice: Option<String> = None;
    let mut last_cancel_key = LastCancelKey::default();

    loop {
        if termination_requested() {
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
            cols,
            ui.color,
        );
        renderer.render(&frame)?;

        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        let key = match event::read()? {
            Event::Key(key) => key,
            Event::Resize(new_cols, new_rows) => {
                let (new_cols, new_rows) = usable_size(new_cols, new_rows);
                cols = new_cols;
                view_state.max_visible_cards = Some(review_visible_cards(new_rows));
                continue;
            }
            _ => continue,
        };
        let since_previous = last_cancel_key.since_previous(is_discard_key(&key), Instant::now());
        match review_key(
            &key,
            items.len(),
            allow_rerecord,
            view_state.confirm_discard,
            since_previous,
        ) {
            ReviewKey::Commit => {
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
                    review: CaptureReview::Confirmed,
                });
            }
            ReviewKey::SelectPrevious => {
                view_state.select_prev(items.len());
                inline_notice = None;
            }
            ReviewKey::SelectNext => {
                view_state.select_next(items.len());
                inline_notice = None;
            }
            ReviewKey::ToggleSkip => {
                view_state.toggle_skip_selected();
                inline_notice = None;
            }
            ReviewKey::ToggleType => {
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
            ReviewKey::ToggleGlobal => {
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
            ReviewKey::CyclePriority => {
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
            ReviewKey::ToggleCommands => {
                view_state.show_raw_commands = !view_state.show_raw_commands;
            }
            ReviewKey::Edit => {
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
                        view_state.target_tasks = resolve_review_targets(&items, open_tasks);
                        inline_notice = None;
                    }
                    Err(e) => {
                        inline_notice = Some(format!("Edit error: {e}"));
                    }
                }
                *guard = TerminalGuard::enter(ui)?;
                drain_pending_key_events(ui);
                // The terminal may have been resized while the editor had it.
                let (new_cols, new_rows) = ui.current_size();
                cols = new_cols;
                view_state.max_visible_cards = Some(review_visible_cards(new_rows));
            }
            ReviewKey::ReRecord => return Ok(ReviewDecision::ReRecord),
            ReviewKey::AskDiscard => view_state.confirm_discard = true,
            ReviewKey::DismissDiscard => view_state.confirm_discard = false,
            ReviewKey::Discard => return Ok(ReviewDecision::Cancel),
            ReviewKey::Nothing => {}
        }
    }
}

/// What a key does in Review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewKey {
    Commit,
    SelectPrevious,
    SelectNext,
    ToggleSkip,
    ToggleType,
    ToggleGlobal,
    CyclePriority,
    ToggleCommands,
    Edit,
    ReRecord,
    /// First Esc / q, or one inside [`HELD_KEY_GAP`] of the previous: show the "press again to
    /// discard" notice, or keep it showing.
    AskDiscard,
    /// Any other key while the notice shows: hide it and do nothing else.
    DismissDiscard,
    /// Discard the capture: Ctrl-C, or a separate Esc / q press while the notice shows.
    Discard,
    Nothing,
}

/// Decide what `key` does in Review with `item_count` items. Navigation also follows
/// auto-repeat; every other key acts on a press only. Discarding always asks first and needs a
/// separate second press (see [`discard_key`]).
pub(crate) fn review_key(
    key: &KeyEvent,
    item_count: usize,
    allow_rerecord: bool,
    discard_notice_showing: bool,
    since_previous_cancel_key: Option<Duration>,
) -> ReviewKey {
    match discard_key(key, discard_notice_showing, true, since_previous_cancel_key) {
        DiscardKey::Discard => return ReviewKey::Discard,
        DiscardKey::AskAgain => return ReviewKey::AskDiscard,
        DiscardKey::Dismiss => return ReviewKey::DismissDiscard,
        DiscardKey::Other => {}
    }
    let press = key.kind == KeyEventKind::Press;
    let nav = matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat);
    let multi = item_count > 1;
    match key.code {
        KeyCode::Enter if press => ReviewKey::Commit,
        KeyCode::Up | KeyCode::Char('k') if nav && multi => ReviewKey::SelectPrevious,
        KeyCode::Down | KeyCode::Char('j') if nav && multi => ReviewKey::SelectNext,
        KeyCode::Char('x' | 'X' | ' ') if press && multi => ReviewKey::ToggleSkip,
        KeyCode::Char('t' | 'T') if press => ReviewKey::ToggleType,
        KeyCode::Char('g' | 'G') if press => ReviewKey::ToggleGlobal,
        KeyCode::Char('p' | 'P') if press => ReviewKey::CyclePriority,
        KeyCode::Char('d' | 'D') if press => ReviewKey::ToggleCommands,
        KeyCode::Char('e' | 'E') if press => ReviewKey::Edit,
        KeyCode::Char('r' | 'R') if press && allow_rerecord => ReviewKey::ReRecord,
        _ => ReviewKey::Nothing,
    }
}

fn confirm_plain_commit(
    items: &[StructuredItem],
    open_tasks: &[TwTask],
    transcript: Option<String>,
    commit_opts: &CommitOptions,
    warning: Option<&str>,
) -> anyhow::Result<ReviewDecision> {
    if let Some(w) = warning {
        eprintln!("warning: {}", sanitize_display_text(w));
    }
    let resolved_targets = resolve_review_targets(items, open_tasks);
    eprintln!("Proposed {} item(s):", items.len());
    for (idx, item) in items.iter().enumerate() {
        let proj = match item.project.as_deref() {
            Some("") => "global",
            Some(p) => p,
            None => commit_opts.default_project.as_deref().unwrap_or("global"),
        };
        let mut details = vec![format!("proj:{}", sanitize_display_text(proj))];
        let target_info = resolved_targets.get(idx).and_then(|t| t.as_ref());
        if target_info.is_none()
            && let Some(ref target) = item.target
        {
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
        let summary = if let Some(info) = target_info {
            let id_label = info
                .id
                .map(|n| format!("#{n} "))
                .or_else(|| {
                    item.target
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|t| format!("[{}] ", short_id(t)))
                })
                .unwrap_or_default();
            let existing = sanitize_display_text(info.description.trim());
            let proposed = sanitize_display_text(item.description.trim());
            match item.kind {
                ItemKind::Complete | ItemKind::Annotate if !proposed.is_empty() => {
                    format!("{id_label}{existing} (note: {proposed})")
                }
                ItemKind::Update if !proposed.is_empty() && proposed != existing => {
                    format!("{id_label}{existing} -> {proposed}")
                }
                _ => format!("{id_label}{existing}"),
            }
        } else {
            sanitize_display_text(&item.description)
        };
        eprintln!(
            "  {}. [{:?}] {} ({})",
            idx + 1,
            item.kind,
            summary,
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
            review: CaptureReview::Confirmed,
        })
    } else {
        Ok(ReviewDecision::Cancel)
    }
}

/// Commit a reviewed capture, then print the receipt, notify and sync.
///
/// `in_flight` (the microphone recording's on-disk copy) is deleted once the items are committed
/// or what was not committed is saved for `retry`, and moved into `failed/` otherwise. When
/// `origin` names a meeting, the committed tasks are recorded in its session.
/// `capture_warnings` (prior recording, Taskwarrior read, or LLM fallback warnings) were already
/// shown in Review or `--yes` stderr; with `--json` they are repeated in the output's `warnings`.
#[allow(clippy::too_many_arguments)]
fn commit_and_finalize(
    renderer: &mut InlineRenderer,
    tw: &TaskwarriorClient,
    cfg: &Config,
    ctx: &ResolvedContext,
    state_dir: &Path,
    origin: &CaptureOrigin,
    items: &[StructuredItem],
    review: CaptureReview,
    annotation_transcript: Option<&str>,
    fallback_transcript: Option<&str>,
    preserve_transcript_on_total_failure: bool,
    in_flight: Option<InFlightCapture>,
    source_annotation: Option<&str>,
    capture_warnings: &[String],
    mut metrics: RunMetrics,
    cli: &Cli,
    ui: UiContext,
    notify_enabled: bool,
    source_tag: &str,
) -> Result<(), FlowAttemptError> {
    let commit_opts = CommitOptions {
        source_annotation: source_annotation.map(ToString::to_string),
        ..CommitOptions::for_capture(cfg, ctx, review, annotation_transcript)
    };
    let transcript_to_save = preserve_transcript_on_total_failure
        .then(|| annotation_transcript.or(fallback_transcript))
        .flatten();

    tw.reset_call_count();
    let commit_t0 = Instant::now();
    let committed = commit_capture(
        tw,
        state_dir,
        items,
        &commit_opts,
        source_tag,
        origin,
        transcript_to_save,
    );

    let mut warnings = Vec::new();
    if let Some(meeting_id) = &origin.meeting_id {
        let committed_items = match &committed {
            Ok(batch) => batch.items.as_slice(),
            Err(failure) => failure.committed_items(),
        };
        if !committed_items.is_empty()
            && let Err(err) =
                meeting::record_committed_in_session(state_dir, meeting_id, committed_items)
        {
            warnings.push(format!(
                "could not record the committed task(s) in meeting `{meeting_id}` ({err:#}); `taskvoice meeting reprocess {meeting_id}` may propose them again"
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
            let failure = if failure.saved_path().is_some() {
                warnings.extend(remove_in_flight(in_flight));
                FlowAttemptError {
                    saved_capture: failure.saved_path().map(Path::to_path_buf),
                    err: failure.into(),
                }
            } else {
                preserve_in_flight(in_flight, "commit", None, failure.into())
            };
            let _ = renderer.clear();
            for warning in warnings {
                eprintln!("{} {warning}", style::amber(ui.color, "⚠"));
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
    metrics.task_calls += tw.call_count();
    metrics.items = batch.items.len();

    // The perf badge (which reads `perf.jsonl`) is computed before the frame is cleared, so the
    // receipt replaces it without a gap.
    let recent_perf = load_perf_records(state_dir);
    let preview_record = metrics.clone().into_record("ok");
    let perf_badge = format_receipt_perf_badge(&preview_record, &recent_perf, ui.stdout_color);

    renderer.clear()?;

    if cli.json {
        let mut output = serde_json::to_value(&batch).map_err(anyhow::Error::from)?;
        let json_warnings: Vec<&str> = capture_warnings
            .iter()
            .chain(warnings.iter())
            .map(String::as_str)
            .collect();
        if !json_warnings.is_empty()
            && let Some(object) = output.as_object_mut()
        {
            object.insert("warnings".to_string(), json!(json_warnings));
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&output).map_err(anyhow::Error::from)?
        );
    } else {
        let receipt = render_permanent_receipt(
            &batch.items,
            &ctx.finding_tag,
            Some(&perf_badge),
            Local::now(),
            ui.stdout_color,
        );
        println!("{receipt}");
    }
    for warning in warnings {
        eprintln!("{} {warning}", style::amber(ui.color, "⚠"));
    }

    let (title, body) = summarize_committed_items(&batch.items, ctx.project.as_deref());
    send_notification(notify_enabled, &title, &body);

    // The Markdown brief sync runs after the receipt is printed, so it never delays it.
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
    explicit_instructions: Option<&str>,
    meeting_id: Option<&str>,
    source_annotation: Option<&str>,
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
    let mut failures = Vec::new();
    let (open_tasks, recent_findings) = export_open_tasks_and_findings(&tw, &ctx, &mut failures);
    let workspace_warning = workspace_warning(&failures);

    let commit_opts = CommitOptions {
        source_annotation: source_annotation.map(ToString::to_string),
        ..CommitOptions::for_capture(cfg, &ctx, CaptureReview::Confirmed, None)
    };
    let origin = CaptureOrigin {
        meeting_id: meeting_id.map(ToString::to_string),
        ..capture_origin(&ctx, cwd, explicit_instructions)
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
        workspace_warning.as_deref(),
        cli,
        ui,
        false,
        false,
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
                &tw,
                cfg,
                &ctx,
                state_dir,
                &origin,
                &selected,
                review,
                edited_transcript.as_deref(),
                None,
                false,
                None,
                source_annotation,
                &capture_warnings,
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

/// Whether a saved capture is a spoken `ask` question (a recording at [`ASK_ASR_STAGE`]) rather
/// than a capture for tasks.
fn is_saved_question(capture: &FailedCapture, meta: Option<&FailedCaptureMeta>) -> bool {
    matches!(capture, FailedCapture::AudioWav(_)) && meta.is_some_and(|m| m.stage == ASK_ASR_STAGE)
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
    // Captures whose process died while handling them become retryable; captures still being
    // processed stay invisible.
    for promoted in promote_orphaned_captures(state_dir) {
        match promoted {
            Ok(capture) if !cli.json => eprintln!(
                "{} Recovered interrupted capture {}",
                style::cyan(ui.color, "↻"),
                capture.path().display()
            ),
            Ok(_) => {}
            Err(err) => eprintln!("{} {err}", style::amber(ui.color, "⚠")),
        }
    }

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
                style::cyan_bold(ui.stdout_color, "◆ Saved failed captures"),
                captures.len()
            );
            for c in captures {
                let meta = read_failed_meta(c.path());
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
                println!(
                    "  [{label}] {}  {}",
                    c.path().display(),
                    style::dim(ui.stdout_color, &detail)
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

    let meta = read_failed_meta(capture.path());
    let question = is_saved_question(&capture, meta.as_ref());

    if args.drop {
        let explicit_selector = args
            .id
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        if !explicit_selector && !cli.yes {
            let what = if question { "question" } else { "capture" };
            let name = capture
                .path()
                .file_name()
                .and_then(|s| s.to_str())
                .map(sanitize_display_text)
                .unwrap_or_else(|| capture.path().display().to_string());
            let mut details = vec![capture.kind_label().to_string()];
            if let Some(ref m) = meta {
                details.push(format!("stage:{}", sanitize_display_text(&m.stage)));
                if let Some(ref p) = m.project {
                    details.push(format!("proj:{}", sanitize_display_text(p)));
                }
            }
            let summary = format!("saved {what} `{name}` ({})", details.join(", "));
            if !ui.can_prompt || cli.json {
                return Err(ConfirmationRequired(format!(
                    "refusing to drop newest {summary} without a name or confirmation (pass a NAME from `taskvoice retry --list`, or `--yes`)"
                ))
                .into());
            }
            eprint!("Drop newest {summary}? [y/N]: ");
            let _ = io::stderr().flush();
            let mut answer = String::new();
            let n = io::stdin().read_line(&mut answer)?;
            let trimmed = answer.trim().to_ascii_lowercase();
            if n == 0 || (trimmed != "y" && trimmed != "yes") {
                eprintln!("{}", style::dim(ui.color, "Cancelled."));
                return Ok(());
            }
        }
        delete_failed_capture(capture.path())?;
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
                "{} Dropped saved {} {}",
                style::green(ui.stdout_color, "✓"),
                if question { "question" } else { "capture" },
                capture.path().display()
            );
        }
        return Ok(());
    }

    // Answering a question commits nothing, so only captures need a way to confirm.
    if !question {
        require_confirmation_possible(cli, ui, "retry the saved capture")?;
    }

    let retry_project = if cli.no_project {
        None
    } else {
        cli.project
            .as_deref()
            .or_else(|| meta.as_ref().and_then(|m| m.project.as_deref()))
    };
    // Preserve global scope when `--no-project` is passed or when the original capture explicitly
    // recorded `project: None`, so retrying inside a Git repo does not silently re-bind it.
    let mut retry_cfg = cfg.clone();
    if cli.no_project
        || (cli.project.is_none() && meta.as_ref().is_some_and(|m| m.project.is_none()))
    {
        retry_cfg.behavior.auto_detect_repo = false;
    }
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

    let result = match &capture {
        // A question never becomes tasks: it is asked again, the same way `ask --file` does.
        FailedCapture::AudioWav(path) if question => {
            let ask = AskArgs {
                question: Vec::new(),
                all: false,
                file: Some(path.clone()),
            };
            run_ask_flow(
                &retry_cfg,
                state_dir,
                retry_cwd,
                &ask,
                retry_project,
                cli,
                ui,
                notify_enabled,
                process_start,
            )
            .await
            .map_err(FlowAttemptError::from)
        }
        FailedCapture::AudioWav(path) => {
            run_voice_flow(
                &retry_cfg,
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
                &retry_cfg,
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
                &retry_cfg,
                state_dir,
                retry_cwd,
                items,
                retry_project,
                retry_instructions,
                meta.as_ref().and_then(|m| m.meeting_id.as_deref()),
                meta.as_ref().and_then(|m| m.source_annotation.as_deref()),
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
            // Cancelling Review, or a saved question before its answer, keeps the capture.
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
            // Remove the retried capture only when this attempt saved a further-along successor
            // (e.g. `.wav` -> `.txt`/`.items.json`, or partial commit -> `.items.json`).
            if let Some(ref successor) = attempt_err.saved_capture
                && successor != capture.path()
            {
                remove_failed_capture(capture.path());
            }
            Err(attempt_err.err)
        }
    }
}

/// Answer a question about the tasks in `explicit_project` (or the project `cwd` resolves to),
/// typed, spoken, or read from `args.file`. A spoken question whose transcription fails is saved
/// under `failed/` at [`ASK_ASR_STAGE`] for `retry`, which runs this again with the saved audio
/// as `args.file`. Ends [`FlowOutcome::Committed`] once the answer is printed.
#[allow(clippy::too_many_arguments)]
async fn run_ask_flow(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &AskArgs,
    explicit_project: Option<&str>,
    cli: &Cli,
    ui: UiContext,
    notify_enabled: bool,
    process_start: Instant,
) -> anyhow::Result<FlowOutcome> {
    let mut metrics = RunMetrics::new("ask", process_start);
    metrics.asr_model = Some(cfg.asr.model.clone());
    metrics.llm_model = Some(cfg.llm.model.clone());

    let shared_http = build_http_client(cfg.asr.timeout_secs.max(cfg.llm.timeout_secs))?;
    let mut renderer = InlineRenderer::new(ui);
    let mut guard = TerminalGuard::enter(ui)?;

    let (ctx, question) = if !args.question.is_empty() {
        let ctx_t0 = Instant::now();
        let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, true);
        metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
        emit_context_warning(&ctx, cli, ui);
        (ctx, args.question.join(" "))
    } else {
        let (ctx, audio_out, device_name) = if let Some(path) = args.file.as_deref() {
            let ctx_t0 = Instant::now();
            let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, true);
            metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
            emit_context_warning(&ctx, cli, ui);
            let (bytes, filename) = load_audio_file(path)?;
            (ctx, CaptureStageOutput::File { bytes, filename }, None)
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
            let ctx_t0 = Instant::now();
            let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, true);
            metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
            emit_context_warning(&ctx, cli, ui);
            // Blocking loop: `block_in_place` keeps other runtime tasks running.
            let out = tokio::task::block_in_place(|| {
                capture_microphone_loop(&mut renderer, capture, &mut level_rx, &ctx, ui)
            })?;
            (ctx, out, Some(device_name))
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
                if !cli.json {
                    eprintln!("{}", style::dim(ui.color, "Cancelled."));
                }
                return Ok(FlowOutcome::Cancelled);
            }
            CaptureStageOutput::RawMic { raw, .. } => {
                let enc_t0 = Instant::now();
                let encoded = tokio::task::spawn_blocking(move || raw.into_wav_result()).await??;
                metrics.ms.encode = Some(enc_t0.elapsed().as_millis() as u64);
                metrics.ms.first_audio = encoded.first_audio_ms;
                metrics.audio_secs = Some(encoded.duration.as_secs_f64());

                // Without a terminal the recording loop has already said why it stopped. On
                // one, clear the frame and say it above the next one.
                if ui.is_tty
                    && !cli.json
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
                        cli,
                        ui,
                        notify_enabled,
                    );
                    return Ok(FlowOutcome::Cancelled);
                }
                (encoded.wav_bytes, "audio.wav".to_string(), true)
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
                if !cli.json {
                    eprintln!("{}", style::dim(ui.color, "Cancelled."));
                }
                return Ok(FlowOutcome::Cancelled);
            }
            Err(err) => {
                renderer.clear()?;
                guard.restore();
                if from_mic {
                    let origin = capture_origin(&ctx, cwd, None);
                    let saved = save_failed_audio_with_meta(
                        state_dir,
                        &bytes,
                        Some(&origin.failed_meta(ASK_ASR_STAGE)),
                    );
                    return Err(err.context(safety_copy_note("audio", &saved, "")));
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
                    return Ok(FlowOutcome::Cancelled);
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
            render_markdown_answer(&answer.answer_markdown, &answer.scope, ui.stdout_color)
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
    Ok(FlowOutcome::Committed)
}

/// The Review `[e]` draft written to `tmp/edit-<uuid>.toml` and read back after `$EDITOR`
/// exits. Written as TOML; read as JSON when the saved text starts with `{`, else as TOML.
#[derive(Debug, Serialize, Deserialize)]
struct EditableDocument {
    /// The raw transcript; when `behavior.annotate_transcript` is on, the edited text is what
    /// gets annotated, and clearing it skips the annotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transcript: Option<String>,
    items: Vec<StructuredItem>,
}

/// A parsed and validated editor draft (see [`parse_edited_document`]).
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
    remove_stale_editor_drafts(&tmp_dir, KEPT_EDITOR_DRAFT_MAX_AGE);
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

    if !status.success() {
        let _ = fs::remove_file(&tmp_path);
        bail!("editor exited with non-zero status");
    }
    let edited = read_edited_draft(&tmp_path)?;

    match parse_edited_document(&edited, default_due_time) {
        Ok(parsed) => {
            let _ = fs::remove_file(&tmp_path);
            Ok(parsed)
        }
        Err(err) => {
            // The draft is kept so a syntax error does not lose the user's edits.
            Err(err.context(format!("edited draft kept at {}", tmp_path.display())))
        }
    }
}

/// How long an editor draft kept after a parse error stays in `state_dir/tmp/`: it contains the
/// transcript, so it must not stay forever, and a week leaves time to recover the edits.
const KEPT_EDITOR_DRAFT_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Delete the editor drafts (`edit-*.toml`) in `tmp_dir` last modified more than `max_age` ago.
fn remove_stale_editor_drafts(tmp_dir: &Path, max_age: Duration) {
    let Ok(entries) = fs::read_dir(tmp_dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let is_draft = name
            .to_str()
            .is_some_and(|n| n.starts_with("edit-") && n.ends_with(".toml"));
        // `DirEntry::metadata` does not follow symlinks, so only regular files are removed.
        let stale = is_draft
            && entry.metadata().is_ok_and(|meta| {
                meta.is_file()
                    && meta
                        .modified()
                        .ok()
                        .and_then(|modified| now.duration_since(modified).ok())
                        .is_some_and(|age| age > max_age)
            });
        if stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Read the draft back after `$EDITOR` exits. An unreadable draft is an error, never an empty edit.
fn read_edited_draft(path: &Path) -> anyhow::Result<String> {
    fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("could not read the edited draft {}: {e}", path.display()))
}

pub fn parse_edited_items(
    raw: &str,
    default_due_time: &str,
) -> anyhow::Result<Vec<StructuredItem>> {
    Ok(parse_edited_document(raw, default_due_time)?.items)
}

/// Parse an editor draft and apply the checks every other item source gets: descriptions and
/// targets where the kind needs them, targets as IDs or UUIDs, dates normalized, tags sanitized.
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
    use clap::Parser;

    use super::*;

    #[test]
    fn every_command_that_enters_raw_mode_or_holds_a_capture_gets_the_signal_watcher() {
        let command = |args: &[&str]| Cli::try_parse_from(args).unwrap().command;
        for args in [
            &["taskvoice"][..],
            &["taskvoice", "record"],
            &["taskvoice", "text", "buy milk"],
            &["taskvoice", "retry"],
            &["taskvoice", "retry", "--list"],
            &["taskvoice", "meeting"],
            &["taskvoice", "ask", "what is open"],
            &["taskvoice", "today"],
            &["taskvoice", "triage"],
            &["taskvoice", "doctor"],
            &["taskvoice", "mcp"],
        ] {
            assert!(
                installs_termination_watcher(command(args).as_ref()),
                "{args:?} must install the watcher"
            );
        }
        // Short commands keep the default signal behaviour; the hotkey worker has its own.
        for args in [
            &["taskvoice", "add", "buy milk"][..],
            &["taskvoice", "status"],
            &["taskvoice", "undo"],
            &["taskvoice", "toggle"],
            &["taskvoice", "_capture-worker"],
        ] {
            assert!(
                !installs_termination_watcher(command(args).as_ref()),
                "{args:?} must not install the watcher"
            );
        }
    }

    /// Clears the simulated termination signal when a test ends, however it ends.
    struct SimulatedSignalReset;

    impl Drop for SimulatedSignalReset {
        fn drop(&mut self) {
            TEST_TERMINATION_REQUESTED.with(|c| c.set(false));
        }
    }

    fn simulate_termination_signal() {
        TEST_TERMINATION_REQUESTED.with(|c| c.set(true));
    }

    /// A microphone recording that has been encoded and written to the in-flight spool, ready
    /// for `process_recording`, in a fresh state directory with mock ASR and LLM endpoints.
    struct RecordingHarness {
        tmp: tempfile::TempDir,
        cfg: Config,
        ctx: ResolvedContext,
        origin: CaptureOrigin,
        /// Never available: the workspace snapshot comes back empty and every commit fails.
        tw: TaskwarriorClient,
    }

    impl RecordingHarness {
        fn new(asr: &wiremock::MockServer, llm: &wiremock::MockServer) -> Self {
            let tmp = tempfile::TempDir::new().unwrap();
            let mut cfg = Config::default();
            cfg.asr.base_url = format!("{}/v1", asr.uri());
            cfg.llm.base_url = format!("{}/v1", llm.uri());
            cfg.behavior.notify = false;
            let ctx = resolve_context(&cfg, tmp.path(), tmp.path(), Some("paper"), false, false);
            let origin = capture_origin(&ctx, tmp.path(), Some("focus on deadlines"));
            let mut tw = TaskwarriorClient::default();
            tw.task_bin = tmp.path().join("no-such-task");
            Self {
                tmp,
                cfg,
                ctx,
                origin,
                tw,
            }
        }

        fn state(&self) -> &Path {
            self.tmp.path()
        }

        fn in_flight_dirs(&self) -> Vec<PathBuf> {
            fs::read_dir(in_flight::processing_dir(self.state()))
                .map(|rd| rd.filter_map(Result::ok).map(|e| e.path()).collect())
                .unwrap_or_default()
        }

        async fn run(&self, cli_args: &[&str]) -> Result<RecordingOutcome, FlowAttemptError> {
            let cli = Cli::try_parse_from(cli_args).unwrap();
            let ui = UiContext {
                quiet: true,
                ..UiContext::plain_for_tests(80)
            };
            let wav = audio::encode_mono_wav_i16(&[0.1_f32; 1600], 16_000).unwrap();
            let in_flight = InFlightCapture::begin_with_audio(
                self.state(),
                &wav,
                &self.origin.failed_meta("processing"),
            )
            .unwrap();
            let prefetch = spawn_workspace_prefetch(
                self.tw.clone(),
                self.ctx.clone(),
                self.cfg.behavior.default_due_time.clone(),
            );
            let mut renderer = InlineRenderer::new(ui);
            let mut guard = TerminalGuard::enter(ui).unwrap();
            process_recording(
                &mut renderer,
                &mut guard,
                &self.cfg,
                self.state(),
                &self.ctx,
                &self.origin,
                &self.tw,
                &build_http_client(15).unwrap(),
                prefetch,
                Recording {
                    bytes: wav,
                    filename: "audio.wav".into(),
                    in_flight: Some(in_flight),
                    no_safety_copy: None,
                    warning: None,
                    input: ProcessingInput::Microphone(Duration::from_millis(100)),
                },
                RunMetrics::new("voice", Instant::now()),
                &cli,
                ui,
                false,
                "voice",
                true,
            )
            .await
        }
    }

    async fn mount_asr(server: &wiremock::MockServer, response: wiremock::ResponseTemplate) {
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/audio/transcriptions"))
            .respond_with(response)
            .mount(server)
            .await;
    }

    async fn mount_llm(server: &wiremock::MockServer, response: wiremock::ResponseTemplate) {
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/chat/completions"))
            .respond_with(response)
            .mount(server)
            .await;
    }

    fn transcript_response(text: &str) -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(200).set_body_json(json!({ "text": text }))
    }

    fn one_todo_response() -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"content":
                r#"{"items":[{"kind":"todo","description":"Email the reviewers","tags":[]}]}"#
            }}]
        }))
    }

    #[tokio::test]
    async fn signal_during_transcription_moves_the_recording_into_failed_and_ends_promptly() {
        let _reset = SimulatedSignalReset;
        let asr = wiremock::MockServer::start().await;
        let llm = wiremock::MockServer::start().await;
        mount_asr(
            &asr,
            transcript_response("never arrives").set_delay(Duration::from_secs(30)),
        )
        .await;
        let harness = RecordingHarness::new(&asr, &llm);

        simulate_termination_signal();
        let started = Instant::now();
        let failure = harness.run(&["taskvoice", "--plain"]).await.unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "must not wait for ASR"
        );

        let failed = list_failed_captures(harness.state());
        assert_eq!(failed.len(), 1);
        assert!(matches!(failed[0], FailedCapture::AudioWav(_)));
        let meta = read_failed_meta(failed[0].path()).unwrap();
        assert_eq!(meta.stage, INTERRUPTED_STAGE);
        assert_eq!(meta.project.as_deref(), Some("paper"));
        assert_eq!(meta.instructions.as_deref(), Some("focus on deadlines"));
        assert!(harness.in_flight_dirs().is_empty());
        assert_eq!(failure.saved_capture.as_deref(), Some(failed[0].path()));
        let msg = format!("{:#}", failure.err);
        assert!(msg.contains("stopped by"), "{msg}");
        assert!(
            msg.contains(&failed[0].path().display().to_string()),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn signal_after_transcription_moves_the_transcript_not_the_recording_into_failed() {
        let _reset = SimulatedSignalReset;
        let asr = wiremock::MockServer::start().await;
        let llm = wiremock::MockServer::start().await;
        mount_asr(&asr, transcript_response("email the reviewers")).await;
        mount_llm(&llm, one_todo_response().set_delay(Duration::from_secs(30))).await;
        let harness = RecordingHarness::new(&asr, &llm);

        // The signal arrives once the transcript is safe on disk, while structuring runs.
        let processing = in_flight::processing_dir(harness.state());
        tokio::spawn(async move {
            loop {
                let transcribed = fs::read_dir(&processing).is_ok_and(|rd| {
                    rd.filter_map(Result::ok)
                        .any(|e| e.path().join("transcript.txt").exists())
                });
                if transcribed {
                    simulate_termination_signal();
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        let started = Instant::now();
        let failure = harness.run(&["taskvoice", "--plain"]).await.unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "must not wait for the LLM"
        );

        let failed = list_failed_captures(harness.state());
        assert_eq!(failed.len(), 1, "only the furthest-along artefact is kept");
        assert!(matches!(failed[0], FailedCapture::Transcript(_)));
        assert_eq!(
            fs::read_to_string(failed[0].path()).unwrap(),
            "email the reviewers"
        );
        assert_eq!(
            read_failed_meta(failed[0].path()).unwrap().stage,
            INTERRUPTED_STAGE
        );
        assert!(harness.in_flight_dirs().is_empty());
        assert!(format!("{:#}", failure.err).contains("stopped by"));
    }

    #[tokio::test]
    async fn asr_failure_moves_the_recording_into_failed() {
        let asr = wiremock::MockServer::start().await;
        let llm = wiremock::MockServer::start().await;
        mount_asr(&asr, wiremock::ResponseTemplate::new(400)).await;
        let harness = RecordingHarness::new(&asr, &llm);

        let failure = harness.run(&["taskvoice", "--plain"]).await.unwrap_err();
        let failed = list_failed_captures(harness.state());
        assert_eq!(failed.len(), 1);
        assert!(matches!(failed[0], FailedCapture::AudioWav(_)));
        assert_eq!(read_failed_meta(failed[0].path()).unwrap().stage, "asr");
        assert!(harness.in_flight_dirs().is_empty());
        let msg = format!("{:#}", failure.err);
        assert!(msg.contains("audio preserved at"), "{msg}");
    }

    #[test]
    fn doctor_shows_config_warnings_in_its_row_instead_of_printing_them_again() {
        let dest = |args: &[&str]| config_warning_destination(&Cli::try_parse_from(args).unwrap());
        assert_eq!(
            dest(&["taskvoice", "doctor"]),
            ConfigWarningDestination::NotPrinted
        );
        assert_eq!(
            dest(&["taskvoice", "today"]),
            ConfigWarningDestination::Stderr
        );
        assert_eq!(
            dest(&["taskvoice", "--json", "today"]),
            ConfigWarningDestination::NotPrinted
        );
    }

    #[test]
    fn the_hotkey_worker_writes_config_warnings_to_its_log() {
        let tmp = tempfile::TempDir::new().unwrap();
        let warnings = vec!["table `[llmm]` in config.toml is not a taskvoice setting".to_string()];
        let worker =
            Cli::try_parse_from(["taskvoice", "_capture-worker", "--cwd", "/tmp"]).unwrap();
        report_config_warnings(
            &warnings,
            &worker,
            tmp.path(),
            UiContext::plain_for_tests(80),
        );
        let log = fs::read_to_string(worker_log::worker_log_path(tmp.path())).unwrap();
        assert!(log.contains("INFO config warning: table `[llmm]`"), "{log}");

        // Other commands do not write the worker log (they print to stderr, or stay silent).
        let quiet = tempfile::TempDir::new().unwrap();
        let hook = Cli::try_parse_from(["taskvoice", "status", "--oneline"]).unwrap();
        report_config_warnings(
            &warnings,
            &hook,
            quiet.path(),
            UiContext::plain_for_tests(80),
        );
        assert!(!worker_log::worker_log_path(quiet.path()).exists());
    }

    #[test]
    fn a_capture_that_could_not_be_confirmed_is_refused_before_it_starts() {
        let ui_for = |can_prompt: bool| UiContext {
            can_prompt,
            ..UiContext::plain_for_tests(80)
        };
        let check = |args: &[&str], can_prompt: bool| {
            let cli = Cli::try_parse_from(args).unwrap();
            require_confirmation_possible(&cli, ui_for(can_prompt), "structure the text")
        };

        let err = check(&["taskvoice", "text", "x", "--json"], true).unwrap_err();
        assert!(err.0.contains("`--json`"), "{}", err.0);
        assert!(err.0.contains("pass --yes"), "{}", err.0);
        let err = check(&["taskvoice", "text", "x", "--plain"], false).unwrap_err();
        assert!(err.0.contains("no terminal"), "{}", err.0);

        assert!(check(&["taskvoice", "text", "x"], true).is_ok());
        assert!(check(&["taskvoice", "text", "x", "--plain"], true).is_ok());
        assert!(check(&["taskvoice", "text", "x", "--json", "--yes"], true).is_ok());
        assert!(check(&["taskvoice", "text", "x", "--yes"], false).is_ok());
    }

    #[tokio::test]
    async fn review_refused_without_confirmation_moves_the_transcript_into_failed() {
        let asr = wiremock::MockServer::start().await;
        let llm = wiremock::MockServer::start().await;
        mount_asr(&asr, transcript_response("email the reviewers")).await;
        mount_llm(&llm, one_todo_response()).await;
        let harness = RecordingHarness::new(&asr, &llm);

        // Non-interactive without `--yes`: Review refuses to commit, and the capture must survive.
        let failure = harness.run(&["taskvoice", "--plain"]).await.unwrap_err();
        assert!(format!("{:#}", failure.err).contains("pass --yes"));
        let failed = list_failed_captures(harness.state());
        assert_eq!(failed.len(), 1);
        assert!(matches!(failed[0], FailedCapture::Transcript(_)));
        assert_eq!(read_failed_meta(failed[0].path()).unwrap().stage, "review");
        assert!(harness.in_flight_dirs().is_empty());
    }

    #[tokio::test]
    async fn failed_commit_keeps_one_copy_of_the_capture_for_retry() {
        let asr = wiremock::MockServer::start().await;
        let llm = wiremock::MockServer::start().await;
        mount_asr(&asr, transcript_response("email the reviewers")).await;
        mount_llm(&llm, one_todo_response()).await;
        let harness = RecordingHarness::new(&asr, &llm);

        // `task` cannot run: nothing is committed and the transcript is saved for `retry`; the
        // in-flight copy is then redundant and deleted.
        let failure = harness
            .run(&["taskvoice", "--plain", "--yes", "--json"])
            .await
            .unwrap_err();
        let failed = list_failed_captures(harness.state());
        assert_eq!(failed.len(), 1);
        assert!(matches!(failed[0], FailedCapture::Transcript(_)));
        assert_eq!(read_failed_meta(failed[0].path()).unwrap().stage, "commit");
        assert_eq!(failure.saved_capture.as_deref(), Some(failed[0].path()));
        assert!(harness.in_flight_dirs().is_empty());
    }

    #[tokio::test]
    async fn committed_capture_leaves_nothing_behind() {
        if !crate::taskwarrior::task_available_for_tests("committed_capture_leaves_nothing_behind")
        {
            return;
        }
        let asr = wiremock::MockServer::start().await;
        let llm = wiremock::MockServer::start().await;
        mount_asr(&asr, transcript_response("email the reviewers")).await;
        mount_llm(&llm, one_todo_response()).await;
        let mut harness = RecordingHarness::new(&asr, &llm);
        let taskrc = harness.state().join("taskrc");
        let data = harness.state().join("taskdata");
        fs::create_dir_all(&data).unwrap();
        fs::write(&taskrc, format!("data.location={}\n", data.display())).unwrap();
        harness.tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);

        let outcome = harness
            .run(&["taskvoice", "--plain", "--yes", "--json"])
            .await
            .unwrap_or_else(|f| panic!("{:#}", f.err));
        assert_eq!(outcome, RecordingOutcome::Committed);
        assert!(harness.in_flight_dirs().is_empty());
        assert!(list_failed_captures(harness.state()).is_empty());
    }

    #[test]
    fn silence_thresholds_and_the_nothing_heard_message_name_the_device() {
        assert!(heard_nothing(Duration::from_millis(249), 0.5));
        assert!(heard_nothing(Duration::from_secs(3), 0.001));
        assert!(!heard_nothing(Duration::from_millis(250), 0.0015));

        let macos = nothing_heard_message_for("MacBook Pro Microphone", true);
        assert!(
            macos.starts_with("Nothing heard from \"MacBook Pro Microphone\""),
            "{macos}"
        );
        assert!(macos.contains("0.25s"), "{macos}");
        assert!(macos.contains("nothing was saved"), "{macos}");
        assert!(
            macos.contains("System Settings → Privacy & Security → Microphone"),
            "{macos}"
        );
        let other = nothing_heard_message_for("USB Audio", false);
        assert!(other.contains("\"USB Audio\""), "{other}");
        assert!(!other.contains("System Settings"), "{other}");
        // Short enough for a desktop notification body.
        assert!(macos.chars().count() < 240, "{}", macos.chars().count());
    }

    #[tokio::test]
    async fn workspace_prefetch_reports_a_taskwarrior_it_cannot_read() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg = Config::default();
        let ctx = resolve_context(&cfg, tmp.path(), tmp.path(), Some("paper"), false, false);
        let mut tw = TaskwarriorClient::default();
        tw.task_bin = tmp.path().join("no-such-task");

        let prefetched = spawn_workspace_prefetch(tw, ctx, cfg.behavior.default_due_time.clone())
            .await
            .unwrap();
        assert!(prefetched.snapshot.open_tasks.is_empty());
        let warning = prefetched.warning.expect("the failure is kept");
        assert!(
            warning.starts_with(
                "could not read your Taskwarrior open tasks, findings, projects, tags"
            ),
            "{warning}"
        );
        assert!(warning.contains("not found"), "{warning}");
    }

    #[test]
    fn a_lost_microphone_ends_the_recording_and_keeps_what_was_captured() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg = Config::default();
        let ctx = resolve_context(&cfg, tmp.path(), tmp.path(), Some("paper"), false, false);
        let ui = UiContext::plain_for_tests(80);
        let mut renderer = InlineRenderer::new(ui);
        let capture = AudioCapture::without_device_for_tests(vec![0.2; 16_000], 16_000);
        capture.report_stream_error_for_tests(cpal::StreamError::DeviceNotAvailable);
        let (_level_tx, mut level_rx) = tokio::sync::mpsc::unbounded_channel();

        let t0 = Instant::now();
        let out = capture_microphone_loop(&mut renderer, capture, &mut level_rx, &ctx, ui).unwrap();
        assert!(t0.elapsed() < Duration::from_secs(2));
        let CaptureStageOutput::RawMic {
            raw,
            stopped_by_signal,
        } = out
        else {
            panic!("a lost microphone must not cancel the capture");
        };
        assert!(!stopped_by_signal);
        assert!(raw.microphone_lost);
        assert_eq!(raw.mono_samples.len(), 16_000);

        let warning = mic_warning(
            raw.stream_error.as_deref(),
            raw.microphone_lost,
            Duration::from_secs(1),
        )
        .unwrap();
        assert!(
            warning.contains("stopped early") && warning.contains("1.0s recorded"),
            "{warning}"
        );
        assert_eq!(
            mic_warning(
                Some("Buffer underrun/overrun occurred."),
                false,
                Duration::ZERO
            )
            .unwrap(),
            "mic warning: Buffer underrun/overrun occurred."
        );
        assert_eq!(mic_warning(None, false, Duration::ZERO), None);

        // Voice `ask` on a terminal shows the reason from the encoded recording.
        let encoded = raw.into_wav_result().unwrap();
        assert!(encoded.microphone_lost);
        let note = microphone_lost_note(&encoded).unwrap();
        assert!(
            note.contains("the microphone stopped working") && note.contains("1.0s recorded"),
            "{note}"
        );
        let healthy = AudioCaptureResult {
            microphone_lost: false,
            ..encoded
        };
        assert_eq!(microphone_lost_note(&healthy), None);
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn repeat(code: KeyCode) -> KeyEvent {
        KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Repeat)
    }

    fn ctrl_c() -> KeyEvent {
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
    }

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn a_long_recording_asks_for_a_second_cancel_key_before_it_is_discarded() {
        let long = RECORDING_DISCARD_CONFIRM_AFTER + Duration::from_secs(1);
        for cancel in [KeyCode::Esc, KeyCode::Char('q')] {
            // First press arms, second press (either cancel key) discards.
            assert_eq!(
                recording_discard_key(&press(cancel), false, long, None),
                DiscardKey::AskAgain
            );
            assert_eq!(
                recording_discard_key(&press(KeyCode::Esc), true, long, None),
                DiscardKey::Discard
            );
            assert_eq!(
                recording_discard_key(&press(KeyCode::Char('q')), true, long, None),
                DiscardKey::Discard
            );
        }
        // Any other key dismisses the notice; Enter still sends the recording.
        assert_eq!(
            recording_discard_key(&press(KeyCode::Char(' ')), true, long, None),
            DiscardKey::Dismiss
        );
        assert_eq!(
            recording_discard_key(&press(KeyCode::Char('x')), true, long, None),
            DiscardKey::Dismiss
        );
        assert_eq!(
            recording_discard_key(&press(KeyCode::Enter), true, long, None),
            DiscardKey::Other
        );
        // Without the notice, other keys are the view's own.
        assert_eq!(
            recording_discard_key(&press(KeyCode::Char(' ')), false, long, None),
            DiscardKey::Other
        );
        // Holding Esc down cannot confirm: its auto-repeat neither arms nor discards.
        assert_eq!(
            recording_discard_key(&repeat(KeyCode::Esc), true, long, None),
            DiscardKey::Other
        );
        assert_eq!(
            recording_discard_key(&repeat(KeyCode::Esc), false, long, None),
            DiscardKey::Other
        );
    }

    #[test]
    fn a_short_recording_is_discarded_at_once_and_ctrl_c_always_is() {
        let short = RECORDING_DISCARD_CONFIRM_AFTER;
        assert_eq!(
            recording_discard_key(&press(KeyCode::Esc), false, Duration::from_secs(1), None),
            DiscardKey::Discard
        );
        assert_eq!(
            recording_discard_key(&press(KeyCode::Char('q')), false, short, None),
            DiscardKey::Discard
        );
        let long = RECORDING_DISCARD_CONFIRM_AFTER * 10;
        assert_eq!(
            recording_discard_key(&ctrl_c(), false, long, None),
            DiscardKey::Discard
        );
        assert_eq!(
            recording_discard_key(&ctrl_c(), true, long, None),
            DiscardKey::Discard
        );
    }

    /// Feed Esc or q presses at `times` (from the first) through `decide`, as a key loop does,
    /// starting with the notice hidden; returns each decision.
    fn press_cancel_key_at(
        times: &[Duration],
        mut decide: impl FnMut(bool, Option<Duration>) -> DiscardKey,
    ) -> Vec<DiscardKey> {
        let start = Instant::now();
        let mut last = LastCancelKey::default();
        let mut notice = false;
        let mut steps = Vec::new();
        for &at in times {
            let since = last.since_previous(true, start + at);
            let step = decide(notice, since);
            notice = matches!(step, DiscardKey::AskAgain);
            steps.push(step);
        }
        steps
    }

    fn held_key_bursts() -> Vec<Vec<Duration>> {
        HELD_KEY_TIMINGS
            .iter()
            .map(|&(initial, interval)| {
                held_key_press_times(
                    Duration::from_millis(initial),
                    Duration::from_millis(interval),
                    Duration::from_secs(5),
                )
            })
            .collect()
    }

    #[test]
    fn holding_esc_or_q_never_discards_a_long_recording_or_a_reviewed_capture() {
        let long = RECORDING_DISCARD_CONFIRM_AFTER * 4;
        for code in [KeyCode::Esc, KeyCode::Char('q')] {
            for burst in held_key_bursts() {
                let recording = press_cancel_key_at(&burst, |notice, since| {
                    recording_discard_key(&press(code), notice, long, since)
                });
                assert!(
                    recording.iter().all(|s| *s == DiscardKey::AskAgain),
                    "{code:?} {recording:?}"
                );
                let review = press_cancel_key_at(&burst, |notice, since| {
                    match review_key(&press(code), 2, true, notice, since) {
                        ReviewKey::AskDiscard => DiscardKey::AskAgain,
                        ReviewKey::Discard => DiscardKey::Discard,
                        other => panic!("{other:?}"),
                    }
                });
                assert!(
                    review.iter().all(|s| *s == DiscardKey::AskAgain),
                    "{code:?} {review:?}"
                );

                // Released, and pressed again after a pause: that press discards.
                let mut then = burst.clone();
                then.push(*burst.last().unwrap() + HELD_KEY_GAP + Duration::from_millis(200));
                let steps = press_cancel_key_at(&then, |notice, since| {
                    recording_discard_key(&press(code), notice, long, since)
                });
                assert_eq!(steps.last(), Some(&DiscardKey::Discard));
            }
        }
    }

    #[test]
    fn a_second_cancel_press_discards_only_after_the_held_key_gap() {
        let long = RECORDING_DISCARD_CONFIRM_AFTER * 4;
        let recording = |times: &[Duration]| {
            press_cancel_key_at(times, |notice, since| {
                recording_discard_key(&press(KeyCode::Esc), notice, long, since)
            })
        };
        let review = |times: &[Duration]| {
            press_cancel_key_at(times, |notice, since| {
                match review_key(&press(KeyCode::Char('q')), 3, false, notice, since) {
                    ReviewKey::AskDiscard => DiscardKey::AskAgain,
                    ReviewKey::Discard => DiscardKey::Discard,
                    other => panic!("{other:?}"),
                }
            })
        };
        let ms = Duration::from_millis;
        let after_gap = HELD_KEY_GAP + ms(100);
        for decide in [
            &recording as &dyn Fn(&[Duration]) -> Vec<DiscardKey>,
            &review,
        ] {
            // A separate press after the gap discards.
            assert_eq!(
                decide(&[Duration::ZERO, after_gap]),
                [DiscardKey::AskAgain, DiscardKey::Discard]
            );
            // A quick second tap inside the gap keeps the notice, and restarts the gap: a third
            // press one gap after the first but not after the second still does not discard.
            assert_eq!(
                decide(&[Duration::ZERO, ms(200), after_gap]),
                [
                    DiscardKey::AskAgain,
                    DiscardKey::AskAgain,
                    DiscardKey::AskAgain
                ]
            );
            assert_eq!(
                decide(&[Duration::ZERO, ms(200), ms(200) + after_gap]),
                [
                    DiscardKey::AskAgain,
                    DiscardKey::AskAgain,
                    DiscardKey::Discard
                ]
            );
        }
        // Short recordings and Ctrl-C are unaffected by the gap.
        assert_eq!(
            recording_discard_key(
                &press(KeyCode::Esc),
                false,
                RECORDING_DISCARD_CONFIRM_AFTER,
                Some(ms(10))
            ),
            DiscardKey::Discard
        );
        assert_eq!(
            recording_discard_key(&ctrl_c(), true, long, Some(ms(10))),
            DiscardKey::Discard
        );
        assert_eq!(
            review_key(&ctrl_c(), 2, true, true, Some(ms(10))),
            ReviewKey::Discard
        );
        // Other keys still dismiss the notice whatever the timing.
        assert_eq!(
            recording_discard_key(&press(KeyCode::Char(' ')), true, long, Some(ms(10))),
            DiscardKey::Dismiss
        );
        assert_eq!(
            review_key(&press(KeyCode::Enter), 2, true, true, Some(ms(10))),
            ReviewKey::DismissDiscard
        );
    }

    #[test]
    fn processing_a_long_recording_asks_for_a_second_separate_esc() {
        let long = ProcessingInput::Microphone(RECORDING_DISCARD_CONFIRM_AFTER + ms(1));
        let after_gap = Some(HELD_KEY_GAP + ms(100));
        // The first Esc only shows the notice; a separate second one discards.
        assert_eq!(
            processing_discard_key(&press(KeyCode::Esc), false, long, None),
            DiscardKey::AskAgain
        );
        assert_eq!(
            processing_discard_key(&press(KeyCode::Esc), true, long, after_gap),
            DiscardKey::Discard
        );
        // Any other key dismisses the notice, q and Enter included.
        for other in [KeyCode::Char('x'), KeyCode::Char('q'), KeyCode::Enter] {
            assert_eq!(
                processing_discard_key(&press(other), true, long, after_gap),
                DiscardKey::Dismiss,
                "{other:?}"
            );
            assert_eq!(
                processing_discard_key(&press(other), false, long, None),
                DiscardKey::Other,
                "{other:?}"
            );
        }
        // Ctrl-C discards at once, notice or not.
        assert_eq!(
            processing_discard_key(&ctrl_c(), false, long, None),
            DiscardKey::Discard
        );
        assert_eq!(
            processing_discard_key(&ctrl_c(), true, long, Some(ms(10))),
            DiscardKey::Discard
        );
    }

    #[test]
    fn holding_or_double_tapping_esc_never_discards_a_long_recording_being_processed() {
        let long = ProcessingInput::Microphone(RECORDING_DISCARD_CONFIRM_AFTER * 4);
        let decide = |times: &[Duration]| {
            press_cancel_key_at(times, |notice, since| {
                processing_discard_key(&press(KeyCode::Esc), notice, long, since)
            })
        };
        for burst in held_key_bursts() {
            let steps = decide(&burst);
            assert!(
                steps.iter().all(|s| *s == DiscardKey::AskAgain),
                "{steps:?}"
            );
            // Released, and pressed again after a pause: that press discards.
            let mut then = burst.clone();
            then.push(*burst.last().unwrap() + HELD_KEY_GAP + ms(200));
            assert_eq!(decide(&then).last(), Some(&DiscardKey::Discard));
        }
        // A quick double tap inside the gap keeps asking.
        assert_eq!(
            decide(&[Duration::ZERO, ms(150)]),
            [DiscardKey::AskAgain, DiscardKey::AskAgain]
        );
        // Auto-repeats reported as such neither show nor confirm the notice.
        assert_eq!(
            processing_discard_key(&repeat(KeyCode::Esc), true, long, None),
            DiscardKey::Other
        );
    }

    #[test]
    fn processing_a_short_recording_a_file_or_text_cancels_on_one_esc() {
        for input in [
            ProcessingInput::Microphone(RECORDING_DISCARD_CONFIRM_AFTER),
            ProcessingInput::Microphone(ms(800)),
            ProcessingInput::File,
            ProcessingInput::Text,
            ProcessingInput::Question,
        ] {
            for esc in [press(KeyCode::Esc), repeat(KeyCode::Esc)] {
                assert_eq!(
                    processing_discard_key(&esc, false, input, None),
                    DiscardKey::Discard,
                    "{input:?} {esc:?}"
                );
                // Even right after a previous Esc.
                assert_eq!(
                    processing_discard_key(&esc, false, input, Some(ms(10))),
                    DiscardKey::Discard,
                    "{input:?} {esc:?}"
                );
            }
            assert_eq!(
                processing_discard_key(&ctrl_c(), false, input, None),
                DiscardKey::Discard,
                "{input:?}"
            );
            // q is not a cancel key while processing.
            assert_eq!(
                processing_discard_key(&press(KeyCode::Char('q')), false, input, None),
                DiscardKey::Other,
                "{input:?}"
            );
        }
    }

    #[test]
    fn the_processing_notice_carries_its_state_between_key_events() {
        let start = Instant::now();
        let mut cancel = ProcessingCancel::new(ProcessingInput::Microphone(
            RECORDING_DISCARD_CONFIRM_AFTER * 2,
        ));
        let esc = press(KeyCode::Esc);
        assert_eq!(cancel.on_key(&esc, start), DiscardKey::AskAgain);
        assert!(cancel.notice_showing);
        assert_eq!(
            cancel.on_key(&press(KeyCode::Char('x')), start + ms(300)),
            DiscardKey::Dismiss
        );
        assert!(!cancel.notice_showing);
        // The next Esc asks again, even more than a gap after the first one.
        let again = start + HELD_KEY_GAP * 2;
        assert_eq!(cancel.on_key(&esc, again), DiscardKey::AskAgain);
        assert!(cancel.notice_showing);
        // Inside the gap it keeps asking; after it, it discards.
        assert_eq!(cancel.on_key(&esc, again + ms(500)), DiscardKey::AskAgain);
        assert_eq!(
            cancel.on_key(&esc, again + ms(500) + HELD_KEY_GAP + ms(1)),
            DiscardKey::Discard
        );

        let mut short = ProcessingCancel::new(ProcessingInput::File);
        assert_eq!(short.on_key(&esc, start), DiscardKey::Discard);
        assert!(!short.notice_showing);
    }

    #[test]
    fn review_asks_for_a_second_cancel_key_and_keeps_every_other_key() {
        // First Esc or q arms; a second one discards.
        assert_eq!(
            review_key(&press(KeyCode::Esc), 2, true, false, None),
            ReviewKey::AskDiscard
        );
        assert_eq!(
            review_key(&press(KeyCode::Char('q')), 2, true, false, None),
            ReviewKey::AskDiscard
        );
        assert_eq!(
            review_key(&press(KeyCode::Char('q')), 2, true, true, None),
            ReviewKey::Discard
        );
        assert_eq!(
            review_key(&press(KeyCode::Esc), 2, true, true, None),
            ReviewKey::Discard
        );
        // Any other key, Enter included, only dismisses the notice.
        for code in [KeyCode::Enter, KeyCode::Char('x'), KeyCode::Down] {
            assert_eq!(
                review_key(&press(code), 2, true, true, None),
                ReviewKey::DismissDiscard
            );
        }
        // Ctrl-C discards at once, notice or not.
        assert_eq!(
            review_key(&ctrl_c(), 2, true, false, None),
            ReviewKey::Discard
        );
        assert_eq!(
            review_key(&ctrl_c(), 2, true, true, None),
            ReviewKey::Discard
        );
        // A held Esc does not confirm.
        assert_eq!(
            review_key(&repeat(KeyCode::Esc), 2, true, true, None),
            ReviewKey::Nothing
        );

        // The other keys keep their meaning.
        let cases = [
            (press(KeyCode::Enter), ReviewKey::Commit),
            (press(KeyCode::Up), ReviewKey::SelectPrevious),
            (press(KeyCode::Char('k')), ReviewKey::SelectPrevious),
            (repeat(KeyCode::Down), ReviewKey::SelectNext),
            (press(KeyCode::Char('j')), ReviewKey::SelectNext),
            (press(KeyCode::Char('x')), ReviewKey::ToggleSkip),
            (press(KeyCode::Char(' ')), ReviewKey::ToggleSkip),
            (press(KeyCode::Char('t')), ReviewKey::ToggleType),
            (press(KeyCode::Char('g')), ReviewKey::ToggleGlobal),
            (press(KeyCode::Char('P')), ReviewKey::CyclePriority),
            (press(KeyCode::Char('d')), ReviewKey::ToggleCommands),
            (press(KeyCode::Char('e')), ReviewKey::Edit),
            (press(KeyCode::Char('r')), ReviewKey::ReRecord),
            (repeat(KeyCode::Enter), ReviewKey::Nothing),
            (press(KeyCode::Char('z')), ReviewKey::Nothing),
        ];
        for (key, expected) in cases {
            assert_eq!(review_key(&key, 2, true, false, None), expected, "{key:?}");
        }
        // Selection and skipping need several items; re-recording needs a recording.
        assert_eq!(
            review_key(&press(KeyCode::Down), 1, true, false, None),
            ReviewKey::Nothing
        );
        assert_eq!(
            review_key(&press(KeyCode::Char('x')), 1, true, false, None),
            ReviewKey::Nothing
        );
        assert_eq!(
            review_key(&press(KeyCode::Char('r')), 2, false, false, None),
            ReviewKey::Nothing
        );
    }

    #[test]
    fn kept_editor_drafts_older_than_a_week_are_removed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let week_and_a_day_ago =
            std::time::SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
        let write = |name: &str, aged: bool| {
            let path = tmp.path().join(name);
            fs::write(&path, "transcript = \"secret\"").unwrap();
            if aged {
                fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(week_and_a_day_ago)
                    .unwrap();
            }
            path
        };
        let stale = write("edit-stale.toml", true);
        let recent = write("edit-recent.toml", false);
        let unrelated = write("other-stale.toml", true);

        remove_stale_editor_drafts(tmp.path(), KEPT_EDITOR_DRAFT_MAX_AGE);
        assert!(!stale.exists());
        assert!(recent.exists());
        assert!(unrelated.exists(), "only editor drafts are removed");
        // A missing directory is not an error.
        remove_stale_editor_drafts(&tmp.path().join("missing"), KEPT_EDITOR_DRAFT_MAX_AGE);
    }

    #[test]
    fn unreadable_editor_draft_is_an_error_not_an_empty_edit() {
        let tmp = tempfile::TempDir::new().unwrap();
        let missing = tmp.path().join("edit-gone.toml");
        let err = read_edited_draft(&missing).unwrap_err();
        assert!(
            err.to_string().contains("could not read the edited draft"),
            "{err}"
        );

        let draft = tmp.path().join("edit-ok.toml");
        fs::write(&draft, "[[items]]\n").unwrap();
        assert_eq!(read_edited_draft(&draft).unwrap(), "[[items]]\n");
    }

    #[test]
    fn safety_copy_note_reports_a_failed_save() {
        let saved: io::Result<PathBuf> = Ok(PathBuf::from("/state/failed/a.wav"));
        assert_eq!(
            safety_copy_note("audio", &saved, " (recover with `taskvoice retry`)"),
            "audio preserved at /state/failed/a.wav (recover with `taskvoice retry`)"
        );
        let failed: io::Result<PathBuf> = Err(io::Error::other("disk full"));
        assert_eq!(
            safety_copy_note("audio", &failed, " (recover with `taskvoice retry`)"),
            "audio could NOT be saved: disk full"
        );
    }

    #[test]
    fn capture_origin_keeps_only_this_captures_instructions() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg = Config::default();
        let mut ctx = resolve_context(&cfg, tmp.path(), tmp.path(), Some("paper"), false, false);
        ctx.instructions = Some("merged config and repo instructions".into());
        let origin = capture_origin(&ctx, tmp.path(), Some("  focus on deadlines  "));
        assert_eq!(origin.instructions.as_deref(), Some("focus on deadlines"));
        assert_eq!(origin.project.as_deref(), Some("paper"));
        assert_eq!(
            capture_origin(&ctx, tmp.path(), Some("  ")).instructions,
            None
        );
    }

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
    fn related_hints_compare_against_the_newest_findings_not_the_oldest() {
        // `task export` lists findings in the order they were added: oldest first.
        let findings: Vec<TwTask> = (0..60)
            .map(|day| {
                serde_json::from_value(serde_json::json!({
                    "uuid": format!("00000000-0000-4000-8000-{day:012}"),
                    "description": format!("finding number {day} about tokenizer drift"),
                    "status": "completed",
                    "tags": ["finding"],
                    "entry": format!("202601{:02}T080000Z", day / 2 + 1),
                    "end": format!("202601{:02}T{:02}0000Z", day / 2 + 1, 10 + day % 2),
                }))
                .unwrap()
            })
            .collect();
        let candidates = related_hint_candidates(&[], &findings);
        assert_eq!(candidates.len(), RELATED_HINT_FINDINGS);
        let has = |n: usize| candidates.iter().any(|t| t.uuid == findings[n].uuid);
        assert!(has(59), "the most recent finding must be compared");
        assert!(has(10));
        assert!(!has(9) && !has(0), "the oldest findings are left out");

        let item = |description: &str| StructuredItem {
            kind: ItemKind::Finding,
            description: description.into(),
            target: None,
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
        };
        let hints = compute_related_hints(
            &[
                item("finding number 59 about tokenizer drift"),
                item("finding number 0 about tokenizer drift"),
            ],
            &[],
            &findings,
        );
        assert!(
            hints[0].as_deref().is_some_and(|h| h.contains("number 59")),
            "{hints:?}"
        );
        assert!(
            hints[1].as_deref().is_none_or(|h| !h.contains("number 0 ")),
            "{hints:?}"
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
