//! The user configuration (`config.toml`), its `TASKVOICE_*` environment overrides, the config
//! and state directory locations, and compatibility exports for the shared file helpers.
//!
//! Precedence, lowest to highest: built-in defaults, the config file (`--config`,
//! `TASKVOICE_CONFIG`, or `~/.config/taskvoice/config.toml`), then environment variables. A
//! repository's `.taskvoice.toml` is not read here; [`crate::context`] layers it on top per
//! capture.
//!
//! Invariants:
//! - Every section is `#[serde(default)]`, so a file that omits a table or key loads with the
//!   default, and a key added later never breaks an older file. Unknown keys are reported as
//!   warnings (`unknown_keys`), never as errors.
//! - Warnings and parse errors never contain a configured value: API keys may live in the file
//!   or the environment.
//! - Files under the state directory are written with [`write_private_file_atomic`] (`0600`,
//!   temporary file plus rename) and directories with [`ensure_private_dir`] (`0700`).

use std::fs;
use std::path::{Path, PathBuf};

use directories::BaseDirs;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use crate::state::{
    ensure_private_dir, open_private_append, write_file_atomic_preserving_mode,
    write_private_file_atomic,
};

#[derive(Debug, Error)]
pub enum ConfigError {
    /// No home directory is known for the current user, so the default config and state paths
    /// cannot be built.
    #[error("could not determine user home directory")]
    NoHomeDir,

    // The I/O error is the `source`, printed once as the cause, not repeated in the message.
    #[error("failed to read config file {path}")]
    ReadFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// The file is not valid TOML or a value has the wrong type. `message` carries the position
    /// and a safe diagnostic, never the offending source text.
    #[error("failed to parse config file {path}: {message}")]
    ParseFailed { path: PathBuf, message: String },

    #[error("failed to write config file {path}")]
    WriteFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// A value parsed but is not usable (currently only `behavior.default_due_time`).
    #[error("invalid `{key}` in {path}: expected {expected}")]
    InvalidValue {
        key: &'static str,
        value: String,
        path: PathBuf,
        expected: &'static str,
    },
}

/// The accepted form of `behavior.default_due_time`, for messages.
const TIME_OF_DAY_FORMS: &str = "HH:MM or HH:MM:SS on a 24-hour clock (e.g. \"18:00\")";

/// Where a loaded configuration came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSource {
    /// The file given with `--config` / `TASKVOICE_CONFIG`, or the default file.
    File(PathBuf),
    /// No file exists at the default path: built-in defaults, plus environment overrides.
    Defaults { default_path: PathBuf },
}

/// A configuration together with where it came from and what was wrong with it but did not stop
/// it from loading (unknown tables and keys, unreadable environment overrides).
#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub config: Config,
    pub source: ConfigSource,
    /// One line per problem, never containing a configured value.
    pub warnings: Vec<String>,
}

/// The whole `config.toml`. Each field is one table of the file.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    /// Domain terms that help recognition and spelling: sent in the ASR prompt and the LLM
    /// system prompt, together with the repository's own terms. Default empty.
    /// `TASKVOICE_VOCABULARY` (comma-separated) adds terms not already present
    /// (case-insensitively); it does not replace the list.
    #[serde(default)]
    pub vocabulary: Vec<String>,
    pub asr: AsrConfig,
    pub llm: LlmConfig,
    pub audio: AudioConfig,
    pub ui: UiConfig,
    pub behavior: BehaviorConfig,
    pub meeting: MeetingConfig,
}

/// `[asr]`: the OpenAI-compatible speech-to-text endpoint (`POST {base_url}/audio/transcriptions`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AsrConfig {
    /// API root, including any version prefix such as `/v1`. Default
    /// `http://127.0.0.1:8081/v1`. Env: `TASKVOICE_ASR_BASE_URL`.
    pub base_url: String,
    /// Literal API key. Used only when neither `TASKVOICE_ASR_API_KEY` nor the variable named by
    /// `api_key_env` is set (see [`AsrConfig::resolve_api_key`]). Default none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Name of an environment variable holding the API key; ignored when it is not a valid
    /// variable name. Default none. Env: `TASKVOICE_ASR_API_KEY_ENV`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Model name sent with every request. Default `whisper-large-v3`. Env: `TASKVOICE_ASR_MODEL`.
    pub model: String,
    /// Seconds allowed for one transcription, retries included, before the per-second-of-audio
    /// allowance is added; at least 5 s. Default 60. Env: `TASKVOICE_ASR_TIMEOUT_SECS`.
    pub timeout_secs: u64,
    /// Spoken-language hint sent as `language` (e.g. `en`); omitted when unset, letting the
    /// server detect it. Default none. Env: `TASKVOICE_ASR_LANGUAGE`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

impl Default for AsrConfig {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:8081/v1".to_string(),
            api_key: None,
            api_key_env: None,
            model: "whisper-large-v3".to_string(),
            timeout_secs: 60,
            language: None,
        }
    }
}

impl AsrConfig {
    /// The API key to send, first non-blank of: `TASKVOICE_ASR_API_KEY`, the variable named by
    /// `api_key_env`, `api_key`. `None` sends no `Authorization` header.
    pub fn resolve_api_key(&self) -> Option<String> {
        self.resolve_api_key_with(|k| std::env::var(k).ok())
    }

    pub fn resolve_api_key_with(
        &self,
        env_lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<String> {
        if let Some(val) = env_lookup("TASKVOICE_ASR_API_KEY")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            return Some(val);
        }
        if let Some(env_name) = self.api_key_env.as_deref().map(str::trim)
            && is_valid_env_var_name(env_name)
            && let Some(val) = env_lookup(env_name)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        {
            return Some(val);
        }
        self.api_key
            .as_deref()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    pub fn api_key_hint(&self) -> String {
        if let Some(env_name) = &self.api_key_env {
            if looks_like_literal_secret(env_name) {
                return "`asr.api_key_env` looks like a literal API key rather than an env var name — rename `api_key_env` to `api_key` in config.toml or set it to an env var name like `TASKVOICE_ASR_API_KEY`".to_string();
            }
            format!("set environment variable `{env_name}` (or `TASKVOICE_ASR_API_KEY`)")
        } else {
            "set `asr.api_key` / `asr.api_key_env` in config.toml or export `TASKVOICE_ASR_API_KEY`"
                .to_string()
        }
    }
}

/// `[llm]`: the OpenAI-compatible chat-completions endpoint
/// (`POST {base_url}/chat/completions`) used for structuring, `ask`, `digest` and meeting
/// summaries.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LlmConfig {
    /// API root, including any version prefix such as `/v1`. Default
    /// `http://127.0.0.1:8080/v1`. Env: `TASKVOICE_LLM_BASE_URL`.
    pub base_url: String,
    /// Literal API key. Used only when neither `TASKVOICE_LLM_API_KEY` nor the variable named by
    /// `api_key_env` is set (see [`LlmConfig::resolve_api_key`]). Default none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Name of an environment variable holding the API key; ignored when it is not a valid
    /// variable name. Default none. Env: `TASKVOICE_LLM_API_KEY_ENV`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Model name sent with every request. Default `qwen3`. Env: `TASKVOICE_LLM_MODEL`.
    pub model: String,
    /// Seconds allowed for one chat call, retries included; at least 5 s. Meeting summaries use
    /// the larger of this and `meeting.llm_timeout_secs`. Default 45.
    /// Env: `TASKVOICE_LLM_TIMEOUT_SECS`.
    pub timeout_secs: u64,
    /// Sent as `reasoning_effort` (e.g. `"none"`, `"low"`) when set; omitted otherwise.
    /// Default none. Env: `TASKVOICE_LLM_REASONING_EFFORT`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// When true, every request carries `chat_template_kwargs.enable_thinking = false` (honoured
    /// by llama.cpp and vLLM chat templates). Default false. Env: `TASKVOICE_LLM_DISABLE_THINKING`.
    #[serde(default)]
    pub disable_thinking: bool,
    /// Standing instructions added to structuring and meeting prompts, before the repository's
    /// and the command line's. Default none. Env: `TASKVOICE_LLM_INSTRUCTIONS` (blank clears it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:8080/v1".to_string(),
            api_key: None,
            api_key_env: None,
            model: "qwen3".to_string(),
            timeout_secs: 45,
            reasoning_effort: None,
            disable_thinking: false,
            instructions: None,
        }
    }
}

impl LlmConfig {
    /// The API key to send, first non-blank of: `TASKVOICE_LLM_API_KEY`, the variable named by
    /// `api_key_env`, `api_key`. `None` sends no `Authorization` header.
    pub fn resolve_api_key(&self) -> Option<String> {
        self.resolve_api_key_with(|k| std::env::var(k).ok())
    }

    pub fn resolve_api_key_with(
        &self,
        env_lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<String> {
        if let Some(val) = env_lookup("TASKVOICE_LLM_API_KEY")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            return Some(val);
        }
        if let Some(env_name) = self.api_key_env.as_deref().map(str::trim)
            && is_valid_env_var_name(env_name)
            && let Some(val) = env_lookup(env_name)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        {
            return Some(val);
        }
        self.api_key
            .as_deref()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    pub fn api_key_hint(&self) -> String {
        if let Some(env_name) = &self.api_key_env {
            if looks_like_literal_secret(env_name) {
                return "`llm.api_key_env` looks like a literal API key rather than an env var name — rename `api_key_env` to `api_key` in config.toml or set it to an env var name like `TASKVOICE_LLM_API_KEY`".to_string();
            }
            format!("set environment variable `{env_name}` (or `TASKVOICE_LLM_API_KEY`)")
        } else {
            "set `llm.api_key` / `llm.api_key_env` in config.toml or export `TASKVOICE_LLM_API_KEY`"
                .to_string()
        }
    }
}

/// Credentials can follow a path change within an HTTP origin. Unparseable endpoints
/// never qualify, even when the strings happen to match.
fn same_provider_origin(previous: &str, next: &str) -> bool {
    let (Ok(previous), Ok(next)) = (reqwest::Url::parse(previous), reqwest::Url::parse(next))
    else {
        return false;
    };
    matches!(previous.scheme(), "http" | "https")
        && previous.host_str().is_some()
        && previous.origin() == next.origin()
        && previous.username() == next.username()
        && previous.password() == next.password()
}

/// Apply the same origin policy to the wizard and runtime URL overrides. Callers may
/// explicitly select a key or variable for the new provider afterward.
pub(crate) fn replace_provider_url(
    url: &mut String,
    next: String,
    key: &mut Option<String>,
    env_name: &mut Option<String>,
) -> bool {
    let changed = !same_provider_origin(url, &next);
    if changed {
        *key = None;
        *env_name = None;
    }
    *url = next;
    changed
}

/// Minimum supported sample rate (Hz) to prevent degenerate DSP/chunking math.
pub const MIN_AUDIO_SAMPLE_RATE: u32 = 8_000;

/// Returns true iff `raw` is a valid POSIX environment variable name (`[A-Za-z_][A-Za-z0-9_]*`).
pub fn is_valid_env_var_name(raw: &str) -> bool {
    let s = raw.trim();
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Heuristic detecting whether user input looks like a pasted API secret rather than an env var name.
/// Only treats an identifier as an env var name if it is currently exported in the environment or
/// strictly `UPPER_SNAKE_CASE` (`[A-Z_][A-Z0-9_]*` containing at least one uppercase ASCII letter),
/// so lowercase/mixed-case hex tokens are safely classified as literal secrets (`0600`).
pub fn looks_like_literal_secret(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() {
        return false;
    }
    if !is_valid_env_var_name(s) {
        return true;
    }
    if std::env::var_os(s).is_some() {
        return false;
    }
    let is_upper_snake = s.chars().any(|c| c.is_ascii_uppercase())
        && s.chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    !is_upper_snake
}

/// `[audio]`: microphone capture for single captures (`record`, `ask`, `toggle`). Meeting
/// recordings take their length cap from `[meeting]`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AudioConfig {
    /// Input device: an exact name (case-insensitive), or a fragment matching exactly one device.
    /// Unset uses the system default input. Default none. Env: `TASKVOICE_AUDIO_DEVICE`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Sample rate in Hz of the mono WAV sent to ASR; the microphone records at its own rate and
    /// is resampled. Non-zero values below [`MIN_AUDIO_SAMPLE_RATE`] are raised to it. Default 16000.
    /// Env: `TASKVOICE_AUDIO_SAMPLE_RATE`.
    pub sample_rate: u32,
    /// Longest single recording in seconds; recording stops there and the capture continues with
    /// what was recorded. 0 means no limit. Default 600. Env: `TASKVOICE_AUDIO_MAX_DURATION_SECS`.
    pub max_duration_secs: u64,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            device: None,
            sample_rate: 16_000,
            max_duration_secs: 600,
        }
    }
}

/// What a Kitty overlay (`--overlay`) does after a successful command (`ui.overlay_exit`).
/// Independently of this setting, an error keeps the overlay open until a key is pressed, `ask`
/// treats `notify` as `pause` so the answer stays readable, and after SIGTERM / SIGHUP the
/// overlay closes at once.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OverlayExit {
    /// Show the result briefly (`kitty::OVERLAY_NOTIFY_FLASH_MS`), then close; any key closes it
    /// earlier.
    #[default]
    Notify,
    /// Stay open until a key is pressed.
    Pause,
    /// Close at once.
    Instant,
}

impl OverlayExit {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "notify" => Some(Self::Notify),
            "pause" => Some(Self::Pause),
            "instant" => Some(Self::Instant),
            _ => None,
        }
    }
}

/// `[ui]`: terminal presentation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UiConfig {
    /// Animate spinners and the live waveform; when false each view is drawn once per change.
    /// Default true. Env: `TASKVOICE_UI_ANIMATIONS`.
    pub animations: bool,
    /// See [`OverlayExit`]. Default `notify`. Env: `TASKVOICE_UI_OVERLAY_EXIT`.
    pub overlay_exit: OverlayExit,
    /// Open Review with the drawer of `task …` commands shown (toggled with `d`).
    /// Default false. Env: `TASKVOICE_UI_SHOW_RAW_COMMANDS`.
    pub show_raw_commands: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            animations: true,
            overlay_exit: OverlayExit::Notify,
            show_raw_commands: false,
        }
    }
}

/// `[behavior]`: how captures become tasks.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct BehaviorConfig {
    /// Local time of day given to a date-only `due` (`HH:MM` or `HH:MM:SS`, 24-hour); a value
    /// that is not a time of day fails [`Config::load`]. Default `23:59:59`.
    /// Env: `TASKVOICE_DEFAULT_DUE_TIME` (ignored with a warning when invalid).
    pub default_due_time: String,
    /// Use the Git repository containing the working directory as the capture's project.
    /// `--no-project` turns it off for one run. Default true. Env: `TASKVOICE_AUTO_DETECT_REPO`.
    pub auto_detect_repo: bool,
    /// Send desktop notifications. `--no-notify` turns them off for one run. Default true.
    /// Env: `TASKVOICE_NOTIFY`.
    pub notify: bool,
    /// Tag that marks a finding (a note logged as an already completed task). Default
    /// `finding`. Env: `TASKVOICE_FINDING_TAG`.
    pub finding_tag: String,
    /// Annotate new tasks with the raw transcript when it differs from the description; skipped
    /// for a batch whose new tasks go to more than one project. Default true.
    /// Env: `TASKVOICE_ANNOTATE_TRANSCRIPT`.
    pub annotate_transcript: bool,
    /// Append a timing record per run to `perf.jsonl` in the state directory (see
    /// [`crate::perf`]). Default true. Env: `TASKVOICE_RECORD_METRICS`.
    pub record_metrics: bool,
    /// Annotate findings logged inside a Git repository with `git: <branch>@<short-sha>`.
    /// Default true. Env: `TASKVOICE_ATTACH_GIT_CONTEXT`.
    pub attach_git_context: bool,
    /// Tag added to captures nobody confirmed in Review (`--yes`, the hotkey worker, LLM
    /// fallback). Default none (no tag). Env: `TASKVOICE_INBOX_TAG` (blank clears it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inbox_tag: Option<String>,
}

impl Default for BehaviorConfig {
    fn default() -> Self {
        Self {
            default_due_time: "23:59:59".to_string(),
            auto_detect_repo: true,
            notify: true,
            finding_tag: "finding".to_string(),
            annotate_transcript: true,
            record_metrics: true,
            attach_git_context: true,
            inbox_tag: None,
        }
    }
}

/// `[meeting]`: meeting mode (`taskvoice meeting`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct MeetingConfig {
    /// Directory for meeting Markdown notes (`~` is expanded). A repository's `meetings_dir`
    /// takes precedence; unset falls back to `meetings/` in the state directory. Default none.
    /// Env: `TASKVOICE_MEETING_DIR` (blank clears it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Target length in seconds of each audio chunk sent to ASR, for live recordings and long
    /// files; `--chunk-secs` overrides it, and values below 15 are raised to 15. Default 120.
    /// Env: `TASKVOICE_MEETING_CHUNK_SECS`.
    pub chunk_secs: u64,
    /// Longest meeting recording in seconds; 0 means no limit. Default 14400 (4 h).
    /// Env: `TASKVOICE_MEETING_MAX_DURATION_SECS`.
    pub max_duration_secs: u64,
    /// Transcribe finished chunks while the meeting is still being recorded. Default true.
    /// Env: `TASKVOICE_MEETING_LIVE_TRANSCRIBE`.
    pub live_transcribe: bool,
    /// Keep chunk WAV files after they were transcribed (chunks that failed are always kept).
    /// Default false. Env: `TASKVOICE_MEETING_KEEP_AUDIO`.
    pub keep_audio: bool,
    /// Seconds allowed for the meeting summary and task extraction call; the larger of this and
    /// `llm.timeout_secs` applies. Default 180. Env: `TASKVOICE_MEETING_LLM_TIMEOUT_SECS`.
    pub llm_timeout_secs: u64,
}

impl Default for MeetingConfig {
    fn default() -> Self {
        Self {
            dir: None,
            chunk_secs: 120,
            max_duration_secs: 14_400,
            live_transcribe: true,
            keep_audio: false,
            llm_timeout_secs: 180,
        }
    }
}

/// Resolves the XDG-consistent config directory (`~/.config/taskvoice`).
pub fn config_dir() -> Result<PathBuf, ConfigError> {
    config_dir_with(|k| std::env::var(k).ok(), home_dir()?)
}

fn config_dir_with(
    env_lookup: impl Fn(&str) -> Option<String>,
    home: PathBuf,
) -> Result<PathBuf, ConfigError> {
    if let Some(xdg) = env_lookup("XDG_CONFIG_HOME").filter(|s| !s.trim().is_empty()) {
        return Ok(PathBuf::from(xdg).join("taskvoice"));
    }
    Ok(home.join(".config").join("taskvoice"))
}

/// Resolves the default config file path (`~/.config/taskvoice/config.toml`).
pub fn default_config_path() -> Result<PathBuf, ConfigError> {
    if let Ok(path) = std::env::var("TASKVOICE_CONFIG")
        && !path.trim().is_empty()
    {
        return Ok(PathBuf::from(path));
    }
    Ok(config_dir()?.join("config.toml"))
}

/// The state directory: `TASKVOICE_STATE_DIR` when set, else `$XDG_STATE_HOME/taskvoice`, else
/// `~/.local/state/taskvoice`. It holds everything taskvoice persists besides the config; the
/// crate documentation lists what lives there and which module owns each file.
pub fn state_dir() -> Result<PathBuf, ConfigError> {
    state_dir_with(|k| std::env::var(k).ok(), home_dir()?)
}

fn state_dir_with(
    env_lookup: impl Fn(&str) -> Option<String>,
    home: PathBuf,
) -> Result<PathBuf, ConfigError> {
    if let Some(override_dir) = env_lookup("TASKVOICE_STATE_DIR").filter(|s| !s.trim().is_empty()) {
        return Ok(PathBuf::from(override_dir));
    }
    if let Some(xdg) = env_lookup("XDG_STATE_HOME").filter(|s| !s.trim().is_empty()) {
        return Ok(PathBuf::from(xdg).join("taskvoice"));
    }
    Ok(home.join(".local").join("state").join("taskvoice"))
}

pub fn home_dir() -> Result<PathBuf, ConfigError> {
    BaseDirs::new()
        .map(|b| b.home_dir().to_path_buf())
        .ok_or(ConfigError::NoHomeDir)
}

impl Config {
    /// Load configuration from `explicit_path` or `~/.config/taskvoice/config.toml`,
    /// falling back to defaults if the default config file does not exist yet, then
    /// applying `TASKVOICE_*` environment overrides. Unknown keys and unreadable overrides are
    /// returned as warnings; a `behavior.default_due_time` that is not a time of day is an error.
    pub fn load(explicit_path: Option<&Path>) -> Result<LoadedConfig, ConfigError> {
        Self::load_with_env(explicit_path, |k| std::env::var(k).ok())
    }

    /// [`Config::load`] with an explicit environment for the overrides.
    pub fn load_with_env(
        explicit_path: Option<&Path>,
        env_lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<LoadedConfig, ConfigError> {
        let (mut config, source, mut warnings) = match explicit_path {
            Some(path) => {
                let (cfg, warnings) = Self::read_file(path)?;
                (cfg, ConfigSource::File(path.to_path_buf()), warnings)
            }
            None => {
                let default_path = default_config_path()?;
                if default_path.exists() {
                    let (cfg, warnings) = Self::read_file(&default_path)?;
                    (cfg, ConfigSource::File(default_path), warnings)
                } else {
                    (
                        Self::default(),
                        ConfigSource::Defaults { default_path },
                        Vec::new(),
                    )
                }
            }
        };
        if let ConfigSource::File(path) = &source
            && parse_time_of_day(&config.behavior.default_due_time).is_none()
        {
            return Err(ConfigError::InvalidValue {
                key: "behavior.default_due_time",
                // Retain the public error shape without keeping the offending value in Debug.
                value: "<redacted>".to_string(),
                path: path.clone(),
                expected: TIME_OF_DAY_FORMS,
            });
        }
        warnings.extend(config.apply_env_with(env_lookup));
        Ok(LoadedConfig {
            config,
            source,
            warnings,
        })
    }

    pub fn load_from_file(path: &Path) -> Result<Self, ConfigError> {
        Ok(Self::read_file(path)?.0)
    }

    /// Parse the config file at `path`, with a warning for each table or key it does not know.
    fn read_file(path: &Path) -> Result<(Self, Vec<String>), ConfigError> {
        let raw = fs::read_to_string(path).map_err(|source| ConfigError::ReadFailed {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse_file_contents(&raw, path)
    }

    /// Parse `raw`, the contents of the config file at `path` (named in errors and warnings),
    /// with a warning for each table or key it does not know.
    fn parse_file_contents(raw: &str, path: &Path) -> Result<(Self, Vec<String>), ConfigError> {
        let parse_failed = |err: toml::de::Error| ConfigError::ParseFailed {
            path: path.to_path_buf(),
            message: sanitize_toml_parse_error(raw, &err),
        };
        let table: toml::Table = toml::from_str(raw).map_err(parse_failed)?;
        let mut cfg: Self = toml::from_str(raw).map_err(parse_failed)?;
        let warnings = unknown_keys(&table, &Self::all_fields_exemplar())
            .into_iter()
            .map(|key| unknown_settings_warning(&[key], path))
            .collect();
        cfg.normalize();
        Ok((cfg, warnings))
    }

    /// A `Config` with every field — including every `Option` — populated with a non-default
    /// value. The struct literals are exhaustive on purpose: adding a field stops this from
    /// compiling until it is listed here, which keeps [`unknown_keys`] typo suggestions and
    /// `config.example.toml` coverage in sync automatically.
    pub(crate) fn all_fields_exemplar() -> Self {
        Self {
            vocabulary: vec!["Taskwarrior".into()],
            asr: AsrConfig {
                base_url: "https://asr.example/v1".into(),
                api_key: Some("inline".into()),
                api_key_env: Some("ASR_KEY".into()),
                model: "whisper".into(),
                timeout_secs: 30,
                language: Some("en".into()),
            },
            llm: LlmConfig {
                base_url: "https://llm.example/v1".into(),
                api_key: Some("inline".into()),
                api_key_env: Some("LLM_KEY".into()),
                model: "model".into(),
                timeout_secs: 20,
                reasoning_effort: Some("low".into()),
                disable_thinking: true,
                instructions: Some("only deadlines".into()),
            },
            audio: AudioConfig {
                device: Some("USB mic".into()),
                sample_rate: 48_000,
                max_duration_secs: 60,
            },
            ui: UiConfig {
                animations: false,
                overlay_exit: OverlayExit::Pause,
                show_raw_commands: true,
            },
            behavior: BehaviorConfig {
                default_due_time: "18:00".into(),
                auto_detect_repo: false,
                notify: false,
                finding_tag: "note".into(),
                annotate_transcript: false,
                record_metrics: false,
                attach_git_context: false,
                inbox_tag: Some("inbox".into()),
            },
            meeting: MeetingConfig {
                dir: Some("~/meetings".into()),
                chunk_secs: 60,
                max_duration_secs: 600,
                live_transcribe: false,
                keep_audio: true,
                llm_timeout_secs: 90,
            },
        }
    }

    /// Clamp values that would break audio processing: a sample rate below
    /// [`MIN_AUDIO_SAMPLE_RATE`] (other than 0) is raised to it.
    pub fn normalize(&mut self) {
        if self.audio.sample_rate > 0 && self.audio.sample_rate < MIN_AUDIO_SAMPLE_RATE {
            self.audio.sample_rate = MIN_AUDIO_SAMPLE_RATE;
        }
    }

    pub fn save_to_file(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| ConfigError::WriteFailed {
                path: path.to_path_buf(),
                source,
            })?;
        }
        // Never fall back to an empty body: that would atomically replace the user's config.
        let body = toml::to_string_pretty(self).map_err(|e| ConfigError::WriteFailed {
            path: path.to_path_buf(),
            source: std::io::Error::other(format!("could not serialize config: {e}")),
        })?;
        // Always write config.toml with owner-only `0600` permissions so credentials or
        // private endpoints/vocabulary are never world-readable.
        write_private_file_atomic(path, body.as_bytes(), true).map_err(|source| {
            ConfigError::WriteFailed {
                path: path.to_path_buf(),
                source,
            }
        })
    }

    /// Apply `TASKVOICE_*` environment overrides; returns a warning for each one that could not
    /// be read (and was ignored).
    pub fn apply_env(&mut self) -> Vec<String> {
        self.apply_env_with(|k| std::env::var(k).ok())
    }

    /// [`Config::apply_env`] with an explicit environment. Warnings name the variable and the
    /// expected form, never the value (some variables hold secrets).
    #[must_use = "an override that could not be read is reported only through the returned warnings"]
    pub fn apply_env_with(&mut self, env_lookup: impl Fn(&str) -> Option<String>) -> Vec<String> {
        const SECONDS: &str = "a whole number of seconds";
        const BOOL: &str = "true/false, yes/no, on/off or 1/0";
        let mut warnings = Vec::new();
        let lookup: &dyn Fn(&str) -> Option<String> = &env_lookup;
        let w = &mut warnings;

        let trimmed_env = |name: &str| {
            env_lookup(name)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };

        if let Some(v) = trimmed_env("TASKVOICE_ASR_BASE_URL") {
            replace_provider_url(
                &mut self.asr.base_url,
                v,
                &mut self.asr.api_key,
                &mut self.asr.api_key_env,
            );
        }
        if let Some(v) = trimmed_env("TASKVOICE_ASR_MODEL") {
            self.asr.model = v;
        }
        if let Some(v) = trimmed_env("TASKVOICE_ASR_API_KEY_ENV") {
            self.asr.api_key_env = Some(v);
        }
        if let Some(v) = trimmed_env("TASKVOICE_ASR_LANGUAGE") {
            self.asr.language = Some(v);
        }
        if let Some(secs) = read_env(lookup, w, "TASKVOICE_ASR_TIMEOUT_SECS", SECONDS, parse_u64) {
            self.asr.timeout_secs = secs;
        }

        if let Some(v) = trimmed_env("TASKVOICE_LLM_BASE_URL") {
            replace_provider_url(
                &mut self.llm.base_url,
                v,
                &mut self.llm.api_key,
                &mut self.llm.api_key_env,
            );
        }
        if let Some(v) = trimmed_env("TASKVOICE_LLM_MODEL") {
            self.llm.model = v;
        }
        if let Some(v) = trimmed_env("TASKVOICE_LLM_API_KEY_ENV") {
            self.llm.api_key_env = Some(v);
        }
        if let Some(secs) = read_env(lookup, w, "TASKVOICE_LLM_TIMEOUT_SECS", SECONDS, parse_u64) {
            self.llm.timeout_secs = secs;
        }
        if let Some(v) = trimmed_env("TASKVOICE_LLM_REASONING_EFFORT") {
            self.llm.reasoning_effort = Some(v);
        }
        if let Some(v) = read_env(
            lookup,
            w,
            "TASKVOICE_LLM_DISABLE_THINKING",
            BOOL,
            parse_bool,
        ) {
            self.llm.disable_thinking = v;
        }
        if let Some(v) = env_lookup("TASKVOICE_LLM_INSTRUCTIONS") {
            let trimmed = v.trim();
            self.llm.instructions = (!trimmed.is_empty()).then(|| trimmed.to_string());
        }

        if let Some(v) = trimmed_env("TASKVOICE_AUDIO_DEVICE") {
            self.audio.device = Some(v);
        }
        if let Some(rate) = read_env(
            lookup,
            w,
            "TASKVOICE_AUDIO_SAMPLE_RATE",
            "a whole number of samples per second (Hz)",
            |s| s.parse::<u32>().ok(),
        ) {
            self.audio.sample_rate = rate;
        }
        if let Some(secs) = read_env(
            lookup,
            w,
            "TASKVOICE_AUDIO_MAX_DURATION_SECS",
            SECONDS,
            parse_u64,
        ) {
            self.audio.max_duration_secs = secs;
        }

        if let Some(v) = read_env(lookup, w, "TASKVOICE_UI_ANIMATIONS", BOOL, parse_bool) {
            self.ui.animations = v;
        }
        if let Some(v) = read_env(
            lookup,
            w,
            "TASKVOICE_UI_OVERLAY_EXIT",
            "notify, pause or instant",
            OverlayExit::parse,
        ) {
            self.ui.overlay_exit = v;
        }
        if let Some(v) = read_env(
            lookup,
            w,
            "TASKVOICE_UI_SHOW_RAW_COMMANDS",
            BOOL,
            parse_bool,
        ) {
            self.ui.show_raw_commands = v;
        }

        if let Some(v) = read_env(
            lookup,
            w,
            "TASKVOICE_DEFAULT_DUE_TIME",
            TIME_OF_DAY_FORMS,
            |s| parse_time_of_day(s).map(|_| s.to_string()),
        ) {
            self.behavior.default_due_time = v;
        }
        if let Some(v) = read_env(lookup, w, "TASKVOICE_AUTO_DETECT_REPO", BOOL, parse_bool) {
            self.behavior.auto_detect_repo = v;
        }
        if let Some(v) = read_env(lookup, w, "TASKVOICE_NOTIFY", BOOL, parse_bool) {
            self.behavior.notify = v;
        }
        if let Some(v) = env_lookup("TASKVOICE_FINDING_TAG").filter(|s| !s.trim().is_empty()) {
            self.behavior.finding_tag = v;
        }
        if let Some(v) = read_env(lookup, w, "TASKVOICE_ANNOTATE_TRANSCRIPT", BOOL, parse_bool) {
            self.behavior.annotate_transcript = v;
        }
        if let Some(v) = read_env(lookup, w, "TASKVOICE_RECORD_METRICS", BOOL, parse_bool) {
            self.behavior.record_metrics = v;
        }
        if let Some(v) = read_env(lookup, w, "TASKVOICE_ATTACH_GIT_CONTEXT", BOOL, parse_bool) {
            self.behavior.attach_git_context = v;
        }
        if let Some(v) = env_lookup("TASKVOICE_INBOX_TAG") {
            let trimmed = v.trim();
            self.behavior.inbox_tag = (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        if let Some(v) = env_lookup("TASKVOICE_VOCABULARY") {
            for term in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if !self
                    .vocabulary
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(term))
                {
                    self.vocabulary.push(term.to_string());
                }
            }
        }

        if let Some(v) = env_lookup("TASKVOICE_MEETING_DIR") {
            let trimmed = v.trim();
            self.meeting.dir = (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        if let Some(secs) = read_env(
            lookup,
            w,
            "TASKVOICE_MEETING_CHUNK_SECS",
            SECONDS,
            parse_u64,
        ) {
            self.meeting.chunk_secs = secs;
        }
        if let Some(secs) = read_env(
            lookup,
            w,
            "TASKVOICE_MEETING_MAX_DURATION_SECS",
            SECONDS,
            parse_u64,
        ) {
            self.meeting.max_duration_secs = secs;
        }
        if let Some(v) = read_env(
            lookup,
            w,
            "TASKVOICE_MEETING_LIVE_TRANSCRIBE",
            BOOL,
            parse_bool,
        ) {
            self.meeting.live_transcribe = v;
        }
        if let Some(v) = read_env(lookup, w, "TASKVOICE_MEETING_KEEP_AUDIO", BOOL, parse_bool) {
            self.meeting.keep_audio = v;
        }
        if let Some(secs) = read_env(
            lookup,
            w,
            "TASKVOICE_MEETING_LLM_TIMEOUT_SECS",
            SECONDS,
            parse_u64,
        ) {
            self.meeting.llm_timeout_secs = secs;
        }
        self.normalize();
        warnings
    }
}

/// The value of environment variable `name` read with `parse`, or `None` when it is unset or
/// blank (no warning: blank means unset) or cannot be read (with a warning naming the variable
/// and `expected`, never the value).
fn read_env<T>(
    lookup: &dyn Fn(&str) -> Option<String>,
    warnings: &mut Vec<String>,
    name: &str,
    expected: &str,
    parse: impl Fn(&str) -> Option<T>,
) -> Option<T> {
    let raw = lookup(name).filter(|v| !v.trim().is_empty())?;
    let value = parse(raw.trim());
    if value.is_none() {
        warnings.push(format!("ignoring {name}: expected {expected}"));
    }
    value
}

fn parse_u64(raw: &str) -> Option<u64> {
    raw.parse().ok()
}

/// A time of day written `HH:MM` or `HH:MM:SS` (24-hour clock), as `behavior.default_due_time`.
pub fn parse_time_of_day(raw: &str) -> Option<chrono::NaiveTime> {
    let trimmed = raw.trim();
    chrono::NaiveTime::parse_from_str(trimmed, "%H:%M:%S")
        .or_else(|_| chrono::NaiveTime::parse_from_str(trimmed, "%H:%M"))
        .ok()
}

/// The tables and keys of a parsed config file that `schema` (an exemplar with every field
/// populated, including optional ones) does not have, as `[table]` or `table.key`, each with a
/// suggestion when a known name is close.
///
/// Using an all-fields exemplar ensures unset optional settings (`api_key`, `language`,
/// `inbox_tag`, etc.) are still present as typo-suggestion candidates.
pub(crate) fn unknown_keys<T: Serialize>(raw: &toml::Table, schema: &T) -> Vec<String> {
    let known = toml::Table::try_from(schema).unwrap_or_default();
    let mut out = Vec::new();
    collect_unknown_keys(raw, &known, "", &mut out);
    out
}

/// The warning for `labels` (from [`unknown_keys`]) found in the file at `path`, e.g.
/// "key `x` in `path` is not a taskvoice setting and is ignored", or "… are not taskvoice
/// settings and are ignored" for more than one.
pub(crate) fn unknown_settings_warning(labels: &[String], path: &Path) -> String {
    let verdict = if labels.len() == 1 {
        "is not a taskvoice setting and is ignored"
    } else {
        "are not taskvoice settings and are ignored"
    };
    format!("{} in {} {verdict}", labels.join(", "), path.display())
}

fn collect_unknown_keys(
    raw: &toml::Table,
    known: &toml::Table,
    prefix: &str,
    out: &mut Vec<String>,
) {
    for (key, value) in raw {
        let path = format!("{prefix}{key}");
        match (value, known.get(key)) {
            (toml::Value::Table(raw_sub), Some(toml::Value::Table(known_sub))) => {
                collect_unknown_keys(raw_sub, known_sub, &format!("{path}."), out);
            }
            (_, Some(_)) => {}
            (value, None) => {
                let label = if value.is_table() {
                    format!("table `[{path}]`")
                } else {
                    format!("key `{path}`")
                };
                let suggestion = known
                    .keys()
                    .filter(|candidate| edit_distance(candidate, key) <= 2)
                    .min_by_key(|candidate| edit_distance(candidate, key))
                    .map(|candidate| format!(" (did you mean `{prefix}{candidate}`?)"))
                    .unwrap_or_default();
                out.push(format!("{label}{suggestion}"));
            }
        }
    }
}

/// Levenshtein distance, for "did you mean" suggestions on short key names.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let substituted = diagonal + usize::from(ca != *cb);
            diagonal = row[j + 1];
            row[j + 1] = substituted.min(row[j] + 1).min(diagonal + 1);
        }
    }
    row[b.len()]
}

/// Keep the source position and a fixed diagnostic. Both TOML and Serde can embed
/// configuration values in the error message itself, including backticks and newlines.
pub(crate) fn sanitize_toml_parse_error(raw: &str, err: &toml::de::Error) -> String {
    let loc = err
        .span()
        .map(|span| {
            let prefix = raw.get(..span.start).unwrap_or("");
            let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
            let col = prefix
                .rsplit('\n')
                .next()
                .map(|s| s.chars().count() + 1)
                .unwrap_or(1);
            format!("line {line}, col {col}: ")
        })
        .unwrap_or_default();
    let message = err.message();
    let diagnostic = if message.starts_with("unknown variant") {
        "invalid `ui.overlay_exit`, expected one of `notify`, `pause`, `instant`"
    } else if message.starts_with("invalid type") {
        "wrong value type, check the setting in config.example.toml"
    } else if message.starts_with("duplicate key") {
        "duplicate key"
    } else if message.starts_with("invalid basic string") {
        "invalid quoted string, check the closing quote and escapes"
    } else {
        "invalid TOML, check the syntax and value type at this location"
    };
    format!("{loc}{diagnostic}")
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::TempDir;

    #[test]
    fn defaults_and_toml_roundtrip() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");

        let cfg = Config {
            vocabulary: vec!["Taskwarrior".into(), "Parakeet".into()],
            asr: AsrConfig {
                api_key_env: Some("OPENAI_API_KEY".into()),
                ..Default::default()
            },
            behavior: BehaviorConfig {
                finding_tag: "note".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        cfg.save_to_file(&path).unwrap();

        let loaded = Config::load_from_file(&path).unwrap();
        assert_eq!(loaded, cfg);
        assert_eq!(loaded.behavior.default_due_time, "23:59:59");
        assert_eq!(loaded.behavior.finding_tag, "note");
    }

    #[test]
    fn env_overrides_take_precedence() {
        let mut cfg = Config::default();
        let env: HashMap<&str, &str> = [
            ("TASKVOICE_ASR_BASE_URL", "https://asr.example/v1"),
            ("TASKVOICE_LLM_MODEL", "gpt-5-mini"),
            ("TASKVOICE_UI_OVERLAY_EXIT", "pause"),
            ("TASKVOICE_FINDING_TAG", "notes"),
            ("TASKVOICE_VOCABULARY", "LoRA, FlashAttention, lora"),
            ("TASKVOICE_NOTIFY", "false"),
        ]
        .into_iter()
        .collect();

        let warnings = cfg.apply_env_with(|k| env.get(k).map(|s| (*s).to_string()));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.asr.base_url, "https://asr.example/v1");
        assert_eq!(cfg.llm.model, "gpt-5-mini");
        assert_eq!(cfg.ui.overlay_exit, OverlayExit::Pause);
        assert_eq!(cfg.behavior.finding_tag, "notes");
        assert!(!cfg.behavior.notify);
        assert_eq!(cfg.vocabulary, vec!["LoRA", "FlashAttention"]);

        let meeting_env: HashMap<&str, &str> = [
            ("TASKVOICE_MEETING_DIR", "~/Documents/meetings"),
            ("TASKVOICE_MEETING_CHUNK_SECS", "90"),
            ("TASKVOICE_MEETING_MAX_DURATION_SECS", "7200"),
            ("TASKVOICE_MEETING_LIVE_TRANSCRIBE", "false"),
            ("TASKVOICE_MEETING_KEEP_AUDIO", "true"),
            ("TASKVOICE_MEETING_LLM_TIMEOUT_SECS", "240"),
        ]
        .into_iter()
        .collect();
        let warnings = cfg.apply_env_with(|k| meeting_env.get(k).map(|s| (*s).to_string()));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.meeting.dir.as_deref(), Some("~/Documents/meetings"));
        assert_eq!(cfg.meeting.chunk_secs, 90);
        assert_eq!(cfg.meeting.max_duration_secs, 7200);
        assert!(!cfg.meeting.live_transcribe);
        assert!(cfg.meeting.keep_audio);
        assert_eq!(cfg.meeting.llm_timeout_secs, 240);
    }

    #[test]
    fn api_key_resolution_order() {
        let mut llm = LlmConfig {
            api_key: Some("inline-secret".into()),
            api_key_env: Some("MY_CUSTOM_KEY".into()),
            ..Default::default()
        };
        let env: HashMap<&str, &str> = [
            ("MY_CUSTOM_KEY", "from-custom-env"),
            ("TASKVOICE_LLM_API_KEY", "from-override"),
        ]
        .into_iter()
        .collect();

        assert_eq!(
            llm.resolve_api_key_with(|k| env.get(k).map(|s| (*s).to_string())),
            Some("from-override".into())
        );

        let env_no_override: HashMap<&str, &str> =
            [("MY_CUSTOM_KEY", "from-custom-env")].into_iter().collect();
        assert_eq!(
            llm.resolve_api_key_with(|k| env_no_override.get(k).map(|s| (*s).to_string())),
            Some("from-custom-env".into())
        );

        llm.api_key_env = Some("MISSING_VAR".into());
        assert_eq!(
            llm.resolve_api_key_with(|_| None),
            Some("inline-secret".into())
        );
    }

    #[test]
    fn xdg_paths_are_consistent() {
        let home = PathBuf::from("/Users/alice");
        assert_eq!(
            config_dir_with(|_| None, home.clone()).unwrap(),
            PathBuf::from("/Users/alice/.config/taskvoice")
        );
        assert_eq!(
            state_dir_with(|_| None, home.clone()).unwrap(),
            PathBuf::from("/Users/alice/.local/state/taskvoice")
        );
        assert_eq!(
            config_dir_with(
                |k| (k == "XDG_CONFIG_HOME").then(|| "/tmp/xdg-cfg".to_string()),
                home.clone()
            )
            .unwrap(),
            PathBuf::from("/tmp/xdg-cfg/taskvoice")
        );
        assert_eq!(
            state_dir_with(
                |k| (k == "TASKVOICE_STATE_DIR").then(|| "/tmp/tv-state".to_string()),
                home
            )
            .unwrap(),
            PathBuf::from("/tmp/tv-state")
        );
    }

    fn config_with_every_field_set() -> Config {
        Config::all_fields_exemplar()
    }

    #[test]
    fn every_config_field_is_a_known_key() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let cfg = config_with_every_field_set();
        fs::write(&path, toml::to_string_pretty(&cfg).unwrap()).unwrap();
        let loaded = Config::load_with_env(Some(&path), |_| None).unwrap();
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        assert_eq!(loaded.config, cfg);
        assert_eq!(loaded.source, ConfigSource::File(path));
    }

    /// The repository's `config.example.toml`.
    const EXAMPLE_CONFIG: &str =
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/config.example.toml"));

    /// `raw` with every commented-out setting (`# key = value`, the key in lower-case letters,
    /// digits and underscores) turned into a live one; prose comments stay comments.
    fn uncomment_settings(raw: &str) -> String {
        raw.lines()
            .map(|line| match line.strip_prefix("# ") {
                Some(rest)
                    if rest.split_once(" = ").is_some_and(|(key, _)| {
                        !key.is_empty()
                            && key
                                .chars()
                                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                    }) =>
                {
                    rest
                }
                _ => line,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_example_config_is_the_defaults_and_names_only_real_settings() {
        let path = Path::new("config.example.toml");
        let (cfg, warnings) = Config::parse_file_contents(EXAMPLE_CONFIG, path).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg, Config::default());

        // The commented-out lines show example values for settings that are unset by default,
        // so turning them on changes the configuration, but every one is a real setting.
        let uncommented = uncomment_settings(EXAMPLE_CONFIG);
        let commented_settings = EXAMPLE_CONFIG
            .lines()
            .zip(uncommented.lines())
            .filter(|(before, after)| before != after)
            .count();
        assert!(commented_settings > 0, "no commented-out settings found");
        let (all_set, warnings) = Config::parse_file_contents(&uncommented, path).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_ne!(all_set, Config::default());

        // And every setting is in it, set or commented out, so a new field cannot be left out.
        let mut settings = Vec::new();
        let every_field = toml::Table::try_from(config_with_every_field_set()).unwrap();
        dotted_keys(&every_field, "", &mut settings);
        let mut shown = Vec::new();
        dotted_keys(&toml::from_str(&uncommented).unwrap(), "", &mut shown);
        for setting in settings {
            assert!(
                shown.contains(&setting),
                "config.example.toml lacks the setting `{setting}`: add it with its default, commented out if it is unset by default"
            );
        }
    }

    /// The dotted names (`asr.model`, `vocabulary`) of the values in `table`.
    fn dotted_keys(table: &toml::Table, prefix: &str, out: &mut Vec<String>) {
        for (key, value) in table {
            let name = format!("{prefix}{key}");
            match value {
                toml::Value::Table(inner) => dotted_keys(inner, &format!("{name}."), out),
                _ => out.push(name),
            }
        }
    }

    #[test]
    fn unknown_tables_and_keys_are_warnings_naming_each_of_them() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[llmm]\nmodel = \"x\"\n\n[behaviour]\nnotify = false\n\n[llm]\nmodle = \"y\"\napi_kye = \"sk-secret-value\"\n",
        )
        .unwrap();
        let loaded = Config::load_with_env(Some(&path), |_| None).unwrap();
        let all = loaded.warnings.join("\n");
        assert_eq!(loaded.warnings.len(), 4, "{all}");
        assert!(
            all.contains("table `[llmm]` (did you mean `llm`?)"),
            "{all}"
        );
        assert!(
            all.contains("table `[behaviour]` (did you mean `behavior`?)"),
            "{all}"
        );
        assert!(
            all.contains("key `llm.modle` (did you mean `llm.model`?)"),
            "{all}"
        );
        assert!(
            all.contains("key `llm.api_kye` (did you mean `llm.api_key`?)"),
            "{all}"
        );
        assert!(all.contains(&path.display().to_string()), "{all}");
        // One warning per key, each a whole sentence.
        assert!(
            loaded
                .warnings
                .iter()
                .all(|w| w.ends_with(" is not a taskvoice setting and is ignored")),
            "{all}"
        );
        assert!(
            !all.contains("sk-secret-value"),
            "values never appear: {all}"
        );
        // Unknown keys are ignored, not fatal: the rest of the file still applies.
        assert!(loaded.config.behavior.notify);
        assert_eq!(loaded.config.llm.model, LlmConfig::default().model);
    }

    #[test]
    fn unknown_key_suggestions_cover_unset_optional_settings() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[asr]\nlanguag = \"en\"\napi_key_en = \"OPENAI_API_KEY\"\n\
             [llm]\ninstruction = \"be brief\"\nreasoning_effrt = \"low\"\n\
             [audio]\ndevic = \"USB\"\n\
             [behavior]\ninbox_ta = \"inbox\"\n\
             [meeting]\ndr = \"~/meetings\"\n",
        )
        .unwrap();
        let loaded = Config::load_with_env(Some(&path), |_| None).unwrap();
        let all = loaded.warnings.join("\n");
        for expected in [
            "key `asr.languag` (did you mean `asr.language`?)",
            "key `asr.api_key_en` (did you mean `asr.api_key_env`?)",
            "key `llm.instruction` (did you mean `llm.instructions`?)",
            "key `llm.reasoning_effrt` (did you mean `llm.reasoning_effort`?)",
            "key `audio.devic` (did you mean `audio.device`?)",
            "key `behavior.inbox_ta` (did you mean `behavior.inbox_tag`?)",
            "key `meeting.dr` (did you mean `meeting.dir`?)",
        ] {
            assert!(all.contains(expected), "missing `{expected}` in:\n{all}");
        }
    }

    #[test]
    fn example_config_doc_references_exist() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut checked = 0usize;
        for token in EXAMPLE_CONFIG.split_whitespace() {
            let clean =
                token.trim_matches(|c: char| matches!(c, '(' | ')' | ',' | '.' | '`' | ';'));
            if clean.starts_with("docs/") && clean.ends_with(".md") {
                assert!(
                    manifest_dir.join(clean).is_file(),
                    "config.example.toml references missing doc file `{clean}`"
                );
                checked += 1;
            }
        }
        assert!(checked > 0, "expected at least one docs/*.md reference");
    }

    #[test]
    fn malformed_values_are_absent_from_display_and_debug_diagnostics() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        for (raw, sensitive) in [
            ("[asr]\napi_key=12345678", "12345678"),
            ("[llm]\ntimeout_secs='sensitive-value'", "sensitive-value"),
            (
                "[ui]\noverlay_exit='some`sensitive-value'",
                "sensitive-value",
            ),
            (
                "[behavior]\ndefault_due_time='sensitive-value'",
                "sensitive-value",
            ),
        ] {
            fs::write(&path, raw).unwrap();
            let err = Config::load_with_env(Some(&path), |_| None).unwrap_err();
            assert!(!format!("{err:?} {err}").contains(sensitive));
            let msg = err.to_string();
            assert!(
                msg.contains("line 2, col ") || msg.contains("behavior.default_due_time"),
                "{msg}"
            );
        }
    }

    #[test]
    fn environment_origin_changes_require_explicit_key_overrides() {
        let mut cfg = Config::default();
        cfg.asr.api_key = Some("old-key".into());
        cfg.llm.api_key_env = Some("OLD_KEY".into());
        let overrides = |name: &str| match name {
            "TASKVOICE_ASR_BASE_URL" | "TASKVOICE_LLM_BASE_URL" => {
                Some("https://new.example/v1".to_string())
            }
            "TASKVOICE_LLM_API_KEY_ENV" => Some("NEW_KEY".to_string()),
            "NEW_KEY" => Some("new-key".to_string()),
            _ => None,
        };
        let _ = cfg.apply_env_with(overrides);
        assert!(cfg.asr.resolve_api_key_with(overrides).is_none());
        assert_eq!(
            cfg.llm.resolve_api_key_with(overrides).as_deref(),
            Some("new-key")
        );
        assert_eq!(
            cfg.asr
                .resolve_api_key_with(
                    |key| (key == "TASKVOICE_ASR_API_KEY").then(|| "direct".to_string())
                )
                .as_deref(),
            Some("direct")
        );
    }

    #[test]
    fn parse_error_redacts_invalid_enum_variant_values() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("bad-enum.toml");
        fs::write(&path, "[ui]\noverlay_exit = \"secret-bad-token\"\n").unwrap();
        let err_msg = Config::load(Some(&path)).unwrap_err().to_string();
        assert!(
            !err_msg.contains("secret-bad-token"),
            "invalid enum value must not leak: {err_msg}"
        );
        assert!(err_msg.contains("expected one of"), "{err_msg}");
    }

    #[test]
    fn unreadable_environment_overrides_are_warnings_without_their_values() {
        let env: HashMap<&str, &str> = [
            ("TASKVOICE_ASR_TIMEOUT_SECS", "sixty"),
            ("TASKVOICE_NOTIFY", "maybe"),
            ("TASKVOICE_UI_OVERLAY_EXIT", "sometimes"),
            ("TASKVOICE_DEFAULT_DUE_TIME", "5pm"),
            ("TASKVOICE_MEETING_CHUNK_SECS", "  "),
            ("TASKVOICE_LLM_TIMEOUT_SECS", " 30 "),
        ]
        .into_iter()
        .collect();
        let mut cfg = Config::default();
        let warnings = cfg.apply_env_with(|k| env.get(k).map(|s| (*s).to_string()));
        let all = warnings.join("\n");
        assert_eq!(warnings.len(), 4, "{all}");
        for name in [
            "TASKVOICE_ASR_TIMEOUT_SECS",
            "TASKVOICE_NOTIFY",
            "TASKVOICE_UI_OVERLAY_EXIT",
            "TASKVOICE_DEFAULT_DUE_TIME",
        ] {
            assert!(all.contains(name), "{name} missing: {all}");
        }
        for value in ["sixty", "maybe", "sometimes", "5pm"] {
            assert!(!all.contains(value), "value `{value}` leaked: {all}");
        }
        // Ignored overrides leave the configured values; readable ones still apply.
        assert_eq!(cfg.asr.timeout_secs, AsrConfig::default().timeout_secs);
        assert!(cfg.behavior.notify);
        assert_eq!(cfg.behavior.default_due_time, "23:59:59");
        assert_eq!(cfg.llm.timeout_secs, 30);
    }

    #[test]
    fn default_due_time_is_validated_when_the_config_is_loaded() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        for good in ["18:00", "07:30:15"] {
            fs::write(
                &path,
                format!("[behavior]\ndefault_due_time = \"{good}\"\n"),
            )
            .unwrap();
            let loaded = Config::load_with_env(Some(&path), |_| None).unwrap();
            assert_eq!(loaded.config.behavior.default_due_time, good);
        }
        fs::write(&path, "[behavior]\ndefault_due_time = \"5pm\"\n").unwrap();
        let err = Config::load_with_env(Some(&path), |_| None).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidValue { .. }), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("behavior.default_due_time"), "{msg}");
        assert!(msg.contains("HH:MM or HH:MM:SS"), "{msg}");
        assert!(msg.contains(&path.display().to_string()), "{msg}");
    }

    #[test]
    fn a_missing_config_file_states_its_cause_once() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("does-not-exist.toml");
        let err = anyhow::Error::from(Config::load_with_env(Some(&missing), |_| None).unwrap_err());
        let lines: Vec<String> = err.chain().map(ToString::to_string).collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("does-not-exist.toml"), "{lines:?}");
        assert!(!lines[0].contains("os error"), "cause repeated: {lines:?}");
    }

    #[test]
    fn load_reports_missing_and_invalid_toml_cleanly() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("does-not-exist.toml");
        assert!(matches!(
            Config::load(Some(&missing)).unwrap_err(),
            ConfigError::ReadFailed { .. }
        ));

        let broken = dir.path().join("broken.toml");
        fs::write(&broken, "[llm\nmodel = ").unwrap();
        assert!(matches!(
            Config::load(Some(&broken)).unwrap_err(),
            ConfigError::ParseFailed { .. }
        ));
    }

    #[test]
    fn env_var_validation_and_masked_hints_prevent_secret_leaks() {
        assert!(is_valid_env_var_name("OPENAI_API_KEY"));
        assert!(is_valid_env_var_name("_MY_KEY_2"));
        assert!(!is_valid_env_var_name("sk-12345secret"));
        assert!(!is_valid_env_var_name(""));
        assert!(looks_like_literal_secret("sk-12345secret"));
        assert!(looks_like_literal_secret("gsk_abc123"));
        assert!(!looks_like_literal_secret("OPENAI_API_KEY"));

        let asr = AsrConfig {
            api_key_env: Some("sk-super-secret-value".into()),
            ..Default::default()
        };
        let hint = asr.api_key_hint();
        assert!(hint.contains("looks like a literal API key"));
        assert!(!hint.contains("sk-super-secret-value"));
    }

    #[cfg(unix)]
    #[test]
    fn save_to_file_sets_0600_permissions_when_inline_key_present() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("secret-config.toml");
        let cfg = Config {
            asr: AsrConfig {
                api_key: Some("sk-test-key".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        cfg.save_to_file(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn parse_error_redacts_raw_toml_api_key_secret_and_normalizes_low_sample_rate() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("broken-secret.toml");
        fs::write(
            &path,
            "[asr]\napi_key = \"sk-super-secret-leak-999\"\nbase_url = [\n",
        )
        .unwrap();
        let err_msg = Config::load(Some(&path)).unwrap_err().to_string();
        assert!(
            !err_msg.contains("sk-super-secret-leak-999"),
            "parse error must never echo raw secret: {err_msg}"
        );

        let low_sr = dir.path().join("low-sr.toml");
        fs::write(&low_sr, "[audio]\nsample_rate = 100\n").unwrap();
        let loaded = Config::load(Some(&low_sr)).unwrap();
        assert_eq!(loaded.config.audio.sample_rate, MIN_AUDIO_SAMPLE_RATE);
    }

    #[test]
    fn parse_error_on_the_secret_line_reports_location_without_the_secret() {
        let dir = TempDir::new().unwrap();
        let cases = [
            // Unterminated string: the error points inside the secret value.
            "[asr]\napi_key = \"sk-super-secret-leak-999\n",
            // Unquoted value: the error span covers the whole secret.
            "[asr]\napi_key = sk-super-secret-leak-999\n",
            // Duplicate key: the second value is the secret.
            "[asr]\napi_key = \"a\"\napi_key = \"sk-super-secret-leak-999\"\n",
        ];
        for raw in cases {
            let path = dir.path().join("broken-secret-line.toml");
            fs::write(&path, raw).unwrap();
            let err_msg = Config::load(Some(&path)).unwrap_err().to_string();
            assert!(
                !err_msg.contains("sk-super-secret-leak-999"),
                "parse error must never echo raw secret: {err_msg}"
            );
            assert!(
                err_msg.contains("line "),
                "parse error should keep its location: {err_msg}"
            );
        }
    }

    #[test]
    fn looks_like_literal_secret_classifies_lowercase_hex_tokens_and_always_saves_0600() {
        assert!(looks_like_literal_secret(
            "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4"
        ));
        assert!(!looks_like_literal_secret("MY_CUSTOM_API_KEY"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("plain-config.toml");
            Config::default().save_to_file(&path).unwrap();
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn provider_origin_checks_userinfo_and_trims_api_key_whitespace() {
        assert!(!same_provider_origin(
            "https://tenant-a:pass-a@proxy.example/v1",
            "https://tenant-b:pass-b@proxy.example/v1"
        ));
        assert!(same_provider_origin(
            "https://proxy.example/v1",
            "https://proxy.example/v2"
        ));
        let asr = AsrConfig {
            api_key_env: Some(" MY_KEY ".into()),
            ..Default::default()
        };
        let resolved =
            asr.resolve_api_key_with(|k| (k == "MY_KEY").then(|| " sk-trimmed \n".into()));
        assert_eq!(resolved.as_deref(), Some("sk-trimmed"));
    }
}
