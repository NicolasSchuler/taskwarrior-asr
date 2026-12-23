//! `taskvoice doctor`: a checklist that exercises each dependency the way a capture would and
//! says what to change when one fails. The rows are the configuration, the Taskwarrior binary
//! and data store, the microphone, the ASR endpoint, the LLM's JSON mode, captures waiting in
//! `failed/`, the hotkey worker's last run, the Kitty and coding-agent integrations, and whether
//! Timewarrior's Taskwarrior hook is in place (looked for, never run).
//!
//! The ASR and LLM checks send real requests with the configured model (a one-second silent WAV
//! and a minimal JSON-mode chat request); the microphone check opens the input device unless
//! `--skip-mic` is given or voice capture is not set up. A server nobody configured (no `[asr]`
//! or `[llm]` settings) is optional: it is still tried at its built-in address, and is marked
//! as not set up rather than failed when nothing usable answers there. Only failures count
//! against `doctor`; every failure and warning comes with a next step, listed under the table.
//!
//! Doctor reads state but does not change it: no task is written and no file in the state
//! directory is created or removed. The live checklist is drawn on stderr; the final report goes
//! to stdout: the problems, how many checks passed and the next steps, every check with `--all`,
//! or the complete `--json` report. Both are drawn by [`presentation`].

mod presentation;

use std::ffi::OsString;
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;

use crate::asr::{AsrClient, AsrError};
use crate::audio::{AudioError, MicProbe, encode_mono_wav_i16, probe_microphone};
use crate::config::{
    AsrConfig, CLEAR_ON_BLANK_ENV_VARS, Config, ConfigSource, ConfiguredServers, LlmConfig,
    ProviderSection, SETTING_ENV_VARS, config_edit_command, display_path, is_valid_env_var_name,
    looks_like_literal_secret, shell_arg, shown_model,
};
use crate::http::{ConnectFailure, diagnostic_origin};
use crate::install::IntegrationStatus;
use crate::llm::{LlmClient, LlmError, StructuredOutput};
use crate::recovery::failed_captures_hint;
use crate::recovery::store::count_failed_captures;
use crate::taskwarrior::{
    FALLBACK_TASK_DIRS, HookSettings, TASK_BIN_ENV, TaskwarriorClient, TaskwarriorError,
};
use crate::ui::input::poll_cancel_key;
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{RenderEnv, wrap_prose};
use crate::ui::{TerminalGuard, UiContext};
use crate::worker_log::{last_run_error, worker_log_path};
use presentation::{render_doctor_checks, render_next_steps, render_problems};

/// Row names, in the order the rows appear (also the `name` of each check in `--json`).
pub const CONFIG_ROW: &str = "Configuration";
pub const TASKWARRIOR_ROW: &str = "Taskwarrior";
pub const MICROPHONE_ROW: &str = "Microphone";
pub const ASR_ROW: &str = "ASR endpoint";
pub const LLM_ROW: &str = "LLM + JSON";
pub const RETRY_ROW: &str = "Captures to retry";
pub const WORKER_ROW: &str = "Hotkey worker";
pub const INTEGRATIONS_ROW: &str = "Integrations";
pub const TIMEWARRIOR_ROW: &str = "Timewarrior hook";
pub const NOTIFICATIONS_ROW: &str = "Notifications";

/// Sends a test notification and names the notifier that took it (see
/// [`crate::notify::send_test_notification`]); injected so tests send nothing.
pub type NotificationSender = fn(&str, &str) -> Result<crate::notify::Notifier, String>;

/// Length and sample rate of the silent clip the ASR check sends for transcription.
const ASR_PROBE_SECS: u32 = 1;
const ASR_PROBE_SAMPLE_RATE: u32 = 16_000;

/// How long the microphone check listens at most.
const MIC_PROBE_DURATION: Duration = Duration::from_millis(1600);

/// Peak RMS below which a microphone that delivered a non-zero signal counts as near-silent.
const QUIET_MIC_RMS: f32 = 0.001;

/// What `doctor` prints when the checks are done. All of them run either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoctorOutput {
    /// The problems, how many checks passed, and the next steps.
    Problems,
    /// Every check, then the next steps (`--all`).
    AllChecks,
    /// The complete report (`--json`).
    Json,
}

/// What `doctor` checks besides the configuration itself, and what it reports about it.
#[derive(Debug, Clone)]
pub struct DoctorOptions {
    pub skip_mic: bool,
    /// Leave the speech-to-text server alone (`--skip-asr`).
    pub skip_asr: bool,
    /// Leave the language model alone (`--skip-llm`).
    pub skip_llm: bool,
    /// The Taskwarrior client to check; `None` uses [`TaskwarriorClient::default`].
    pub taskwarrior: Option<TaskwarriorClient>,
    /// Where the configuration was loaded from.
    pub config_source: ConfigSource,
    /// Warnings from loading the configuration (the file and the `TASKVOICE_*` variables).
    /// `doctor` shows them in its configuration row, so the caller must not print them as well;
    /// the same holds for the two lists below.
    pub config_warnings: Vec<String>,
    /// Problems with the repository's `.taskvoice.toml`.
    pub repository_warnings: Vec<String>,
    /// One notice per repository whose instructions or vocabulary are left out of model
    /// requests until approved with `taskvoice trust`.
    pub unapproved_repository_text: Vec<String>,
    /// Names of the `TASKVOICE_*` environment variables that override a setting (see
    /// [`taskvoice_env_overrides`]).
    pub env_overrides: Vec<String>,
    /// Which servers the configuration sets up; a server nobody set up is optional.
    pub configured: ConfiguredServers,
    /// Which integrations are set up (see [`crate::install::detect_integrations`]).
    pub integrations: IntegrationStatus,
    pub state_dir: PathBuf,
    /// With `--notify`: how to send the test notification. `None` leaves the row out.
    pub notify: Option<NotificationSender>,
}

/// The state of a diagnostic check. Only final statuses appear in a completed report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Pending,
    Running,
    Pass,
    Warn,
    Fail,
    /// Not checked: skipped by a flag, or a part the user has not set up.
    Skip,
}

/// What to do about one problem: a line of advice and, when one command does it, that command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NextStep {
    pub text: String,
    /// The command to run. UPPERCASE words stand for values only the user knows (for example
    /// `taskvoice config set asr.base_url ADDRESS`).
    pub command: Option<String>,
}

/// One row of the report, as printed by `doctor --json`.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorCheckResult {
    /// The row name (one of the `*_ROW` constants).
    pub name: String,
    /// `pass`, `warn`, `fail` or `skip`.
    pub status: CheckStatus,
    /// What the check found and, for a problem, what to change.
    pub detail: String,
    /// Whether this part belongs to the user's setup: false for a server nobody configured, the
    /// microphone without voice capture, and the optional rows (captures to retry, hotkey
    /// worker, integrations).
    pub required: bool,
    /// What to do about each problem this row found; empty when there is none.
    pub next_steps: Vec<NextStep>,
    /// The detail as the table shows it, without the advice the next steps repeat.
    #[serde(skip)]
    pub summary: String,
}

impl DoctorCheckResult {
    /// A row with `detail` and nothing to do.
    pub fn new(name: &str, status: CheckStatus, detail: &str) -> Self {
        Self {
            name: name.to_string(),
            status,
            detail: detail.to_string(),
            required: false,
            next_steps: Vec::new(),
            summary: detail.to_string(),
        }
    }
}

/// The finished checklist, printed as JSON by `doctor --json`.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    /// True when no check failed; warnings and skipped checks do not count as failures.
    pub all_passed: bool,
    pub checks: Vec<DoctorCheckResult>,
}

impl DoctorReport {
    fn finish(checks: Vec<DoctorCheckResult>) -> anyhow::Result<Self> {
        anyhow::ensure!(
            checks
                .iter()
                .all(|c| !matches!(c.status, CheckStatus::Pending | CheckStatus::Running)),
            "doctor did not complete all checks"
        );
        Ok(Self {
            all_passed: checks.iter().all(|c| c.status != CheckStatus::Fail),
            checks,
        })
    }

    /// The number of failed checks, independent of presentation and JSON spelling.
    pub fn failure_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| c.status == CheckStatus::Fail)
            .count()
    }

    /// The check named `name` (one of the `*_ROW` constants).
    #[cfg(test)]
    pub fn check(&self, name: &str) -> Option<&DoctorCheckResult> {
        self.checks.iter().find(|c| c.name == name)
    }
}

/// A finished check, before it is written into its row.
#[derive(Debug)]
struct Verdict {
    status: CheckStatus,
    summary: String,
    /// Advice that belongs in the detail after the summary (`summary — advice`).
    advice: Vec<String>,
    steps: Vec<NextStep>,
    failure: ServerFailure,
}

/// What a failed server check failed on, for `taskvoice init`, which asks for a key after the
/// first two.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServerFailure {
    /// The server refused the key sent, or wants one and got none.
    KeyRefused,
    /// The variable that should hold the key is unset or no variable name.
    KeyMissing,
    Other,
}

impl Verdict {
    fn new(status: CheckStatus, summary: impl Into<String>) -> Self {
        Self {
            status,
            summary: summary.into(),
            advice: Vec::new(),
            steps: Vec::new(),
            failure: ServerFailure::Other,
        }
    }

    /// Say what a failed server check failed on.
    fn because(mut self, failure: ServerFailure) -> Self {
        self.failure = failure;
        self
    }

    fn skip(summary: impl Into<String>) -> Self {
        Self::new(CheckStatus::Skip, summary)
    }

    /// Add a next step whose advice the summary does not give yet.
    fn fix(mut self, text: impl Into<String>, command: Option<String>) -> Self {
        let text = text.into();
        self.advice.push(text.clone());
        self.steps.push(NextStep { text, command });
        self
    }

    /// Add a next step for advice the summary already gives.
    fn step(mut self, text: impl Into<String>, command: Option<String>) -> Self {
        self.steps.push(NextStep {
            text: text.into(),
            command,
        });
        self
    }

    fn detail(&self) -> String {
        if self.advice.is_empty() {
            self.summary.clone()
        } else {
            format!("{} — {}", self.summary, self.advice.join("; "))
        }
    }
}

/// Names (never values) of the `TASKVOICE_*` variables among `vars` that override a setting,
/// sorted. A blank value counts only for the variables in [`CLEAR_ON_BLANK_ENV_VARS`], whose
/// blank value deliberately clears a setting. Variables that choose files or switch `doctor`'s own
/// checks (such as `TASKVOICE_CONFIG` or `TASKVOICE_DOCTOR_SKIP_MIC`) are not overrides.
pub fn taskvoice_env_overrides(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<String> {
    let mut names: Vec<String> = vars
        .into_iter()
        .filter_map(|(name, value)| {
            let name = name.into_string().ok()?;
            if !SETTING_ENV_VARS.iter().any(|(_, var)| *var == name) {
                return None;
            }
            let non_blank = !value.to_string_lossy().trim().is_empty();
            (non_blank || CLEAR_ON_BLANK_ENV_VARS.contains(&name.as_str())).then_some(name)
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

/// The failure for a server whose key variable is missing, before anything is sent.
fn check_missing_api_key_env(
    section: ProviderSection,
    resolved_key: Option<String>,
    api_key_env: Option<&str>,
) -> Option<Verdict> {
    if resolved_key.is_some() {
        return None;
    }
    let env_name = api_key_env.map(str::trim).filter(|s| !s.is_empty())?;
    let key = section.key();
    if !is_valid_env_var_name(env_name) {
        return Some(
            Verdict::new(
                CheckStatus::Fail,
                format!("`{key}.api_key_env` is not a valid environment variable name"),
            )
            .fix(
                format!(
                    "move a pasted key to `{key}.api_key`, or set `{key}.api_key_env` to the name of the variable that holds it"
                ),
                Some("taskvoice config edit".to_string()),
            )
            .because(ServerFailure::KeyMissing),
        );
    }
    if looks_like_literal_secret(env_name) {
        return Some(
            Verdict::new(
                CheckStatus::Fail,
                "the configured API key variable is unset",
            )
            .fix(
                format!("check `{key}.api_key_env`, or run `taskvoice init`"),
                Some("taskvoice config edit".to_string()),
            )
            .because(ServerFailure::KeyMissing),
        );
    }
    Some(
        Verdict::new(
            CheckStatus::Fail,
            format!("env var `{env_name}` is not set"),
        )
        .fix(
            format!("export {env_name}=... in your shell profile, or run `taskvoice init`"),
            Some("taskvoice init".to_string()),
        )
        .because(ServerFailure::KeyMissing),
    )
}

fn new_row(rows: &mut Vec<DoctorCheckResult>, label: &str) -> usize {
    rows.push(DoctorCheckResult::new(
        label,
        CheckStatus::Pending,
        "waiting…",
    ));
    rows.len() - 1
}

fn set_running(row: &mut DoctorCheckResult, summary: String) {
    row.status = CheckStatus::Running;
    row.detail.clone_from(&summary);
    row.summary = summary;
}

fn set_row(row: &mut DoctorCheckResult, verdict: Verdict, required: bool) {
    row.status = verdict.status;
    row.detail = verdict.detail();
    row.summary = verdict.summary;
    row.required = required;
    row.next_steps = verdict.steps;
}

/// Run the live diagnostic checklist (`taskvoice doctor`) with an injectable Taskwarrior client
/// and optional `--skip-mic`. Every row is found through the index returned when it was added,
/// so adding or reordering rows cannot make one check write into another's row.
pub async fn run_doctor_with_options(
    cfg: &Config,
    ui: UiContext,
    output: DoctorOutput,
    opts: DoctorOptions,
) -> anyhow::Result<DoctorReport> {
    let draws_live = output != DoctorOutput::Json && ui.is_tty;
    let mut rows = Vec::new();
    let config_row = new_row(&mut rows, CONFIG_ROW);
    let tw_row = new_row(&mut rows, TASKWARRIOR_ROW);
    let mic_row = new_row(&mut rows, MICROPHONE_ROW);
    let asr_row = new_row(&mut rows, ASR_ROW);
    let llm_row = new_row(&mut rows, LLM_ROW);
    let retry_row = new_row(&mut rows, RETRY_ROW);
    let worker_row = new_row(&mut rows, WORKER_ROW);
    let integrations_row = new_row(&mut rows, INTEGRATIONS_ROW);
    let timewarrior_row = new_row(&mut rows, TIMEWARRIOR_ROW);
    let notify_row = opts
        .notify
        .map(|send| (new_row(&mut rows, NOTIFICATIONS_ROW), send));

    let mut guard = if draws_live {
        Some(TerminalGuard::enter(ui)?)
    } else {
        None
    };

    let mut renderer = if draws_live {
        Some(InlineRenderer::new(ui))
    } else {
        None
    };
    let mut tick = 0usize;

    // Which configuration is in effect, and what was wrong with it.
    set_row(&mut rows[config_row], configuration_check(&opts), true);

    // Taskwarrior binary, version & rc/store readiness
    set_running(&mut rows[tw_row], "checking `task`…".into());
    let tw = opts.taskwarrior.unwrap_or_default();
    let Some(tw_check) = run_with_spinner(&mut renderer, &rows, &mut tick, ui, async {
        tokio::task::spawn_blocking(move || {
            let ready = tw.check_ready();
            let hooks = ready.is_ok().then(|| tw.hook_settings());
            ((tw.version(), ready, tw.resolved_bin_path()), hooks)
        })
        .await
    })
    .await
    else {
        cleanup_doctor(&mut renderer, &mut guard);
        anyhow::bail!("stopped before every check was done");
    };
    let (tw_check, hooks) = match tw_check {
        Ok((probe, hooks)) => (Ok(probe), hooks),
        Err(e) => (Err(e), None),
    };
    set_row(&mut rows[tw_row], taskwarrior_check(tw_check), true);

    // The defaults that stand in for an unusable config say nothing about the user's servers.
    let no_config = matches!(opts.config_source, ConfigSource::Unusable { .. });
    let not_checked = || Verdict::skip("not checked: the configuration could not be read");

    // Speech to text before the microphone: whether voice capture works decides whether the
    // microphone matters.
    let asr_verdict = if no_config {
        not_checked()
    } else if opts.skip_asr {
        Verdict::skip("skipped (--skip-asr)")
    } else {
        set_running(
            &mut rows[asr_row],
            format!(
                "transcribing a test clip via {}…",
                AsrClient::target_label(&cfg.asr)
            ),
        );
        let asr_cfg = cfg.asr.clone();
        let Some(verdict) = run_with_spinner(&mut renderer, &rows, &mut tick, ui, async move {
            check_asr_server(asr_cfg).await
        })
        .await
        else {
            cleanup_doctor(&mut renderer, &mut guard);
            anyhow::bail!("stopped before every check was done");
        };
        unless_not_set_up(
            verdict,
            ProviderSection::Asr,
            opts.configured.asr,
            &cfg.asr.base_url,
        )
    };
    let voice_set_up = opts.configured.asr || asr_verdict.status == CheckStatus::Pass;
    let asr_verdict = name_variables(asr_verdict, &opts.env_overrides);
    set_row(&mut rows[asr_row], asr_verdict, opts.configured.asr);

    // Microphone capture & signal check
    let mic_verdict = if no_config {
        not_checked()
    } else if !voice_set_up {
        Verdict::skip("not checked: voice capture is not set up")
    } else if opts.skip_mic {
        Verdict::skip("skipped (--skip-mic)")
    } else {
        set_running(&mut rows[mic_row], "sampling microphone…".into());
        let preferred_device = cfg.audio.device.clone();
        let Some(mic_res) = run_with_spinner(&mut renderer, &rows, &mut tick, ui, async move {
            tokio::task::spawn_blocking(move || {
                probe_microphone(preferred_device.as_deref(), MIC_PROBE_DURATION)
            })
            .await
        })
        .await
        else {
            cleanup_doctor(&mut renderer, &mut guard);
            anyhow::bail!("stopped before every check was done");
        };
        match mic_res {
            Ok(Ok(probe)) => microphone_verdict(&probe, cfg!(target_os = "macos")),
            Ok(Err(e @ AudioError::NoMicrophoneSupport)) => {
                Verdict::new(CheckStatus::Fail, e.to_string()).fix(
                    "install a build with the default features to record; typing with `taskvoice text` and `--file` work without it",
                    None,
                )
            }
            Ok(Err(e)) => Verdict::new(CheckStatus::Fail, e.to_string()).fix(
                "check the input device in your system settings, or type instead with `taskvoice text`",
                None,
            ),
            Err(e) => Verdict::new(CheckStatus::Fail, format!("mic probe panicked: {e}")).fix(
                "run `taskvoice doctor` again; if it fails the same way, report it",
                None,
            ),
        }
    };
    set_row(&mut rows[mic_row], mic_verdict, voice_set_up);

    // LLM: a minimal chat request with the configured model, checked for JSON compliance.
    let llm_verdict = if no_config {
        not_checked()
    } else if opts.skip_llm {
        Verdict::skip("skipped (--skip-llm)")
    } else {
        set_running(
            &mut rows[llm_row],
            format!("testing JSON mode on {}…", shown_model(&cfg.llm.model)),
        );
        let llm_cfg = cfg.llm.clone();
        let Some(verdict) = run_with_spinner(&mut renderer, &rows, &mut tick, ui, async move {
            check_llm_server(llm_cfg).await
        })
        .await
        else {
            cleanup_doctor(&mut renderer, &mut guard);
            anyhow::bail!("stopped before every check was done");
        };
        unless_not_set_up(
            verdict,
            ProviderSection::Llm,
            opts.configured.llm,
            &cfg.llm.base_url,
        )
    };
    let llm_verdict = name_variables(llm_verdict, &opts.env_overrides);
    set_row(&mut rows[llm_row], llm_verdict, opts.configured.llm);

    set_row(
        &mut rows[retry_row],
        failed_captures_check(&opts.state_dir),
        false,
    );
    set_row(
        &mut rows[worker_row],
        hotkey_worker_check(&opts.state_dir),
        false,
    );
    set_row(
        &mut rows[integrations_row],
        integrations_check(&opts.integrations),
        false,
    );
    set_row(&mut rows[timewarrior_row], timewarrior_check(hooks), false);
    if let Some((row, send)) = notify_row {
        set_row(&mut rows[row], notification_check(send), false);
    }

    cleanup_doctor(&mut renderer, &mut guard);

    let report = DoctorReport::finish(rows)?;
    let mut out = io::stdout().lock();
    let env = RenderEnv::stdout(ui);
    let table = match output {
        DoctorOutput::Json => {
            writeln!(out, "{}", crate::text::to_json_pretty(&report)?)?;
            return Ok(report);
        }
        DoctorOutput::Problems => render_problems(&report.checks, env),
        DoctorOutput::AllChecks => render_doctor_checks(&report.checks, 0, env),
    };
    let steps = render_next_steps(&report.checks, env);
    for line in table.iter().chain(&steps) {
        writeln!(out, "{line}")?;
    }
    if output == DoctorOutput::Problems {
        writeln!(
            out,
            "\n{}",
            wrap_prose("Every check: `taskvoice doctor --all`", env.width, 0)
        )?;
    }

    Ok(report)
}

/// `doctor --notify`: send a notification the way captures do. Passing means a notifier took
/// it; only the user can see whether it appeared.
fn notification_check(send: NotificationSender) -> Verdict {
    use crate::notify::Notifier;
    match send(
        "taskvoice doctor",
        "Test notification: captures notify you like this.",
    ) {
        Ok(Notifier::Kitty) => Verdict::new(
            CheckStatus::Pass,
            "sent through Kitty — if none appeared, check Kitty's notification permission in your system settings",
        ),
        Ok(Notifier::Osascript) => Verdict::new(
            CheckStatus::Pass,
            "sent through osascript — if none appeared, allow notifications for Script Editor in System Settings → Notifications",
        ),
        Ok(Notifier::NotifySend) => Verdict::new(
            CheckStatus::Pass,
            "sent through notify-send — if none appeared, check that a notification daemon is running",
        ),
        Err(problem) => Verdict::new(
            CheckStatus::Warn,
            format!("no notification sent: {problem}"),
        )
        .fix(
            if cfg!(target_os = "linux") {
                "install notify-send (libnotify) to get capture notifications"
            } else {
                "capture results are still printed and kept in `taskvoice status`"
            },
            None,
        ),
    }
}

/// The configuration row: the file in use (or that built-in defaults are), the `TASKVOICE_*`
/// setting overrides in effect by name, and the warnings about the configuration and the
/// repository's `.taskvoice.toml`. Warnings make it a warning, and so does a configuration that
/// sets up no server.
fn configuration_check(opts: &DoctorOptions) -> Verdict {
    let mut status = CheckStatus::Pass;
    let mut parts = Vec::new();
    let mut steps = Vec::new();
    let no_server = !opts.configured.any();
    match &opts.config_source {
        ConfigSource::File(path) => parts.push(format!("using {}", display_path(path))),
        ConfigSource::Defaults { default_path } if no_server => parts.push(format!(
            "no config file at {}, so built-in defaults are in use (local servers on 127.0.0.1)",
            display_path(default_path)
        )),
        ConfigSource::Defaults { default_path } => parts.push(format!(
            "no config file at {}; the servers come from TASKVOICE_* variables",
            display_path(default_path)
        )),
        ConfigSource::Unusable {
            path,
            missing: true,
            problem,
        } => {
            return Verdict::new(CheckStatus::Fail, problem).fix(
                "check the path given with `--config` or `TASKVOICE_CONFIG`, or create a config file there",
                Some(format!("taskvoice init --config {}", shell_arg(path))),
            );
        }
        ConfigSource::Unusable { path, problem, .. } => {
            return Verdict::new(CheckStatus::Fail, problem).fix(
                "fix the file, or name another one with `--config`",
                Some(config_edit_command(path)),
            );
        }
    }
    if no_server {
        status = CheckStatus::Warn;
        if matches!(opts.config_source, ConfigSource::File(_)) {
            parts.push(
                "no speech or language model server is set up, so built-in defaults are in use (local servers on 127.0.0.1)"
                    .to_string(),
            );
        }
        steps.push(NextStep {
            text:
                "to capture by voice or typed text, set up your speech and language model servers"
                    .to_string(),
            command: Some("taskvoice init".to_string()),
        });
    }
    if opts.env_overrides.is_empty() {
        parts.push("no TASKVOICE_* overrides".to_string());
    } else {
        parts.push(format!("overridden by {}", opts.env_overrides.join(", ")));
    }
    let warnings: Vec<&str> = opts
        .config_warnings
        .iter()
        .chain(&opts.repository_warnings)
        .chain(&opts.unapproved_repository_text)
        .map(String::as_str)
        .collect();
    if !warnings.is_empty() {
        status = CheckStatus::Warn;
        parts.push(format!(
            "{} warning(s): {}",
            warnings.len(),
            warnings.join("; ")
        ));
    }
    if !opts.config_warnings.is_empty() {
        steps.push(NextStep {
            text: "correct the settings or TASKVOICE_* variables the warnings name".to_string(),
            command: Some("taskvoice config edit".to_string()),
        });
    }
    if !opts.repository_warnings.is_empty() {
        steps.push(NextStep {
            text: "correct the repository's `.taskvoice.toml` as the warning says".to_string(),
            command: None,
        });
    }
    if !opts.unapproved_repository_text.is_empty() {
        steps.push(NextStep {
            text:
                "review the repository's settings that need approval, then approve or decline them"
                    .to_string(),
            command: Some("taskvoice trust".to_string()),
        });
    }
    let mut verdict = Verdict::new(status, parts.join(" · "));
    verdict.steps = steps;
    verdict
}

type TaskwarriorProbe = (
    Result<String, TaskwarriorError>,
    Result<(), TaskwarriorError>,
    Option<PathBuf>,
);

fn taskwarrior_check(probe: Result<TaskwarriorProbe, tokio::task::JoinError>) -> Verdict {
    let at = |path: &Option<PathBuf>| {
        path.as_ref()
            .map(|p| format!(" · {}", display_path(p)))
            .unwrap_or_default()
    };
    match probe {
        Ok((Ok(ver), Ok(()), path)) => Verdict::new(
            CheckStatus::Pass,
            format!("task {ver} (ready){}", at(&path)),
        ),
        Ok((Ok(ver), Err(e), path)) => Verdict::new(
            CheckStatus::Fail,
            format!(
                "task {ver} installed{}, but store not initialized ({e})",
                at(&path)
            ),
        )
        .fix(
            "run `task` once to create ~/.taskrc",
            Some("task".to_string()),
        ),
        Ok((Err(e @ TaskwarriorError::NotFound { .. }), _, _)) => Verdict::new(
            CheckStatus::Fail,
            format!(
                "{e} (searched PATH, then {})",
                FALLBACK_TASK_DIRS.join(", ")
            ),
        )
        .fix(
            format!(
                "install Taskwarrior (`brew install task` on macOS, `sudo apt install taskwarrior` on Debian/Ubuntu) or set `{TASK_BIN_ENV}` to its path"
            ),
            Some(
                if cfg!(target_os = "macos") {
                    "brew install task"
                } else {
                    "sudo apt install taskwarrior"
                }
                .to_string(),
            ),
        ),
        Ok((Err(e), _, path)) => Verdict::new(CheckStatus::Fail, format!("{e}{}", at(&path)))
            .fix("install Taskwarrior 3.x or 2.x", None),
        Err(e) => Verdict::new(CheckStatus::Fail, format!("task check failed: {e}"))
            .fix("run `task --version` to see what goes wrong", Some("task --version".to_string())),
    }
}

/// Judge a microphone probe. Only exact digital silence (every sample zero, or no samples at
/// all) fails: that is what a muted input or a denied microphone permission delivers. A quiet
/// but non-zero signal is a warning, since a silent room is quiet too.
fn microphone_verdict(probe: &MicProbe, macos: bool) -> Verdict {
    let dev = &probe.device_name;
    let permission = if macos {
        "; on macOS allow your terminal in System Settings → Privacy & Security → Microphone"
    } else {
        ""
    };
    if probe.samples == 0 {
        return Verdict::new(
            CheckStatus::Fail,
            format!(
                "{dev} opened but delivered no audio in {:.1}s",
                MIC_PROBE_DURATION.as_secs_f64()
            ),
        )
        .fix(
            format!("check that it is connected and not held by another app{permission}"),
            None,
        );
    }
    if probe.all_zero {
        return Verdict::new(
            CheckStatus::Fail,
            format!(
                "{dev} delivered only digital silence (every sample zero): the input is muted or microphone access is denied"
            ),
        )
        .fix(format!("unmute it{permission}"), None);
    }
    if probe.peak_rms < QUIET_MIC_RMS {
        return Verdict::new(
            CheckStatus::Warn,
            format!("{dev} opened, near-silent (peak RMS {:.4})", probe.peak_rms),
        )
        .fix(
            "speak during the check, or raise the input level",
            Some("taskvoice doctor".to_string()),
        );
    }
    Verdict::new(
        CheckStatus::Pass,
        format!(
            "{dev} (live signal peak RMS {:.4}, {} ticks)",
            probe.peak_rms, probe.ticks
        ),
    )
}

/// What one server's test request found, for `taskvoice init`.
#[derive(Debug, Clone)]
pub(crate) struct ServerTest {
    /// What it failed on; `None` when the server can be used.
    pub failure: Option<ServerFailure>,
    pub summary: String,
    /// What to change, when the test failed.
    pub next_step: Option<String>,
}

/// Send `section`'s server in `cfg` the same test request this checklist sends: one second of
/// silence for speech-to-text, a one-line prompt for the language model. Neither carries text
/// of the user's.
pub(crate) async fn test_server(cfg: &Config, section: ProviderSection) -> ServerTest {
    let verdict = match section {
        ProviderSection::Asr => check_asr_server(cfg.asr.clone()).await,
        ProviderSection::Llm => check_llm_server(cfg.llm.clone()).await,
    };
    ServerTest {
        // A warning is about an optional setting: the server itself answered.
        failure: (verdict.status == CheckStatus::Fail).then_some(verdict.failure),
        next_step: verdict.steps.first().map(|step| step.text.clone()),
        summary: verdict.summary,
    }
}

/// A server check that did not pass for a server nobody configured becomes "not set up": it
/// is optional, so it is not blamed for what its built-in address did.
fn unless_not_set_up(
    verdict: Verdict,
    section: ProviderSection,
    configured: bool,
    base_url: &str,
) -> Verdict {
    if configured || verdict.status == CheckStatus::Pass {
        return verdict;
    }
    let needed_for = match section {
        ProviderSection::Asr => "voice capture needs it",
        ProviderSection::Llm => "typed and voice capture need it",
    };
    Verdict::skip(format!(
        "not set up ({needed_for}): no `[{}]` settings, and nothing usable answers at the built-in address {} — `taskvoice init` sets one up",
        section.key(),
        diagnostic_origin(base_url)
    ))
}

async fn check_asr_server(cfg: AsrConfig) -> Verdict {
    // A local transcription program (`asr.command`) is sent no key, so a key variable that is
    // missing does not matter.
    if cfg.command.is_empty()
        && let Some(verdict) = check_missing_api_key_env(
            ProviderSection::Asr,
            cfg.resolve_api_key(),
            cfg.api_key_env.as_deref(),
        )
    {
        return verdict;
    }
    match AsrClient::new(cfg.clone()) {
        Ok(client) => check_asr(&client, &cfg).await,
        Err(e) => asr_failure(&e, &cfg),
    }
}

/// Send a short silent WAV through the real transcription endpoint with the configured model.
/// Any transcript passes, an empty one included.
async fn check_asr(client: &AsrClient, cfg: &AsrConfig) -> Verdict {
    let (url, model) = if client.uses_command() {
        (AsrClient::target_label(cfg), String::new())
    } else {
        (
            diagnostic_origin(&client.transcriptions_url()),
            format!(" · model {}", shown_model(&cfg.model)),
        )
    };
    let silence = vec![0.0_f32; (ASR_PROBE_SECS * ASR_PROBE_SAMPLE_RATE) as usize];
    let wav = match encode_mono_wav_i16(&silence, ASR_PROBE_SAMPLE_RATE) {
        Ok(wav) => wav,
        Err(e) => {
            return Verdict::new(
                CheckStatus::Fail,
                format!("could not build the test clip: {e}"),
            )
            .fix(
                "run `taskvoice doctor` again; if it fails the same way, report it",
                None,
            );
        }
    };
    match client.transcribe(wav, "audio.wav", &[]).await {
        Ok(_) | Err(AsrError::EmptyTranscript) => Verdict::new(
            CheckStatus::Pass,
            format!("transcribed a {ASR_PROBE_SECS}s test clip via {url}{model}"),
        ),
        Err(e) => asr_failure(&e, cfg),
    }
}

/// What the ASR check found when it failed with `e`, and what to change.
fn asr_failure(e: &AsrError, cfg: &AsrConfig) -> Verdict {
    const SECTION: ProviderSection = ProviderSection::Asr;
    let summary = match e {
        AsrError::ConnectionFailed {
            url,
            failure,
            details,
            ..
        } => connection_summary(url, *failure, details),
        AsrError::Command { .. } => format!("ran it on a {ASR_PROBE_SECS}s silent WAV: {e}"),
        _ => format!(
            "sent a {ASR_PROBE_SECS}s silent WAV with model `{}`: {e}",
            shown_model(&cfg.model)
        ),
    };
    let verdict = Verdict::new(CheckStatus::Fail, summary);
    match e {
        AsrError::NotFound { .. } => verdict.fix(
            not_found_fix("asr", shown_model(&cfg.model)),
            Some("taskvoice config edit".into()),
        ),
        AsrError::HttpStatus { status, body, .. } => {
            let (text, command) = http_status_fix(SECTION, shown_model(&cfg.model), *status, body);
            verdict.fix(text, command)
        }
        AsrError::Unauthorized { .. } => {
            let (text, command) = key_source(
                SECTION,
                cfg.api_key_env.as_deref(),
                cfg.api_key.as_deref(),
            );
            verdict
                .fix(text, command)
                .because(ServerFailure::KeyRefused)
        }
        AsrError::Timeout { .. } => verdict.fix(
            "raise `asr.timeout_secs` or check the server's load (a model still loading can take this long)",
            Some(set_command(SECTION, "timeout_secs", "SECONDS")),
        ),
        AsrError::ConnectionFailed { failure, .. } => {
            let (text, command) = connect_fix(SECTION, *failure);
            verdict.fix(text, command)
        }
        AsrError::InvalidResponse(_) => verdict.fix(
            "the server answered, but not with a transcript: check that `asr.base_url` points at the OpenAI-compatible API (it usually ends in `/v1`), not a web page",
            Some(set_command(SECTION, "base_url", "ADDRESS")),
        ),
        AsrError::EmptyTranscript => verdict,
        AsrError::Command { .. } => verdict.fix(
            "run `asr.command` in a terminal with a WAV file in place of {file} to see its own messages",
            Some("taskvoice config edit".into()),
        ),
    }
}

async fn check_llm_server(cfg: LlmConfig) -> Verdict {
    if let Some(verdict) = check_missing_api_key_env(
        ProviderSection::Llm,
        cfg.resolve_api_key(),
        cfg.api_key_env.as_deref(),
    ) {
        return verdict;
    }
    match LlmClient::new(cfg.clone()) {
        Ok(client) => check_llm(&client, &cfg).await,
        Err(e) => llm_failure(&e, &cfg),
    }
}

/// Send the minimal JSON-mode chat request with the configured model.
async fn check_llm(client: &LlmClient, cfg: &LlmConfig) -> Verdict {
    match client.doctor_check().await {
        Ok(msg) => {
            let verdict = Verdict::new(
                CheckStatus::Pass,
                format!("{msg} via {}", diagnostic_origin(&client.chat_url())),
            );
            let verdict = with_structured_output(client, cfg, verdict).await;
            with_embeddings(client, cfg, verdict).await
        }
        Err(e) => llm_failure(&e, cfg),
    }
}

/// `verdict` with whether `llm.embedding_model`, when set, answers: one short text is embedded.
/// A failure warns instead of failing, since `ask` then still finds tasks by their words.
async fn with_embeddings(client: &LlmClient, cfg: &LlmConfig, mut verdict: Verdict) -> Verdict {
    let Some(model) = cfg
        .embedding_model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
    else {
        return verdict;
    };
    let embed = client.embed(model, &["taskvoice doctor"]).await;
    let model = shown_model(model);
    match embed {
        Ok(_) => {
            verdict
                .summary
                .push_str(&format!("; embeddings from `{model}` work"));
            verdict
        }
        Err(e) => {
            verdict.status = CheckStatus::Warn;
            verdict.summary.push_str(&format!(
                "; embeddings from `{model}` failed: {}",
                e.summary()
            ));
            verdict.fix(
                "`ask` falls back to matching words until they work: check `llm.embedding_model`, or unset it",
                Some(set_command(ProviderSection::Llm, "embedding_model", "MODEL")),
            )
        }
    }
}

/// `verdict` with what the server does with `llm.response_format` when it is on: follows it,
/// ignores it, or refuses it (captures then send requests without it).
async fn with_structured_output(client: &LlmClient, cfg: &LlmConfig, verdict: Verdict) -> Verdict {
    let Some(found) = client.probe_structured_output().await else {
        return verdict;
    };
    let format = cfg.response_format.as_str();
    let turn_off = || Some(set_command(ProviderSection::Llm, "response_format", "off"));
    let summary = &verdict.summary;
    match found {
        Ok(StructuredOutput::Followed) => Verdict::new(
            verdict.status,
            format!("{summary}; follows response_format {format}"),
        ),
        Ok(StructuredOutput::Ignored) => Verdict::new(
            CheckStatus::Warn,
            format!("{summary}; ignores response_format {format}"),
        )
        .fix(
            "replies are still checked, but the setting gains nothing here; turn it off",
            turn_off(),
        ),
        Ok(StructuredOutput::Refused) => Verdict::new(
            CheckStatus::Warn,
            format!("{summary}; refuses response_format {format}"),
        )
        .fix(
            "each run sends the request again without it; turn it off or try json_object",
            turn_off(),
        ),
        Err(e) => Verdict::new(
            CheckStatus::Warn,
            format!(
                "{summary}; response_format {format} not checked: {}",
                e.summary()
            ),
        ),
    }
}

/// What the LLM check found when it failed with `e`, and what to change.
fn llm_failure(e: &LlmError, cfg: &LlmConfig) -> Verdict {
    const SECTION: ProviderSection = ProviderSection::Llm;
    let summary = match e {
        LlmError::ConnectionFailed {
            url,
            failure,
            details,
            ..
        } => connection_summary(url, *failure, details),
        _ => format!(
            "sent a one-line chat request with model `{}`: {e}",
            shown_model(&cfg.model)
        ),
    };
    let verdict = Verdict::new(CheckStatus::Fail, summary);
    match e {
        LlmError::NotFound { .. } => verdict.fix(
            not_found_fix("llm", shown_model(&cfg.model)),
            Some("taskvoice config edit".into()),
        ),
        LlmError::HttpStatus { status, body, .. } => {
            let (text, command) = http_status_fix(SECTION, shown_model(&cfg.model), *status, body);
            verdict.fix(text, command)
        }
        LlmError::Unauthorized { .. } => {
            let (text, command) = key_source(
                SECTION,
                cfg.api_key_env.as_deref(),
                cfg.api_key.as_deref(),
            );
            verdict
                .fix(text, command)
                .because(ServerFailure::KeyRefused)
        }
        LlmError::Timeout { .. } => verdict.fix(
            "raise `llm.timeout_secs`, use a faster model, or check the server's load",
            Some(set_command(SECTION, "timeout_secs", "SECONDS")),
        ),
        LlmError::ConnectionFailed { failure, .. } => {
            let (text, command) = connect_fix(SECTION, *failure);
            verdict.fix(text, command)
        }
        // Doctor's probe is never streamed and proposes no items.
        LlmError::Interrupted { .. } | LlmError::NothingToSave => verdict,
        LlmError::InvalidSchema(_) => verdict.fix(
            format!(
                "the server answered, but model `{}` did not return the requested JSON object; taskvoice needs a model that follows JSON instructions — try another `llm.model`",
                shown_model(&cfg.model)
            ),
            Some(set_command(SECTION, "model", "MODEL")),
        ),
    }
}

/// A failed connection, naming the server's address once. The details already name it, except
/// for a connection that broke off for another reason.
fn connection_summary(url: &str, failure: ConnectFailure, details: &str) -> String {
    match failure {
        ConnectFailure::Other => format!("{details} ({url})"),
        _ => details.to_string(),
    }
}

/// `verdict` with each step that changes a setting in the config file corrected when a variable
/// among `overrides` sets it: the file's value would not be used.
fn name_variables(mut verdict: Verdict, overrides: &[String]) -> Verdict {
    for step in &mut verdict.steps {
        let setting = step
            .command
            .as_deref()
            .and_then(|command| command.strip_prefix("taskvoice config set "))
            .and_then(|rest| rest.split_whitespace().next());
        let variable = SETTING_ENV_VARS
            .iter()
            .find(|(name, variable)| {
                setting == Some(*name) && overrides.iter().any(|set| set == variable)
            })
            .map(|(_, variable)| variable);
        if let Some(variable) = variable {
            step.text = format!(
                "{} — {variable} sets it now and wins over the config file, so change or unset that variable",
                step.text
            );
            step.command = None;
        }
    }
    verdict
}

/// `taskvoice config set <section>.<setting> <PLACEHOLDER>`.
fn set_command(section: ProviderSection, setting: &str, placeholder: &str) -> String {
    format!(
        "taskvoice config set {}.{setting} {placeholder}",
        section.key()
    )
}

fn not_found_fix(section: &str, model: &str) -> String {
    format!(
        "either the path is wrong (check that `{section}.base_url` ends with the API prefix your server uses, usually `/v1`) or the server does not serve model `{model}` (check `{section}.model`)"
    )
}

fn http_status_fix(
    section: ProviderSection,
    model: &str,
    status: u16,
    body: &str,
) -> (String, Option<String>) {
    let key = section.key();
    match status {
        405 => (
            format!(
                "the path does not accept this request: check that `{key}.base_url` ends with the API prefix your server uses, usually `/v1`"
            ),
            Some(set_command(section, "base_url", "ADDRESS")),
        ),
        400 | 422 if body.to_ascii_lowercase().contains("model") => (
            format!(
                "the server rejected model `{model}`: set `{key}.model` to a model your server serves"
            ),
            Some(set_command(section, "model", "MODEL")),
        ),
        400..=499 => (
            format!(
                "the server refused the request: check `{key}.model` and that `{key}.base_url` is an OpenAI-compatible API"
            ),
            Some("taskvoice config edit".to_string()),
        ),
        _ => (
            "the server failed while handling the request: check its logs (a model that is not loaded often shows up this way)".to_string(),
            None,
        ),
    }
}

fn connect_fix(section: ProviderSection, failure: ConnectFailure) -> (String, Option<String>) {
    let key = section.key();
    let set_address = Some(set_command(section, "base_url", "ADDRESS"));
    match failure {
        ConnectFailure::Refused { local: true } => (
            format!("start your local server, or correct the port in `{key}.base_url`"),
            set_address,
        ),
        ConnectFailure::Refused { local: false } => (
            format!("check the host and port in `{key}.base_url` and that the server is up"),
            set_address,
        ),
        ConnectFailure::NameResolution => (
            format!("check the host name in `{key}.base_url` and your network connection"),
            set_address,
        ),
        ConnectFailure::Tls => (
            format!(
                "use `http://` in `{key}.base_url` if the server does not speak TLS; otherwise check its certificate"
            ),
            set_address,
        ),
        ConnectFailure::TimedOut => (
            format!("check `{key}.base_url`, your network or VPN, and any firewall"),
            None,
        ),
        ConnectFailure::InvalidAddress => (
            format!("give `{key}.base_url` a whole address, such as `http://127.0.0.1:8080/v1`"),
            set_address,
        ),
        ConnectFailure::Other => (
            format!("check `{key}.base_url` and that the server is up"),
            set_address,
        ),
    }
}

/// Where the API key that was rejected came from, in the order `resolve_api_key` looks, and
/// the command that changes it when one does.
fn key_source(
    section: ProviderSection,
    api_key_env: Option<&str>,
    api_key: Option<&str>,
) -> (String, Option<String>) {
    let key = section.key();
    let override_var = section.api_key_var();
    let is_set = |name: &str| std::env::var(name).is_ok_and(|v| !v.trim().is_empty());
    if is_set(override_var) {
        return (
            format!("the key sent came from `{override_var}`; check its value"),
            None,
        );
    }
    if let Some(name) = api_key_env
        .map(str::trim)
        .filter(|name| is_valid_env_var_name(name) && is_set(name))
    {
        return (
            format!(
                "the key sent came from environment variable `{name}` (`{key}.api_key_env`); check its value"
            ),
            None,
        );
    }
    if api_key.is_some_and(|k| !k.trim().is_empty()) {
        return (
            format!(
                "the key sent is `{key}.api_key` in the config file; check it or run `taskvoice init`"
            ),
            Some("taskvoice config edit".to_string()),
        );
    }
    (
        format!(
            "no key was sent because none is configured: set `{key}.api_key_env` (or `{override_var}`), or run `taskvoice init`"
        ),
        Some(set_command(section, "api_key_env", "VARIABLE")),
    )
}

fn failed_captures_check(state_dir: &Path) -> Verdict {
    match failed_captures_hint(count_failed_captures(state_dir)) {
        Some(hint) => Verdict::new(CheckStatus::Warn, hint).step(
            "send the saved captures again, or drop the ones you no longer need",
            Some("taskvoice inbox --list".to_string()),
        ),
        None => Verdict::new(CheckStatus::Pass, "none waiting"),
    }
}

fn hotkey_worker_check(state_dir: &Path) -> Verdict {
    let log = worker_log_path(state_dir);
    match last_run_error(state_dir) {
        Some(error) => Verdict::new(
            CheckStatus::Warn,
            format!(
                "the last hotkey capture or session harvest logged an error at {}: {} — log: {}",
                error.timestamp,
                error.message,
                display_path(&log)
            ),
        )
        .step(
            "read the end of the hotkey worker's log",
            Some(format!("tail -n 20 {}", crate::config::shell_arg(&log))),
        ),
        None if log.exists() => Verdict::new(
            CheckStatus::Pass,
            format!(
                "no error in the last hotkey capture or session harvest (log: {})",
                display_path(&log)
            ),
        ),
        None => Verdict::new(
            CheckStatus::Pass,
            "no hotkey captures yet (`taskvoice install hotkey` shows how to set one up)",
        ),
    }
}

/// The integrations row: what is set up passes, nothing set up is skipped (they are all
/// optional), and only Kitty keys that take one of Kitty's own shortcuts warn.
fn integrations_check(status: &IntegrationStatus) -> Verdict {
    let mut parts = Vec::new();
    if status.kitty_conf_configured {
        parts.push("Kitty overlay keys mapped".to_string());
    }
    if status.in_kitty {
        parts.push(if status.in_tmux {
            "Kitty inside tmux (notifications fall back to the OS)".to_string()
        } else {
            "running inside Kitty (OSC 99 notifications)".to_string()
        });
    }
    if !status.agents.is_empty() {
        parts.push(format!(
            "MCP server registered with {}",
            status.agents.join(", ")
        ));
    }
    if let Some(advice) = &status.kitty_key_advice {
        parts.push("an overlay key takes one of Kitty's own shortcuts".to_string());
        return advice.lines().fold(
            Verdict::new(CheckStatus::Warn, parts.join(" · ")),
            |verdict, line| verdict.fix(line, None),
        );
    }
    if !status.kitty_conf_configured && status.agents.is_empty() {
        parts.push(
            "none set up (optional): `taskvoice install kitty` adds overlay keys, and a coding agent connects through `taskvoice mcp`"
                .to_string(),
        );
        return Verdict::skip(parts.join(" · "));
    }
    Verdict::new(CheckStatus::Pass, parts.join(" · "))
}

/// The Timewarrior row: whether Timewarrior's `on-modify` hook (`on-modify.timewarrior`) is in
/// Taskwarrior's hook folder and would run. `hooks` is `None` when Taskwarrior is not ready. The
/// hook is looked for by name and never run. Without it the row is skipped: it is optional.
fn timewarrior_check(hooks: Option<Result<Option<HookSettings>, TaskwarriorError>>) -> Verdict {
    let settings = match hooks {
        None => return Verdict::skip("not checked: Taskwarrior is not ready"),
        Some(Err(_)) | Some(Ok(None)) => {
            return Verdict::skip("not checked: Taskwarrior did not name its hook folder");
        }
        Some(Ok(Some(settings))) => settings,
    };
    let found: Vec<_> = settings
        .scripts("on-modify")
        .into_iter()
        .filter(|script| {
            script
                .path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().to_lowercase().contains("timew"))
        })
        .collect();
    let Some(first) = found.first() else {
        return Verdict::skip(format!(
            "not found in {} (optional: Timewarrior's on-modify hook tracks time when you start and stop tasks)",
            display_path(&settings.dir)
        ));
    };
    let Some(runnable) = found.iter().find(|script| script.executable) else {
        return Verdict::new(
            CheckStatus::Warn,
            format!(
                "{} is not executable, so Taskwarrior skips it",
                display_path(&first.path)
            ),
        )
        .step(
            "make the hook executable",
            Some(format!(
                "chmod +x {}",
                crate::config::shell_arg(&first.path)
            )),
        );
    };
    if !settings.enabled {
        return Verdict::new(
            CheckStatus::Warn,
            format!(
                "{} is in place, but Taskwarrior's `hooks` setting is off, so it never runs",
                display_path(&runnable.path)
            ),
        )
        .step(
            "turn Taskwarrior's hooks on",
            Some("task config hooks on".to_string()),
        );
    }
    Verdict::new(
        CheckStatus::Pass,
        format!(
            "{}: starting or stopping a task in taskvoice also starts or stops Timewarrior",
            display_path(&runnable.path)
        ),
    )
}

fn cleanup_doctor(renderer: &mut Option<InlineRenderer>, guard: &mut Option<TerminalGuard>) {
    if let Some(r) = renderer.as_mut() {
        let _ = r.clear();
    }
    if let Some(g) = guard.as_mut() {
        g.restore();
    }
}

async fn run_with_spinner<T, F>(
    renderer: &mut Option<InlineRenderer>,
    rows: &[DoctorCheckResult],
    tick: &mut usize,
    ui: UiContext,
    fut: F,
) -> Option<T>
where
    F: Future<Output = T>,
{
    if let Some(r) = renderer.as_mut() {
        let frame = render_doctor_checks(rows, *tick, RenderEnv::current(ui));
        let _ = r.render(&frame);
    }
    if crate::shutdown::termination_requested() {
        return None;
    }

    let mut pinned = Box::pin(fut);
    let mut interval = tokio::time::interval(Duration::from_millis(80));
    // Skip immediate first tick since we already drew the initial frame above.
    interval.tick().await;

    loop {
        tokio::select! {
            res = &mut pinned => return Some(res),
            _ = interval.tick() => {
                if poll_cancel_key(ui) {
                    return None;
                }
                if ui.animations {
                    *tick = tick.wrapping_add(1);
                    if let Some(r) = renderer.as_mut() {
                        let frame = render_doctor_checks(rows, *tick, RenderEnv::current(ui));
                        let _ = r.render(&frame);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AsrConfig, LlmConfig};
    use serde_json::json;
    use std::fs;
    use tempfile::TempDir;
    use unicode_width::UnicodeWidthStr;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A setup with both servers configured and no integration; the microphone is never opened.
    fn options(state_dir: &Path, taskwarrior: TaskwarriorClient) -> DoctorOptions {
        DoctorOptions {
            skip_mic: true,
            skip_asr: false,
            skip_llm: false,
            taskwarrior: Some(taskwarrior),
            config_source: ConfigSource::File(state_dir.join("config.toml")),
            config_warnings: Vec::new(),
            repository_warnings: Vec::new(),
            unapproved_repository_text: Vec::new(),
            env_overrides: Vec::new(),
            configured: ConfiguredServers {
                asr: true,
                llm: true,
            },
            integrations: IntegrationStatus::default(),
            state_dir: state_dir.to_path_buf(),
            notify: None,
        }
    }

    /// `--notify` adds a row that sends one notification through the injected sender
    /// and names the notifier; without it nothing is sent and the row is absent.
    #[tokio::test]
    async fn notify_row_appears_only_when_asked_and_names_the_notifier() {
        use crate::notify::Notifier;
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENT: AtomicUsize = AtomicUsize::new(0);
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg = Config::default();
        let run = |notify: Option<NotificationSender>| {
            let mut opts = options(
                tmp.path(),
                TaskwarriorClient::with_isolated_store(
                    tmp.path().join("no-such-task"),
                    &tmp.path().join("taskrc"),
                    &tmp.path().join("data"),
                ),
            );
            opts.skip_asr = true;
            opts.skip_llm = true;
            opts.notify = notify;
            run_doctor_with_options(
                &cfg,
                UiContext::plain_for_tests(80),
                DoctorOutput::Json,
                opts,
            )
        };
        let report = run(None).await.unwrap();
        assert!(report.checks.iter().all(|c| c.name != NOTIFICATIONS_ROW));

        let report = run(Some(|title, body| {
            assert_eq!(title, "taskvoice doctor");
            assert!(body.starts_with("Test notification"));
            SENT.fetch_add(1, Ordering::SeqCst);
            Ok(Notifier::Osascript)
        }))
        .await
        .unwrap();
        assert_eq!(SENT.load(Ordering::SeqCst), 1);
        assert_eq!(status(&report, NOTIFICATIONS_ROW), CheckStatus::Pass);
        assert!(detail(&report, NOTIFICATIONS_ROW).contains("Script Editor"));

        let report = run(Some(|_, _| {
            Err("could not run `notify-send` (not found)".into())
        }))
        .await
        .unwrap();
        assert_eq!(status(&report, NOTIFICATIONS_ROW), CheckStatus::Warn);
        assert!(detail(&report, NOTIFICATIONS_ROW).contains("no notification sent"));
    }

    fn row<'a>(report: &'a DoctorReport, name: &str) -> &'a DoctorCheckResult {
        report
            .check(name)
            .unwrap_or_else(|| panic!("no {name} row"))
    }

    fn commands(check: &DoctorCheckResult) -> Vec<&str> {
        check
            .next_steps
            .iter()
            .filter_map(|step| step.command.as_deref())
            .collect()
    }

    fn status(report: &DoctorReport, name: &str) -> CheckStatus {
        row(report, name).status
    }

    fn detail<'a>(report: &'a DoctorReport, name: &str) -> &'a str {
        &row(report, name).detail
    }

    /// An ASR server whose transcription endpoint answers like a healthy one does for silence.
    /// (The multipart body holds binary WAV data, so it cannot be matched as a string.)
    async fn healthy_asr() -> MockServer {
        let asr = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": ""})))
            .mount(&asr)
            .await;
        asr
    }

    #[tokio::test]
    async fn a_transcription_command_needs_no_key_variable() {
        let dir = TempDir::new().unwrap();
        let program = dir.path().join("transcribe");
        fs::write(&program, "#!/bin/sh\necho hello\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let verdict = check_asr_server(AsrConfig {
            command: vec![program.display().to_string(), "{file}".into()],
            api_key_env: Some("TASKVOICE_TEST_DEFINITELY_UNSET_999".into()),
            ..Default::default()
        })
        .await;
        assert_eq!(verdict.status, CheckStatus::Pass, "{}", verdict.summary);
        assert!(!verdict.summary.contains("not set"), "{}", verdict.summary);
    }

    #[tokio::test]
    async fn an_embedding_model_is_checked_with_the_language_model() {
        let llm = healthy_llm().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .and(body_string_contains("nomic-embed"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"embedding": [0.1, 0.2], "index": 0}]
            })))
            .mount(&llm)
            .await;
        let cfg = |model: &str| LlmConfig {
            base_url: format!("{}/v1", llm.uri()),
            model: "qwen3".into(),
            embedding_model: Some(model.into()),
            ..Default::default()
        };
        let verdict = check_llm_server(cfg("nomic-embed")).await;
        assert_eq!(verdict.status, CheckStatus::Pass, "{}", verdict.summary);
        assert!(
            verdict
                .summary
                .ends_with("; embeddings from `nomic-embed` work"),
            "{}",
            verdict.summary
        );

        // A model the server does not have warns: `ask` still works without it.
        let verdict = check_llm_server(cfg("missing-model")).await;
        assert_eq!(verdict.status, CheckStatus::Warn, "{}", verdict.summary);
        assert!(
            verdict
                .summary
                .contains("embeddings from `missing-model` failed"),
            "{}",
            verdict.summary
        );
        assert!(verdict.steps.iter().any(|step| step.command.as_deref()
            == Some("taskvoice config set llm.embedding_model MODEL")),);
    }

    async fn healthy_llm() -> MockServer {
        let llm = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"content": "{\"ok\": true}"}}]
            })))
            .mount(&llm)
            .await;
        llm
    }

    fn endpoints(asr: &MockServer, llm: &MockServer) -> Config {
        Config {
            asr: AsrConfig {
                base_url: format!("{}/v1", asr.uri()),
                model: "whisper-large-v3".into(),
                ..Default::default()
            },
            llm: LlmConfig {
                base_url: format!("{}/v1", llm.uri()),
                model: "qwen3".into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn missing_task(tmp: &TempDir) -> TaskwarriorClient {
        TaskwarriorClient::with_isolated_store(
            tmp.path().join("task-nonexistent-binary-xyz"),
            &tmp.path().join("missing-rc"),
            &tmp.path().join("missing-data"),
        )
    }

    #[tokio::test]
    async fn cancellation_also_stops_a_probe_without_a_terminal() {
        let mut tick = 0;
        crate::shutdown::TEST_TERMINATION_REQUESTED.with(|flag| flag.set(true));
        let result = run_with_spinner(
            &mut None,
            &[],
            &mut tick,
            UiContext::plain_for_tests(80),
            async { true },
        )
        .await;
        crate::shutdown::TEST_TERMINATION_REQUESTED.with(|flag| flag.set(false));
        assert!(result.is_none());
    }

    #[test]
    fn report_status_and_serialization_are_independent_of_display() {
        let row =
            |status| DoctorCheckResult::new("Synthetic", status, "unrelated text saying fail");
        let report =
            DoctorReport::finish(vec![row(CheckStatus::Warn), row(CheckStatus::Pass)]).unwrap();
        assert_eq!(report.failure_count(), 0);
        assert!(report.all_passed);
        assert_eq!(
            serde_json::to_value(&report).unwrap()["checks"][0]["status"],
            "warn"
        );
        let report =
            DoctorReport::finish(vec![row(CheckStatus::Fail), row(CheckStatus::Fail)]).unwrap();
        assert_eq!(report.failure_count(), 2);
        assert!(!report.all_passed);
        assert_eq!(
            serde_json::to_value(&report).unwrap()["checks"][1]["status"],
            "fail"
        );
        assert!(DoctorReport::finish(vec![row(CheckStatus::Running)]).is_err());
    }

    #[tokio::test]
    async fn doctor_reports_pass_fail_and_missing_api_key_env() {
        let asr = healthy_asr().await;
        let llm = healthy_llm().await;

        let tmp = TempDir::new().unwrap();
        let data = tmp.path().join("data");
        let taskrc = tmp.path().join("taskrc");
        let hooks = tmp.path().join("hooks");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&hooks).unwrap();
        // An empty hook directory, so the developer's own Taskwarrior hooks never run here.
        fs::write(
            &taskrc,
            format!(
                "data.location={}\nhooks.location={}\n",
                data.display(),
                hooks.display()
            ),
        )
        .unwrap();

        let tw_installed = crate::taskwarrior::task_available_for_tests(
            "doctor_reports_pass_fail_and_missing_api_key_env",
        );
        let cfg = endpoints(&asr, &llm);

        let report = run_doctor_with_options(
            &cfg,
            UiContext::plain_for_tests(80),
            DoctorOutput::Json,
            options(
                tmp.path(),
                TaskwarriorClient::with_isolated_store("task", &taskrc, &data),
            ),
        )
        .await
        .unwrap();

        if tw_installed {
            assert!(report.all_passed, "report={report:?}");
            assert_eq!(status(&report, TASKWARRIOR_ROW), CheckStatus::Pass);
            assert!(
                detail(&report, TASKWARRIOR_ROW).contains('/'),
                "the resolved binary path is shown: {report:?}"
            );
        }
        // A skipped check is not a problem, so it is marked as skipped rather than as a warning.
        assert_eq!(status(&report, MICROPHONE_ROW), CheckStatus::Skip);
        assert_eq!(detail(&report, MICROPHONE_ROW), "skipped (--skip-mic)");
        assert_eq!(status(&report, ASR_ROW), CheckStatus::Pass, "{report:?}");
        assert!(detail(&report, ASR_ROW).contains(&asr.uri()));
        assert!(!detail(&report, ASR_ROW).contains("/v1/audio/transcriptions"));
        assert_eq!(status(&report, LLM_ROW), CheckStatus::Pass);

        // Missing api_key_env must explicitly fail even when mock server is reachable.
        let unset_env_cfg = Config {
            asr: AsrConfig {
                base_url: format!("{}/v1", asr.uri()),
                api_key_env: Some("TASKVOICE_TEST_DEFINITELY_UNSET_999".into()),
                ..Default::default()
            },
            llm: LlmConfig {
                base_url: format!("{}/v1", llm.uri()),
                api_key_env: Some("TASKVOICE_TEST_DEFINITELY_UNSET_999".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let env_fail = run_doctor_with_options(
            &unset_env_cfg,
            UiContext::plain_for_tests(80),
            DoctorOutput::Json,
            options(
                tmp.path(),
                TaskwarriorClient::with_isolated_store("task", &taskrc, &data),
            ),
        )
        .await
        .unwrap();
        assert!(!env_fail.all_passed);
        assert_eq!(status(&env_fail, ASR_ROW), CheckStatus::Fail);
        assert!(detail(&env_fail, ASR_ROW).contains("not set"));
        assert_eq!(status(&env_fail, LLM_ROW), CheckStatus::Fail);
        assert!(detail(&env_fail, LLM_ROW).contains("not set"));

        // Failing endpoints surface clean failure statuses.
        let bad_cfg = Config {
            asr: AsrConfig {
                base_url: crate::http::tests::closed_local_port_url(),
                ..Default::default()
            },
            llm: LlmConfig {
                base_url: crate::http::tests::closed_local_port_url(),
                ..Default::default()
            },
            ..Default::default()
        };
        let fail_report = run_doctor_with_options(
            &bad_cfg,
            UiContext::plain_for_tests(80),
            DoctorOutput::Json,
            options(
                tmp.path(),
                TaskwarriorClient::with_isolated_store("task", &taskrc, &data),
            ),
        )
        .await
        .unwrap();

        assert!(!fail_report.all_passed);
        assert_eq!(status(&fail_report, ASR_ROW), CheckStatus::Fail);
        assert!(
            detail(&fail_report, ASR_ROW).contains("asr.base_url"),
            "{fail_report:?}"
        );
        assert_eq!(status(&fail_report, LLM_ROW), CheckStatus::Fail);
    }

    #[tokio::test]
    async fn doctor_accepts_inline_or_override_api_key_and_fails_broken_taskwarrior() {
        let asr = healthy_asr().await;
        let llm = healthy_llm().await;
        let tmp = TempDir::new().unwrap();

        // An inline api_key (same path as the TASKVOICE_*_API_KEY override) must not fail when
        // api_key_env is unset.
        let mut cfg = endpoints(&asr, &llm);
        cfg.asr.api_key = Some("sk-override-key".into());
        cfg.asr.api_key_env = Some("TASKVOICE_TEST_DEFINITELY_UNSET_999".into());
        cfg.llm.api_key = Some("sk-override-key".into());
        cfg.llm.api_key_env = Some("TASKVOICE_TEST_DEFINITELY_UNSET_999".into());

        let report = run_doctor_with_options(
            &cfg,
            UiContext::plain_for_tests(80),
            DoctorOutput::Json,
            options(tmp.path(), missing_task(&tmp)),
        )
        .await
        .unwrap();

        // A missing or broken Taskwarrior fails (not warns), with the install pointer.
        assert_eq!(status(&report, TASKWARRIOR_ROW), CheckStatus::Fail);
        assert!(detail(&report, TASKWARRIOR_ROW).contains("brew install task"));
        assert!(detail(&report, TASKWARRIOR_ROW).contains(TASK_BIN_ENV));
        assert!(!report.all_passed);
        // The ASR and LLM checks pass because the resolved API key is present.
        assert_eq!(status(&report, ASR_ROW), CheckStatus::Pass);
        assert_eq!(status(&report, LLM_ROW), CheckStatus::Pass);
    }

    #[tokio::test]
    async fn asr_answering_404_on_the_transcription_path_fails_although_models_answers() {
        let asr = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .mount(&asr)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&asr)
            .await;
        let llm = healthy_llm().await;
        let tmp = TempDir::new().unwrap();

        let report = run_doctor_with_options(
            &endpoints(&asr, &llm),
            UiContext::plain_for_tests(80),
            DoctorOutput::Json,
            options(tmp.path(), missing_task(&tmp)),
        )
        .await
        .unwrap();

        assert_eq!(status(&report, ASR_ROW), CheckStatus::Fail, "{report:?}");
        let asr_detail = detail(&report, ASR_ROW);
        assert!(
            asr_detail.contains("silent WAV with model `whisper-large-v3`"),
            "{asr_detail}"
        );
        assert!(asr_detail.contains("HTTP 404"), "{asr_detail}");
        assert!(
            asr_detail.contains("`asr.base_url` ends with the API prefix"),
            "{asr_detail}"
        );
        assert!(asr_detail.contains("`asr.model`"), "{asr_detail}");
        assert_eq!(status(&report, LLM_ROW), CheckStatus::Pass);
        assert!(!report.all_passed);

        // The request really went to the transcription endpoint, as a multipart upload of a WAV.
        let requests = asr.received_requests().await.unwrap();
        let upload = requests
            .iter()
            .find(|r| r.url.path() == "/v1/audio/transcriptions")
            .expect("transcription request sent");
        let body = String::from_utf8_lossy(&upload.body);
        assert!(
            body.contains("RIFF") && body.contains("WAVE"),
            "a WAV clip is sent"
        );
        assert!(
            body.contains("whisper-large-v3"),
            "the configured model is sent"
        );
    }

    #[tokio::test]
    async fn asr_and_llm_rejecting_the_model_fail_with_the_model_pointer() {
        let asr = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_string(r#"{"error": "model 'whisper-large-v3' is not available"}"#),
            )
            .mount(&asr)
            .await;
        let llm = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("\"model\":\"qwen3\""))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_string(r#"{"error": "The model `qwen3` does not exist."}"#),
            )
            .mount(&llm)
            .await;
        let tmp = TempDir::new().unwrap();

        let report = run_doctor_with_options(
            &endpoints(&asr, &llm),
            UiContext::plain_for_tests(80),
            DoctorOutput::Json,
            options(tmp.path(), missing_task(&tmp)),
        )
        .await
        .unwrap();

        assert_eq!(status(&report, ASR_ROW), CheckStatus::Fail);
        assert!(
            detail(&report, ASR_ROW).contains("rejected model `whisper-large-v3`"),
            "{report:?}"
        );
        assert_eq!(status(&report, LLM_ROW), CheckStatus::Fail);
        let llm_detail = detail(&report, LLM_ROW);
        assert!(
            llm_detail.contains("chat request with model `qwen3`"),
            "{llm_detail}"
        );
        assert!(
            llm_detail.contains("does not serve model `qwen3`"),
            "{llm_detail}"
        );
    }

    #[tokio::test]
    async fn asr_rejecting_the_key_names_where_the_key_came_from() {
        let asr = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&asr)
            .await;
        let cfg = AsrConfig {
            base_url: format!("{}/v1", asr.uri()),
            api_key: Some("sk-inline-test-key".into()),
            ..Default::default()
        };
        let client = AsrClient::new(cfg.clone()).unwrap();
        let verdict = check_asr(&client, &cfg).await;
        assert_eq!(verdict.status, CheckStatus::Fail);
        let detail = verdict.detail();
        assert!(detail.contains("HTTP 401/403"), "{detail}");
        assert!(
            detail.contains("`asr.api_key` in the config file"),
            "{detail}"
        );
        assert!(!detail.contains("sk-inline-test-key"), "{detail}");
    }

    fn probe(samples: usize, all_zero: bool, peak_rms: f32) -> MicProbe {
        MicProbe {
            device_name: "MacBook Pro Microphone".into(),
            peak_rms,
            ticks: 12,
            samples,
            all_zero,
        }
    }

    #[test]
    fn microphone_digital_silence_fails_and_a_quiet_signal_warns() {
        let verdict = |probe: MicProbe, macos: bool| {
            let verdict = microphone_verdict(&probe, macos);
            (verdict.status, verdict.detail())
        };
        // Every sample zero: a muted input or denied permission fails, with the settings pointer.
        let (status, detail) = verdict(probe(16_000, true, 0.0), true);
        assert_eq!(status, CheckStatus::Fail);
        assert!(detail.contains("every sample zero"), "{detail}");
        assert!(
            detail.contains("System Settings → Privacy & Security → Microphone"),
            "{detail}"
        );
        let (_, other_os) = verdict(probe(16_000, true, 0.0), false);
        assert!(!other_os.contains("System Settings"), "{other_os}");

        // No samples at all fails too.
        let (status, _) = verdict(probe(0, true, 0.0), true);
        assert_eq!(status, CheckStatus::Fail);

        // Quiet but not exactly zero (a silent room): a warning only.
        let (status, detail) = verdict(probe(16_000, false, 0.0002), true);
        assert_eq!(status, CheckStatus::Warn);
        assert!(detail.contains("near-silent"), "{detail}");

        // A live signal passes.
        let (status, _) = verdict(probe(16_000, false, 0.05), true);
        assert_eq!(status, CheckStatus::Pass);
    }

    #[test]
    fn configuration_row_names_the_source_and_overrides_but_never_values() {
        let overrides = taskvoice_env_overrides([
            ("TASKVOICE_LLM_API_KEY".into(), "sk-secret-override".into()),
            ("TASKVOICE_ASR_MODEL".into(), "whisper-secret-model".into()),
            ("TASKVOICE_NOTIFY".into(), " ".into()),
            ("OPENAI_API_KEY".into(), "sk-other".into()),
        ]);
        assert_eq!(overrides, ["TASKVOICE_ASR_MODEL", "TASKVOICE_LLM_API_KEY"]);

        let file = PathBuf::from("/home/me/.config/taskvoice/config.toml");
        let mut opts = options(Path::new("/unused"), TaskwarriorClient::default());
        opts.config_source = ConfigSource::File(file.clone());
        opts.env_overrides = overrides;
        let verdict = configuration_check(&opts);
        let detail = verdict.detail();
        assert_eq!(verdict.status, CheckStatus::Pass, "{detail}");
        assert!(
            detail.contains(&format!("using {}", file.display())),
            "{detail}"
        );
        assert!(
            detail.contains("TASKVOICE_ASR_MODEL, TASKVOICE_LLM_API_KEY"),
            "{detail}"
        );
        assert!(!detail.contains("secret"), "{detail}");
        assert!(verdict.steps.is_empty(), "{:?}", verdict.steps);

        // Built-in defaults: no server is set up, which is a warning with `init` as the
        // way out, next to the step for the warnings.
        opts.config_source = ConfigSource::Defaults {
            default_path: file.clone(),
        };
        opts.configured = ConfiguredServers::default();
        opts.env_overrides = Vec::new();
        opts.config_warnings =
            vec!["key `llm.modle` in config.toml is not a taskvoice setting and is ignored".into()];
        let verdict = configuration_check(&opts);
        let detail = verdict.detail();
        assert_eq!(verdict.status, CheckStatus::Warn);
        assert!(detail.contains("built-in defaults are in use"), "{detail}");
        assert!(detail.contains(&file.display().to_string()), "{detail}");
        assert!(detail.contains("no TASKVOICE_* overrides"), "{detail}");
        assert!(detail.contains("1 warning(s): key `llm.modle`"), "{detail}");
        let commands: Vec<_> = verdict
            .steps
            .iter()
            .filter_map(|step| step.command.as_deref())
            .collect();
        assert_eq!(commands, ["taskvoice init", "taskvoice config edit"]);
    }

    #[test]
    fn only_variables_that_override_a_setting_count_as_overrides() {
        let overrides = taskvoice_env_overrides([
            ("TASKVOICE_CONFIG".into(), "/tmp/config.toml".into()),
            ("TASKVOICE_DOCTOR_SKIP_MIC".into(), "1".into()),
            ("TASKVOICE_STATE_DIR".into(), "/tmp/state".into()),
            ("TASKVOICE_TASK_BIN".into(), "/usr/bin/task".into()),
            ("TASKVOICE_WORKER_INSTRUCTIONS".into(), "x".into()),
            ("TASKVOICE_LLM_MODEL".into(), "qwen3".into()),
            ("TASKVOICE_MEETING_DIR".into(), "".into()),
        ]);
        assert_eq!(overrides, ["TASKVOICE_LLM_MODEL", "TASKVOICE_MEETING_DIR"]);
    }

    #[test]
    fn a_file_without_server_settings_warns_and_points_to_init() {
        let mut opts = options(Path::new("/unused"), TaskwarriorClient::default());
        opts.configured = ConfiguredServers::default();
        let verdict = configuration_check(&opts);
        assert_eq!(verdict.status, CheckStatus::Warn);
        assert!(
            verdict
                .summary
                .contains("no speech or language model server is set up"),
            "{}",
            verdict.summary
        );
        assert_eq!(verdict.steps.len(), 1, "{:?}", verdict.steps);
        assert_eq!(verdict.steps[0].command.as_deref(), Some("taskvoice init"));

        // A broken `.taskvoice.toml` and unapproved repository text each get their own step.
        opts.configured = ConfiguredServers {
            asr: false,
            llm: true,
        };
        opts.repository_warnings = vec!["`.taskvoice.toml` in /repo could not be parsed".into()];
        opts.unapproved_repository_text =
            vec!["Not sent to your models: the instructions from /repo/.taskvoice.toml".into()];
        let verdict = configuration_check(&opts);
        assert_eq!(verdict.status, CheckStatus::Warn);
        assert!(
            verdict.summary.contains("2 warning(s)"),
            "{}",
            verdict.summary
        );
        assert_eq!(verdict.steps.len(), 2, "{:?}", verdict.steps);
        assert_eq!(verdict.steps[0].command, None);
        assert_eq!(verdict.steps[1].command.as_deref(), Some("taskvoice trust"));
    }

    #[tokio::test]
    async fn a_text_only_setup_passes_with_voice_marked_as_not_set_up() {
        let llm = healthy_llm().await;
        let tmp = TempDir::new().unwrap();
        let mut cfg = Config::default();
        cfg.asr.base_url = crate::http::tests::closed_local_port_url();
        cfg.llm.base_url = format!("{}/v1", llm.uri());
        let mut opts = options(tmp.path(), missing_task(&tmp));
        opts.configured = ConfiguredServers {
            asr: false,
            llm: true,
        };

        let report = run_doctor_with_options(
            &cfg,
            UiContext::plain_for_tests(80),
            DoctorOutput::Json,
            opts,
        )
        .await
        .unwrap();

        let asr = row(&report, ASR_ROW);
        assert_eq!(asr.status, CheckStatus::Skip, "{asr:?}");
        assert!(!asr.required);
        assert!(asr.detail.contains("not set up"), "{asr:?}");
        assert!(asr.detail.contains("taskvoice init"), "{asr:?}");
        assert!(asr.next_steps.is_empty(), "{asr:?}");
        // Without voice capture the microphone does not matter, whatever the flags say.
        let mic = row(&report, MICROPHONE_ROW);
        assert_eq!(mic.status, CheckStatus::Skip);
        assert!(
            mic.detail.contains("voice capture is not set up"),
            "{mic:?}"
        );
        assert!(!mic.required);
        let llm_row = row(&report, LLM_ROW);
        assert_eq!(llm_row.status, CheckStatus::Pass);
        assert!(llm_row.required);
        // Only the missing Taskwarrior fails.
        assert_eq!(report.failure_count(), 1, "{report:?}");
        assert_eq!(status(&report, TASKWARRIOR_ROW), CheckStatus::Fail);
    }

    #[tokio::test]
    async fn a_setup_without_servers_passes_with_both_marked_as_not_set_up() {
        let tmp = TempDir::new().unwrap();
        let mut cfg = Config::default();
        cfg.asr.base_url = crate::http::tests::closed_local_port_url();
        cfg.llm.base_url = crate::http::tests::closed_local_port_url();
        let mut opts = options(tmp.path(), missing_task(&tmp));
        opts.configured = ConfiguredServers::default();
        opts.integrations = IntegrationStatus {
            agents: vec!["Claude Code", "Codex"],
            ..Default::default()
        };

        let report = run_doctor_with_options(
            &cfg,
            UiContext::plain_for_tests(80),
            DoctorOutput::Json,
            opts,
        )
        .await
        .unwrap();

        for name in [MICROPHONE_ROW, ASR_ROW, LLM_ROW] {
            assert_eq!(status(&report, name), CheckStatus::Skip, "{report:?}");
            assert!(!row(&report, name).required);
        }
        assert_eq!(status(&report, CONFIG_ROW), CheckStatus::Warn);
        assert_eq!(commands(row(&report, CONFIG_ROW)), ["taskvoice init"]);
        let integrations = row(&report, INTEGRATIONS_ROW);
        assert_eq!(integrations.status, CheckStatus::Pass);
        assert!(
            integrations.detail.contains("Claude Code, Codex"),
            "{integrations:?}"
        );
        assert_eq!(report.failure_count(), 1, "only Taskwarrior: {report:?}");
    }

    #[tokio::test]
    async fn a_configured_server_that_refuses_fails_naming_its_address_once() {
        let tmp = TempDir::new().unwrap();
        let address = crate::http::tests::closed_local_port_url();
        let authority = address
            .trim_start_matches("http://")
            .trim_end_matches("/v1")
            .to_string();
        let mut cfg = Config::default();
        cfg.asr.base_url = address.clone();
        cfg.llm.base_url = address;
        let mut opts = options(tmp.path(), missing_task(&tmp));
        opts.configured = ConfiguredServers {
            asr: true,
            llm: false,
        };

        let report = run_doctor_with_options(
            &cfg,
            UiContext::plain_for_tests(80),
            DoctorOutput::Json,
            opts,
        )
        .await
        .unwrap();

        let asr = row(&report, ASR_ROW);
        assert_eq!(asr.status, CheckStatus::Fail, "{asr:?}");
        assert!(asr.required);
        assert_eq!(asr.summary.matches(&authority).count(), 1, "{asr:?}");
        assert!(!asr.detail.contains("attempts"), "sent once: {asr:?}");
        assert_eq!(
            commands(asr),
            ["taskvoice config set asr.base_url ADDRESS"],
            "{asr:?}"
        );
        assert!(asr.detail.contains("start your local server"), "{asr:?}");
        // The language model nobody configured is not blamed for the same refusal.
        assert_eq!(status(&report, LLM_ROW), CheckStatus::Skip);
        // Voice capture is set up, so the microphone matters (here skipped by the flag).
        let mic = row(&report, MICROPHONE_ROW);
        assert!(mic.required);
        assert_eq!(mic.detail, "skipped (--skip-mic)");
    }

    #[tokio::test]
    async fn skip_flags_leave_both_servers_alone() {
        let asr = healthy_asr().await;
        let llm = healthy_llm().await;
        let tmp = TempDir::new().unwrap();
        let mut opts = options(tmp.path(), missing_task(&tmp));
        opts.skip_asr = true;
        opts.skip_llm = true;

        let report = run_doctor_with_options(
            &endpoints(&asr, &llm),
            UiContext::plain_for_tests(80),
            DoctorOutput::Json,
            opts,
        )
        .await
        .unwrap();

        assert_eq!(detail(&report, ASR_ROW), "skipped (--skip-asr)");
        assert_eq!(detail(&report, LLM_ROW), "skipped (--skip-llm)");
        assert_eq!(status(&report, ASR_ROW), CheckStatus::Skip);
        assert_eq!(status(&report, LLM_ROW), CheckStatus::Skip);
        assert!(asr.received_requests().await.unwrap().is_empty());
        assert!(llm.received_requests().await.unwrap().is_empty());
        let json = serde_json::to_value(&report).unwrap();
        let asr_json = &json["checks"][3];
        assert_eq!(asr_json["name"], ASR_ROW);
        assert_eq!(asr_json["status"], "skip");
        assert_eq!(asr_json["required"], true);
        assert!(asr_json["next_steps"].as_array().unwrap().is_empty());
        assert!(asr_json.get("summary").is_none());
    }

    #[tokio::test]
    async fn every_problem_gets_a_next_step_and_failures_come_first() {
        let tmp = TempDir::new().unwrap();
        crate::recovery::store::save_failed_audio(tmp.path(), b"RIFF-one").unwrap();
        let mut cfg = Config::default();
        cfg.asr.base_url = crate::http::tests::closed_local_port_url();
        cfg.llm.base_url = crate::http::tests::closed_local_port_url();
        let report = run_doctor_with_options(
            &cfg,
            UiContext::plain_for_tests(80),
            DoctorOutput::Json,
            options(tmp.path(), missing_task(&tmp)),
        )
        .await
        .unwrap();

        for check in &report.checks {
            if matches!(check.status, CheckStatus::Fail | CheckStatus::Warn) {
                assert!(!check.next_steps.is_empty(), "{check:?}");
            }
        }
        let task_install = if cfg!(target_os = "macos") {
            "brew install task"
        } else {
            "sudo apt install taskwarrior"
        };
        assert_eq!(commands(row(&report, TASKWARRIOR_ROW)), [task_install]);
        assert_eq!(
            commands(row(&report, RETRY_ROW)),
            ["taskvoice inbox --list"]
        );

        let lines = render_next_steps(&report.checks, RenderEnv::plain(80));
        let text = lines.join("\n");
        assert!(text.contains("Next steps"), "{text}");
        let taskwarrior = text.find("Taskwarrior: ").unwrap();
        let retry = text.find("Captures to retry: ").unwrap();
        assert!(taskwarrior < retry, "failures first: {text}");
        assert!(
            lines.iter().any(|line| line.trim() == task_install),
            "{text}"
        );
        assert!(
            lines
                .iter()
                .all(|line| UnicodeWidthStr::width(line.as_str()) <= 80),
            "{text}"
        );

        // Nothing to do, nothing printed.
        let quiet = vec![DoctorCheckResult::new(
            "Synthetic",
            CheckStatus::Pass,
            "fine",
        )];
        assert!(render_next_steps(&quiet, RenderEnv::plain(80)).is_empty());
    }

    #[test]
    fn integrations_never_warn_about_something_unused() {
        let verdict = integrations_check(&IntegrationStatus::default());
        assert_eq!(verdict.status, CheckStatus::Skip);
        assert!(verdict.steps.is_empty());
        assert!(
            verdict.summary.contains("taskvoice install kitty"),
            "{}",
            verdict.summary
        );

        let verdict = integrations_check(&IntegrationStatus {
            kitty_conf_configured: true,
            ..Default::default()
        });
        assert_eq!(verdict.status, CheckStatus::Pass, "{}", verdict.summary);

        let verdict = integrations_check(&IntegrationStatus {
            kitty_conf_configured: true,
            kitty_key_advice: Some(
                "~/.config/kitty/kitty.conf:3 maps taskvoice to `ctrl+shift+v`, which is Kitty's paste. To get it back, change it".into(),
            ),
            ..Default::default()
        });
        assert_eq!(verdict.status, CheckStatus::Warn);
        assert_eq!(verdict.steps.len(), 1);
        assert!(
            verdict.detail().contains("kitty.conf:3"),
            "{}",
            verdict.detail()
        );
    }

    #[tokio::test]
    async fn doctor_shows_configuration_retry_and_worker_rows() {
        let asr = healthy_asr().await;
        let llm = healthy_llm().await;
        let tmp = TempDir::new().unwrap();
        let mut opts = options(tmp.path(), missing_task(&tmp));
        opts.config_warnings = vec!["`.taskvoice.toml` in /repo could not be parsed".into()];
        opts.env_overrides = vec!["TASKVOICE_ASR_BASE_URL".into()];

        let fresh = run_doctor_with_options(
            &endpoints(&asr, &llm),
            UiContext::plain_for_tests(80),
            DoctorOutput::Json,
            opts.clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            fresh
                .checks
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            [
                CONFIG_ROW,
                TASKWARRIOR_ROW,
                MICROPHONE_ROW,
                ASR_ROW,
                LLM_ROW,
                RETRY_ROW,
                WORKER_ROW,
                INTEGRATIONS_ROW,
                TIMEWARRIOR_ROW
            ]
        );
        // Without a working Taskwarrior there is no hook folder to look in.
        assert_eq!(status(&fresh, TIMEWARRIOR_ROW), CheckStatus::Skip);
        assert_eq!(status(&fresh, CONFIG_ROW), CheckStatus::Warn);
        assert!(detail(&fresh, CONFIG_ROW).contains("`.taskvoice.toml` in /repo"));
        assert!(detail(&fresh, CONFIG_ROW).contains("TASKVOICE_ASR_BASE_URL"));
        assert_eq!(status(&fresh, RETRY_ROW), CheckStatus::Pass);
        assert_eq!(detail(&fresh, RETRY_ROW), "none waiting");
        assert_eq!(status(&fresh, WORKER_ROW), CheckStatus::Pass);
        assert!(detail(&fresh, WORKER_ROW).contains("no hotkey captures yet"));

        // Two failed captures and a worker run that logged an error.
        crate::recovery::store::save_failed_audio(tmp.path(), b"RIFF-one").unwrap();
        crate::recovery::store::save_failed_audio(tmp.path(), b"RIFF-two").unwrap();
        let log = worker_log_path(tmp.path());
        fs::write(
            &log,
            "2026-12-03T08:00:00.000+01:00 [pid 13] INFO worker started\n\
             2026-12-03T08:00:02.000+01:00 [pid 13] ERROR taskwarrior binary `task` not found\n",
        )
        .unwrap();
        let after = run_doctor_with_options(
            &endpoints(&asr, &llm),
            UiContext::plain_for_tests(80),
            DoctorOutput::Json,
            opts,
        )
        .await
        .unwrap();
        assert_eq!(status(&after, RETRY_ROW), CheckStatus::Warn);
        assert_eq!(
            detail(&after, RETRY_ROW),
            "2 failed captures wait: run `taskvoice inbox --list`"
        );
        assert_eq!(status(&after, WORKER_ROW), CheckStatus::Warn);
        let worker = detail(&after, WORKER_ROW);
        assert!(
            worker.contains("taskwarrior binary `task` not found"),
            "{worker}"
        );
        assert!(worker.contains("2026-12-03T08:00:02"), "{worker}");
        assert!(worker.contains(&log.display().to_string()), "{worker}");
    }

    #[test]
    fn doctor_flags_pasted_secret_in_api_key_env_and_lists_blank_clearing_overrides() {
        let diag = check_missing_api_key_env(ProviderSection::Llm, None, Some("sk-proj-secret123"))
            .unwrap()
            .detail();
        assert!(!diag.contains("sk-proj-secret123"));
        assert!(diag.contains("api_key_env"));

        let vars = vec![
            (OsString::from("TASKVOICE_INBOX_TAG"), OsString::from("")),
            (OsString::from("TASKVOICE_ASR_MODEL"), OsString::from("")),
        ];
        assert_eq!(
            taskvoice_env_overrides(vars),
            vec!["TASKVOICE_INBOX_TAG".to_string()]
        );
    }
}
