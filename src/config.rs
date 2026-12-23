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
//!   temporary file plus rename) and directories with [`crate::state::ensure_private_dir`] (`0700`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use directories::BaseDirs;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::domain::parse_time_of_day;
use crate::http::{MIN_TIMEOUT_SECS, is_http_address};

mod pass_through;

pub(crate) use pass_through::{PassThrough, extra_form_fields, merge_extra_body};
use pass_through::{parse_field_value, pass_through_warnings};

pub use crate::state::write_private_file_atomic;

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
    /// The file at `path` could not be used, for the reason in `problem` (`missing`: it does not
    /// exist). The settings are the built-in defaults and stand for nothing the user chose; only
    /// `doctor` goes on with them ([`LoadedConfig::unusable`]).
    Unusable {
        path: PathBuf,
        missing: bool,
        problem: String,
    },
}

/// A configuration together with where it came from and what was wrong with it but did not stop
/// it from loading (unknown tables and keys, unreadable environment overrides).
#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub config: Config,
    pub source: ConfigSource,
    /// One line per problem, never containing a configured value.
    pub warnings: Vec<String>,
    /// Which servers the file or the environment set up, as opposed to leaving the built-in
    /// local default in place.
    pub configured: ConfiguredServers,
}

impl LoadedConfig {
    /// What `doctor` reports on when the config file cannot be used: the built-in defaults and
    /// what is wrong with the file. `Err(err)` when `err` is not about a file.
    pub(crate) fn unusable(err: ConfigError) -> Result<Self, ConfigError> {
        let (path, missing) = match &err {
            ConfigError::NoHomeDir => return Err(err),
            ConfigError::ReadFailed { path, source } => {
                (path, source.kind() == std::io::ErrorKind::NotFound)
            }
            ConfigError::ParseFailed { path, .. }
            | ConfigError::WriteFailed { path, .. }
            | ConfigError::InvalidValue { path, .. } => (path, false),
        };
        let problem = match std::error::Error::source(&err) {
            Some(source) => format!("{err}: {source}"),
            None => err.to_string(),
        };
        Ok(Self {
            config: Config::default(),
            source: ConfigSource::Unusable {
                path: path.clone(),
                missing,
                problem,
            },
            warnings: Vec::new(),
            configured: ConfiguredServers::default(),
        })
    }
}

/// The command that opens the config file at `path` in the user's editor. It names the file
/// unless taskvoice finds it on its own.
pub fn config_edit_command(path: &Path) -> String {
    let found = std::env::var_os("TASKVOICE_CONFIG")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| default_config_path().ok());
    if found.as_deref() == Some(path) {
        "taskvoice config edit".to_string()
    } else {
        format!("taskvoice --config {} config edit", shell_arg(path))
    }
}

/// Whether the config file has a non-empty `[asr]` / `[llm]` table, or a `TASKVOICE_ASR_*` /
/// `TASKVOICE_LLM_*` setting variable is set. `doctor` treats a server nobody set up as optional.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConfiguredServers {
    pub asr: bool,
    pub llm: bool,
}

impl ConfiguredServers {
    pub fn get(self, section: ProviderSection) -> bool {
        match section {
            ProviderSection::Asr => self.asr,
            ProviderSection::Llm => self.llm,
        }
    }

    fn set(&mut self, section: ProviderSection, value: bool) {
        match section {
            ProviderSection::Asr => self.asr = value,
            ProviderSection::Llm => self.llm = value,
        }
    }

    /// True when at least one server is set up.
    pub fn any(self) -> bool {
        self.asr || self.llm
    }
}

/// A parsed config file: its settings, its unknown-key warnings and the raw table.
#[derive(Debug, Default)]
struct ParsedFile {
    config: Config,
    warnings: Vec<String>,
    table: toml::Table,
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
    pub ask: AskConfig,
    pub agents: AgentsConfig,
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
    /// Send the vocabulary (and, in meetings, attendees and the end of the previous chunk) as the
    /// `prompt` form field. Turn off for a server that refuses `prompt`, such as Mistral's.
    /// Default true. Env: `TASKVOICE_ASR_SEND_PROMPT`.
    pub send_prompt: bool,
    /// Extra form fields sent with every transcription request, for server options taskvoice has
    /// no setting for; a list is sent as one field per item (`"languages[]" = ["en", "de"]`). A
    /// field taskvoice sends itself wins, and `file`, `model` and `stream` are never replaced.
    /// Read only from the user's config file; values are never shown. Default none.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_fields: BTreeMap<String, serde_json::Value>,
    /// A local program that transcribes instead of the server: the program and its arguments,
    /// run without a shell, with the argument `{file}` replaced by the audio file's path; what it
    /// prints is the transcript. It gets the same deadline as a server request. Read only from
    /// the user's config file, never from a repository or the environment. Default none (use the
    /// server).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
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
            send_prompt: true,
            extra_fields: BTreeMap::new(),
            command: Vec::new(),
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
        ProviderSection::Asr.resolve_api_key_with(
            self.api_key_env.as_deref(),
            self.api_key.as_deref(),
            env_lookup,
        )
    }

    pub fn api_key_hint(&self) -> String {
        ProviderSection::Asr.api_key_hint(self.api_key_env.as_deref())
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
    /// Extra top-level fields of every chat request, for server options taskvoice has no setting
    /// for (`top_p = 0.9`). A field taskvoice sets itself wins, and `model`, `messages` and
    /// `stream` are never replaced. Read only from the user's config file; values are never shown.
    /// Default none.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_body: BTreeMap<String, serde_json::Value>,
    /// See [`ResponseFormat`]. Default `off`. Env: `TASKVOICE_LLM_RESPONSE_FORMAT`.
    pub response_format: ResponseFormat,
    /// Embedding model of the same server (`POST {base_url}/embeddings`). When set, `ask`
    /// prefers the tasks and findings closest in meaning to the question when not all of them
    /// fit in `ask.context_chars`, and sends their text to that endpoint to compare them (see
    /// `qa::semantic`). Default none: off, nothing more is sent. Env:
    /// `TASKVOICE_LLM_EMBEDDING_MODEL` (blank clears it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedding_model: Option<String>,
}

/// Whether structuring and meeting requests ask the server for JSON (`llm.response_format`).
/// When on, those requests also carry `max_tokens`, generous for the prompt, and a reply cut
/// off by it is requested once more without it. A server that answers 400 or 422 is asked
/// again without `max_tokens`, then without `response_format`, and the process remembers what
/// it refused. Every reply is validated either way.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ResponseFormat {
    /// Ask for JSON in the prompt only, as before.
    #[default]
    Off,
    /// Send `response_format: {"type": "json_object"}`: any JSON object.
    JsonObject,
    /// Send `response_format: {"type": "json_schema", ...}` with the shape of each reply.
    JsonSchema,
}

impl ResponseFormat {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "json_object" => Some(Self::JsonObject),
            "json_schema" => Some(Self::JsonSchema),
            _ => None,
        }
    }

    /// The setting's value as written in the config file.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::JsonObject => "json_object",
            Self::JsonSchema => "json_schema",
        }
    }
}

/// What a meeting asks the speech-to-text server for so its transcript tells speakers apart
/// (`meeting.speakers`, `meeting --speakers`). Speaker segments a server returns without being
/// asked are kept either way.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SpeakerLabels {
    /// Ask for nothing extra.
    #[default]
    Off,
    /// OpenAI style: `response_format=diarized_json` and `chunking_strategy=auto`, without the
    /// vocabulary hint, which that model does not accept.
    DiarizedJson,
    /// Mistral style: `diarize=true` and `timestamp_granularities=segment`.
    Diarize,
}

impl SpeakerLabels {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "diarized_json" => Some(Self::DiarizedJson),
            "diarize" => Some(Self::Diarize),
            _ => None,
        }
    }

    /// The setting's value as written in the config file.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::DiarizedJson => "diarized_json",
            Self::Diarize => "diarize",
        }
    }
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
            extra_body: BTreeMap::new(),
            response_format: ResponseFormat::Off,
            embedding_model: None,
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
        ProviderSection::Llm.resolve_api_key_with(
            self.api_key_env.as_deref(),
            self.api_key.as_deref(),
            env_lookup,
        )
    }

    pub fn api_key_hint(&self) -> String {
        ProviderSection::Llm.api_key_hint(self.api_key_env.as_deref())
    }
}

/// The two OpenAI-compatible servers: speech-to-text (`[asr]`) and the language model (`[llm]`).
/// Their URL and credential settings follow the same rules, implemented once here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderSection {
    Asr,
    Llm,
}

impl ProviderSection {
    pub const ALL: [Self; 2] = [Self::Asr, Self::Llm];

    /// The table name in `config.toml` (`asr`, `llm`).
    pub fn key(self) -> &'static str {
        match self {
            Self::Asr => "asr",
            Self::Llm => "llm",
        }
    }

    /// The variable that holds this server's key itself and wins over the file.
    pub fn api_key_var(self) -> &'static str {
        match self {
            Self::Asr => "TASKVOICE_ASR_API_KEY",
            Self::Llm => "TASKVOICE_LLM_API_KEY",
        }
    }

    /// The variable that overrides `base_url`.
    pub fn base_url_var(self) -> &'static str {
        match self {
            Self::Asr => "TASKVOICE_ASR_BASE_URL",
            Self::Llm => "TASKVOICE_LLM_BASE_URL",
        }
    }

    /// This section's `(base_url, api_key_env, api_key)` in `cfg`.
    pub fn endpoint(self, cfg: &Config) -> (&str, Option<&str>, Option<&str>) {
        match self {
            Self::Asr => (
                &cfg.asr.base_url,
                cfg.asr.api_key_env.as_deref(),
                cfg.asr.api_key.as_deref(),
            ),
            Self::Llm => (
                &cfg.llm.base_url,
                cfg.llm.api_key_env.as_deref(),
                cfg.llm.api_key.as_deref(),
            ),
        }
    }

    /// The key to send, first non-blank of: [`ProviderSection::api_key_var`], the variable named
    /// by `api_key_env` (only when that is a valid variable name), `api_key`.
    pub fn resolve_api_key_with(
        self,
        api_key_env: Option<&str>,
        api_key: Option<&str>,
        env_lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<String> {
        let non_blank = |value: Option<String>| {
            value
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        if let Some(val) = non_blank(env_lookup(self.api_key_var())) {
            return Some(val);
        }
        if let Some(env_name) = api_key_env.map(str::trim)
            && is_valid_env_var_name(env_name)
            && let Some(val) = non_blank(env_lookup(env_name))
        {
            return Some(val);
        }
        non_blank(api_key.map(ToString::to_string))
    }

    /// What to set when the server rejected the key, never repeating a configured value.
    pub fn api_key_hint(self, api_key_env: Option<&str>) -> String {
        let section = self.key();
        let var = self.api_key_var();
        match api_key_env {
            Some(env_name) if looks_like_literal_secret(env_name) => format!(
                "`{section}.api_key_env` looks like a literal API key rather than an env var name — rename `api_key_env` to `api_key` in config.toml or set it to an env var name like `{var}`"
            ),
            Some(env_name) => format!("set environment variable `{env_name}` (or `{var}`)"),
            None => format!(
                "set `{section}.api_key` / `{section}.api_key_env` in config.toml or export `{var}`"
            ),
        }
    }

    /// The warning for a configured `api_key_env` that is not a valid variable name (it is
    /// ignored when the key is looked up), or `None`. Never contains the value.
    fn api_key_env_warning(self, api_key_env: Option<&str>) -> Option<String> {
        let name = api_key_env.map(str::trim).filter(|s| !s.is_empty())?;
        if is_valid_env_var_name(name) {
            return None;
        }
        let section = self.key();
        Some(format!(
            "`{section}.api_key_env` is not a valid environment variable name, so it is ignored; if it holds the key itself, move it to `{section}.api_key` or set `{}`",
            self.api_key_var()
        ))
    }

    /// The warning for a `base_url` that is not an `http://` or `https://` address with a host,
    /// with the corrected address when it can be shown safely, or `None`.
    fn base_url_warning(self, base_url: &str, from_env: bool) -> Option<String> {
        let suggestion = check_base_url(base_url).err()?;
        let section = self.key();
        let source = if from_env {
            format!(" (from {})", self.base_url_var())
        } else {
            String::new()
        };
        Some(format!(
            "`{section}.base_url`{source} is not an http:// or https:// address ({}); requests to that server fail until it is fixed",
            base_url_advice(base_url, suggestion.as_deref())
        ))
    }
}

/// What to do about a `base_url` that [`check_base_url`] rejected, never repeating more of it
/// than the suggestion holds.
fn base_url_advice(raw: &str, suggestion: Option<&str>) -> String {
    match suggestion {
        Some(url) => format!("did you mean `{url}`?"),
        None if raw.contains("://") => {
            "it must start with http:// or https:// and name a host".to_string()
        }
        None => "add http:// or https:// in front of the address".to_string(),
    }
}

/// `Ok` when `raw` is an `http://` or `https://` URL with a host. Otherwise `Err` with the
/// corrected address when it is obvious and safe to print, else `Err(None)`.
///
/// A suggestion is made only for a bare `host[:port][/path]` whose host is `localhost`, an IP
/// address or a dotted host name, and it holds only the scheme, host and port (`/…` stands for a
/// path left out), so a key pasted into the setting is never repeated. Local and private
/// addresses get `http://`, others `https://`.
pub fn check_base_url(raw: &str) -> Result<(), Option<String>> {
    let trimmed = raw.trim();
    if is_http_address(trimmed) {
        return Ok(());
    }
    if trimmed.contains("://") || trimmed.contains(['@', '?', '#']) {
        return Err(None);
    }
    let (authority, path) = match trimmed.split_once('/') {
        Some((authority, path)) => (authority, !path.is_empty()),
        None => (trimmed, false),
    };
    let (host, port) = match authority.strip_prefix('[') {
        Some(bracketed) => match bracketed.split_once(']') {
            Some((host, rest)) => (host, rest.strip_prefix(':')),
            None => return Err(None),
        },
        None => match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        },
    };
    let host_ok = host.eq_ignore_ascii_case("localhost")
        || host.parse::<std::net::IpAddr>().is_ok()
        || is_dotted_host_name(host);
    let port_ok = port.is_none_or(|port| !port.is_empty() && port.parse::<u16>().is_ok());
    if !host_ok || !port_ok {
        return Err(None);
    }
    let scheme = if is_private_host(host) {
        "http"
    } else {
        "https"
    };
    let candidate = format!("{scheme}://{authority}");
    if !is_http_address(&candidate) {
        return Err(None);
    }
    Err(Some(if path {
        format!("{candidate}/…")
    } else {
        candidate
    }))
}

/// A DNS host name with at least two labels and an alphabetic top-level label (`gpu.lan`,
/// `api.example.com`), which pasted keys and tokens practically never are.
fn is_dotted_host_name(host: &str) -> bool {
    let labels: Vec<&str> = host.split('.').collect();
    let Some(top) = labels.last() else {
        return false;
    };
    labels.len() >= 2
        && host.len() <= 253
        && (2..=24).contains(&top.len())
        && top.chars().all(|c| c.is_ascii_alphabetic())
        && labels.iter().all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// Whether `host` is this machine or a private network address, where servers usually speak
/// plain HTTP.
fn is_private_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost")
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".lan")
        || host.ends_with(".internal")
    {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => {
            ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified()
        }
        Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Err(_) => false,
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
/// Minimum non-zero silence-stop window (seconds); 0 disables silence stop.
pub const MIN_SILENCE_STOP_SECS: u64 = 2;
/// Minimum meeting audio chunk length (seconds).
pub const MIN_MEETING_CHUNK_SECS: u64 = 15;
/// Maximum meeting chunks transcribed concurrently.
pub const MAX_MEETING_ASR_CONCURRENCY: usize = 8;

/// Whether a setting was raised to its minimum or lowered to its maximum by [`Config::normalize`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bound {
    AtLeast(u64),
    AtMost(u64),
}

/// A setting whose value was outside the supported range and was clamped to it
/// ([`Config::normalize`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Raised {
    pub setting: &'static str,
    pub bound: Bound,
}

impl Raised {
    fn warning(self) -> String {
        let Self { setting, bound } = self;
        match bound {
            Bound::AtLeast(least) => {
                format!("`{setting}` is below {least}, the least it can be, so {least} is used")
            }
            Bound::AtMost(most) => {
                format!("`{setting}` is above {most}, the most it can be, so {most} is used")
            }
        }
    }

    fn setting_error(self) -> String {
        let Self { setting, bound } = self;
        match bound {
            Bound::AtLeast(least) => format!("`{setting}` must be {least} or more"),
            Bound::AtMost(most) => format!("`{setting}` must be {most} or less"),
        }
    }
}

/// Every setting that an environment variable overrides, as `(setting, variable)`. The two
/// `*_API_KEY` variables hold a key that wins over `api_key_env` and `api_key`, and
/// `TASKVOICE_VOCABULARY` adds terms instead of replacing the list. A test keeps this in step with
/// [`Config::apply_env_with`].
pub const SETTING_ENV_VARS: &[(&str, &str)] = &[
    ("vocabulary", "TASKVOICE_VOCABULARY"),
    ("asr.base_url", "TASKVOICE_ASR_BASE_URL"),
    ("asr.api_key", "TASKVOICE_ASR_API_KEY"),
    ("asr.api_key_env", "TASKVOICE_ASR_API_KEY_ENV"),
    ("asr.model", "TASKVOICE_ASR_MODEL"),
    ("asr.timeout_secs", "TASKVOICE_ASR_TIMEOUT_SECS"),
    ("asr.language", "TASKVOICE_ASR_LANGUAGE"),
    ("asr.send_prompt", "TASKVOICE_ASR_SEND_PROMPT"),
    ("llm.base_url", "TASKVOICE_LLM_BASE_URL"),
    ("llm.api_key", "TASKVOICE_LLM_API_KEY"),
    ("llm.api_key_env", "TASKVOICE_LLM_API_KEY_ENV"),
    ("llm.model", "TASKVOICE_LLM_MODEL"),
    ("llm.timeout_secs", "TASKVOICE_LLM_TIMEOUT_SECS"),
    ("llm.reasoning_effort", "TASKVOICE_LLM_REASONING_EFFORT"),
    ("llm.disable_thinking", "TASKVOICE_LLM_DISABLE_THINKING"),
    ("llm.instructions", "TASKVOICE_LLM_INSTRUCTIONS"),
    ("llm.response_format", "TASKVOICE_LLM_RESPONSE_FORMAT"),
    ("llm.embedding_model", "TASKVOICE_LLM_EMBEDDING_MODEL"),
    ("audio.device", "TASKVOICE_AUDIO_DEVICE"),
    ("audio.sample_rate", "TASKVOICE_AUDIO_SAMPLE_RATE"),
    (
        "audio.max_duration_secs",
        "TASKVOICE_AUDIO_MAX_DURATION_SECS",
    ),
    (
        "audio.stop_after_silence_secs",
        "TASKVOICE_AUDIO_STOP_AFTER_SILENCE_SECS",
    ),
    ("ui.animations", "TASKVOICE_UI_ANIMATIONS"),
    ("ui.overlay_exit", "TASKVOICE_UI_OVERLAY_EXIT"),
    ("ui.show_raw_commands", "TASKVOICE_UI_SHOW_RAW_COMMANDS"),
    // Named like the `--plain` flag it makes permanent.
    ("ui.plain", "TASKVOICE_PLAIN"),
    ("behavior.default_due_time", "TASKVOICE_DEFAULT_DUE_TIME"),
    ("behavior.auto_detect_repo", "TASKVOICE_AUTO_DETECT_REPO"),
    ("behavior.notify", "TASKVOICE_NOTIFY"),
    ("behavior.finding_tag", "TASKVOICE_FINDING_TAG"),
    (
        "behavior.annotate_transcript",
        "TASKVOICE_ANNOTATE_TRANSCRIPT",
    ),
    ("behavior.record_metrics", "TASKVOICE_RECORD_METRICS"),
    (
        "behavior.attach_git_context",
        "TASKVOICE_ATTACH_GIT_CONTEXT",
    ),
    ("behavior.inbox_tag", "TASKVOICE_INBOX_TAG"),
    (
        "behavior.remember_spellings",
        "TASKVOICE_REMEMBER_SPELLINGS",
    ),
    ("behavior.notify_task_text", "TASKVOICE_NOTIFY_TASK_TEXT"),
    ("behavior.hotkey_inbox", "TASKVOICE_HOTKEY_INBOX"),
    ("behavior.single_active", "TASKVOICE_SINGLE_ACTIVE"),
    ("meeting.dir", "TASKVOICE_MEETING_DIR"),
    ("meeting.chunk_secs", "TASKVOICE_MEETING_CHUNK_SECS"),
    (
        "meeting.max_duration_secs",
        "TASKVOICE_MEETING_MAX_DURATION_SECS",
    ),
    (
        "meeting.live_transcribe",
        "TASKVOICE_MEETING_LIVE_TRANSCRIBE",
    ),
    ("meeting.keep_audio", "TASKVOICE_MEETING_KEEP_AUDIO"),
    (
        "meeting.llm_timeout_secs",
        "TASKVOICE_MEETING_LLM_TIMEOUT_SECS",
    ),
    (
        "meeting.asr_concurrency",
        "TASKVOICE_MEETING_ASR_CONCURRENCY",
    ),
    ("meeting.my_name", "TASKVOICE_MEETING_MY_NAME"),
    ("meeting.speakers", "TASKVOICE_MEETING_SPEAKERS"),
    (
        "meeting.system_audio_device",
        "TASKVOICE_MEETING_SYSTEM_AUDIO_DEVICE",
    ),
    ("ask.context_chars", "TASKVOICE_ASK_CONTEXT_CHARS"),
    (
        "agents.harvest_sessions",
        "TASKVOICE_AGENTS_HARVEST_SESSIONS",
    ),
    (
        "agents.harvest_max_chars",
        "TASKVOICE_AGENTS_HARVEST_MAX_CHARS",
    ),
];

/// Variables whose blank value deliberately clears a setting (every other blank variable counts
/// as unset).
pub const CLEAR_ON_BLANK_ENV_VARS: &[&str] = &[
    "TASKVOICE_INBOX_TAG",
    "TASKVOICE_LLM_EMBEDDING_MODEL",
    "TASKVOICE_LLM_INSTRUCTIONS",
    "TASKVOICE_MEETING_DIR",
    "TASKVOICE_MEETING_MY_NAME",
];

/// The variable that overrides `setting` (a dotted key such as `llm.model`), if any.
pub fn setting_env_var(setting: &str) -> Option<&'static str> {
    SETTING_ENV_VARS
        .iter()
        .find(|(key, _)| *key == setting)
        .map(|(_, var)| *var)
}

/// Read a yes/no switch the way every `TASKVOICE_*` switch is read: `true`/`false`, `yes`/`no`,
/// `on`/`off` or `1`/`0` in any letter case. `None` for anything else.
pub fn parse_switch(raw: &str) -> Option<bool> {
    parse_bool(raw)
}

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
    /// Stop a recording (`taskvoice`, `record`, `toggle`) after this many seconds of quiet, once
    /// speech was heard; values from 1 are raised to 2. 0 (the default) keeps recording until you
    /// stop it. Env: `TASKVOICE_AUDIO_STOP_AFTER_SILENCE_SECS`.
    pub stop_after_silence_secs: u64,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            device: None,
            sample_rate: 16_000,
            max_duration_secs: 600,
            stop_after_silence_secs: 0,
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
    /// Show the result briefly (`ui::overlay::OVERLAY_NOTIFY_FLASH_MS`), then close; any key closes it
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
    /// Open Review with the drawer of `task …` commands shown (toggled with `c`).
    /// Default false. Env: `TASKVOICE_UI_SHOW_RAW_COMMANDS`.
    pub show_raw_commands: bool,
    /// Always run as with `--plain`: no animations or colour, and Review as lines of text with
    /// prompts. Default false. Env: `TASKVOICE_PLAIN`.
    pub plain: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            animations: true,
            overlay_exit: OverlayExit::Notify,
            show_raw_commands: false,
            plain: false,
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
    /// Add the spellings remembered with `taskvoice spellings add` to the vocabulary of captures
    /// in their project (see [`crate::spellings`]). Nothing is remembered without that command.
    /// Default true. Env: `TASKVOICE_REMEMBER_SPELLINGS`.
    pub remember_spellings: bool,
    /// Show task descriptions, and Taskwarrior's reason for refusing a change, in desktop
    /// notifications. Off, they show kinds, task numbers and counts only, so no task text or
    /// spoken words reach the system's notification history. Default false.
    /// Env: `TASKVOICE_NOTIFY_TASK_TEXT`.
    pub notify_task_text: bool,
    /// Save nothing from the hotkey without a Review: whole captures wait in `taskvoice inbox`.
    /// Off, new tasks and findings are saved at once and only changes to existing tasks wait there
    /// (a spoken "done", say). For one capture, `toggle --inbox` queues everything and
    /// `toggle --no-inbox` saves everything. Default false. Env: `TASKVOICE_HOTKEY_INBOX`.
    pub hotkey_inbox: bool,
    /// A command run on capture events, for a status bar or a phone push: the program and its
    /// arguments, run without a shell and never waited for, with `TASKVOICE_EVENT`
    /// (`recording_started`, `recording_stopped`, `committed`, `failed`, `queued`),
    /// `TASKVOICE_PROJECT`, `TASKVOICE_COUNT` and `TASKVOICE_SOURCE` set; never task text or
    /// what was said. Read only from the user's config file, never from a repository or the
    /// environment; its arguments are never shown. Default none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub on_event: Vec<String>,
    /// Starting a task in Today or Triage stops the other active tasks of the same list in the
    /// same change, so one task at a time is active. Off by default: then several tasks can be
    /// active at once. Env: `TASKVOICE_SINGLE_ACTIVE`.
    pub single_active: bool,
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
            remember_spellings: true,
            notify_task_text: false,
            hotkey_inbox: false,
            on_event: Vec::new(),
            single_active: false,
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
    /// How many audio chunks may be at the speech-to-text server at once: for a `--file`, a
    /// reprocess and the chunks left when a recording stops (while recording, one at a time). 1
    /// sends one after the other as before; 0 counts as 1, at most 8; `asr.command` always runs
    /// one at a time. Default 2. Env: `TASKVOICE_MEETING_ASR_CONCURRENCY`.
    pub asr_concurrency: usize,
    /// Your name as others say it, such as `Ana` or `Ana Diaz`. Tasks the summary gives to someone
    /// else (`[Ben] Check the split`) then start as skipped in Review, and `--yes` leaves them out.
    /// Unset proposes everyone's tasks alike. Default none.
    /// Env: `TASKVOICE_MEETING_MY_NAME` (blank clears it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub my_name: Option<String>,
    /// Ask the speech-to-text server to tell speakers apart: `off`, `diarized_json` (OpenAI
    /// style) or `diarize` (Mistral style); see [`SpeakerLabels`]. `meeting --speakers`
    /// overrides it for one meeting. Default `off`. Env: `TASKVOICE_MEETING_SPEAKERS`.
    pub speakers: SpeakerLabels,
    /// Where `meeting --system-audio` takes what the computer plays from, matched like
    /// `audio.device`. On macOS an output device (unset: the default output, which must not have
    /// a microphone of its own); a named device that has an input, such as a loopback device, is
    /// recorded through that input. On Linux an input that records the output (a monitor
    /// source), which must be set. Only used with `--system-audio`. Default none.
    /// Env: `TASKVOICE_MEETING_SYSTEM_AUDIO_DEVICE`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_audio_device: Option<String>,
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
            asr_concurrency: 2,
            my_name: None,
            speakers: SpeakerLabels::Off,
            system_audio_device: None,
        }
    }
}

/// `[ask]`: questions about your tasks (`taskvoice ask`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AskConfig {
    /// Characters of task data sent with a question, about four per token: the most urgent open
    /// tasks, then tasks and findings that match the question, then the rest by urgency and
    /// date while there is room. Values below [`MIN_ASK_CONTEXT_CHARS`] count as that.
    /// Default 16000. Env: `TASKVOICE_ASK_CONTEXT_CHARS`.
    pub context_chars: u64,
}

/// The smallest `ask.context_chars` taken into account.
pub const MIN_ASK_CONTEXT_CHARS: u64 = 2_000;

impl Default for AskConfig {
    fn default() -> Self {
        Self {
            context_chars: 16_000,
        }
    }
}

impl AskConfig {
    /// `context_chars`, raised to [`MIN_ASK_CONTEXT_CHARS`].
    pub fn context_budget(&self) -> usize {
        usize::try_from(self.context_chars.max(MIN_ASK_CONTEXT_CHARS)).unwrap_or(usize::MAX)
    }
}

/// `[agents]`: what taskvoice does with coding agents' sessions (`taskvoice harvest`). Only in
/// your own config file: a repository's `.taskvoice.toml` cannot turn it on.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AgentsConfig {
    /// Let `taskvoice harvest`, run by a coding agent's session-end hook (`taskvoice install
    /// claude-harvest`), send the end of the session's conversation to your LLM and queue the
    /// findings and tasks it proposes in the inbox for Review. Off by default: the conversation
    /// leaves your computer when the LLM is remote. Env: `TASKVOICE_AGENTS_HARVEST_SESSIONS`.
    pub harvest_sessions: bool,
    /// Characters of conversation `harvest` sends: the newest messages of you and the agent, without
    /// tool calls or tool output, with known forms of keys and passwords replaced. Between
    /// [`MIN_HARVEST_CHARS`] and [`MAX_HARVEST_CHARS`]; values outside count as the nearer one.
    /// Default 12000. Env: `TASKVOICE_AGENTS_HARVEST_MAX_CHARS`.
    pub harvest_max_chars: u64,
}

/// The smallest `agents.harvest_max_chars` taken into account.
pub const MIN_HARVEST_CHARS: u64 = 1_000;
/// The largest `agents.harvest_max_chars` taken into account.
pub const MAX_HARVEST_CHARS: u64 = 50_000;

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            harvest_sessions: false,
            harvest_max_chars: 12_000,
        }
    }
}

impl AgentsConfig {
    /// `harvest_max_chars`, kept between [`MIN_HARVEST_CHARS`] and [`MAX_HARVEST_CHARS`].
    pub fn harvest_budget(&self) -> usize {
        usize::try_from(
            self.harvest_max_chars
                .clamp(MIN_HARVEST_CHARS, MAX_HARVEST_CHARS),
        )
        .unwrap_or(usize::MAX)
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

/// `path` for display, with the home directory shortened to `~`.
pub fn display_path(path: &Path) -> String {
    display_path_from(path, home_dir().ok().as_deref())
}

/// `path` as one shell word for a command line to copy: `~/…` when that needs no quoting, else
/// the full path in single quotes.
pub(crate) fn shell_arg(path: &Path) -> String {
    let shown = display_path(path);
    let plain = |s: &str| {
        s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-~+@%,:=".contains(c))
    };
    if plain(&shown) {
        return shown;
    }
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

fn display_path_from(path: &Path, home: Option<&Path>) -> String {
    match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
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
        let (parsed, source) = match explicit_path {
            Some(path) => (
                Self::read_file(path)?,
                ConfigSource::File(path.to_path_buf()),
            ),
            None => {
                let default_path = default_config_path()?;
                if default_path.exists() {
                    (
                        Self::read_file(&default_path)?,
                        ConfigSource::File(default_path),
                    )
                } else {
                    (
                        ParsedFile::default(),
                        ConfigSource::Defaults { default_path },
                    )
                }
            }
        };
        let ParsedFile {
            mut config,
            mut warnings,
            table,
        } = parsed;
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
        warnings.extend(config.apply_env_with(&env_lookup));
        let env_set = |name: &str| env_lookup(name).is_some_and(|v| !v.trim().is_empty());
        let mut configured = ConfiguredServers::default();
        for section in ProviderSection::ALL {
            let in_file = table
                .get(section.key())
                .and_then(toml::Value::as_table)
                .is_some_and(|t| !t.is_empty());
            let prefix = format!("TASKVOICE_{}_", section.key().to_ascii_uppercase());
            let in_env = SETTING_ENV_VARS
                .iter()
                .any(|(_, name)| name.starts_with(&prefix) && env_set(name));
            configured.set(section, in_file || in_env);
            let (base_url, api_key_env, _) = section.endpoint(&config);
            warnings.extend(section.base_url_warning(base_url, env_set(section.base_url_var())));
            warnings.extend(section.api_key_env_warning(api_key_env));
        }
        warnings.extend(model_key_warnings(&config));
        Ok(LoadedConfig {
            config,
            source,
            warnings,
            configured,
        })
    }

    pub fn load_from_file(path: &Path) -> Result<Self, ConfigError> {
        Ok(Self::read_file(path)?.config)
    }

    /// Parse the config file at `path`, with a warning for each table or key it does not know.
    fn read_file(path: &Path) -> Result<ParsedFile, ConfigError> {
        let raw = fs::read_to_string(path).map_err(|source| ConfigError::ReadFailed {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse_file_contents(&raw, path)
    }

    /// Parse `raw`, the contents of the config file at `path` (named in errors and warnings),
    /// with a warning for each table or key it does not know.
    fn parse_file_contents(raw: &str, path: &Path) -> Result<ParsedFile, ConfigError> {
        let schema = TomlSchema::config();
        let parse_failed = |err: toml::de::Error| ConfigError::ParseFailed {
            path: path.to_path_buf(),
            message: describe_toml_error(raw, &err, &schema),
        };
        let table: toml::Table = toml::from_str(raw).map_err(parse_failed)?;
        let mut config: Self = toml::from_str(raw).map_err(parse_failed)?;
        let mut warnings: Vec<String> = unknown_keys(&table, &schema.table)
            .into_iter()
            .map(|key| unknown_settings_warning(&[key], path))
            .collect();
        warnings.extend(pass_through_warnings(&config));
        warnings.extend(asr_command_problem(&config.asr.command).map(|problem| {
            format!("`asr.command` {problem}, so transcription fails until it is fixed")
        }));
        warnings.extend(config.normalize().into_iter().map(Raised::warning));
        Ok(ParsedFile {
            config,
            warnings,
            table,
        })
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
                send_prompt: false,
                extra_fields: BTreeMap::from([("languages[]".into(), serde_json::json!(["en"]))]),
                command: vec!["whisper-cli".into(), "-f".into(), "{file}".into()],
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
                extra_body: BTreeMap::from([("top_p".into(), serde_json::json!(0.9))]),
                response_format: ResponseFormat::JsonSchema,
                embedding_model: Some("embedder".into()),
            },
            audio: AudioConfig {
                device: Some("USB mic".into()),
                sample_rate: 48_000,
                max_duration_secs: 60,
                stop_after_silence_secs: 3,
            },
            ui: UiConfig {
                animations: false,
                overlay_exit: OverlayExit::Pause,
                show_raw_commands: true,
                plain: true,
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
                remember_spellings: false,
                notify_task_text: true,
                hotkey_inbox: true,
                on_event: vec!["sketchybar".into(), "--trigger".into(), "taskvoice".into()],
                single_active: true,
            },
            meeting: MeetingConfig {
                dir: Some("~/meetings".into()),
                chunk_secs: 60,
                max_duration_secs: 600,
                live_transcribe: false,
                keep_audio: true,
                llm_timeout_secs: 90,
                asr_concurrency: 4,
                my_name: Some("Ana".into()),
                speakers: SpeakerLabels::Diarize,
                system_audio_device: Some("BlackHole 2ch".into()),
            },
            ask: AskConfig {
                context_chars: 8_000,
            },
            agents: AgentsConfig {
                harvest_sessions: true,
                harvest_max_chars: 20_000,
            },
        }
    }

    /// Clamp values outside the range that works to their effective bounds, so that `config get`
    /// and loaded settings say what is in effect. Returns every adjustment made.
    pub fn normalize(&mut self) -> Vec<Raised> {
        let mut raised = Vec::new();
        for (setting, secs) in [
            ("asr.timeout_secs", &mut self.asr.timeout_secs),
            ("llm.timeout_secs", &mut self.llm.timeout_secs),
        ] {
            if *secs < MIN_TIMEOUT_SECS {
                *secs = MIN_TIMEOUT_SECS;
                raised.push(Raised {
                    setting,
                    bound: Bound::AtLeast(MIN_TIMEOUT_SECS),
                });
            }
        }
        if (1..MIN_AUDIO_SAMPLE_RATE).contains(&self.audio.sample_rate) {
            self.audio.sample_rate = MIN_AUDIO_SAMPLE_RATE;
            raised.push(Raised {
                setting: "audio.sample_rate",
                bound: Bound::AtLeast(u64::from(MIN_AUDIO_SAMPLE_RATE)),
            });
        }
        if (1..MIN_SILENCE_STOP_SECS).contains(&self.audio.stop_after_silence_secs) {
            self.audio.stop_after_silence_secs = MIN_SILENCE_STOP_SECS;
            raised.push(Raised {
                setting: "audio.stop_after_silence_secs",
                bound: Bound::AtLeast(MIN_SILENCE_STOP_SECS),
            });
        }
        if self.meeting.chunk_secs < MIN_MEETING_CHUNK_SECS {
            self.meeting.chunk_secs = MIN_MEETING_CHUNK_SECS;
            raised.push(Raised {
                setting: "meeting.chunk_secs",
                bound: Bound::AtLeast(MIN_MEETING_CHUNK_SECS),
            });
        }
        if self.meeting.asr_concurrency < 1 {
            self.meeting.asr_concurrency = 1;
            raised.push(Raised {
                setting: "meeting.asr_concurrency",
                bound: Bound::AtLeast(1),
            });
        } else if self.meeting.asr_concurrency > MAX_MEETING_ASR_CONCURRENCY {
            self.meeting.asr_concurrency = MAX_MEETING_ASR_CONCURRENCY;
            raised.push(Raised {
                setting: "meeting.asr_concurrency",
                bound: Bound::AtMost(MAX_MEETING_ASR_CONCURRENCY as u64),
            });
        }
        if self.ask.context_chars < MIN_ASK_CONTEXT_CHARS {
            self.ask.context_chars = MIN_ASK_CONTEXT_CHARS;
            raised.push(Raised {
                setting: "ask.context_chars",
                bound: Bound::AtLeast(MIN_ASK_CONTEXT_CHARS),
            });
        }
        if self.agents.harvest_max_chars < MIN_HARVEST_CHARS {
            self.agents.harvest_max_chars = MIN_HARVEST_CHARS;
            raised.push(Raised {
                setting: "agents.harvest_max_chars",
                bound: Bound::AtLeast(MIN_HARVEST_CHARS),
            });
        } else if self.agents.harvest_max_chars > MAX_HARVEST_CHARS {
            self.agents.harvest_max_chars = MAX_HARVEST_CHARS;
            raised.push(Raised {
                setting: "agents.harvest_max_chars",
                bound: Bound::AtMost(MAX_HARVEST_CHARS),
            });
        }
        if let Some(name) = self.meeting.my_name.take() {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                self.meeting.my_name = Some(trimmed.to_string());
            }
        }
        raised
    }

    pub fn save_to_file(&self, path: &Path) -> Result<(), ConfigError> {
        // Never fall back to an empty body: that would atomically replace the user's config.
        let body = toml::to_string_pretty(self).map_err(|e| ConfigError::WriteFailed {
            path: path.to_path_buf(),
            source: std::io::Error::other(format!("could not serialize config: {e}")),
        })?;
        // Always write config.toml with owner-only `0600` permissions (and `0700` for newly
        // created parent directories) so credentials or private endpoints/vocabulary are never
        // world-readable; through a link, as `save` does.
        crate::state::resolve_link(path)
            .and_then(|target| write_private_file_atomic(&target, body.as_bytes(), true))
            .map_err(|source| ConfigError::WriteFailed {
                path: path.to_path_buf(),
                source,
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
        let mut env = EnvOverrides {
            lookup: &env_lookup,
            warnings: Vec::new(),
        };
        env.asr(&mut self.asr);
        env.llm(&mut self.llm);
        env.audio(&mut self.audio);
        env.ui(&mut self.ui);
        env.behavior(&mut self.behavior);
        env.vocabulary(&mut self.vocabulary);
        env.meeting(&mut self.meeting);
        env.ask(&mut self.ask);
        env.agents(&mut self.agents);
        let mut warnings = env.warnings;
        warnings.extend(self.normalize().into_iter().map(Raised::warning));
        warnings
    }
}

/// Reads the `TASKVOICE_*` overrides of [`Config::apply_env_with`], one settings table at a
/// time, and collects a warning for each value that cannot be read (which is then ignored).
struct EnvOverrides<'a> {
    lookup: &'a dyn Fn(&str) -> Option<String>,
    warnings: Vec<String>,
}

const SECONDS: &str = "a whole number of seconds";

/// Replace `setting` with the override, if there is one.
fn set<T>(setting: &mut T, value: Option<T>) {
    if let Some(value) = value {
        *setting = value;
    }
}

impl EnvOverrides<'_> {
    /// The trimmed value of `name`; unset and blank are both no override.
    fn text(&self, name: &str) -> Option<String> {
        (self.lookup)(name)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    }

    /// The override of an optional setting: a blank value clears it (`Some(None)`).
    fn optional_text(&self, name: &str) -> Option<Option<String>> {
        (self.lookup)(name).map(|value| {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
    }

    /// The value of `name` read by `parse`; one it cannot read is ignored with a warning that
    /// names the `expected` form.
    fn parsed<T>(
        &mut self,
        name: &str,
        expected: &str,
        parse: impl Fn(&str) -> Option<T>,
    ) -> Option<T> {
        read_env(self.lookup, &mut self.warnings, name, expected, parse)
    }

    fn flag(&mut self, name: &str) -> Option<bool> {
        self.parsed(name, "true/false, yes/no, on/off or 1/0", parse_bool)
    }

    fn seconds(&mut self, name: &str) -> Option<u64> {
        self.parsed(name, SECONDS, parse_u64)
    }

    fn asr(&mut self, asr: &mut AsrConfig) {
        if let Some(url) = self.text("TASKVOICE_ASR_BASE_URL") {
            replace_provider_url(
                &mut asr.base_url,
                url,
                &mut asr.api_key,
                &mut asr.api_key_env,
            );
        }
        set(&mut asr.model, self.text("TASKVOICE_ASR_MODEL"));
        set(
            &mut asr.api_key_env,
            self.text("TASKVOICE_ASR_API_KEY_ENV").map(Some),
        );
        set(
            &mut asr.language,
            self.text("TASKVOICE_ASR_LANGUAGE").map(Some),
        );
        set(
            &mut asr.timeout_secs,
            self.seconds("TASKVOICE_ASR_TIMEOUT_SECS"),
        );
        set(&mut asr.send_prompt, self.flag("TASKVOICE_ASR_SEND_PROMPT"));
    }

    fn llm(&mut self, llm: &mut LlmConfig) {
        if let Some(url) = self.text("TASKVOICE_LLM_BASE_URL") {
            replace_provider_url(
                &mut llm.base_url,
                url,
                &mut llm.api_key,
                &mut llm.api_key_env,
            );
        }
        set(&mut llm.model, self.text("TASKVOICE_LLM_MODEL"));
        set(
            &mut llm.api_key_env,
            self.text("TASKVOICE_LLM_API_KEY_ENV").map(Some),
        );
        set(
            &mut llm.timeout_secs,
            self.seconds("TASKVOICE_LLM_TIMEOUT_SECS"),
        );
        set(
            &mut llm.reasoning_effort,
            self.text("TASKVOICE_LLM_REASONING_EFFORT").map(Some),
        );
        set(
            &mut llm.disable_thinking,
            self.flag("TASKVOICE_LLM_DISABLE_THINKING"),
        );
        set(
            &mut llm.response_format,
            self.parsed(
                "TASKVOICE_LLM_RESPONSE_FORMAT",
                "off, json_object or json_schema",
                ResponseFormat::parse,
            ),
        );
        set(
            &mut llm.instructions,
            self.optional_text("TASKVOICE_LLM_INSTRUCTIONS"),
        );
        set(
            &mut llm.embedding_model,
            self.optional_text("TASKVOICE_LLM_EMBEDDING_MODEL"),
        );
    }

    fn audio(&mut self, audio: &mut AudioConfig) {
        set(
            &mut audio.device,
            self.text("TASKVOICE_AUDIO_DEVICE").map(Some),
        );
        set(
            &mut audio.sample_rate,
            self.parsed(
                "TASKVOICE_AUDIO_SAMPLE_RATE",
                "a whole number of samples per second (Hz)",
                |s| s.parse::<u32>().ok(),
            ),
        );
        set(
            &mut audio.max_duration_secs,
            self.seconds("TASKVOICE_AUDIO_MAX_DURATION_SECS"),
        );
        set(
            &mut audio.stop_after_silence_secs,
            self.seconds("TASKVOICE_AUDIO_STOP_AFTER_SILENCE_SECS"),
        );
    }

    fn ui(&mut self, ui: &mut UiConfig) {
        set(&mut ui.animations, self.flag("TASKVOICE_UI_ANIMATIONS"));
        set(
            &mut ui.overlay_exit,
            self.parsed(
                "TASKVOICE_UI_OVERLAY_EXIT",
                "notify, pause or instant",
                OverlayExit::parse,
            ),
        );
        set(
            &mut ui.show_raw_commands,
            self.flag("TASKVOICE_UI_SHOW_RAW_COMMANDS"),
        );
        set(&mut ui.plain, self.flag("TASKVOICE_PLAIN"));
    }

    fn behavior(&mut self, behavior: &mut BehaviorConfig) {
        set(
            &mut behavior.default_due_time,
            self.parsed("TASKVOICE_DEFAULT_DUE_TIME", TIME_OF_DAY_FORMS, |s| {
                parse_time_of_day(s).map(|_| s.to_string())
            }),
        );
        set(
            &mut behavior.auto_detect_repo,
            self.flag("TASKVOICE_AUTO_DETECT_REPO"),
        );
        set(&mut behavior.notify, self.flag("TASKVOICE_NOTIFY"));
        set(
            &mut behavior.finding_tag,
            self.text("TASKVOICE_FINDING_TAG"),
        );
        set(
            &mut behavior.annotate_transcript,
            self.flag("TASKVOICE_ANNOTATE_TRANSCRIPT"),
        );
        set(
            &mut behavior.record_metrics,
            self.flag("TASKVOICE_RECORD_METRICS"),
        );
        set(
            &mut behavior.attach_git_context,
            self.flag("TASKVOICE_ATTACH_GIT_CONTEXT"),
        );
        set(
            &mut behavior.remember_spellings,
            self.flag("TASKVOICE_REMEMBER_SPELLINGS"),
        );
        set(
            &mut behavior.notify_task_text,
            self.flag("TASKVOICE_NOTIFY_TASK_TEXT"),
        );
        set(
            &mut behavior.hotkey_inbox,
            self.flag("TASKVOICE_HOTKEY_INBOX"),
        );
        set(
            &mut behavior.single_active,
            self.flag("TASKVOICE_SINGLE_ACTIVE"),
        );
        set(
            &mut behavior.inbox_tag,
            self.optional_text("TASKVOICE_INBOX_TAG"),
        );
    }

    /// `TASKVOICE_VOCABULARY` adds its comma-separated terms to the list, skipping those already
    /// in it (letter case aside).
    fn vocabulary(&mut self, vocabulary: &mut Vec<String>) {
        let Some(terms) = (self.lookup)("TASKVOICE_VOCABULARY") else {
            return;
        };
        for term in terms.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if !vocabulary
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(term))
            {
                vocabulary.push(term.to_string());
            }
        }
    }

    fn meeting(&mut self, meeting: &mut MeetingConfig) {
        set(
            &mut meeting.dir,
            self.optional_text("TASKVOICE_MEETING_DIR"),
        );
        set(
            &mut meeting.chunk_secs,
            self.seconds("TASKVOICE_MEETING_CHUNK_SECS"),
        );
        set(
            &mut meeting.max_duration_secs,
            self.seconds("TASKVOICE_MEETING_MAX_DURATION_SECS"),
        );
        set(
            &mut meeting.live_transcribe,
            self.flag("TASKVOICE_MEETING_LIVE_TRANSCRIBE"),
        );
        set(
            &mut meeting.keep_audio,
            self.flag("TASKVOICE_MEETING_KEEP_AUDIO"),
        );
        set(
            &mut meeting.llm_timeout_secs,
            self.seconds("TASKVOICE_MEETING_LLM_TIMEOUT_SECS"),
        );
        set(
            &mut meeting.asr_concurrency,
            self.parsed(
                "TASKVOICE_MEETING_ASR_CONCURRENCY",
                "a whole number of requests",
                parse_u64,
            )
            .map(|requests| usize::try_from(requests).unwrap_or(usize::MAX)),
        );
        set(
            &mut meeting.my_name,
            self.optional_text("TASKVOICE_MEETING_MY_NAME"),
        );
        set(
            &mut meeting.speakers,
            self.parsed(
                "TASKVOICE_MEETING_SPEAKERS",
                "off, diarized_json or diarize",
                SpeakerLabels::parse,
            ),
        );
        set(
            &mut meeting.system_audio_device,
            self.text("TASKVOICE_MEETING_SYSTEM_AUDIO_DEVICE").map(Some),
        );
    }

    fn agents(&mut self, agents: &mut AgentsConfig) {
        set(
            &mut agents.harvest_sessions,
            self.flag("TASKVOICE_AGENTS_HARVEST_SESSIONS"),
        );
        set(
            &mut agents.harvest_max_chars,
            self.parsed(
                "TASKVOICE_AGENTS_HARVEST_MAX_CHARS",
                "a whole number of characters",
                parse_u64,
            ),
        );
    }

    fn ask(&mut self, ask: &mut AskConfig) {
        set(
            &mut ask.context_chars,
            self.parsed(
                "TASKVOICE_ASK_CONTEXT_CHARS",
                "a whole number of characters",
                parse_u64,
            ),
        );
    }
}

/// A config file opened for changes. Changes rewrite only the settings whose value changes and
/// keep everything else as written: comments, key order, formatting and keys taskvoice does not
/// know. A missing file starts empty, so a new file holds only what was set.
#[derive(Debug, Clone)]
pub struct ConfigDocument {
    path: PathBuf,
    doc: toml_edit::DocumentMut,
    /// The file's settings, without environment overrides.
    settings: Config,
}

impl ConfigDocument {
    /// Open the config file at `path`; a missing file opens as an empty document. A file that is
    /// not valid TOML, or whose settings do not parse, is an error and is never rewritten.
    pub fn open(path: &Path) -> Result<Self, ConfigError> {
        let raw = match fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(source) => {
                return Err(ConfigError::ReadFailed {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        let settings = Config::parse_file_contents(&raw, path)?.config;
        let doc = raw
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| ConfigError::ParseFailed {
                path: path.to_path_buf(),
                message: "invalid TOML".to_string(),
            })?;
        Ok(Self {
            path: path.to_path_buf(),
            doc,
            settings,
        })
    }

    /// The file's settings (defaults for what it leaves out), without environment overrides.
    pub fn settings(&self) -> &Config {
        &self.settings
    }

    /// Whether the file itself sets `setting` (a dotted key such as `llm.model`).
    pub fn contains(&self, setting: &str) -> bool {
        let mut parts = setting.split('.');
        let Some(first) = parts.next() else {
            return false;
        };
        let mut item = self.doc.get(first);
        for part in parts {
            item = item.and_then(|item| item.get(part));
        }
        item.is_some_and(|item| !item.is_none())
    }

    /// Change the document so that its settings become `next`. A setting whose value differs is
    /// replaced in place (keeping its comment) or added; one `next` leaves unset is removed.
    pub fn update(&mut self, next: &Config) {
        let before = settings_table(&self.settings);
        let after = settings_table(next);
        for setting in setting_names() {
            if let Some((table, None)) = PassThrough::parse(&setting) {
                self.update_pass_through(table, next);
                continue;
            }
            let old = table_value(&before, &setting);
            let new = table_value(&after, &setting);
            if old == new {
                continue;
            }
            match new {
                Some(value) => self.set_item(&setting, value),
                None => {
                    self.remove_item(&setting);
                }
            }
        }
        self.settings = next.clone();
    }

    /// [`Self::update`], and write `setting` even when `next` leaves its value as it is in effect:
    /// a value equal to the default, or to what a too small one was raised to, then stands in the
    /// file as the user set it.
    pub fn update_setting(&mut self, setting: &str, next: &Config) {
        self.update(next);
        if PassThrough::parse(setting).is_none()
            && let Some(value) = table_value(&settings_table(next), setting)
        {
            self.set_item(setting, value);
        }
    }

    /// Remove `setting` from the file, so its default applies. `None` when the file did not set
    /// it; otherwise the key settings that were removed with it: when a server's address returns
    /// to a default on another origin, its saved `api_key` and `api_key_env` go too, as with
    /// [`Config::set_setting`].
    pub fn unset(&mut self, setting: &str) -> Result<Option<Vec<String>>, ConfigError> {
        if !self.remove_item(setting) {
            return Ok(None);
        }
        let mut next = Config::parse_file_contents(&self.doc.to_string(), &self.path)?.config;
        let cleared = clear_keys_of_moved_servers(&self.settings, &mut next);
        for name in &cleared {
            self.remove_item(name);
        }
        self.settings = next;
        Ok(Some(cleared))
    }

    /// The file's text as it would be saved.
    pub fn render(&self) -> String {
        self.doc.to_string()
    }

    /// Write the document atomically with owner-only permissions (`0600`), after checking that
    /// it still loads. A config that is a symbolic link (into a dotfiles folder, say) stays one:
    /// the file it points to is replaced.
    pub fn save(&self) -> Result<(), ConfigError> {
        let body = self.render();
        Config::parse_file_contents(&body, &self.path)?;
        let target =
            crate::state::resolve_link(&self.path).map_err(|source| ConfigError::WriteFailed {
                path: self.path.clone(),
                source,
            })?;
        write_private_file_atomic(&target, body.as_bytes(), true).map_err(|source| {
            ConfigError::WriteFailed {
                path: self.path.clone(),
                source,
            }
        })
    }

    fn set_item(&mut self, setting: &str, value: &toml::Value) {
        let mut new = edit_value(value);
        let (table, key) = match setting.split_once('.') {
            Some((table, key)) => (Some(table), key),
            None => (None, setting),
        };
        let slot = match table {
            Some(table) => {
                if self.doc.get(table).is_none_or(toml_edit::Item::is_none) {
                    self.doc
                        .insert(table, toml_edit::Item::Table(toml_edit::Table::new()));
                }
                &mut self.doc[table][key]
            }
            None => &mut self.doc[key],
        };
        if let Some(old) = slot.as_value() {
            *new.decor_mut() = old.decor().clone();
        }
        *slot = toml_edit::Item::Value(new);
    }

    /// Write the fields of `table` that differ in `next`, one by one, so the others keep their
    /// place and comments.
    fn update_pass_through(&mut self, table: PassThrough, next: &Config) {
        let old = table.fields(&self.settings).clone();
        let new = table.fields(next);
        for field in old.keys().filter(|field| !new.contains_key(*field)) {
            self.remove_pass_through(table, field);
        }
        let (section, name) = table.setting().split_once('.').unwrap_or_default();
        for (field, value) in new
            .iter()
            .filter(|(field, value)| old.get(*field) != Some(value))
        {
            let Ok(value) = toml::Value::try_from(value) else {
                continue;
            };
            let section = self.doc.entry(section).or_insert_with(|| {
                let mut table = toml_edit::Table::new();
                table.set_implicit(true);
                toml_edit::Item::Table(table)
            });
            let fields = section
                .as_table_like_mut()
                .map(|section| section.entry(name).or_insert(toml_edit::table()))
                .and_then(toml_edit::Item::as_table_like_mut);
            if let Some(fields) = fields {
                fields.insert(field, toml_edit::Item::Value(edit_value(&value)));
            }
        }
    }

    /// Remove one pass-through field, and its table when that leaves it empty.
    fn remove_pass_through(&mut self, table: PassThrough, field: &str) -> bool {
        let (section, name) = table.setting().split_once('.').unwrap_or_default();
        let Some(section) = self
            .doc
            .get_mut(section)
            .and_then(toml_edit::Item::as_table_like_mut)
        else {
            return false;
        };
        let Some(fields) = section
            .get_mut(name)
            .and_then(toml_edit::Item::as_table_like_mut)
        else {
            return false;
        };
        let removed = fields.remove(field).is_some();
        if fields.is_empty() {
            section.remove(name);
        }
        removed
    }

    /// Remove `setting`; a table left empty goes too, unless a comment sits on its header.
    fn remove_item(&mut self, setting: &str) -> bool {
        if let Some((table, Some(field))) = PassThrough::parse(setting) {
            return self.remove_pass_through(table, field);
        }
        let Some((table, key)) = setting.split_once('.') else {
            return self.doc.remove(setting).is_some();
        };
        let removed = self
            .doc
            .get_mut(table)
            .and_then(toml_edit::Item::as_table_like_mut)
            .and_then(|table| table.remove(key))
            .is_some();
        let left_empty = self
            .doc
            .get(table)
            .and_then(toml_edit::Item::as_table)
            .is_some_and(|t| {
                let commented = t
                    .decor()
                    .prefix()
                    .and_then(toml_edit::RawString::as_str)
                    .is_some_and(|prefix| prefix.contains('#'));
                t.is_empty() && !commented
            });
        if removed && left_empty {
            self.doc.remove(table);
        }
        removed
    }
}

/// Every setting's dotted name, in the order of the config file (`vocabulary`, then each table
/// in turn, keys in declaration order).
pub fn setting_names() -> Vec<String> {
    let text = toml::to_string(&Config::all_fields_exemplar()).unwrap_or_default();
    let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for (key, item) in doc.iter() {
        match item.as_table() {
            Some(table) => names.extend(table.iter().map(|(inner, _)| format!("{key}.{inner}"))),
            None => names.push(key.to_string()),
        }
    }
    names
}

/// `cfg` as a TOML table; unset optional settings are absent.
fn settings_table(cfg: &Config) -> toml::Table {
    toml::Table::try_from(cfg).unwrap_or_default()
}

/// The dotted names of the values (not tables) in `table`.
fn collect_leaf_keys(table: &toml::Table, prefix: &str, out: &mut BTreeSet<String>) {
    for (key, value) in table {
        match value {
            toml::Value::Table(inner) => collect_leaf_keys(inner, &format!("{prefix}{key}."), out),
            _ => {
                out.insert(format!("{prefix}{key}"));
            }
        }
    }
}

/// The value at dotted `setting` in `table`.
fn table_value<'a>(table: &'a toml::Table, setting: &str) -> Option<&'a toml::Value> {
    let mut parts = setting.split('.');
    let mut value = table.get(parts.next()?)?;
    for part in parts {
        value = value.as_table()?.get(part)?;
    }
    Some(value)
}

/// `value` as a formatting-preserving `toml_edit` value.
fn edit_value(value: &toml::Value) -> toml_edit::Value {
    match value {
        toml::Value::String(s) => s.as_str().into(),
        toml::Value::Integer(i) => (*i).into(),
        toml::Value::Float(f) => (*f).into(),
        toml::Value::Boolean(b) => (*b).into(),
        toml::Value::Datetime(d) => d.to_string().into(),
        toml::Value::Array(items) => {
            toml_edit::Value::Array(items.iter().map(edit_value).collect())
        }
        toml::Value::Table(table) => {
            let mut inline = toml_edit::InlineTable::new();
            for (key, value) in table {
                inline.insert(key, edit_value(value));
            }
            toml_edit::Value::InlineTable(inline)
        }
    }
}

/// How a setting is shown by `taskvoice config get`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingDisplay {
    /// The setting is unset (an optional setting with no value).
    Unset,
    /// A secret that is set; its value is never shown.
    Hidden,
    /// The value, as TOML (strings without quotes).
    Value(String),
}

/// Settings whose value is never printed.
const SECRET_SETTINGS: &[&str] = &["asr.api_key", "llm.api_key"];

/// Settings that name a model: shown and stored only through [`shown_model`].
const MODEL_SETTINGS: &[&str] = &["asr.model", "llm.model", "llm.embedding_model"];

/// How to store the key of server `section` (`asr`, `llm`) in the config file without putting
/// it on the command line, for hints.
pub(crate) fn store_key_hint(section: &str) -> String {
    format!(
        "to store the key itself, run `taskvoice config set {section}.api_key -` and paste it (read from standard input, it stays out of your shell history)"
    )
}

/// A warning for each model setting that looks like a key; never contains the value.
fn model_key_warnings(config: &Config) -> Vec<String> {
    [
        (ProviderSection::Asr, "asr.model", Some(config.asr.model.as_str())),
        (ProviderSection::Llm, "llm.model", Some(config.llm.model.as_str())),
        (
            ProviderSection::Llm,
            "llm.embedding_model",
            config.llm.embedding_model.as_deref(),
        ),
    ]
    .into_iter()
    .filter(|(_, _, value)| value.is_some_and(|value| shown_model(value) != value))
    .map(|(section, setting, _)| {
        format!(
            "`{setting}` looks like an API key, so taskvoice does not show it: put the model's name there; {}",
            store_key_hint(section.key())
        )
    })
    .collect()
}

/// What taskvoice shows and records instead of a model setting that holds a key.
pub(crate) const HIDDEN_MODEL: &str = "(hidden: looks like a key)";

/// A model setting's value as taskvoice shows it (`doctor`, errors, notifications, the progress
/// line) and records it (`perf.jsonl`): the name, or [`HIDDEN_MODEL`] when it holds something
/// that looks like a key, pasted into the wrong setting.
pub(crate) fn shown_model(model: &str) -> &str {
    if crate::text::secrets::holds_secret(model) {
        HIDDEN_MODEL
    } else {
        model
    }
}

impl Config {
    /// The value of `setting` (a dotted key) for display, with secrets hidden and credentials
    /// in URLs masked. `None` when `setting` is not a setting.
    pub fn display_setting(&self, setting: &str) -> Option<SettingDisplay> {
        if let Some(argv) = self.command_setting(setting) {
            return Some(if argv.is_empty() {
                SettingDisplay::Unset
            } else {
                SettingDisplay::Value(format!(
                    "{} with {} arguments (not shown)",
                    command_program_name(argv),
                    argv.len() - 1
                ))
            });
        }
        if let Some((table, field)) = PassThrough::parse(setting) {
            let shown = match field {
                Some(field) if table.fields(self).contains_key(field) => SettingDisplay::Hidden,
                Some(_) => SettingDisplay::Unset,
                None => table
                    .describe(self)
                    .map_or(SettingDisplay::Unset, SettingDisplay::Value),
            };
            return Some(shown);
        }
        let schema = TomlSchema::config();
        let kind = schema.value(setting)?;
        if kind.is_table() {
            return None;
        }
        let table = settings_table(self);
        let Some(value) = table_value(&table, setting) else {
            return Some(SettingDisplay::Unset);
        };
        if SECRET_SETTINGS.contains(&setting) {
            return Some(SettingDisplay::Hidden);
        }
        Some(SettingDisplay::Value(match value {
            // A key pasted where a variable name belongs stays hidden.
            toml::Value::String(s)
                if setting.ends_with(".api_key_env") && looks_like_literal_secret(s) =>
            {
                return Some(SettingDisplay::Hidden);
            }
            toml::Value::String(s) if MODEL_SETTINGS.contains(&setting) && shown_model(s) != s => {
                return Some(SettingDisplay::Hidden);
            }
            toml::Value::String(s) if setting.ends_with(".base_url") => display_base_url(s),
            toml::Value::String(s) => s.clone(),
            other => other.to_string(),
        }))
    }

    /// Every setting with its display value, in file order (`vocabulary`, then each table).
    pub fn display_settings(&self) -> Vec<(String, SettingDisplay)> {
        setting_names()
            .into_iter()
            .filter_map(|key| {
                let shown = self.display_setting(&key)?;
                Some((key, shown))
            })
            .collect()
    }

    /// The settings of [`Self::display_settings`] whose value differs from the default. The
    /// values are compared, not what is shown of them, so a hidden one counts too.
    pub fn changed_settings(&self) -> Vec<(String, SettingDisplay)> {
        let (current, default) = (settings_table(self), settings_table(&Self::default()));
        self.display_settings()
            .into_iter()
            .filter(|(name, _)| table_value(&current, name) != table_value(&default, name))
            .collect()
    }

    /// Set `setting` (a dotted key) from command-line text, checked the way the config file is:
    /// numbers, `true`/`false` (or yes/no, on/off, 1/0), the overlay mode, a time of day, a
    /// server address and a variable name must be valid. `vocabulary` takes comma-separated
    /// terms. Changing a server's scheme, host or port clears its saved key settings, as the
    /// setup wizard does; the returned list names what was cleared.
    pub fn set_setting(&mut self, setting: &str, raw: &str) -> Result<Vec<String>, String> {
        if let Some(problem) = name_with_value(setting) {
            return Err(problem);
        }
        if let Some((table, field)) = PassThrough::parse(setting) {
            return self
                .set_pass_through(table, field, raw)
                .map(|()| Vec::new());
        }
        if setting == "asr.command" {
            let argv = parse_command(raw).ok_or_else(|| {
                "`asr.command` must be a list of text in quotes, like [\"whisper-cli\", \"-f\", \"{file}\"], or words separated by spaces".to_string()
            })?;
            if argv.is_empty() {
                return Err(
                    "give a value for `asr.command`, or use `taskvoice config unset asr.command` to return to its default"
                        .to_string(),
                );
            }
            if let Some(problem) = asr_command_problem(&argv) {
                return Err(format!("`asr.command` {problem}"));
            }
            self.asr.command = argv;
            return Ok(Vec::new());
        }
        if setting == "behavior.on_event" {
            let argv = parse_command(raw).ok_or_else(|| {
                "`behavior.on_event` must be a list of text in quotes, like [\"sketchybar\", \"--trigger\", \"taskvoice\"], or words separated by spaces".to_string()
            })?;
            if argv.is_empty() {
                return Err(
                    "give a value for `behavior.on_event`, or use `taskvoice config unset behavior.on_event` to return to its default"
                        .to_string(),
                );
            }
            if argv
                .first()
                .is_some_and(|program| program.trim().is_empty())
            {
                return Err("`behavior.on_event` needs a program first".to_string());
            }
            self.behavior.on_event = argv;
            return Ok(Vec::new());
        }
        let schema = TomlSchema::config();
        let kind = match schema.value(setting) {
            Some(kind) if !kind.is_table() => kind,
            _ => return Err(unknown_setting_message(setting, &schema)),
        };
        let trimmed = raw.trim();
        let expected = || {
            format!(
                "`{setting}` must be {}",
                schema.expected(setting).unwrap_or_default()
            )
        };
        let value = match kind {
            toml::Value::Integer(_) => toml::Value::Integer(
                trimmed
                    .parse::<u64>()
                    .ok()
                    .and_then(|n| i64::try_from(n).ok())
                    .ok_or_else(expected)?,
            ),
            toml::Value::Boolean(_) => {
                toml::Value::Boolean(parse_switch(trimmed).ok_or_else(|| {
                    format!("`{setting}` must be true/false, yes/no, on/off or 1/0")
                })?)
            }
            toml::Value::Array(_) => toml::Value::Array(
                trimmed
                    .split(',')
                    .map(str::trim)
                    .filter(|term| !term.is_empty())
                    .map(|term| toml::Value::String(term.to_string()))
                    .collect(),
            ),
            _ if matches!(
                setting,
                "ui.overlay_exit" | "llm.response_format" | "meeting.speakers"
            ) =>
            {
                toml::Value::String(trimmed.to_ascii_lowercase())
            }
            _ => toml::Value::String(trimmed.to_string()),
        };
        if trimmed.is_empty() && !matches!(kind, toml::Value::Array(_)) {
            return Err(format!(
                "give a value for `{setting}`, or use `taskvoice config unset {setting}` to return to its default"
            ));
        }
        match setting {
            "ui.overlay_exit" if OverlayExit::parse(trimmed).is_none() => return Err(expected()),
            "llm.response_format" if ResponseFormat::parse(trimmed).is_none() => {
                return Err(expected());
            }
            "meeting.speakers" if SpeakerLabels::parse(trimmed).is_none() => {
                return Err(expected());
            }
            "behavior.default_due_time" if parse_time_of_day(trimmed).is_none() => {
                return Err(format!(
                    "`behavior.default_due_time` must be {TIME_OF_DAY_FORMS}"
                ));
            }
            "asr.base_url" | "llm.base_url" => {
                if let Err(suggestion) = check_base_url(trimmed) {
                    return Err(format!(
                        "`{setting}` must be an http:// or https:// address with a host: {}",
                        base_url_advice(trimmed, suggestion.as_deref())
                    ));
                }
            }
            "asr.api_key_env" | "llm.api_key_env" if !is_valid_env_var_name(trimmed) => {
                let section = setting.split('.').next().unwrap_or_default();
                return Err(format!(
                    "`{setting}` must be the name of an environment variable (letters, digits and _); {}",
                    store_key_hint(section)
                ));
            }
            _ => {}
        }

        let mut table = settings_table(self);
        let (section, key) = match setting.split_once('.') {
            Some((section, key)) => (Some(section), key),
            None => (None, setting),
        };
        let slot = match section {
            Some(section) => table
                .entry(section)
                .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                .as_table_mut()
                .ok_or_else(expected)?,
            None => &mut table,
        };
        slot.insert(key.to_string(), value);
        let mut next: Config = toml::Value::Table(table)
            .try_into()
            .map_err(|_| expected())?;
        if let Some(raised) = next.normalize().first() {
            return Err(raised.setting_error());
        }

        let cleared = clear_keys_of_moved_servers(self, &mut next);
        *self = next;
        Ok(cleared)
    }
}

impl Config {
    /// Set one pass-through field from command-line text (see [`parse_field_value`]); the error
    /// names the field, never the value.
    fn set_pass_through(
        &mut self,
        table: PassThrough,
        field: Option<&str>,
        raw: &str,
    ) -> Result<(), String> {
        let name = table.setting();
        let Some(field) = field else {
            return Err(format!(
                "`{name}` holds one value per field: use `taskvoice config set {name}.FIELD VALUE`"
            ));
        };
        let shown = pass_through::shown_name(field);
        if raw.trim().is_empty() {
            return Err(format!(
                "give a value for `{name}.{shown}`, or use `taskvoice config unset {name}.{shown}` to remove it"
            ));
        }
        let value = parse_field_value(raw);
        if let Some(problem) = table.problem(field, &value) {
            return Err(format!("`{name}.{shown}` cannot be set: {problem}"));
        }
        table.fields_mut(self).insert(field.to_string(), value);
        Ok(())
    }
}

impl Config {
    /// The value of a setting that holds a command to run (`asr.command`, `behavior.on_event`),
    /// whose arguments are never shown.
    fn command_setting(&self, setting: &str) -> Option<&[String]> {
        match setting {
            "asr.command" => Some(&self.asr.command),
            "behavior.on_event" => Some(&self.behavior.on_event),
            _ => None,
        }
    }
}

/// The argument of `asr.command` replaced by the audio file's path.
pub(crate) const ASR_COMMAND_FILE: &str = "{file}";

/// What is wrong with `argv` as `asr.command`, if anything (nothing when it is unset).
pub(crate) fn asr_command_problem(argv: &[String]) -> Option<&'static str> {
    let (program, args) = argv.split_first()?;
    if program.trim().is_empty() {
        return Some("needs a program first");
    }
    if !args.iter().any(|arg| arg.contains(ASR_COMMAND_FILE)) {
        return Some("needs an argument {file}, which becomes the audio file's path");
    }
    None
}

/// The file name of `argv`'s program, for messages: never its directory or arguments.
pub(crate) fn command_program_name(argv: &[String]) -> String {
    argv.first()
        .map(Path::new)
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "(none)".into())
}

/// `asr.command` typed on the command line: a TOML list of text, or words separated by spaces.
fn parse_command(raw: &str) -> Option<Vec<String>> {
    #[derive(Deserialize)]
    struct Wrapper {
        v: Vec<String>,
    }
    let text = raw.trim();
    if text.starts_with('[') {
        let value = text.parse::<toml_edit::Value>().ok()?;
        return toml::from_str::<Wrapper>(&format!("v = {value}"))
            .ok()
            .map(|wrapper| wrapper.v);
    }
    Some(text.split_whitespace().map(str::to_string).collect())
}

/// Clear the saved key settings (`api_key`, `api_key_env`) of every server whose address in
/// `next` has another origin (scheme, host, port or credentials) than in `previous`, so a key is
/// never sent to a server it was not saved for; the setup wizard and runtime URL overrides follow
/// the same rule (see [`replace_provider_url`]). Returns the dotted names of the settings cleared.
pub(crate) fn clear_keys_of_moved_servers(previous: &Config, next: &mut Config) -> Vec<String> {
    let mut cleared = Vec::new();
    for provider in ProviderSection::ALL {
        let (old_url, ..) = provider.endpoint(previous);
        let (url, key, env_name) = match provider {
            ProviderSection::Asr => (
                &next.asr.base_url,
                &mut next.asr.api_key,
                &mut next.asr.api_key_env,
            ),
            ProviderSection::Llm => (
                &next.llm.base_url,
                &mut next.llm.api_key,
                &mut next.llm.api_key_env,
            ),
        };
        if old_url == url.as_str() || same_provider_origin(old_url, url) {
            continue;
        }
        let section = provider.key();
        if key.take().is_some() {
            cleared.push(format!("{section}.api_key"));
        }
        if env_name.take().is_some() {
            cleared.push(format!("{section}.api_key_env"));
        }
    }
    cleared
}

/// "unknown setting `x`", with the closest real setting when one is near.
fn unknown_setting_message(setting: &str, schema: &TomlSchema) -> String {
    let mut leaves = BTreeSet::new();
    collect_leaf_keys(&schema.table, "", &mut leaves);
    let suggestion = closest_name(setting, leaves.iter().map(String::as_str))
        .map(|candidate| format!(" (did you mean `{candidate}`?)"))
        .unwrap_or_default();
    format!(
        "`{}` is not a taskvoice setting{suggestion}; `taskvoice config example` lists them all",
        shown_setting_name(setting)
    )
}

/// `name` as messages show it: what follows a `=` (`llm.api_key=KEY`, a value typed into the
/// name) is left out, and a name that looks like a pasted key is replaced so it never leaks.
fn shown_setting_name(name: &str) -> std::borrow::Cow<'_, str> {
    fn safe_part(part: &str) -> &str {
        if crate::text::secrets::holds_secret(part) {
            "(a name that looks like a key)"
        } else {
            part
        }
    }
    match name.split_once('=') {
        Some((before, _)) => format!("{}=…", safe_part(before)).into(),
        None => safe_part(name).into(),
    }
}

/// The refusal of a setting name that holds a `=`: the value typed into it is never repeated.
fn name_with_value(setting: &str) -> Option<String> {
    let (name, _) = setting.split_once('=')?;
    let name = name.trim();
    let key_hint = name
        .strip_suffix(".api_key")
        .map(|section| format!("; {}", store_key_hint(section)))
        .unwrap_or_default();
    let shown = if crate::text::secrets::holds_secret(name) {
        "(a name that looks like a key)"
    } else {
        name
    };
    Some(format!(
        "`{shown}=…` is not a setting name: put the value after the name, separated by a space{key_hint}"
    ))
}

/// Check that `setting` names a setting, for `config get` and `config unset`.
pub fn check_setting_name(setting: &str) -> Result<(), String> {
    if let Some(problem) = name_with_value(setting) {
        return Err(problem);
    }
    if let Some((_, field)) = PassThrough::parse(setting)
        && field.is_none_or(|field| !field.is_empty())
    {
        return Ok(());
    }
    let schema = TomlSchema::config();
    match schema.value(setting) {
        Some(value) if !value.is_table() => Ok(()),
        _ => Err(unknown_setting_message(setting, &schema)),
    }
}

/// What `taskvoice config get` shows for a server address that is not an `http://` or
/// `https://` URL with a host: it could be a pasted key, so it is never repeated.
pub const UNREADABLE_ADDRESS: &str = "(hidden: not an http:// or https:// address)";

/// A server address for display: user name, password, query and fragment replaced by `***`,
/// scheme, host, port and path kept. An address that does not parse as `http://` or `https://`
/// with a host shows as [`UNREADABLE_ADDRESS`]. (Diagnostics use
/// [`crate::http::diagnostic_origin`], which also drops the path; `config get` keeps the path
/// because it is part of the setting the user asked to see.)
fn display_base_url(url: &str) -> String {
    let Some(mut parsed) = reqwest::Url::parse(url.trim())
        .ok()
        .filter(|parsed| matches!(parsed.scheme(), "http" | "https") && parsed.host().is_some())
    else {
        return UNREADABLE_ADDRESS.to_string();
    };
    if !parsed.username().is_empty() {
        let _ = parsed.set_username("***");
    }
    if parsed.password().is_some() {
        let _ = parsed.set_password(Some("***"));
    }
    // Some servers take their key in the path (`/v1/KEY/chat`).
    let hidden: Vec<String> = parsed
        .path_segments()
        .into_iter()
        .flatten()
        .map(
            |segment| match crate::text::secrets::holds_secret(segment) {
                true => "***".to_string(),
                false => segment.to_string(),
            },
        )
        .collect();
    parsed.set_path(&hidden.join("/"));
    if parsed.query().is_some() {
        parsed.set_query(Some("***"));
    }
    if parsed.fragment().is_some() {
        parsed.set_fragment(Some("***"));
    }
    parsed.to_string()
}

/// The example configuration shipped with taskvoice: every setting with its default and a
/// comment (`taskvoice config example`).
pub const EXAMPLE_CONFIG: &str = include_str!("../config.example.toml");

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

/// The settings a TOML file may hold, as a table with every setting populated (see
/// [`Config::all_fields_exemplar`]), plus the allowed values of enum settings and where to read
/// about the file, for warnings and parse errors.
#[derive(Debug, Clone)]
pub(crate) struct TomlSchema {
    pub(crate) table: toml::Table,
    enums: &'static [(&'static str, &'static str)],
    pointer: &'static str,
}

impl TomlSchema {
    pub(crate) fn new<T: Serialize>(
        exemplar: &T,
        enums: &'static [(&'static str, &'static str)],
        pointer: &'static str,
    ) -> Self {
        Self {
            table: toml::Table::try_from(exemplar).unwrap_or_default(),
            enums,
            pointer,
        }
    }

    /// The schema of `config.toml`.
    pub(crate) fn config() -> Self {
        Self::new(
            &Config::all_fields_exemplar(),
            &[
                ("ui.overlay_exit", "one of `notify`, `pause`, `instant`"),
                (
                    "llm.response_format",
                    "one of `off`, `json_object`, `json_schema`",
                ),
                (
                    "meeting.speakers",
                    "one of `off`, `diarized_json`, `diarize`",
                ),
            ],
            "`taskvoice config example` shows every setting",
        )
    }

    /// The value `setting` (a dotted key) holds in the exemplar, if it is a setting.
    pub(crate) fn value(&self, setting: &str) -> Option<&toml::Value> {
        let mut parts = setting.split('.');
        let mut value = self.table.get(parts.next()?)?;
        for part in parts {
            value = value.as_table()?.get(part)?;
        }
        Some(value)
    }

    /// What `setting` must be, in words (`a whole number`), if it is a setting.
    pub(crate) fn expected(&self, setting: &str) -> Option<String> {
        if let Some((_, values)) = self.enums.iter().find(|(key, _)| *key == setting) {
            return Some((*values).to_string());
        }
        let expected = match self.value(setting)? {
            toml::Value::String(_) => "text in quotes, like \"…\"",
            toml::Value::Integer(_) => "a whole number",
            toml::Value::Float(_) => "a number",
            toml::Value::Boolean(_) => "`true` or `false`",
            toml::Value::Datetime(_) => "a date",
            toml::Value::Array(_) => "a list of text in quotes, like [\"a\", \"b\"]",
            toml::Value::Table(_) => "a table of settings",
        };
        Some(expected.to_string())
    }
}

/// The tables and keys of a parsed config file that `known` (the table of a [`TomlSchema`]) does
/// not have, as `[table]` or `table.key`, each with a suggestion when a known name is close.
///
/// Using an all-fields exemplar ensures unset optional settings (`api_key`, `language`,
/// `inbox_tag`, etc.) are still present as typo-suggestion candidates.
pub(crate) fn unknown_keys(raw: &toml::Table, known: &toml::Table) -> Vec<String> {
    let mut out = Vec::new();
    collect_unknown_keys(raw, known, "", &mut out);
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
            // Pass-through tables hold server fields, not settings.
            (toml::Value::Table(_), Some(_)) if PassThrough::parse(&path).is_some() => {}
            (toml::Value::Table(raw_sub), Some(toml::Value::Table(known_sub))) => {
                collect_unknown_keys(raw_sub, known_sub, &format!("{path}."), out);
            }
            (_, Some(_)) => {}
            (value, None) => {
                let shown = shown_setting_name(&path);
                let label = if value.is_table() {
                    format!("table `[{shown}]`")
                } else {
                    format!("key `{shown}`")
                };
                let suggestion = closest_name(key, known.keys().map(String::as_str))
                    .map(|candidate| format!(" (did you mean `{prefix}{candidate}`?)"))
                    .unwrap_or_default();
                out.push(format!("{label}{suggestion}"));
            }
        }
    }
}

/// The candidate closest to `name` within an edit distance of 2, for "did you mean" hints.
pub(crate) fn closest_name<'a>(
    name: &str,
    candidates: impl Iterator<Item = &'a str>,
) -> Option<&'a str> {
    candidates
        .filter(|candidate| edit_distance(candidate, name) <= 2)
        .min_by_key(|candidate| edit_distance(candidate, name))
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

/// Describe a TOML error by its position and a fixed diagnosis, naming the setting and the type
/// it expects when the value has the wrong type. Both TOML and Serde can embed configuration
/// values in the error message itself, including backticks and newlines, so the message is never
/// repeated.
pub(crate) fn describe_toml_error(raw: &str, err: &toml::de::Error, schema: &TomlSchema) -> String {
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
    // Serde's and TOML's wordings for a value of the wrong type or out of range.
    let wrong_value = [
        "unknown variant",
        "invalid type",
        "invalid value",
        "wanted ",
    ]
    .iter()
    .any(|prefix| message.starts_with(prefix));
    let diagnostic = if wrong_value {
        let setting = err.span().and_then(|span| setting_at(raw, span.start));
        let expected = setting.as_deref().and_then(|key| schema.expected(key));
        let what = match (setting, expected) {
            (Some(setting), Some(expected)) => format!("`{setting}` must be {expected}"),
            (Some(setting), None) => format!("`{setting}` has the wrong value type"),
            (None, _) => "wrong value type".to_string(),
        };
        format!("{what} ({})", schema.pointer)
    } else if message.starts_with("duplicate key") {
        "duplicate key".to_string()
    } else if message.starts_with("invalid basic string") {
        "invalid quoted string, check the closing quote and escapes".to_string()
    } else {
        "invalid TOML, check the syntax and value type at this location".to_string()
    };
    format!("{loc}{diagnostic}")
}

/// The dotted name of the setting whose value covers byte `offset` of `raw` (`asr.timeout_secs`),
/// when `raw` is valid TOML.
fn setting_at(raw: &str, offset: usize) -> Option<String> {
    let doc = toml_edit::Document::parse(raw).ok()?;
    find_setting_in_table(doc.as_table(), offset, "")
}

fn find_setting_in_table(table: &toml_edit::Table, offset: usize, prefix: &str) -> Option<String> {
    table.iter().find_map(|(key, item)| {
        let path = format!("{prefix}{key}");
        match item {
            toml_edit::Item::Value(value) => find_setting_in_value(value, offset, &path),
            toml_edit::Item::Table(inner) => {
                find_setting_in_table(inner, offset, &format!("{path}."))
            }
            toml_edit::Item::None | toml_edit::Item::ArrayOfTables(_) => None,
        }
    })
}

fn find_setting_in_value(value: &toml_edit::Value, offset: usize, path: &str) -> Option<String> {
    if let toml_edit::Value::InlineTable(inline) = value
        && let Some(found) = inline
            .iter()
            .find_map(|(key, inner)| find_setting_in_value(inner, offset, &format!("{path}.{key}")))
    {
        return Some(found);
    }
    value
        .span()
        .is_some_and(|span| span.contains(&offset))
        .then(|| path.to_string())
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
        assert!(
            !loaded.behavior.single_active,
            "one active task at a time is opt-in"
        );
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
            ("TASKVOICE_MEETING_ASR_CONCURRENCY", "3"),
            ("TASKVOICE_MEETING_SPEAKERS", "Diarized_JSON"),
            (
                "TASKVOICE_MEETING_SYSTEM_AUDIO_DEVICE",
                " Monitor of Speakers ",
            ),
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
        assert_eq!(cfg.meeting.asr_concurrency, 3);
        assert_eq!(cfg.meeting.speakers, SpeakerLabels::DiarizedJson);
        assert_eq!(
            cfg.meeting.system_audio_device.as_deref(),
            Some("Monitor of Speakers")
        );
    }

    /// A blank variable clears an optional setting, leaves a required one and a number alone,
    /// and is no warning.
    #[test]
    fn a_blank_override_clears_only_optional_settings() {
        let mut cfg = Config::all_fields_exemplar();
        let before = cfg.clone();
        let blank = |name: &str| name.starts_with("TASKVOICE_").then(|| "  ".to_string());
        let warnings = cfg.apply_env_with(blank);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.llm.instructions, None);
        assert_eq!(cfg.llm.embedding_model, None);
        assert_eq!(cfg.behavior.inbox_tag, None);
        assert_eq!(cfg.meeting.dir, None);
        assert_eq!(cfg.llm.model, before.llm.model);
        assert_eq!(cfg.asr.base_url, before.asr.base_url);
        assert_eq!(cfg.asr.language, before.asr.language);
        assert_eq!(cfg.behavior.finding_tag, before.behavior.finding_tag);
        assert_eq!(cfg.asr.timeout_secs, before.asr.timeout_secs);
        assert_eq!(cfg.vocabulary, before.vocabulary);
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
        let ParsedFile {
            config: cfg,
            warnings,
            ..
        } = Config::parse_file_contents(EXAMPLE_CONFIG, path).unwrap();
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
        let ParsedFile {
            config: all_set,
            warnings,
            ..
        } = Config::parse_file_contents(&uncommented, path).unwrap();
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
        let err_msg = Config::load_with_env(Some(&path), |_| None)
            .unwrap_err()
            .to_string();
        assert!(
            !err_msg.contains("secret-bad-token"),
            "invalid enum value must not leak: {err_msg}"
        );
        assert!(
            err_msg.contains("`ui.overlay_exit` must be one of"),
            "{err_msg}"
        );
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
            Config::load_with_env(Some(&missing), |_| None).unwrap_err(),
            ConfigError::ReadFailed { .. }
        ));

        let broken = dir.path().join("broken.toml");
        fs::write(&broken, "[llm\nmodel = ").unwrap();
        assert!(matches!(
            Config::load_with_env(Some(&broken), |_| None).unwrap_err(),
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
        let err_msg = Config::load_with_env(Some(&path), |_| None)
            .unwrap_err()
            .to_string();
        assert!(
            !err_msg.contains("sk-super-secret-leak-999"),
            "parse error must never echo raw secret: {err_msg}"
        );

        let low_sr = dir.path().join("low-sr.toml");
        fs::write(&low_sr, "[audio]\nsample_rate = 100\n").unwrap();
        let loaded = Config::load_with_env(Some(&low_sr), |_| None).unwrap();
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
            let err_msg = Config::load_with_env(Some(&path), |_| None)
                .unwrap_err()
                .to_string();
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
    fn type_errors_name_the_setting_and_the_expected_type_but_never_the_value() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        for (raw, expected) in [
            (
                "[asr]\ntimeout_secs = \"sixty-secret\"\n",
                "line 2, col 16: `asr.timeout_secs` must be a whole number",
            ),
            (
                "vocabulary = \"RoPE-secret\"\n",
                "`vocabulary` must be a list of text in quotes",
            ),
            (
                "[ui]\noverlay_exit = \"secret-mode\"\n",
                "`ui.overlay_exit` must be one of `notify`, `pause`, `instant`",
            ),
            (
                "[ui]\noverlay_exit = 7\n",
                "`ui.overlay_exit` must be one of `notify`, `pause`, `instant`",
            ),
            (
                "[behavior]\nnotify = \"yes-secret\"\n",
                "`behavior.notify` must be `true` or `false`",
            ),
            (
                "asr = { timeout_secs = \"x-secret\" }\n",
                "`asr.timeout_secs` must be a whole number",
            ),
            ("asr = \"secret\"\n", "`asr` must be a table of settings"),
        ] {
            fs::write(&path, raw).unwrap();
            let err = Config::load_with_env(Some(&path), |_| None).unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains(expected), "{raw:?}: {msg}");
            assert!(
                msg.contains("`taskvoice config example` shows every setting"),
                "{msg}"
            );
            assert!(!msg.contains("secret"), "value leaked: {msg}");
            assert!(!msg.contains("config.example.toml"), "{msg}");
        }
    }

    #[test]
    fn server_addresses_without_a_scheme_are_reported_with_the_corrected_address() {
        assert_eq!(check_base_url("http://127.0.0.1:8080/v1"), Ok(()));
        assert_eq!(check_base_url("https://api.example.com/v1"), Ok(()));
        // Only the scheme and host are suggested, so nothing else the value holds is repeated.
        for (raw, suggestion) in [
            ("localhost:8080", Some("http://localhost:8080")),
            ("127.0.0.1:8081/v1", Some("http://127.0.0.1:8081/…")),
            ("192.168.1.20:8080/v1", Some("http://192.168.1.20:8080/…")),
            ("[::1]:8080", Some("http://[::1]:8080")),
            ("gpu-box.local:8080/v1", Some("http://gpu-box.local:8080/…")),
            ("api.example.com/v1", Some("https://api.example.com/…")),
            (
                "api.example.com/v1/tok-secret",
                Some("https://api.example.com/…"),
            ),
            ("ftp://files.example.com", None),
            ("user:secret@host.example", None),
            ("host.example/v1?token=secret", None),
            ("sk-pasted-secret", None),
            ("gpu-box:8080", None),
            ("sk-abc.secret123", None),
            (
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
                None,
            ),
            ("", None),
        ] {
            assert_eq!(
                check_base_url(raw),
                Err(suggestion.map(ToString::to_string)),
                "{raw}"
            );
        }

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[llm]\nbase_url = \"localhost:8080\"\n").unwrap();
        let loaded = Config::load_with_env(Some(&path), |_| None).unwrap();
        let all = loaded.warnings.join("\n");
        assert_eq!(loaded.warnings.len(), 1, "{all}");
        assert!(
            all.contains("`llm.base_url` is not an http:// or https:// address (did you mean `http://localhost:8080`?)"),
            "{all}"
        );

        let env = |name: &str| {
            (name == "TASKVOICE_ASR_BASE_URL").then(|| "user:pw-secret@asr.example".to_string())
        };
        let loaded = Config::load_with_env(Some(&path), env).unwrap();
        let all = loaded.warnings.join("\n");
        assert!(
            all.contains("`asr.base_url` (from TASKVOICE_ASR_BASE_URL) is not an http:// or https:// address (add http:// or https:// in front of the address)"),
            "{all}"
        );
        assert!(!all.contains("pw-secret"), "{all}");

        fs::write(&path, "[llm]\nbase_url = \"ftp://files.example\"\n").unwrap();
        let loaded = Config::load_with_env(Some(&path), |_| None).unwrap();
        let all = loaded.warnings.join("\n");
        assert!(
            all.contains("(it must start with http:// or https:// and name a host)"),
            "{all}"
        );

        fs::write(&path, "").unwrap();
        let loaded = Config::load_with_env(Some(&path), |_| None).unwrap();
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
    }

    #[test]
    fn an_api_key_env_that_is_not_a_variable_name_is_reported_without_its_value() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[asr]\napi_key_env = \"sk-pasted-secret\"\n[llm]\napi_key_env = \"OPENAI_API_KEY\"\n",
        )
        .unwrap();
        let loaded = Config::load_with_env(Some(&path), |_| None).unwrap();
        let all = loaded.warnings.join("\n");
        assert_eq!(loaded.warnings.len(), 1, "{all}");
        assert!(
            all.contains("`asr.api_key_env` is not a valid environment variable name, so it is ignored; if it holds the key itself, move it to `asr.api_key` or set `TASKVOICE_ASR_API_KEY`"),
            "{all}"
        );
        assert!(!all.contains("sk-pasted-secret"), "{all}");

        // The same rule through the environment override.
        let env =
            |name: &str| (name == "TASKVOICE_LLM_API_KEY_ENV").then(|| "not a name".to_string());
        let loaded = Config::load_with_env(Some(&path), env).unwrap();
        assert!(
            loaded
                .warnings
                .iter()
                .any(|w| w.starts_with("`llm.api_key_env` is not a valid")),
            "{:?}",
            loaded.warnings
        );
    }

    #[test]
    fn both_servers_resolve_keys_and_hints_by_the_same_rules() {
        for section in ProviderSection::ALL {
            let var = section.api_key_var();
            let lookup = |name: &str| match name {
                "MY_KEY" => Some(" from-variable ".to_string()),
                _ => None,
            };
            assert_eq!(
                section.resolve_api_key_with(Some("MY_KEY"), Some("inline"), lookup),
                Some("from-variable".into())
            );
            assert_eq!(
                section.resolve_api_key_with(Some("sk-not-a-name"), Some(" inline "), lookup),
                Some("inline".into()),
                "an invalid variable name falls through to the inline key"
            );
            let with_override = |name: &str| (name == var).then(|| "override".to_string());
            assert_eq!(
                section.resolve_api_key_with(Some("MY_KEY"), Some("inline"), with_override),
                Some("override".into())
            );
            assert!(section.api_key_hint(None).contains(var));
            assert!(
                section
                    .api_key_hint(Some("sk-pasted"))
                    .contains("looks like a literal API key")
            );
        }
        let asr = AsrConfig {
            api_key_env: Some("ASR_KEY".into()),
            ..Default::default()
        };
        assert_eq!(
            asr.api_key_hint(),
            "set environment variable `ASR_KEY` (or `TASKVOICE_ASR_API_KEY`)"
        );
        let llm = LlmConfig::default();
        assert_eq!(
            llm.api_key_hint(),
            "set `llm.api_key` / `llm.api_key_env` in config.toml or export `TASKVOICE_LLM_API_KEY`"
        );
    }

    #[test]
    fn the_setting_variable_table_matches_the_variables_taskvoice_reads() {
        let read = std::cell::RefCell::new(Vec::new());
        let record = |name: &str| {
            read.borrow_mut().push(name.to_string());
            None
        };
        let mut cfg = Config::default();
        let _ = cfg.apply_env_with(record);
        let _ = cfg.asr.resolve_api_key_with(record);
        let _ = cfg.llm.resolve_api_key_with(record);
        let mut read = read.into_inner();
        read.sort();
        read.dedup();
        let mut listed: Vec<String> = SETTING_ENV_VARS
            .iter()
            .map(|(_, var)| (*var).to_string())
            .collect();
        listed.sort();
        assert_eq!(listed, read);

        let schema = TomlSchema::config();
        for (setting, var) in SETTING_ENV_VARS {
            assert!(
                schema.value(setting).is_some(),
                "{setting} is not a setting"
            );
            assert_eq!(setting_env_var(setting), Some(*var));
        }
        for var in CLEAR_ON_BLANK_ENV_VARS {
            assert!(listed.iter().any(|v| v == var), "{var}");
        }
        // Exhaustively verify that `CLEAR_ON_BLANK_ENV_VARS` equals the exact set of variables
        // whose blank value mutates a populated Config.
        let mut clears_when_blank: Vec<&str> = SETTING_ENV_VARS
            .iter()
            .filter_map(|(_, var)| {
                let mut cfg = Config::all_fields_exemplar();
                let before = cfg.clone();
                let _ = cfg.apply_env_with(|k| (k == *var).then(String::new));
                (cfg != before).then_some(*var)
            })
            .collect();
        clears_when_blank.sort();
        let mut expected_clear: Vec<&str> = CLEAR_ON_BLANK_ENV_VARS.to_vec();
        expected_clear.sort();
        assert_eq!(clears_when_blank, expected_clear);
    }

    #[test]
    fn configured_servers_come_from_the_file_or_the_environment() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "vocabulary = [\"x\"]\n[asr]\n").unwrap();
        let loaded = Config::load_with_env(Some(&path), |_| None).unwrap();
        assert_eq!(loaded.configured, ConfiguredServers::default());
        assert!(!loaded.configured.any());

        fs::write(&path, "[llm]\nmodel = \"m\"\n").unwrap();
        let loaded = Config::load_with_env(Some(&path), |_| None).unwrap();
        assert!(loaded.configured.llm && !loaded.configured.asr);

        let env = |name: &str| (name == "TASKVOICE_ASR_MODEL").then(|| "w".to_string());
        let loaded = Config::load_with_env(Some(&path), env).unwrap();
        assert!(loaded.configured.get(ProviderSection::Asr));
        let blank = |name: &str| (name == "TASKVOICE_ASR_MODEL").then(|| " ".to_string());
        let loaded = Config::load_with_env(Some(&path), blank).unwrap();
        assert!(!loaded.configured.get(ProviderSection::Asr));
    }

    #[test]
    fn updating_a_config_document_keeps_comments_unknown_keys_and_unchanged_settings() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let original = "# my endpoints\n[asr]\nbase_url = \"http://10.0.0.5:8081/v1\" # GPU box\nmodel = \"whisper-large-v3\"\napi_key = \"sk-old\"\n\n[custom]\nkept = true\n";
        fs::write(&path, original).unwrap();

        let mut doc = ConfigDocument::open(&path).unwrap();
        assert!(doc.contains("asr.base_url"));
        assert!(!doc.contains("asr.timeout_secs"));
        let mut next = doc.settings().clone();
        next.asr.base_url = "http://10.0.0.6:8081/v1".into();
        next.asr.api_key = None;
        next.llm.model = "gpt-5-mini".into();
        next.vocabulary = vec!["RoPE".into()];
        doc.update(&next);
        doc.save().unwrap();

        let saved = fs::read_to_string(&path).unwrap();
        assert!(
            saved.starts_with("vocabulary = [\"RoPE\"]\n# my endpoints\n"),
            "{saved}"
        );
        assert!(
            saved.contains("base_url = \"http://10.0.0.6:8081/v1\" # GPU box\n"),
            "{saved}"
        );
        assert!(saved.contains("model = \"whisper-large-v3\"\n"), "{saved}");
        assert!(!saved.contains("api_key"), "{saved}");
        assert!(saved.contains("[custom]\nkept = true\n"), "{saved}");
        assert!(saved.contains("[llm]\nmodel = \"gpt-5-mini\"\n"), "{saved}");
        // Nothing else was written: defaults stay implicit.
        assert!(!saved.contains("timeout_secs"), "{saved}");
        assert!(!saved.contains("[behavior]"), "{saved}");
        let loaded = Config::load_from_file(&path).unwrap();
        assert_eq!(loaded, next);

        // Unset removes the key and returns to the default.
        let mut doc = ConfigDocument::open(&path).unwrap();
        assert_eq!(doc.unset("llm.model").unwrap(), Some(Vec::new()));
        assert_eq!(doc.unset("llm.model").unwrap(), None);
        doc.save().unwrap();
        let loaded = Config::load_from_file(&path).unwrap();
        assert_eq!(loaded.llm.model, LlmConfig::default().model);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn a_new_config_document_holds_only_the_settings_that_differ_from_the_defaults() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nested/config.toml");
        let mut doc = ConfigDocument::open(&path).unwrap();
        let mut next = Config::default();
        next.llm.base_url = "https://api.example.com/v1".into();
        next.llm.api_key_env = Some("OPENAI_API_KEY".into());
        doc.update(&next);
        doc.save().unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[llm]\nbase_url = \"https://api.example.com/v1\"\napi_key_env = \"OPENAI_API_KEY\"\n"
        );
    }

    #[test]
    fn a_broken_config_file_is_never_opened_for_changes() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[asr\napi_key = \"sk-keep\"\n").unwrap();
        assert!(matches!(
            ConfigDocument::open(&path).unwrap_err(),
            ConfigError::ParseFailed { .. }
        ));
        fs::write(&path, "[asr]\ntimeout_secs = \"x\"\n").unwrap();
        assert!(ConfigDocument::open(&path).is_err());
    }

    #[test]
    fn setting_values_from_text_are_checked_like_the_file() {
        let mut cfg = Config::default();
        assert_eq!(cfg.set_setting("asr.timeout_secs", " 90 "), Ok(Vec::new()));
        assert_eq!(cfg.asr.timeout_secs, 90);
        cfg.set_setting("behavior.notify", "off").unwrap();
        assert!(!cfg.behavior.notify);
        cfg.set_setting("ui.overlay_exit", "Pause").unwrap();
        assert_eq!(cfg.ui.overlay_exit, OverlayExit::Pause);
        cfg.set_setting("vocabulary", "RoPE, FlashAttention-3,,")
            .unwrap();
        assert_eq!(cfg.vocabulary, ["RoPE", "FlashAttention-3"]);
        cfg.set_setting("behavior.default_due_time", "18:00")
            .unwrap();
        cfg.set_setting("llm.base_url", "http://localhost:8080/v1")
            .unwrap();

        for (setting, raw, problem) in [
            (
                "asr.timeout_secs",
                "sixty",
                "`asr.timeout_secs` must be a whole number",
            ),
            ("asr.timeout_secs", "-5", "must be a whole number"),
            ("behavior.notify", "maybe", "must be true/false"),
            (
                "ui.overlay_exit",
                "sometimes",
                "must be one of `notify`, `pause`, `instant`",
            ),
            ("behavior.default_due_time", "5pm", "HH:MM or HH:MM:SS"),
            (
                "llm.base_url",
                "localhost:8080",
                "did you mean `http://localhost:8080`?",
            ),
            (
                "asr.api_key_env",
                "sk-secret",
                "must be the name of an environment variable",
            ),
            (
                "llm.modle",
                "x",
                "`llm.modle` is not a taskvoice setting (did you mean `llm.model`?)",
            ),
            ("asr", "x", "is not a taskvoice setting"),
            ("llm.model", " ", "taskvoice config unset llm.model"),
        ] {
            let before = cfg.clone();
            let err = cfg.set_setting(setting, raw).unwrap_err();
            assert!(err.contains(problem), "{setting}={raw}: {err}");
            assert!(!err.contains("sk-secret"), "{err}");
            assert_eq!(cfg, before, "a rejected value changes nothing");
        }
    }

    #[test]
    fn moving_a_server_to_another_origin_clears_its_saved_key_settings() {
        let mut cfg = Config::default();
        cfg.llm.base_url = "https://llm.example/v1".into();
        cfg.llm.api_key = Some("sk-old".into());
        cfg.llm.api_key_env = Some("OLD_KEY".into());
        cfg.asr.api_key = Some("sk-asr".into());

        // Same origin, other path: the key stays.
        assert_eq!(
            cfg.set_setting("llm.base_url", "https://llm.example/v2"),
            Ok(Vec::new())
        );
        assert_eq!(cfg.llm.api_key.as_deref(), Some("sk-old"));

        let cleared = cfg
            .set_setting("llm.base_url", "https://other.example/v1")
            .unwrap();
        assert_eq!(cleared, ["llm.api_key", "llm.api_key_env"]);
        assert!(cfg.llm.api_key.is_none() && cfg.llm.api_key_env.is_none());
        assert_eq!(cfg.llm.base_url, "https://other.example/v1");
        assert_eq!(
            cfg.asr.api_key.as_deref(),
            Some("sk-asr"),
            "other server untouched"
        );
    }

    #[test]
    fn displayed_settings_hide_keys_and_url_credentials() {
        let mut cfg = Config::default();
        cfg.asr.api_key = Some("sk-shown-never".into());
        cfg.llm.base_url = "https://user:pw-secret@llm.example/v1?token=tok-secret".into();
        assert_eq!(
            cfg.display_setting("asr.api_key"),
            Some(SettingDisplay::Hidden)
        );
        assert_eq!(
            cfg.display_setting("llm.api_key"),
            Some(SettingDisplay::Unset)
        );
        assert_eq!(
            cfg.display_setting("asr.timeout_secs"),
            Some(SettingDisplay::Value("60".into()))
        );
        assert_eq!(
            cfg.display_setting("asr.model"),
            Some(SettingDisplay::Value("whisper-large-v3".into()))
        );
        let Some(SettingDisplay::Value(url)) = cfg.display_setting("llm.base_url") else {
            panic!()
        };
        assert!(!url.contains("secret"), "{url}");
        assert!(url.contains("llm.example"), "{url}");
        assert_eq!(cfg.display_setting("asr"), None);
        assert_eq!(cfg.display_setting("nope"), None);

        let all = cfg.display_settings();
        assert_eq!(all[0].0, "vocabulary");
        assert_eq!(all.len(), {
            let mut leaves = BTreeSet::new();
            collect_leaf_keys(&TomlSchema::config().table, "", &mut leaves);
            leaves.len()
        });
        let shown = format!("{all:?}");
        assert!(
            !shown.contains("secret") && !shown.contains("sk-shown-never"),
            "{shown}"
        );
    }

    #[test]
    fn displayed_addresses_hide_user_names_and_addresses_that_do_not_parse() {
        let mut cfg = Config::default();
        cfg.llm.base_url = "https://tok-secret@llm.example/v1#frag-secret".into();
        let Some(SettingDisplay::Value(url)) = cfg.display_setting("llm.base_url") else {
            panic!()
        };
        assert!(!url.contains("secret"), "{url}");
        assert!(url.contains("llm.example/v1"), "{url}");

        for unreadable in [
            "sk-pasted-secret",
            "ftp://user:pw-secret@files.example",
            "mailto:secret@example.com",
        ] {
            cfg.llm.base_url = unreadable.into();
            assert_eq!(
                cfg.display_setting("llm.base_url"),
                Some(SettingDisplay::Value(UNREADABLE_ADDRESS.into())),
                "{unreadable}"
            );
        }
    }

    #[test]
    fn pasted_keys_are_never_displayed_or_repeated_in_load_warnings() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[asr]\napi_key_env = \"sk-pasted-secret\"\n[llm]\nbase_url = \"sk-pasted-secret\"\napi_key_env = \"deadbeefcafe0123\"\n",
        )
        .unwrap();
        let loaded = Config::load_with_env(Some(&path), |_| None).unwrap();
        let warnings = loaded.warnings.join("\n");
        assert!(
            warnings.contains(
                "`llm.base_url` is not an http:// or https:// address (add http:// or https:// in front of the address)"
            ),
            "{warnings}"
        );
        assert!(
            warnings.contains("`asr.api_key_env` is not a valid environment variable name"),
            "{warnings}"
        );
        for setting in ["asr.api_key_env", "llm.api_key_env"] {
            assert_eq!(
                loaded.config.display_setting(setting),
                Some(SettingDisplay::Hidden),
                "{setting}"
            );
        }
        let shown = format!("{:?}\n{warnings}", loaded.config.display_settings());
        assert!(
            !shown.contains("sk-pasted-secret") && !shown.contains("deadbeef"),
            "{shown}"
        );

        // A variable name is not a secret and stays visible.
        let mut cfg = Config::default();
        cfg.asr.api_key_env = Some("MY_ASR_KEY".into());
        assert_eq!(
            cfg.display_setting("asr.api_key_env"),
            Some(SettingDisplay::Value("MY_ASR_KEY".into()))
        );
    }

    #[test]
    fn displayed_paths_shorten_the_home_directory() {
        let home = Path::new("/home/ada");
        for (path, shown) in [
            (
                "/home/ada/.config/taskvoice/config.toml",
                "~/.config/taskvoice/config.toml",
            ),
            ("/home/ada", "~"),
            ("/home/adam/x", "/home/adam/x"),
            ("/etc/taskvoice.toml", "/etc/taskvoice.toml"),
        ] {
            assert_eq!(display_path_from(Path::new(path), Some(home)), shown);
        }
        assert_eq!(display_path_from(Path::new("/a"), None), "/a");
    }

    #[test]
    fn unsetting_a_server_address_clears_the_keys_saved_for_it() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "[asr]\napi_key = \"sk-asr\"\n\n[llm]\nbase_url = \"https://other.example/v1\" # hosted\napi_key = \"sk-old\"\napi_key_env = \"OLD_KEY\"\nmodel = \"m\"\n",
        )
        .unwrap();
        let mut document = ConfigDocument::open(&path).unwrap();
        assert_eq!(
            document.unset("llm.base_url").unwrap(),
            Some(vec![
                "llm.api_key".to_string(),
                "llm.api_key_env".to_string()
            ])
        );
        assert_eq!(
            document.render(),
            "[asr]\napi_key = \"sk-asr\"\n\n[llm]\nmodel = \"m\"\n"
        );
        let settings = document.settings();
        assert!(settings.llm.api_key.is_none() && settings.llm.api_key_env.is_none());
        assert_eq!(settings.llm.base_url, LlmConfig::default().base_url);
        assert_eq!(settings.asr.api_key.as_deref(), Some("sk-asr"));

        // Back to the default origin with only another path: the key stays.
        let default_origin = reqwest::Url::parse(&AsrConfig::default().base_url)
            .unwrap()
            .origin()
            .ascii_serialization();
        fs::write(
            &path,
            format!("[asr]\nbase_url = \"{default_origin}/other\"\napi_key = \"sk-asr\"\n"),
        )
        .unwrap();
        let mut document = ConfigDocument::open(&path).unwrap();
        assert_eq!(document.unset("asr.base_url").unwrap(), Some(Vec::new()));
        assert_eq!(document.render(), "[asr]\napi_key = \"sk-asr\"\n");
        assert_eq!(document.unset("asr.base_url").unwrap(), None);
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

        // Blank `meeting.my_name` normalizes to `None`.
        let mut cfg = Config::default();
        cfg.meeting.my_name = Some("   ".into());
        cfg.normalize();
        assert_eq!(cfg.meeting.my_name, None);
    }
}
