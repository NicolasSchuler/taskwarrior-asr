//! taskvoice turns speech or typed text into Taskwarrior tasks. It is a CLI and a stdio MCP
//! server; speech recognition and structuring are delegated to an OpenAI-compatible ASR endpoint
//! and chat-completions LLM configured in [`config`].
//!
//! # Capture pipeline
//!
//! 1. Recording: the microphone ([`audio`]) is captured and encoded as a mono 16-bit WAV.
//! 2. Transcription: the WAV is sent to the ASR endpoint ([`asr`]).
//! 3. Structuring: the transcript plus a snapshot of the user's open tasks, projects and tags
//!    goes to the LLM ([`llm`]), which proposes [`domain::StructuredItem`]s. When it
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
//! - `failed/`: captures waiting in `taskvoice inbox`, with `.meta.json` sidecars (recovery store).
//! - `processing/`: captures still in flight, each locked by its owning process ([`in_flight`]).
//! - `capture.pid`, `capture.lock`, `toggle.lock`: hotkey worker
//!   coordination ([`toggle`]).
//! - `retry.lock`: serialized access to the recovery queue.
//! - `worker.log`: the hotkey worker's event log ([`worker_log`]).
//! - `meeting_sessions/`, and `meetings/` when no other notes directory is configured: meeting
//!   records and Markdown notes ([`meeting`]).
//! - `perf.jsonl` / `perf.lock`: timing records ([`perf`]).
//! - `last_repo`: the last repository a capture ran in ([`context`]).
//! - `status_cooldown/`: per-project and per-folder stamps for `status --cooldown` ([`commands`]).
//! - `tmp/`: `$EDITOR` drafts from Review, deleted after use, or after a week when kept because
//!   they did not parse (application editor).
//!
//! # Library target
//!
//! The library exists for the `taskvoice` binary and its integration tests. It is not a stable
//! API and makes no compatibility promise between versions: every module is private, and the
//! public surface is the short list of re-exports below plus a hidden `testing` module.

// The modules are private on purpose, so documentation links between them point at private
// items; broken links are still errors.
#![allow(rustdoc::private_intra_doc_links)]

mod asr;
mod audio;
mod capture_commit;
mod cli;
mod commands;
mod config;
mod context;
mod doctor;
mod domain;
mod generate;
mod history;
mod http;
mod in_flight;
mod init;
mod install;
mod kitty;
mod llm;
mod mcp;
mod meeting;
mod notify;
mod pause;
mod perf;
mod planning;
mod process;
mod providers;
mod qa;
mod recovery;
mod settings;
mod shutdown;
mod spellings;
mod state;
mod taskwarrior;
mod text;
mod toggle;
mod tty;
mod ui;
mod worker_log;

mod application;

/// Hermetic Git for unit tests; the same file serves the integration-test harness.
#[cfg(test)]
#[path = "../tests/support/git.rs"]
pub(crate) mod test_git;
/// An address that refuses connections, for unit tests; shared with the integration tests too.
#[cfg(test)]
#[path = "../tests/support/net.rs"]
pub(crate) mod test_net;
/// Waiting for a condition, for unit tests; the same file serves the integration-test harness.
#[cfg(test)]
#[path = "../tests/support/wait.rs"]
pub(crate) mod test_wait;

// ---- Public surface -------------------------------------------------------------------------
// The library target exists for the `taskvoice` binary (src/main.rs) and the integration tests
// under tests/. It is not a stable API and makes no compatibility promise between versions; every
// module is private, and only the items below are public.

/// What the binary needs: the entry point and argument parser, the error types it picks hints for,
/// and how it prints and notifies an error.
pub use crate::application::advice::{Setup, asr_advice, llm_advice};
pub use crate::application::{ConfirmationRequired, capture::VoiceNotSetUp};
pub use crate::asr::AsrError;
pub use crate::audio::AudioError;
pub use crate::cli::Cli;
pub use crate::config::{ConfigError, ConfiguredServers, config_edit_command, default_config_path};
pub use crate::http::ConnectFailure;
pub use crate::llm::LlmError;
pub use crate::notify::{error_notification_body, send_notification};
pub use crate::state::format::NewerFormat;
pub use crate::taskwarrior::{TaskwarriorError, UnavailableTarget};
pub use crate::ui::overlay::handle_overlay_error;
pub use crate::ui::{sanitize_display_text, style, wrap_for_stderr};

/// What the integration tests under `tests/` use. Hidden from the documentation and not a stable
/// API: it changes whenever the tests need something else.
#[doc(hidden)]
pub mod testing {
    pub use crate::audio::encode_mono_wav_i16;
    pub use crate::capture_commit::{CaptureOrigin, commit_capture};
    pub use crate::config::Config;
    pub use crate::domain::{
        CommitOptions, DirectChange, ItemKind, PatchField, Priority, StructuredItem, TaskPatch,
        TaskUpdate,
    };
    pub use crate::history::{
        AnnotationOutcome, UndoBatch, UndoBatchReport, UndoOutcome, history_path,
        peek_last_undo_batch,
    };
    pub use crate::in_flight::{InFlightCapture, processing_dir};
    pub use crate::init::{InitEnvironment, Prompter, run_init_with};
    pub use crate::meeting::store::{load_meeting_session, session_chunks_dir};
    pub use crate::perf::load_perf_records;
    pub use crate::recovery::store::{
        FailedCaptureMeta, list_failed_captures, meta_path_for, read_failed_items,
        save_failed_audio_with_meta, save_failed_items_with_meta, save_failed_transcript_with_meta,
    };
    pub use crate::taskwarrior::TaskwarriorClient;
}

use application::{CaptureOutput, CaptureRequest, OutputMode};

use crate::cli::{Command, CommandPolicy, Signals};
use crate::config::{Config, LoadedConfig, state_dir};
use crate::context::resolve_context;
use crate::doctor::{DoctorOptions, DoctorOutput};
use crate::mcp::{McpOptions, McpServer};
use crate::shutdown::{
    install_termination_watcher, stopped_by_signal_error, termination_requested,
    termination_signal, work_completed,
};
use crate::taskwarrior::TaskwarriorClient;
use crate::ui::{UiContext, warning_row};
use anyhow::bail;
use application::capture::{run_text_flow, run_voice_flow};
use application::commit::CaptureSource;
use application::questions::run_ask_flow;
use application::require_confirmation_possible;
use application::retry::run_retry_flow;
use std::env;
use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

/// Parse the process arguments, or end the process with clap's usage error (exit code 2) or
/// output (`--help`, `--version`). Words typed where a command belongs (`taskvoice "send the
/// draft tomorrow"`) go to `taskvoice text` once the user agrees on a terminal; without one they
/// stay a usage error, with a tip naming that command. A mistyped command keeps clap's
/// suggestion and is never sent to a model without that answer.
pub fn parse_command_line() -> Cli {
    let args: Vec<OsString> = env::args_os().collect();
    let err = match Cli::try_parse_validated_from(&args) {
        Ok(cli) => return cli,
        Err(err) => err,
    };
    let Some(free) = cli::free_text(&err, &args) else {
        exit_with(&err)
    };
    if free.may_be_a_typo || !(io::stdin().is_terminal() && io::stderr().is_terminal()) {
        exit_with(&free.with_hint(err))
    }
    match ask_to_capture_free_text(&free) {
        Ok(true) => Cli::try_parse_validated_from(&free.as_text_command)
            .unwrap_or_else(|err| exit_with(&err)),
        _ => {
            let message = "Nothing was captured; `taskvoice --help` lists the commands.";
            eprintln!("{}", wrap_for_stderr(message, 0));
            std::process::exit(2)
        }
    }
}

/// End the process like [`clap::Error::exit`], with a usage error on a terminal broken between
/// words.
fn exit_with(err: &clap::Error) -> ! {
    if !err.use_stderr() || !io::stderr().is_terminal() {
        err.exit()
    }
    let text = err.render();
    let text = match UiContext::detect(false, false, false).color {
        true => text.ansi().to_string(),
        false => text.to_string(),
    };
    for line in text.lines() {
        eprintln!("{}", wrap_for_stderr(line, 0));
    }
    std::process::exit(err.exit_code())
}

/// Ask whether `free`, typed where a command belongs, should be captured with `taskvoice text`.
/// Enter or yes agrees; anything else, the end of input or a closed terminal declines.
fn ask_to_capture_free_text(free: &cli::FreeText) -> io::Result<bool> {
    let closest = match &free.closest {
        Some(command) => format!(" (the closest is `{command}`)"),
        None => String::new(),
    };
    let question = format!(
        "\"{}\" is not a command{closest}. Turn it into tasks with `taskvoice text`? [Y/n]",
        sanitize_display_text(&free.text)
    );
    let mut err = io::stderr().lock();
    write!(err, "{} ", wrap_for_stderr(&question, 0))?;
    err.flush()?;
    drop(err);
    let answer = ui::input::read_prompt_line()?;
    if answer.is_empty() {
        eprintln!();
        return Ok(false);
    }
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "" | "y" | "yes"
    ))
}

/// Run the command `cli` describes. `notify_out` receives whether notifications are enabled
/// (config and `--no-notify`) and `configured_out` receives which servers the loaded config sets
/// up, so the caller can notify and choose setup hints accurately.
pub async fn run(
    cli: Cli,
    notify_out: &mut bool,
    configured_out: &mut Option<ConfiguredServers>,
) -> anyhow::Result<()> {
    // Before the config loads: `toggle --stop` compares it with a `--start` still starting.
    let pressed_at = chrono::Utc::now();
    shutdown::begin_run();
    let policy = cli.policy();
    if policy.before_config {
        report_notes(&cli, UiContext::detect(cli.plain, cli.json, false));
        return run_before_config(&cli, policy.signals).await;
    }

    let loaded = match Config::load(cli.config.as_deref()) {
        Ok(loaded) => loaded,
        // The command to run when something is wrong says so itself, and checks the rest.
        Err(err) if matches!(cli.command, Some(Command::Doctor(_))) => LoadedConfig::unusable(err)?,
        Err(err) => return Err(err.into()),
    };
    let session = Session::start(&cli, loaded, pressed_at)?;
    *notify_out = session.output.notify_enabled;
    *configured_out = Some(session.loaded.configured);
    let sigterm_rx =
        installs_termination_watcher(cli.command.as_ref()).then(install_termination_watcher);
    if policy.asks_about_repository_text {
        settings::confirm_repository_text(
            session.cfg(),
            session.output.mode,
            &session.cwd,
            &session.state,
            session.output.ui,
        )?;
    }
    if termination_requested() {
        return Err(stopped_by_signal_error());
    }
    // Read once, before anything is recorded or sent (`--clipboard` only goes with a capture).
    let clipboard = cli
        .clipboard
        .then(application::clipboard::read)
        .transpose()?;

    let result = session.dispatch(clipboard.as_deref(), sigterm_rx).await;

    // The caller prints the error next: not to a terminal that closed meanwhile.
    tty::notice_hangup();
    if policy.sends_repository_text {
        settings::report_withheld_repository_text(
            policy.detached,
            &session.state,
            session.output.ui,
        );
    }
    stopped_by_signal(
        output_no_longer_read(result, policy.signals),
        policy.signals,
    )
}

/// A command that runs with the config loaded: the parsed command line and what its handlers
/// share.
struct Session<'a> {
    cli: &'a Cli,
    /// The config, with `--no-project` applied.
    loaded: LoadedConfig,
    state: PathBuf,
    cwd: PathBuf,
    output: CaptureOutput,
    /// When the command started, before the config loaded.
    pressed_at: chrono::DateTime<chrono::Utc>,
}

impl<'a> Session<'a> {
    /// Apply `--no-project`, find the state directory and the output mode, and report the
    /// config warnings and parse notes once.
    fn start(
        cli: &'a Cli,
        mut loaded: LoadedConfig,
        pressed_at: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<Self> {
        if cli.no_project {
            loaded.config.behavior.auto_detect_repo = false;
        }
        let state = state_dir()?;
        let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let cfg = &loaded.config;
        let plain = cli.plain || cfg.ui.plain;
        let ui = UiContext::detect(plain, cli.json, cfg.ui.animations);
        let output = CaptureOutput {
            mode: OutputMode {
                plain,
                ..OutputMode::of(cli)
            },
            ui,
            notify_enabled: cfg.behavior.notify && !cli.no_notify,
        };
        report_config_warnings(&loaded.warnings, cli, &state, ui);
        report_notes(cli, ui);
        Ok(Self {
            cli,
            loaded,
            state,
            cwd,
            output,
            pressed_at,
        })
    }

    fn cfg(&self) -> &Config {
        &self.loaded.config
    }

    /// Run the command's handler.
    async fn dispatch(
        &self,
        clipboard: Option<&str>,
        sigterm_rx: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> anyhow::Result<()> {
        let cli = self.cli;
        let output = self.output;
        let request = CaptureRequest {
            cfg: self.cfg(),
            state_dir: &self.state,
            cwd: &self.cwd,
            explicit_project: cli.project.as_deref(),
            no_project: cli.no_project,
            explicit_instructions: cli.instructions.as_deref(),
            allow_fallback: cli.allow_fallback,
            captured_at: None,
            clipboard,
            llm_set_up: self.loaded.configured.llm,
        };
        match &cli.command {
            None => self.record(request, None).await,
            Some(Command::Record(args)) => self.record(request, Some(args)).await,
            Some(Command::Meeting(args)) => {
                meeting::run_meeting_command(request, output, args).await
            }
            Some(Command::Text(args)) => run_text_flow(request, output, args).await.map(|_| ()),
            Some(Command::Add(args)) => commands::run_quick_add_flow(request, output, args),
            Some(Command::Note(args)) => commands::run_quick_note_flow(request, output, args),
            Some(Command::Today(args)) => commands::run_today_flow(request, output, args),
            Some(Command::Triage(args)) => commands::run_triage_flow(request, output, args),
            Some(Command::Done(args)) => commands::run_done_flow(request, output, args),
            Some(Command::Toggle(args)) => self.toggle(args),
            Some(Command::CaptureWorker(args)) => self.capture_worker(args).await,
            Some(Command::Ask(args)) => run_ask_flow(request, output, args).await.map(|_| ()),
            Some(Command::Findings(args)) => commands::run_findings_flow(request, output, args),
            Some(Command::Spellings(args)) => commands::run_spellings_flow(request, output, args),
            Some(Command::Status(args)) => commands::run_status_flow(request, output, args),
            Some(Command::Digest(args)) => commands::run_digest_flow(request, output, args).await,
            Some(Command::Standup(args)) => commands::run_standup_flow(request, output, args),
            Some(Command::Perf(args)) => commands::run_perf_flow(request, output, args),
            Some(Command::Undo(args)) => commands::run_undo_flow(request, output, args),
            Some(Command::Retry(args)) => run_retry_flow(request, output, args).await,
            Some(Command::Inbox(args)) => {
                application::inbox::run_inbox_flow(request, output, args).await
            }
            Some(Command::Import(args)) => {
                application::import::run_import_flow(request, output, args).await
            }
            Some(Command::TryTour(args)) => commands::tour::run_tour(request, output, &args.dir),
            Some(Command::Context(args)) => commands::run_context_flow(request, output, args),
            Some(Command::Pause(args)) => commands::run_pause_flow(request, output, args),
            Some(Command::Resume(args)) => commands::run_resume_flow(request, output, args),
            Some(Command::Mcp(args)) => self.mcp(args, sigterm_rx).await,
            Some(Command::HarvestWorker(args)) => {
                commands::harvest::run_harvest_worker(request, args).await
            }
            Some(Command::Doctor(args)) => self.doctor(args).await,
            Some(Command::Install(args)) => install_command(args, self.output.ui),
            Some(
                Command::Init
                | Command::Config(_)
                | Command::Trust(_)
                | Command::Completions(_)
                | Command::Man(_)
                | Command::Try
                | Command::Harvest(_),
            ) => {
                unreachable!("runs before Config::load")
            }
        }
    }

    /// Bare `taskvoice` (`args` is `None`) or `taskvoice record`.
    async fn record(
        &self,
        request: CaptureRequest<'_>,
        args: Option<&cli::RecordArgs>,
    ) -> anyhow::Result<()> {
        require_confirmation_possible(self.output.mode, self.output.ui, "record")?;
        let file = args
            .and_then(|args| args.file.as_deref())
            .or(self.cli.file.as_deref());
        if file.is_none() {
            application::capture::check_speech_to_text_is_set_up(
                self.cfg(),
                self.loaded.configured.asr,
            )?;
        }
        run_voice_flow(request, self.output, file, CaptureSource::Voice)
            .await
            .map(|_| ())
    }

    /// What becomes of a hotkey capture, from the press's flags and `behavior.hotkey_inbox`.
    fn hotkey_mode(&self, inbox: bool, no_inbox: bool) -> toggle::HotkeyMode {
        toggle::HotkeyMode::of(inbox, no_inbox, self.cfg().behavior.hotkey_inbox)
    }

    fn toggle(&self, args: &cli::ToggleArgs) -> anyhow::Result<()> {
        let intent = match (args.start, args.stop) {
            (true, _) => toggle::ToggleIntent::Start,
            (_, true) => toggle::ToggleIntent::Stop,
            _ => toggle::ToggleIntent::Toggle,
        };
        let outcome = toggle::run_toggle(toggle::ToggleRequest {
            cfg: self.cfg(),
            state_dir: &self.state,
            cwd: args.cwd.as_deref().unwrap_or(&self.cwd),
            explicit_project: self.cli.project.as_deref(),
            capture: toggle::WorkerCapture {
                instructions: self.cli.instructions.as_deref(),
                allow_fallback: self.cli.allow_fallback,
                mode: self.hotkey_mode(args.inbox, args.no_inbox),
            },
            config_path: self.cli.config.as_deref(),
            notify_enabled: self.output.notify_enabled,
            intent,
            pressed_at: self.pressed_at,
            asr_configured: self.loaded.configured.asr,
        })?;
        let text = if self.cli.json {
            crate::text::to_json_pretty(&outcome)?
        } else {
            outcome.summary()
        };
        writeln!(io::stdout().lock(), "{text}")?;
        Ok(())
    }

    async fn capture_worker(&self, args: &cli::CaptureWorkerArgs) -> anyhow::Result<()> {
        // `toggle` forwards its `--instructions` in the environment (see
        // `toggle::launcher::capture_worker_command`), never on the command line.
        let forwarded_instructions = env::var(toggle::WORKER_INSTRUCTIONS_ENV).ok();
        toggle::run_capture_worker(toggle::WorkerRun {
            cfg: self.cfg(),
            state_dir: &self.state,
            cwd: args.cwd.as_deref().unwrap_or(&self.cwd),
            explicit_project: self.cli.project.as_deref(),
            capture: toggle::WorkerCapture {
                instructions: self
                    .cli
                    .instructions
                    .as_deref()
                    .or(forwarded_instructions.as_deref()),
                allow_fallback: self.cli.allow_fallback,
                mode: self.hotkey_mode(args.inbox, args.no_inbox),
            },
            pid_file: args.pid_file.as_deref(),
            notify_enabled: self.output.notify_enabled,
        })
        .await
    }

    async fn mcp(
        &self,
        args: &cli::McpArgs,
        sigterm_rx: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> anyhow::Result<()> {
        let server = McpServer::new(
            self.cfg().clone(),
            self.state.clone(),
            self.cwd.clone(),
            self.cli.project.clone(),
            TaskwarriorClient::default(),
        )
        .with_options(McpOptions {
            read_only: args.read_only,
            lock_project: args.lock_project.clone(),
            client_project_dir: std::env::var_os("CLAUDE_PROJECT_DIR")
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from),
        })?;
        match sigterm_rx {
            Some(rx) => server.run_stdio_with_shutdown(rx).await,
            None => server.run_stdio().await,
        }
    }

    async fn doctor(&self, args: &cli::DoctorArgs) -> anyhow::Result<()> {
        // The repository's `.taskvoice.toml` warning and the notice about its unapproved text
        // join the config warnings in the configuration row (and are not printed on their own).
        let ctx = resolve_context(
            self.cfg(),
            &self.cwd,
            &self.state,
            self.cli.project.as_deref(),
            false,
            false,
        );
        let mut config_warnings = self.loaded.warnings.clone();
        let (skip_mic_env, skip_mic_warning) =
            doctor_skip_mic_env(env::var(DOCTOR_SKIP_MIC_ENV).ok().as_deref());
        config_warnings.extend(skip_mic_warning);
        let report = doctor::run_doctor_with_options(
            self.cfg(),
            self.output.ui,
            match (self.cli.json, args.all) {
                (true, _) => DoctorOutput::Json,
                (false, true) => DoctorOutput::AllChecks,
                (false, false) => DoctorOutput::Problems,
            },
            DoctorOptions {
                skip_mic: args.skip_mic || skip_mic_env,
                skip_asr: args.skip_asr,
                skip_llm: args.skip_llm,
                taskwarrior: None,
                config_source: self.loaded.source.clone(),
                config_warnings,
                repository_warnings: ctx.config_warning.into_iter().collect(),
                unapproved_repository_text: context::take_withheld()
                    .iter()
                    .map(settings::withheld_notice)
                    .collect(),
                env_overrides: doctor::taskvoice_env_overrides(env::vars_os()),
                configured: self.loaded.configured,
                integrations: install::detect_integrations(),
                state_dir: self.state.clone(),
                notify: args
                    .notify
                    .then_some(notify::send_test_notification as doctor::NotificationSender),
            },
        )
        .await?;
        if !report.all_passed {
            let failed = report.failure_count();
            bail!(
                "{} failed",
                crate::ui::count_noun(failed, "doctor check", "doctor checks")
            )
        }
        Ok(())
    }
}

/// `taskvoice install TARGET`: print the setup, or with `--apply` write it.
fn install_command(args: &cli::InstallArgs, ui: UiContext) -> anyhow::Result<()> {
    let read_tools: Vec<&str> = mcp::auto_approved_tool_names().collect();
    let output = install::run_install(
        args.target,
        install::InstallOptions {
            apply: args.apply,
            shell: args.shell,
            hotkey_tool: args.tool,
            skill_destination: args.to,
            skill_dir: args.dir.as_deref(),
            width: ui.interactive_lists.then(|| ui.current_width()),
        },
        &read_tools,
    )?;
    write!(io::stdout().lock(), "{output}")?;
    Ok(())
}

/// Whether the binary ends with `err` without a message: it comes from writing results to a
/// standard output nobody reads any more (the end of `| head -1`), where there is nobody to tell,
/// or the command already said how it ended: a `taskvoice try` tour, or a capture whose words the
/// user chose to save for later.
pub fn ends_quietly(err: &anyhow::Error) -> bool {
    stdout_closed(err)
        || err.is::<commands::tour::TourEnded>()
        || err.is::<application::commit::SavedForLater>()
}

/// Whether `err` comes from writing results to a standard output nobody reads any more.
fn stdout_closed(err: &anyhow::Error) -> bool {
    tty::is_closed_stdout(err)
}

/// A command that only prints (no capture, write or screen in progress, [`Signals::Default`]),
/// or one that already delivered its work, succeeded even when the reader of its output left
/// early, as `taskvoice completions zsh | head -1` does. Any other command keeps the error
/// (exit code 1, printed without a message), since part of its work may not have happened.
fn output_no_longer_read(result: anyhow::Result<()>, signals: Signals) -> anyhow::Result<()> {
    match result {
        Err(err) if stdout_closed(&err) && (signals == Signals::Default || work_completed()) => {
            Ok(())
        }
        other => other,
    }
}

/// `init`, `config` and `trust` run before the config loads: `init` must start with a missing
/// or broken `--config`, `config` can repair a file that does not load, and `trust` does not
/// depend on it.
async fn run_before_config(cli: &Cli, signals: Signals) -> anyhow::Result<()> {
    let ui = UiContext::detect(cli.plain, cli.json, false);
    let mode = OutputMode::of(cli);
    let _signals = signals.watched().then(install_termination_watcher);
    let result = match &cli.command {
        Some(Command::Init) => init::run_init(cli.config.as_deref(), ui.stdout_color).await,
        Some(Command::Config(args)) => {
            settings::run_config_command(&args.action, cli.config.as_deref(), mode, ui)
        }
        Some(Command::Trust(args)) => settings::run_trust_command(args, mode, ui),
        // Generated from the CLI definition alone: no config, state or terminal needed (package
        // builds run these in a sandbox).
        Some(Command::Completions(args)) => generate::print_completions(args.shell),
        Some(Command::Man(args)) => generate::run_man(args.dir.as_deref()),
        // Its tour loads the practice config in a process of its own.
        Some(Command::Try) => commands::tour::run_try(cli.plain).await,
        // Run by an agent's hook: a config that does not load is noted in worker.log only.
        Some(Command::Harvest(args)) => commands::harvest::run_harvest(cli, args.agent),
        _ => unreachable!("Command::policy sends no other command here"),
    };
    // The caller prints the error next: not to a terminal that closed meanwhile.
    tty::notice_hangup();
    stopped_by_signal(output_no_longer_read(result, signals), signals)
}

/// A command stopped by a signal did not finish what it was asked to do, unless it handles the
/// signal itself (`init`) or the signal is its normal shutdown (`mcp`). Commands that already
/// completed their work and delivered output are not turned into failures if a signal arrives
/// during the overlay pause.
fn stopped_by_signal(result: anyhow::Result<()>, signals: Signals) -> anyhow::Result<()> {
    if signals == Signals::HandledByCommand {
        return result;
    }
    match termination_signal() {
        Some(signal) if signals == Signals::Stop && result.is_ok() && !work_completed() => {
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
                eprintln!("{}", warning_row(warning, ui.color));
            }
        }
        ConfigWarningDestination::NotPrinted => {}
    }
}

/// Say how parsing changed a value (`Cli::notes`), on stderr where config warnings go, so a
/// project typed as `My Paper` is not silently saved as `My-Paper`. Not in the hotkey worker,
/// whose `toggle` already said it.
fn report_notes(cli: &Cli, ui: UiContext) {
    if config_warning_destination(cli) != ConfigWarningDestination::Stderr {
        return;
    }
    for note in &cli.notes {
        eprintln!(
            "{} {}",
            style::muted(ui.color, "note:"),
            wrap_for_stderr(&sanitize_display_text(note), "note: ".len())
        );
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
    let policy = cli.policy();
    if policy.detached {
        ConfigWarningDestination::WorkerLog
    } else if !policy.prints_config_warnings || cli.json {
        ConfigWarningDestination::NotPrinted
    } else {
        ConfigWarningDestination::Stderr
    }
}

/// Whether `command` gets the SIGTERM/SIGHUP watcher, see [`Signals`].
fn installs_termination_watcher(command: Option<&Command>) -> bool {
    CommandPolicy::of(command).signals.watched()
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
