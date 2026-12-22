//! `taskvoice doctor`: a checklist that exercises each dependency the way a capture would and
//! says what to change when one fails. The rows are the configuration, the Taskwarrior binary
//! and data store, the microphone, the ASR endpoint, the LLM's JSON mode, captures waiting in
//! `failed/`, the hotkey worker's last run, and the Kitty and MCP integrations.
//!
//! The ASR and LLM checks send real requests with the configured model (a one-second silent WAV
//! and a minimal JSON-mode chat request); the microphone check opens the input device unless
//! `--skip-mic` is given. Doctor reads state but does not change it: no task is written and no
//! file in the state directory is created or removed. The live checklist is drawn on stderr;
//! the final table, or the `--json` report, goes to stdout.

use std::ffi::OsString;
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;

use crate::asr::{AsrClient, AsrError};
use crate::audio::{MicProbe, encode_mono_wav_i16, probe_microphone};
use crate::config::{
    AsrConfig, Config, ConfigSource, LlmConfig, is_valid_env_var_name, looks_like_literal_secret,
};
use crate::http::{ConnectFailure, diagnostic_origin};
use crate::install::detect_integrations;
use crate::kitty;
use crate::llm::{LlmClient, LlmError};
use crate::poll_cancel_key;
use crate::recovery::failed_captures_hint;
use crate::recovery::store::count_failed_captures;
use crate::taskwarrior::{FALLBACK_TASK_DIRS, TASK_BIN_ENV, TaskwarriorClient, TaskwarriorError};
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::render_doctor_checks;
use crate::ui::{TerminalGuard, UiContext};
use crate::worker_log::{last_run_error, worker_log_path};

/// Row names, in the order the rows appear (also the `name` of each check in `--json`).
pub const CONFIG_ROW: &str = "Configuration";
pub const TASKWARRIOR_ROW: &str = "Taskwarrior";
pub const MICROPHONE_ROW: &str = "Microphone";
pub const ASR_ROW: &str = "ASR endpoint";
pub const LLM_ROW: &str = "LLM + JSON";
pub const RETRY_ROW: &str = "Captures to retry";
pub const WORKER_ROW: &str = "Hotkey worker";
pub const INTEGRATIONS_ROW: &str = "Integrations";

/// Length and sample rate of the silent clip the ASR check sends for transcription.
const ASR_PROBE_SECS: u32 = 1;
const ASR_PROBE_SAMPLE_RATE: u32 = 16_000;

/// How long the microphone check listens at most.
const MIC_PROBE_DURATION: Duration = Duration::from_millis(1600);

/// Peak RMS below which a microphone that delivered a non-zero signal counts as near-silent.
const QUIET_MIC_RMS: f32 = 0.001;

/// What `doctor` checks besides the configuration itself, and what it reports about it.
#[derive(Debug, Clone)]
pub struct DoctorOptions {
    pub skip_mic: bool,
    /// The Taskwarrior client to check; `None` uses [`TaskwarriorClient::default`].
    pub taskwarrior: Option<TaskwarriorClient>,
    /// Where the configuration was loaded from.
    pub config_source: ConfigSource,
    /// Warnings from loading the configuration and the repository's `.taskvoice.toml`. `doctor`
    /// shows them in its configuration row, so the caller must not print them as well.
    pub config_warnings: Vec<String>,
    /// Names of the `TASKVOICE_*` environment variables in effect (see
    /// [`taskvoice_env_overrides`]).
    pub env_overrides: Vec<String>,
    pub state_dir: PathBuf,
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
}

/// One row of the report, as printed by `doctor --json`.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorCheckResult {
    /// The row name (one of the `*_ROW` constants).
    pub name: String,
    /// `pass`, `warn` or `fail`.
    pub status: CheckStatus,
    pub detail: String,
}

/// The finished checklist, printed as JSON by `doctor --json`.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    /// True when no check failed; warnings do not count as failures.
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
    pub fn check(&self, name: &str) -> Option<&DoctorCheckResult> {
        self.checks.iter().find(|c| c.name == name)
    }
}

/// Names (never values) of active `TASKVOICE_*` overrides among `vars`, sorted.
/// Includes the three variables whose blank value deliberately clears a config setting.
pub fn taskvoice_env_overrides(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<String> {
    const CLEAR_ON_BLANK: &[&str] = &[
        "TASKVOICE_INBOX_TAG",
        "TASKVOICE_LLM_INSTRUCTIONS",
        "TASKVOICE_MEETING_DIR",
    ];
    let mut names: Vec<String> = vars
        .into_iter()
        .filter_map(|(name, value)| {
            let name = name.into_string().ok()?;
            if !name.starts_with("TASKVOICE_") {
                return None;
            }
            let non_blank = !value.to_string_lossy().trim().is_empty();
            (non_blank || CLEAR_ON_BLANK.contains(&name.as_str())).then_some(name)
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

fn check_missing_api_key_env(
    resolved_key: Option<String>,
    api_key_env: Option<&str>,
) -> Option<String> {
    if resolved_key.is_some() {
        return None;
    }
    let env_name = api_key_env.map(str::trim).filter(|s| !s.is_empty())?;
    if !is_valid_env_var_name(env_name) {
        return Some(
            "api_key_env is not a valid environment variable name — move a literal key to api_key or run `taskvoice init`"
                .into(),
        );
    }
    if looks_like_literal_secret(env_name) {
        return Some(
            "the configured API key variable is unset. Check api_key_env or run `taskvoice init`"
                .into(),
        );
    }
    Some(format!(
        "env var `{env_name}` is not set (export {env_name}=... or run `taskvoice init`)"
    ))
}

fn new_row(rows: &mut Vec<DoctorCheckResult>, label: &str) -> usize {
    rows.push(DoctorCheckResult {
        name: label.into(),
        status: CheckStatus::Pending,
        detail: "waiting…".into(),
    });
    rows.len() - 1
}

fn set_row(row: &mut DoctorCheckResult, (status, detail): (CheckStatus, String)) {
    row.status = status;
    row.detail = detail;
}

/// Run the live diagnostic checklist (`taskvoice doctor`) with an injectable Taskwarrior client
/// and optional `--skip-mic`. Every row is found through the index returned when it was added,
/// so adding or reordering rows cannot make one check write into another's row.
pub async fn run_doctor_with_options(
    cfg: &Config,
    ui: UiContext,
    json_output: bool,
    opts: DoctorOptions,
) -> anyhow::Result<DoctorReport> {
    let mut rows = Vec::new();
    let config_row = new_row(&mut rows, CONFIG_ROW);
    let tw_row = new_row(&mut rows, TASKWARRIOR_ROW);
    let mic_row = new_row(&mut rows, MICROPHONE_ROW);
    let asr_row = new_row(&mut rows, ASR_ROW);
    let llm_row = new_row(&mut rows, LLM_ROW);
    let retry_row = new_row(&mut rows, RETRY_ROW);
    let worker_row = new_row(&mut rows, WORKER_ROW);
    let integrations_row = new_row(&mut rows, INTEGRATIONS_ROW);

    let mut guard = if !json_output && ui.is_tty {
        Some(TerminalGuard::enter(ui)?)
    } else {
        None
    };

    let mut renderer = if !json_output && ui.is_tty {
        Some(InlineRenderer::new(ui))
    } else {
        None
    };
    let mut tick = 0usize;

    // Which configuration is in effect, and what was wrong with it.
    set_row(
        &mut rows[config_row],
        configuration_check(
            &opts.config_source,
            &opts.config_warnings,
            &opts.env_overrides,
        ),
    );

    // Taskwarrior binary, version & rc/store readiness
    rows[tw_row].status = CheckStatus::Running;
    rows[tw_row].detail = "checking `task`…".into();
    let tw = opts.taskwarrior.unwrap_or_default();
    let Some(tw_check) = run_with_spinner(&mut renderer, &rows, &mut tick, ui, async {
        tokio::task::spawn_blocking(move || {
            (tw.version(), tw.check_ready(), tw.resolved_bin_path())
        })
        .await
    })
    .await
    else {
        cleanup_doctor(&mut renderer, &mut guard);
        anyhow::bail!("doctor cancelled");
    };
    set_row(&mut rows[tw_row], taskwarrior_check(tw_check));

    // Microphone capture & signal check
    if opts.skip_mic {
        rows[mic_row].status = CheckStatus::Warn;
        rows[mic_row].detail = "skipped (--skip-mic)".into();
    } else {
        rows[mic_row].status = CheckStatus::Running;
        rows[mic_row].detail = "sampling microphone…".into();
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
            anyhow::bail!("doctor cancelled");
        };

        set_row(
            &mut rows[mic_row],
            match mic_res {
                Ok(Ok(probe)) => microphone_verdict(&probe, cfg!(target_os = "macos")),
                Ok(Err(e)) => (CheckStatus::Fail, e.to_string()),
                Err(e) => (CheckStatus::Fail, format!("mic probe panicked: {e}")),
            },
        );
    }

    // ASR: transcribe a short clip with the configured model, as a capture would.
    rows[asr_row].status = CheckStatus::Running;
    rows[asr_row].detail = format!(
        "transcribing a test clip via {}…",
        diagnostic_origin(&cfg.asr.base_url)
    );
    if let Some(env_err) =
        check_missing_api_key_env(cfg.asr.resolve_api_key(), cfg.asr.api_key_env.as_deref())
    {
        set_row(&mut rows[asr_row], (CheckStatus::Fail, env_err));
    } else {
        let asr_cfg = cfg.asr.clone();
        let Some(asr_res) = run_with_spinner(&mut renderer, &rows, &mut tick, ui, async move {
            match AsrClient::new(asr_cfg.clone()) {
                Ok(client) => check_asr(&client, &asr_cfg).await,
                Err(e) => (CheckStatus::Fail, e.to_string()),
            }
        })
        .await
        else {
            cleanup_doctor(&mut renderer, &mut guard);
            anyhow::bail!("doctor cancelled");
        };
        set_row(&mut rows[asr_row], asr_res);
    }

    // LLM: a minimal chat request with the configured model, checked for JSON compliance.
    rows[llm_row].status = CheckStatus::Running;
    rows[llm_row].detail = format!("testing JSON mode on {}…", cfg.llm.model);
    if let Some(env_err) =
        check_missing_api_key_env(cfg.llm.resolve_api_key(), cfg.llm.api_key_env.as_deref())
    {
        set_row(&mut rows[llm_row], (CheckStatus::Fail, env_err));
    } else {
        let llm_cfg = cfg.llm.clone();
        let Some(llm_res) = run_with_spinner(&mut renderer, &rows, &mut tick, ui, async move {
            match LlmClient::new(llm_cfg.clone()) {
                Ok(client) => check_llm(&client, &llm_cfg).await,
                Err(e) => (CheckStatus::Fail, e.to_string()),
            }
        })
        .await
        else {
            cleanup_doctor(&mut renderer, &mut guard);
            anyhow::bail!("doctor cancelled");
        };
        set_row(&mut rows[llm_row], llm_res);
    }

    set_row(&mut rows[retry_row], failed_captures_check(&opts.state_dir));
    set_row(&mut rows[worker_row], hotkey_worker_check(&opts.state_dir));

    // Kitty, shell & Antigravity integration status
    let status = detect_integrations();
    let mut parts = Vec::new();
    if kitty::is_kitty() {
        if kitty::is_tmux() {
            parts.push("Kitty inside tmux (OS notifications fallback)".to_string());
        } else {
            parts.push("running inside Kitty (OSC 99 ready)".to_string());
        }
    } else if status.kitty_conf_configured {
        parts.push("kitty.conf bound".to_string());
    } else {
        parts.push("Kitty binding not yet installed (`taskvoice install kitty`)".to_string());
    }
    if status.agy_mcp_configured {
        parts.push("agy MCP registered".to_string());
    } else {
        parts.push("agy MCP optional (`taskvoice install agy`)".to_string());
    }
    let integrations_status = if kitty::is_kitty() || status.kitty_conf_configured {
        CheckStatus::Pass
    } else {
        CheckStatus::Warn
    };
    set_row(
        &mut rows[integrations_row],
        (integrations_status, parts.join(" · ")),
    );

    cleanup_doctor(&mut renderer, &mut guard);

    let report = DoctorReport::finish(rows)?;
    let mut out = io::stdout().lock();
    if json_output {
        writeln!(out, "{}", serde_json::to_string_pretty(&report)?)?;
    } else {
        for line in render_doctor_checks(
            &report.checks,
            0,
            ui.stdout_color,
            false,
            ui.current_width(),
        ) {
            writeln!(out, "{line}")?;
        }
    }

    Ok(report)
}

/// The configuration row: the file in use (or that built-in defaults are), the `TASKVOICE_*`
/// overrides in effect by name, and the warnings from loading the configuration. Warnings
/// make it a warning, and so does running on built-in defaults.
fn configuration_check(
    source: &ConfigSource,
    warnings: &[String],
    env_overrides: &[String],
) -> (CheckStatus, String) {
    let mut status = CheckStatus::Pass;
    let mut parts = Vec::new();
    match source {
        ConfigSource::File(path) => parts.push(format!("using {}", path.display())),
        ConfigSource::Defaults { default_path } => {
            status = CheckStatus::Warn;
            parts.push(format!(
                "no config file at {}, so built-in defaults are in use (local servers on 127.0.0.1) — run `taskvoice init` to create one",
                default_path.display()
            ));
        }
    }
    if env_overrides.is_empty() {
        parts.push("no TASKVOICE_* overrides".to_string());
    } else {
        parts.push(format!("overridden by {}", env_overrides.join(", ")));
    }
    if !warnings.is_empty() {
        status = CheckStatus::Warn;
        parts.push(format!(
            "{} warning(s): {}",
            warnings.len(),
            warnings.join("; ")
        ));
    }
    (status, parts.join(" · "))
}

type TaskwarriorProbe = (
    Result<String, TaskwarriorError>,
    Result<(), TaskwarriorError>,
    Option<PathBuf>,
);

fn taskwarrior_check(
    probe: Result<TaskwarriorProbe, tokio::task::JoinError>,
) -> (CheckStatus, String) {
    let at = |path: &Option<PathBuf>| {
        path.as_ref()
            .map(|p| format!(" · {}", p.display()))
            .unwrap_or_default()
    };
    match probe {
        Ok((Ok(ver), Ok(()), path)) => (
            CheckStatus::Pass,
            format!("task {ver} (ready){}", at(&path)),
        ),
        Ok((Ok(ver), Err(e), path)) => (
            CheckStatus::Fail,
            format!(
                "task {ver} installed{}, but store not initialized ({e}) — run `task` once to create ~/.taskrc",
                at(&path)
            ),
        ),
        Ok((Err(e @ TaskwarriorError::NotFound { .. }), _, _)) => (
            CheckStatus::Fail,
            format!(
                "{e} — install Taskwarrior (`brew install task` on macOS, `sudo apt install taskwarrior` on Debian/Ubuntu) or set `{TASK_BIN_ENV}` to its path (searched PATH, then {})",
                FALLBACK_TASK_DIRS.join(", ")
            ),
        ),
        Ok((Err(e), _, path)) => (
            CheckStatus::Fail,
            format!("{e}{} (install Taskwarrior 3.x or 2.x)", at(&path)),
        ),
        Err(e) => (CheckStatus::Fail, format!("task check failed: {e}")),
    }
}

/// Judge a microphone probe. Only exact digital silence (every sample zero, or no samples at
/// all) fails: that is what a muted input or a denied microphone permission delivers. A quiet
/// but non-zero signal is a warning, since a silent room is quiet too.
fn microphone_verdict(probe: &MicProbe, macos: bool) -> (CheckStatus, String) {
    let dev = &probe.device_name;
    let permission = if macos {
        "; on macOS allow your terminal in System Settings → Privacy & Security → Microphone"
    } else {
        ""
    };
    if probe.samples == 0 {
        return (
            CheckStatus::Fail,
            format!(
                "{dev} opened but delivered no audio in {:.1}s — check that it is connected and not held by another app{permission}",
                MIC_PROBE_DURATION.as_secs_f64()
            ),
        );
    }
    if probe.all_zero {
        return (
            CheckStatus::Fail,
            format!(
                "{dev} delivered only digital silence (every sample zero): the input is muted or microphone access is denied — unmute it{permission}"
            ),
        );
    }
    if probe.peak_rms < QUIET_MIC_RMS {
        return (
            CheckStatus::Warn,
            format!(
                "{dev} opened, near-silent (peak RMS {:.4}) — speak during the check, or raise the input level",
                probe.peak_rms
            ),
        );
    }
    (
        CheckStatus::Pass,
        format!(
            "{dev} (live signal peak RMS {:.4}, {} ticks)",
            probe.peak_rms, probe.ticks
        ),
    )
}

/// Send a short silent WAV through the real transcription endpoint with the configured model.
/// Any transcript passes, an empty one included.
async fn check_asr(client: &AsrClient, cfg: &AsrConfig) -> (CheckStatus, String) {
    let url = diagnostic_origin(&client.transcriptions_url());
    let silence = vec![0.0_f32; (ASR_PROBE_SECS * ASR_PROBE_SAMPLE_RATE) as usize];
    let wav = match encode_mono_wav_i16(&silence, ASR_PROBE_SAMPLE_RATE) {
        Ok(wav) => wav,
        Err(e) => {
            return (
                CheckStatus::Fail,
                format!("could not build the test clip: {e}"),
            );
        }
    };
    match client.transcribe(wav, "audio.wav", &[]).await {
        Ok(_) | Err(AsrError::EmptyTranscript) => (
            CheckStatus::Pass,
            format!(
                "transcribed a {ASR_PROBE_SECS}s test clip via {url} · model {}",
                cfg.model
            ),
        ),
        Err(e) => (
            CheckStatus::Fail,
            format!(
                "sent a {ASR_PROBE_SECS}s silent WAV with model `{}`: {e} — {}",
                cfg.model,
                asr_fix(&e, cfg)
            ),
        ),
    }
}

/// What to change when the ASR check failed with `e`.
fn asr_fix(e: &AsrError, cfg: &AsrConfig) -> String {
    match e {
        AsrError::NotFound { .. } => not_found_fix("asr", &cfg.model),
        AsrError::HttpStatus { status, body, .. } => http_status_fix("asr", &cfg.model, *status, body),
        AsrError::Unauthorized { .. } => key_source(
            "asr",
            "TASKVOICE_ASR_API_KEY",
            cfg.api_key_env.as_deref(),
            cfg.api_key.as_deref(),
        ),
        AsrError::Timeout { .. } => {
            "raise `asr.timeout_secs` or check the server's load (a model still loading can take this long)"
                .to_string()
        }
        AsrError::ConnectionFailed { failure, .. } => connect_fix("asr", *failure),
        AsrError::InvalidResponse(_) => {
            "the server answered, but not with a transcript: check that `asr.base_url` points at the OpenAI-compatible API (it usually ends in `/v1`), not a web page"
                .to_string()
        }
        AsrError::EmptyTranscript => String::new(),
    }
}

/// Send the minimal JSON-mode chat request with the configured model.
async fn check_llm(client: &LlmClient, cfg: &LlmConfig) -> (CheckStatus, String) {
    match client.doctor_check().await {
        Ok(msg) => (
            CheckStatus::Pass,
            format!("{msg} via {}", diagnostic_origin(&client.chat_url())),
        ),
        Err(e) => (
            CheckStatus::Fail,
            format!(
                "sent a one-line chat request with model `{}`: {e} — {}",
                cfg.model,
                llm_fix(&e, cfg)
            ),
        ),
    }
}

/// What to change when the LLM check failed with `e`.
fn llm_fix(e: &LlmError, cfg: &LlmConfig) -> String {
    match e {
        LlmError::NotFound { .. } => not_found_fix("llm", &cfg.model),
        LlmError::HttpStatus { status, body, .. } => {
            http_status_fix("llm", &cfg.model, *status, body)
        }
        LlmError::Unauthorized { .. } => key_source(
            "llm",
            "TASKVOICE_LLM_API_KEY",
            cfg.api_key_env.as_deref(),
            cfg.api_key.as_deref(),
        ),
        LlmError::Timeout { .. } => {
            "raise `llm.timeout_secs`, use a faster model, or check the server's load".to_string()
        }
        LlmError::ConnectionFailed { failure, .. } => connect_fix("llm", *failure),
        LlmError::InvalidSchema(_) => format!(
            "the server answered, but model `{}` did not return the requested JSON object; taskvoice needs a model that follows JSON instructions — try another `llm.model`",
            cfg.model
        ),
    }
}

fn not_found_fix(section: &str, model: &str) -> String {
    format!(
        "either the path is wrong (check that `{section}.base_url` ends with the API prefix your server uses, usually `/v1`) or the server does not serve model `{model}` (check `{section}.model`)"
    )
}

fn http_status_fix(section: &str, model: &str, status: u16, body: &str) -> String {
    match status {
        405 => format!(
            "the path does not accept this request: check that `{section}.base_url` ends with the API prefix your server uses, usually `/v1`"
        ),
        400 | 422 if body.to_ascii_lowercase().contains("model") => format!(
            "the server rejected model `{model}`: set `{section}.model` to a model your server serves"
        ),
        400..=499 => format!(
            "the server refused the request: check `{section}.model` and that `{section}.base_url` is an OpenAI-compatible API"
        ),
        _ => "the server failed while handling the request: check its logs (a model that is not loaded often shows up this way)".to_string(),
    }
}

fn connect_fix(section: &str, failure: ConnectFailure) -> String {
    match failure {
        ConnectFailure::Refused { local: true } => {
            format!("start your local server, or correct the port in `{section}.base_url`")
        }
        ConnectFailure::Refused { local: false } => {
            format!("check the host and port in `{section}.base_url` and that the server is up")
        }
        ConnectFailure::NameResolution => {
            format!("check the host name in `{section}.base_url` and your network connection")
        }
        ConnectFailure::Tls => format!(
            "use `http://` in `{section}.base_url` if the server does not speak TLS; otherwise check its certificate"
        ),
        ConnectFailure::TimedOut => {
            format!("check `{section}.base_url`, your network or VPN, and any firewall")
        }
        ConnectFailure::Other => format!("check `{section}.base_url` and that the server is up"),
    }
}

/// Where the API key that was rejected came from, in the order `resolve_api_key` looks.
fn key_source(
    section: &str,
    override_var: &str,
    api_key_env: Option<&str>,
    api_key: Option<&str>,
) -> String {
    let is_set = |name: &str| std::env::var(name).is_ok_and(|v| !v.trim().is_empty());
    if is_set(override_var) {
        return format!("the key sent came from `{override_var}`; check its value");
    }
    if let Some(name) = api_key_env
        .map(str::trim)
        .filter(|name| is_valid_env_var_name(name) && is_set(name))
    {
        return format!(
            "the key sent came from environment variable `{name}` (`{section}.api_key_env`); check its value"
        );
    }
    if api_key.is_some_and(|key| !key.trim().is_empty()) {
        return format!(
            "the key sent is `{section}.api_key` in the config file; check it or run `taskvoice init`"
        );
    }
    format!(
        "no key was sent because none is configured: set `{section}.api_key_env` (or `{override_var}`), or run `taskvoice init`"
    )
}

fn failed_captures_check(state_dir: &Path) -> (CheckStatus, String) {
    match failed_captures_hint(count_failed_captures(state_dir)) {
        Some(hint) => (CheckStatus::Warn, hint),
        None => (CheckStatus::Pass, "none waiting".to_string()),
    }
}

fn hotkey_worker_check(state_dir: &Path) -> (CheckStatus, String) {
    let log = worker_log_path(state_dir);
    match last_run_error(state_dir) {
        Some(error) => (
            CheckStatus::Warn,
            format!(
                "the last hotkey capture logged an error at {}: {} — log: {}",
                error.timestamp,
                error.message,
                log.display()
            ),
        ),
        None if log.exists() => (
            CheckStatus::Pass,
            format!(
                "no error in the last hotkey capture (log: {})",
                log.display()
            ),
        ),
        None => (
            CheckStatus::Pass,
            "no hotkey captures yet (`taskvoice install hotkey` shows how to set one up)"
                .to_string(),
        ),
    }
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
        let frame = render_doctor_checks(rows, *tick, ui.color, ui.animations, ui.current_width());
        let _ = r.render(&frame);
    }
    if crate::termination_requested() {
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
                        let frame = render_doctor_checks(rows, *tick, ui.color, true, ui.current_width());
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
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn options(state_dir: &Path, taskwarrior: TaskwarriorClient) -> DoctorOptions {
        DoctorOptions {
            skip_mic: true,
            taskwarrior: Some(taskwarrior),
            config_source: ConfigSource::File(state_dir.join("config.toml")),
            config_warnings: Vec::new(),
            env_overrides: Vec::new(),
            state_dir: state_dir.to_path_buf(),
        }
    }

    fn status(report: &DoctorReport, name: &str) -> CheckStatus {
        report
            .check(name)
            .unwrap_or_else(|| panic!("no {name} row"))
            .status
    }

    fn detail<'a>(report: &'a DoctorReport, name: &str) -> &'a str {
        &report
            .check(name)
            .unwrap_or_else(|| panic!("no {name} row"))
            .detail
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
        crate::TEST_TERMINATION_REQUESTED.with(|flag| flag.set(true));
        let result = run_with_spinner(
            &mut None,
            &[],
            &mut tick,
            UiContext::plain_for_tests(80),
            async { true },
        )
        .await;
        crate::TEST_TERMINATION_REQUESTED.with(|flag| flag.set(false));
        assert!(result.is_none());
    }

    #[test]
    fn report_status_and_serialization_are_independent_of_display() {
        let row = |status| DoctorCheckResult {
            name: "Synthetic".into(),
            status,
            detail: "unrelated text saying fail".into(),
        };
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
            true,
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
        assert_eq!(status(&report, MICROPHONE_ROW), CheckStatus::Warn); // skipped mic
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
            true,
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
                base_url: "http://127.0.0.1:1/v1".into(),
                ..Default::default()
            },
            llm: LlmConfig {
                base_url: "http://127.0.0.1:1/v1".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let fail_report = run_doctor_with_options(
            &bad_cfg,
            UiContext::plain_for_tests(80),
            true,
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
            true,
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
            true,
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
            true,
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
        let (status, detail) = check_asr(&client, &cfg).await;
        assert_eq!(status, CheckStatus::Fail);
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
        // Every sample zero: a muted input or denied permission fails, with the settings pointer.
        let (status, detail) = microphone_verdict(&probe(16_000, true, 0.0), true);
        assert_eq!(status, CheckStatus::Fail);
        assert!(detail.contains("every sample zero"), "{detail}");
        assert!(
            detail.contains("System Settings → Privacy & Security → Microphone"),
            "{detail}"
        );
        let (_, other_os) = microphone_verdict(&probe(16_000, true, 0.0), false);
        assert!(!other_os.contains("System Settings"), "{other_os}");

        // No samples at all fails too.
        let (status, _) = microphone_verdict(&probe(0, true, 0.0), true);
        assert_eq!(status, CheckStatus::Fail);

        // Quiet but not exactly zero (a silent room): a warning only.
        let (status, detail) = microphone_verdict(&probe(16_000, false, 0.0002), true);
        assert_eq!(status, CheckStatus::Warn);
        assert!(detail.contains("near-silent"), "{detail}");

        // A live signal passes.
        let (status, _) = microphone_verdict(&probe(16_000, false, 0.05), true);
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
        let (status, detail) =
            configuration_check(&ConfigSource::File(file.clone()), &[], &overrides);
        assert_eq!(status, CheckStatus::Pass);
        assert!(
            detail.contains(&format!("using {}", file.display())),
            "{detail}"
        );
        assert!(
            detail.contains("TASKVOICE_ASR_MODEL, TASKVOICE_LLM_API_KEY"),
            "{detail}"
        );
        assert!(!detail.contains("secret"), "{detail}");

        let (status, detail) = configuration_check(
            &ConfigSource::Defaults {
                default_path: file.clone(),
            },
            &["key `llm.modle` in config.toml is not a taskvoice setting and is ignored".into()],
            &[],
        );
        assert_eq!(status, CheckStatus::Warn);
        assert!(detail.contains("built-in defaults are in use"), "{detail}");
        assert!(detail.contains(&file.display().to_string()), "{detail}");
        assert!(detail.contains("no TASKVOICE_* overrides"), "{detail}");
        assert!(detail.contains("1 warning(s): key `llm.modle`"), "{detail}");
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
            true,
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
                INTEGRATIONS_ROW
            ]
        );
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
            true,
            opts,
        )
        .await
        .unwrap();
        assert_eq!(status(&after, RETRY_ROW), CheckStatus::Warn);
        assert_eq!(
            detail(&after, RETRY_ROW),
            "2 failed captures waiting — run `taskvoice retry`"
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
        let diag = check_missing_api_key_env(None, Some("sk-proj-secret123")).unwrap();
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
