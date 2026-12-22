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
//! - Interactive capture (`record`, `text`, `ask`, `retry`): application workflows. Interactive UI goes to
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
//! - `history.jsonl` / `history.lock`: the undo journal ([`history`]).
//! - `failed/`: captures waiting for `taskvoice retry`, with `.meta.json` sidecars (recovery store).
//! - `processing/`: captures still in flight, each locked by its owning process ([`in_flight`]).
//! - `capture.pid`, `capture.lock`, `toggle.lock`: hotkey worker
//!   coordination ([`toggle`]).
//! - `retry.lock`: serialized access to the recovery queue.
//! - `worker.log`: the hotkey worker's event log ([`worker_log`]).
//! - `meeting_sessions/`, and `meetings/` when no other notes directory is configured: meeting
//!   records and Markdown notes ([`meeting`]).
//! - `perf.jsonl` / `perf.lock`: timing records ([`perf`]).
//! - `last_repo`: the last repository a capture ran in ([`context`]).
//! - `status_cooldown/`: per-project stamps for `status --cooldown` ([`commands`]).
//! - `tmp/`: `$EDITOR` drafts from Review, deleted after use, or after a week when kept because
//!   they did not parse (application editor).

pub mod asr;
pub mod audio;
pub mod capture_commit;
pub mod cli;
pub mod commands;
pub mod config;
pub mod context;
pub mod doctor;
pub mod domain;
mod generate;
pub mod history;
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
mod planning;
mod prompt;
mod recovery;
pub(crate) use prompt::{poll_prompt_line, read_prompt_line};
pub mod qa;
mod settings;
mod state;
pub mod taskwarrior;
mod text;
pub mod toggle;
pub mod ui;
pub mod worker_log;

mod application;

/// Hermetic Git for unit tests; the same file serves the integration-test harness.
#[cfg(test)]
#[path = "../tests/support/git.rs"]
pub(crate) mod test_git;

pub(crate) use application::capture::{
    MIN_SPEECH_DURATION_MS, MIN_SPEECH_PEAK_RMS, NOTHING_HEARD_TITLE, heard_nothing, mic_warning,
    nothing_heard_message,
};
pub use application::editor::{
    EditedReviewDraft, parse_edited_document, parse_edited_items, split_editor_command,
};
pub(crate) use application::input::{
    DiscardKey, LastCancelKey, answer_discard_question, drain_pending_key_events, poll_cancel_key,
};
#[cfg(test)]
pub(crate) use application::input::{HELD_KEY_GAP, HELD_KEY_TIMINGS, held_key_press_times};
pub use application::review::compute_related_hints;
pub(crate) use application::review::{ReviewDecision, ReviewRequest, review_items_interactive};
pub(crate) use application::workspace::spawn_workspace_prefetch_at;
use application::{CaptureOutput, CaptureRequest};
pub(crate) use application::{capture_clock, capture_origin, remove_in_flight};

use crate::cli::{Cli, Command};
use crate::config::{Config, state_dir};
use crate::context::resolve_context;
use crate::doctor::DoctorOptions;
use crate::mcp::{McpOptions, McpServer};
use crate::taskwarrior::TaskwarriorClient;
use crate::ui::{UiContext, sanitize_display_text, style};
use anyhow::bail;
use application::capture::{run_text_flow, run_voice_flow};
use application::commit::CaptureSource;
use application::questions::run_ask_flow;
use application::retry::run_retry_flow;
use std::env;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Instant;

/// The termination signal received while a watched command ran: 0 for none, else one of the
/// codes below. See [`install_termination_watcher`].
static TERMINATION_SIGNAL: AtomicU8 = AtomicU8::new(0);
const RECEIVED_SIGTERM: u8 = 1;
const RECEIVED_SIGHUP: u8 = 2;
const RECEIVED_SIGINT: u8 = 3;

/// Set once a command has already completed its primary effect and delivered its result, so a
/// late signal (such as closing a Kitty overlay window while reading the receipt) does not turn
/// success into an error.
static WORK_COMPLETED: AtomicBool = AtomicBool::new(false);

pub(crate) fn mark_work_completed() {
    WORK_COMPLETED.store(true, Ordering::Relaxed);
}

fn work_completed() -> bool {
    WORK_COMPLETED.load(Ordering::Relaxed)
}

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
    WORK_COMPLETED.store(false, Ordering::Relaxed);
    // Handle `taskvoice init` BEFORE strict `Config::load` so a broken/missing `--config`
    // never prevents the onboarding wizard from launching.
    if matches!(cli.command, Some(Command::Init)) {
        let ui = UiContext::detect(cli.plain, cli.json, false);
        let _signals = install_termination_watcher();
        return init::run_init(cli.config.as_deref(), ui.stdout_color);
    }
    // `taskvoice config` also runs before loading, so it can repair a file that does not load;
    // `taskvoice trust` does not depend on the config either.
    if let Some(Command::Config(args)) = &cli.command {
        let ui = UiContext::detect(cli.plain, cli.json, false);
        return settings::run_config_command(&args.action, &cli, ui);
    }
    if let Some(Command::Trust(args)) = &cli.command {
        let ui = UiContext::detect(cli.plain, cli.json, false);
        let _signals = install_termination_watcher();
        let result = settings::run_trust_command(args, &cli, ui);
        return match termination_signal() {
            Some(signal) if result.is_ok() => bail!("stopped by {signal}"),
            _ => result,
        };
    }
    // Generated from the CLI definition alone: no config, state or terminal needed (package
    // builds run these in a sandbox).
    match &cli.command {
        Some(Command::Completions(args)) => return generate::print_completions(args.shell),
        Some(Command::Man(args)) => return generate::run_man(args.dir.as_deref()),
        _ => {}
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
    settings::confirm_repository_text(&cfg, &cli, &cwd, &state, ui)?;
    if termination_requested() {
        return Err(stopped_by_signal_error());
    }

    let request = CaptureRequest {
        cfg: &cfg,
        state_dir: &state,
        cwd: &cwd,
        explicit_project: cli.project.as_deref(),
        explicit_instructions: cli.instructions.as_deref(),
        process_start,
        captured_at: None,
    };
    let output = CaptureOutput {
        cli: &cli,
        ui,
        notify_enabled,
    };

    let result = match &cli.command {
        None | Some(Command::Record(_)) => {
            require_confirmation_possible(&cli, ui, "record")?;
            let file = match &cli.command {
                Some(Command::Record(args)) => args.file.as_deref().or(cli.file.as_deref()),
                _ => cli.file.as_deref(),
            };
            run_voice_flow(request, output, file, CaptureSource::Voice)
                .await
                .map(|_| ())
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
            run_text_flow(request, output, args).await.map(|_| ())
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
                toggle::WorkerCapture {
                    instructions: cli.instructions.as_deref(),
                    allow_fallback: cli.allow_fallback,
                },
                cli.config.as_deref(),
                notify_enabled,
            )?;
            if cli.json {
                writeln!(
                    io::stdout().lock(),
                    "{}",
                    serde_json::to_string_pretty(&outcome)?
                )?;
            } else {
                writeln!(
                    io::stdout().lock(),
                    "taskvoice toggle: {} (pid {})",
                    outcome.action,
                    outcome.pid
                )?;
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
                toggle::WorkerCapture {
                    instructions: cli
                        .instructions
                        .as_deref()
                        .or(forwarded_instructions.as_deref()),
                    allow_fallback: cli.allow_fallback,
                },
                args.pid_file.as_deref(),
                notify_enabled,
            )
            .await
        }
        Some(Command::Ask(args)) => run_ask_flow(request, output, args).await.map(|_| ()),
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
        Some(Command::Retry(args)) => run_retry_flow(request, output, args).await,
        Some(Command::Context(args)) => {
            commands::run_context_flow(&cfg, &state, &cwd, args, &cli, ui)
        }
        Some(Command::Mcp(args)) => {
            let tw = TaskwarriorClient::default();
            let server = McpServer::new(cfg, state.clone(), cwd, cli.project.clone(), tw)
                .with_options(McpOptions {
                    read_only: args.read_only,
                    lock_project: args.lock_project.clone(),
                    client_project_dir: std::env::var_os("CLAUDE_PROJECT_DIR")
                        .filter(|dir| !dir.is_empty())
                        .map(PathBuf::from),
                })?;
            if let Some(rx) = sigterm_rx {
                server.run_stdio_with_shutdown(rx).await
            } else {
                server.run_stdio().await
            }
        }
        Some(
            Command::Init
            | Command::Config(_)
            | Command::Trust(_)
            | Command::Completions(_)
            | Command::Man(_),
        ) => {
            unreachable!("handled before Config::load")
        }
        Some(Command::Doctor(args)) => {
            // The repository's `.taskvoice.toml` warning and the notice about its unapproved
            // text join the config warnings in the configuration row (and are not printed on
            // their own).
            let ctx = resolve_context(&cfg, &cwd, &state, cli.project.as_deref(), false, false);
            let mut config_warnings = loaded.warnings.clone();
            let (skip_mic_env, skip_mic_warning) =
                doctor_skip_mic_env(env::var(DOCTOR_SKIP_MIC_ENV).ok().as_deref());
            config_warnings.extend(skip_mic_warning);
            let report = doctor::run_doctor_with_options(
                &cfg,
                ui,
                cli.json,
                DoctorOptions {
                    skip_mic: args.skip_mic || skip_mic_env,
                    skip_asr: args.skip_asr,
                    skip_llm: args.skip_llm,
                    taskwarrior: None,
                    config_source: loaded.source.clone(),
                    config_warnings,
                    repository_warnings: ctx.config_warning.into_iter().collect(),
                    unapproved_repository_text: context::take_withheld()
                        .iter()
                        .map(settings::withheld_notice)
                        .collect(),
                    env_overrides: doctor::taskvoice_env_overrides(env::vars_os()),
                    configured: loaded.configured,
                    integrations: install::detect_integrations(),
                    state_dir: state.clone(),
                },
            )
            .await?;
            if report.all_passed {
                Ok(())
            } else {
                let failed = report.failure_count();
                bail!("{failed} doctor check(s) failed")
            }
        }
        Some(Command::Install(args)) => {
            let output = install::run_install(args.target, args.apply)?;
            write!(io::stdout().lock(), "{output}")?;
            Ok(())
        }
    };

    // The caller prints the error next: not to a terminal that closed meanwhile.
    ui::tty::notice_hangup();
    if cli.sends_repository_text() {
        settings::report_withheld_repository_text(&cli, &state, ui);
    }

    // A command stopped by a signal did not finish what it was asked to do. `mcp` is the
    // exception (SIGTERM is normal shutdown), and commands that already completed their work and
    // delivered output are not turned into failures if a signal arrives during overlay pause.
    match termination_signal() {
        Some(signal)
            if result.is_ok()
                && !work_completed()
                && !matches!(cli.command, Some(Command::Mcp(_))) =>
        {
            bail!("stopped by {signal}")
        }
        _ => result,
    }
}

/// Skips the microphone check in `taskvoice doctor` like `--skip-mic`.
const DOCTOR_SKIP_MIC_ENV: &str = "TASKVOICE_DOCTOR_SKIP_MIC";

/// Whether `TASKVOICE_DOCTOR_SKIP_MIC` skips the microphone check, read like every other switch
/// (unset or blank is `false`), with a warning naming the variable (not the value) when it is
/// not a switch. Such a value still skips the check: whoever set the variable meant to keep the
/// microphone closed.
fn doctor_skip_mic_env(raw: Option<&str>) -> (bool, Option<String>) {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None => (false, None),
        Some(value) => match config::parse_switch(value) {
            Some(skip) => (skip, None),
            None => (
                true,
                Some(format!(
                    "{DOCTOR_SKIP_MIC_ENV} is not true/false, yes/no, on/off or 1/0; the microphone check is skipped because it is set"
                )),
            ),
        },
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
/// worker installs its own handlers. Direct writes also need a chance to persist the receipt.
fn installs_termination_watcher(command: Option<&Command>) -> bool {
    matches!(
        command,
        None | Some(
            Command::Record(_)
                | Command::Text(_)
                | Command::Retry(_)
                | Command::Meeting(_)
                | Command::Ask(_)
                | Command::Add(_)
                | Command::Note(_)
                | Command::Undo(_)
                | Command::Done(_)
                | Command::Today(_)
                | Command::Triage(_)
                | Command::Doctor(_)
                | Command::Mcp(_)
        )
    )
}

/// Catch SIGTERM, SIGHUP and SIGINT instead of dying: the flows poll [`termination_requested`]
/// and end through their normal exit path (terminal restored, in-flight writes finished and
/// recorded, unstarted captures preserved). The receiver fires on the first of them, for servers
/// that wait instead of polling. A terminal that closes without sending SIGHUP counts as one
/// ([`ui::tty`] watches for it).
fn install_termination_watcher() -> tokio::sync::watch::Receiver<bool> {
    let (tx, rx) = tokio::sync::watch::channel(false);
    TERMINATION_SIGNAL.store(0, Ordering::Relaxed);
    ui::tty::watch_for_hangup();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        for (kind, code) in [
            (SignalKind::terminate(), RECEIVED_SIGTERM),
            (SignalKind::hangup(), RECEIVED_SIGHUP),
            (SignalKind::interrupt(), RECEIVED_SIGINT),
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

/// The termination signal (`SIGTERM`, `SIGHUP`, or `SIGINT`) this process received, if any.
pub fn termination_signal() -> Option<&'static str> {
    let signal = match TERMINATION_SIGNAL.load(Ordering::Relaxed) {
        RECEIVED_SIGTERM => Some("SIGTERM"),
        RECEIVED_SIGHUP => Some("SIGHUP"),
        RECEIVED_SIGINT => Some("SIGINT"),
        _ => None,
    };
    match signal {
        // A signal often comes with a closed terminal (SIGHUP always does). Notice that before
        // the exit path writes to it.
        Some(_) => {
            ui::tty::notice_hangup();
            signal
        }
        // A closed terminal ends the command like the SIGHUP that usually comes with it, also
        // when it was not the controlling terminal (see `ui::tty`).
        None if ui::tty::terminal_hung_up() => Some("SIGHUP"),
        None => None,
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn the_doctor_microphone_switch_reads_like_every_other_switch() {
        for on in ["true", "1", "yes", "ON", " True "] {
            assert_eq!(doctor_skip_mic_env(Some(on)), (true, None), "{on}");
        }
        for off in ["false", "0", "no", "off"] {
            assert_eq!(doctor_skip_mic_env(Some(off)), (false, None), "{off}");
        }
        assert_eq!(doctor_skip_mic_env(None), (false, None));
        assert_eq!(doctor_skip_mic_env(Some("  ")), (false, None));
        let (skip, warning) = doctor_skip_mic_env(Some("maybe-secret"));
        let warning = warning.unwrap();
        assert!(skip, "a set variable never opens the microphone");
        assert!(
            warning.starts_with("TASKVOICE_DOCTOR_SKIP_MIC is not"),
            "{warning}"
        );
        assert!(!warning.contains("maybe-secret"), "{warning}");
    }

    #[test]
    fn worker_log_config_warnings_never_repeat_pasted_keys() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[asr]\napi_key_env = \"sk-pasted-secret\"\n[llm]\nbase_url = \"sk-pasted-secret\"\n",
        )
        .unwrap();
        let loaded = Config::load_with_env(Some(&path), |_| None).unwrap();
        let cli = Cli::try_parse_from(["taskvoice", "_capture-worker"]).unwrap();
        report_config_warnings(
            &loaded.warnings,
            &cli,
            dir.path(),
            UiContext::detect(true, false, false),
        );
        let log = std::fs::read_to_string(worker_log::worker_log_path(dir.path())).unwrap();
        assert!(log.contains("config warning: `llm.base_url`"), "{log}");
        assert!(log.contains("config warning: `asr.api_key_env`"), "{log}");
        assert!(!log.contains("sk-pasted-secret"), "{log}");
    }
}
