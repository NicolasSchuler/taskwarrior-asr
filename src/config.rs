use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use directories::BaseDirs;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("could not determine user home directory")]
    NoHomeDir,

    #[error("failed to read config file {path}: {source}")]
    ReadFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse config file {path}: {message}")]
    ParseFailed { path: PathBuf, message: String },

    #[error("failed to write config file {path}: {source}")]
    WriteFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    /// Global domain terms passed to ASR prompt and LLM system prompt.
    #[serde(default)]
    pub vocabulary: Vec<String>,
    pub asr: AsrConfig,
    pub llm: LlmConfig,
    pub audio: AudioConfig,
    pub ui: UiConfig,
    pub behavior: BehaviorConfig,
    pub meeting: MeetingConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AsrConfig {
    pub base_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    pub model: String,
    pub timeout_secs: u64,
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
    pub fn resolve_api_key(&self) -> Option<String> {
        self.resolve_api_key_with(|k| std::env::var(k).ok())
    }

    pub fn resolve_api_key_with(
        &self,
        env_lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<String> {
        if let Some(val) = env_lookup("TASKVOICE_ASR_API_KEY").filter(|s| !s.trim().is_empty()) {
            return Some(val);
        }
        if let Some(env_name) = &self.api_key_env
            && is_valid_env_var_name(env_name)
            && let Some(val) = env_lookup(env_name).filter(|s| !s.trim().is_empty())
        {
            return Some(val);
        }
        self.api_key.clone().filter(|s| !s.trim().is_empty())
    }

    pub fn api_key_hint(&self) -> String {
        if let Some(env_name) = &self.api_key_env {
            if !is_valid_env_var_name(env_name) {
                return "`asr.api_key_env` looks like a literal API key rather than an env var name — rename `api_key_env` to `api_key` in config.toml or set it to an env var name like `TASKVOICE_ASR_API_KEY`".to_string();
            }
            format!("set environment variable `{env_name}` (or `TASKVOICE_ASR_API_KEY`)")
        } else {
            "set `asr.api_key` / `asr.api_key_env` in config.toml or export `TASKVOICE_ASR_API_KEY`"
                .to_string()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LlmConfig {
    pub base_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    pub model: String,
    pub timeout_secs: u64,
    /// Optional OpenAI-compatible reasoning effort hint (e.g. `"none"`, `"low"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Optional llama.cpp / vLLM flag sending `chat_template_kwargs.enable_thinking = false`.
    #[serde(default)]
    pub disable_thinking: bool,
    /// Optional default custom instructions / focus guidance passed to LLM structuring and meeting passes.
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
    pub fn resolve_api_key(&self) -> Option<String> {
        self.resolve_api_key_with(|k| std::env::var(k).ok())
    }

    pub fn resolve_api_key_with(
        &self,
        env_lookup: impl Fn(&str) -> Option<String>,
    ) -> Option<String> {
        if let Some(val) = env_lookup("TASKVOICE_LLM_API_KEY").filter(|s| !s.trim().is_empty()) {
            return Some(val);
        }
        if let Some(env_name) = &self.api_key_env
            && is_valid_env_var_name(env_name)
            && let Some(val) = env_lookup(env_name).filter(|s| !s.trim().is_empty())
        {
            return Some(val);
        }
        self.api_key.clone().filter(|s| !s.trim().is_empty())
    }

    pub fn api_key_hint(&self) -> String {
        if let Some(env_name) = &self.api_key_env {
            if !is_valid_env_var_name(env_name) {
                return "`llm.api_key_env` looks like a literal API key rather than an env var name — rename `api_key_env` to `api_key` in config.toml or set it to an env var name like `TASKVOICE_LLM_API_KEY`".to_string();
            }
            format!("set environment variable `{env_name}` (or `TASKVOICE_LLM_API_KEY`)")
        } else {
            "set `llm.api_key` / `llm.api_key_env` in config.toml or export `TASKVOICE_LLM_API_KEY`"
                .to_string()
        }
    }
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AudioConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    pub sample_rate: u32,
    /// Safety cap for headless `toggle` recordings in seconds (default 600s = 10 min).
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

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OverlayExit {
    #[default]
    Notify,
    Pause,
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UiConfig {
    pub animations: bool,
    pub overlay_exit: OverlayExit,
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct BehaviorConfig {
    pub default_due_time: String,
    pub auto_detect_repo: bool,
    pub notify: bool,
    /// Tag applied to logged findings/notes (default: "finding"; e.g. "note" or "notes").
    pub finding_tag: String,
    /// Attach the raw spoken/typed transcript as a Taskwarrior annotation when it differs
    /// from the compressed task description.
    pub annotate_transcript: bool,
    /// Record lightweight local latency metrics to `~/.local/state/taskvoice/perf.jsonl`.
    pub record_metrics: bool,
    /// Attach `git: <branch>@<short-sha>` annotation to logged findings inside a Git repo.
    pub attach_git_context: bool,
    /// Optional tag applied to unreviewed captures (`toggle` / `--yes` / LLM fallback).
    /// Disabled (`None`) by default to keep tasks tag-light unless requested.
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct MeetingConfig {
    /// Optional custom directory where meeting Markdown notes are saved.
    /// Defaults to `~/.local/state/taskvoice/meetings` when unset (unless repo `.taskvoice.toml`
    /// sets `meetings_dir`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Target audio chunk length in seconds for live & long-file chunked ASR (default 120s).
    pub chunk_secs: u64,
    /// Safety cap for live meeting recordings in seconds (default 14400s = 4 hours).
    pub max_duration_secs: u64,
    /// Transcribe completed audio chunks in the background while recording.
    pub live_transcribe: bool,
    /// Keep raw WAV chunk files after successful transcription (failed chunks are always kept).
    pub keep_audio: bool,
    /// LLM timeout in seconds for full-meeting summarization and task extraction (default 180s).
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

/// Resolves the XDG-consistent state directory (`~/.local/state/taskvoice`).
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
    /// applying `TASKVOICE_*` environment overrides.
    pub fn load(explicit_path: Option<&Path>) -> Result<Self, ConfigError> {
        let mut cfg = if let Some(path) = explicit_path {
            Self::load_from_file(path)?
        } else {
            let default_path = default_config_path()?;
            if default_path.exists() {
                Self::load_from_file(&default_path)?
            } else {
                Self::default()
            }
        };
        cfg.apply_env();
        Ok(cfg)
    }

    pub fn load_from_file(path: &Path) -> Result<Self, ConfigError> {
        let raw = fs::read_to_string(path).map_err(|source| ConfigError::ReadFailed {
            path: path.to_path_buf(),
            source,
        })?;
        let mut cfg: Self = toml::from_str(&raw).map_err(|err| ConfigError::ParseFailed {
            path: path.to_path_buf(),
            message: sanitize_toml_parse_error(&raw, &err),
        })?;
        cfg.normalize();
        Ok(cfg)
    }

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
        let body = toml::to_string_pretty(self).unwrap_or_default();
        // Always write config.toml with owner-only `0600` permissions so credentials or
        // private endpoints/vocabulary are never world-readable.
        write_private_file_atomic(path, body.as_bytes(), true).map_err(|source| {
            ConfigError::WriteFailed {
                path: path.to_path_buf(),
                source,
            }
        })
    }

    pub fn apply_env(&mut self) {
        self.apply_env_with(|k| std::env::var(k).ok());
    }

    pub fn apply_env_with(&mut self, env_lookup: impl Fn(&str) -> Option<String>) {
        if let Some(v) = env_lookup("TASKVOICE_ASR_BASE_URL").filter(|s| !s.trim().is_empty()) {
            self.asr.base_url = v;
        }
        if let Some(v) = env_lookup("TASKVOICE_ASR_MODEL").filter(|s| !s.trim().is_empty()) {
            self.asr.model = v;
        }
        if let Some(v) = env_lookup("TASKVOICE_ASR_API_KEY_ENV").filter(|s| !s.trim().is_empty()) {
            self.asr.api_key_env = Some(v);
        }
        if let Some(v) = env_lookup("TASKVOICE_ASR_LANGUAGE").filter(|s| !s.trim().is_empty()) {
            self.asr.language = Some(v);
        }
        if let Some(v) = env_lookup("TASKVOICE_ASR_TIMEOUT_SECS")
            && let Ok(secs) = v.trim().parse::<u64>()
        {
            self.asr.timeout_secs = secs;
        }

        if let Some(v) = env_lookup("TASKVOICE_LLM_BASE_URL").filter(|s| !s.trim().is_empty()) {
            self.llm.base_url = v;
        }
        if let Some(v) = env_lookup("TASKVOICE_LLM_MODEL").filter(|s| !s.trim().is_empty()) {
            self.llm.model = v;
        }
        if let Some(v) = env_lookup("TASKVOICE_LLM_API_KEY_ENV").filter(|s| !s.trim().is_empty()) {
            self.llm.api_key_env = Some(v);
        }
        if let Some(v) = env_lookup("TASKVOICE_LLM_TIMEOUT_SECS")
            && let Ok(secs) = v.trim().parse::<u64>()
        {
            self.llm.timeout_secs = secs;
        }
        if let Some(v) =
            env_lookup("TASKVOICE_LLM_REASONING_EFFORT").filter(|s| !s.trim().is_empty())
        {
            self.llm.reasoning_effort = Some(v);
        }
        if let Some(v) = env_lookup("TASKVOICE_LLM_DISABLE_THINKING").and_then(|s| parse_bool(&s)) {
            self.llm.disable_thinking = v;
        }
        if let Some(v) = env_lookup("TASKVOICE_LLM_INSTRUCTIONS") {
            let trimmed = v.trim();
            self.llm.instructions = (!trimmed.is_empty()).then(|| trimmed.to_string());
        }

        if let Some(v) = env_lookup("TASKVOICE_AUDIO_DEVICE").filter(|s| !s.trim().is_empty()) {
            self.audio.device = Some(v);
        }
        if let Some(v) = env_lookup("TASKVOICE_AUDIO_SAMPLE_RATE")
            && let Ok(rate) = v.trim().parse::<u32>()
        {
            self.audio.sample_rate = rate;
        }
        if let Some(v) = env_lookup("TASKVOICE_AUDIO_MAX_DURATION_SECS")
            && let Ok(secs) = v.trim().parse::<u64>()
        {
            self.audio.max_duration_secs = secs;
        }

        if let Some(v) = env_lookup("TASKVOICE_UI_ANIMATIONS").and_then(|s| parse_bool(&s)) {
            self.ui.animations = v;
        }
        if let Some(v) =
            env_lookup("TASKVOICE_UI_OVERLAY_EXIT").and_then(|s| OverlayExit::parse(&s))
        {
            self.ui.overlay_exit = v;
        }
        if let Some(v) = env_lookup("TASKVOICE_UI_SHOW_RAW_COMMANDS").and_then(|s| parse_bool(&s)) {
            self.ui.show_raw_commands = v;
        }

        if let Some(v) = env_lookup("TASKVOICE_DEFAULT_DUE_TIME").filter(|s| !s.trim().is_empty()) {
            self.behavior.default_due_time = v;
        }
        if let Some(v) = env_lookup("TASKVOICE_AUTO_DETECT_REPO").and_then(|s| parse_bool(&s)) {
            self.behavior.auto_detect_repo = v;
        }
        if let Some(v) = env_lookup("TASKVOICE_NOTIFY").and_then(|s| parse_bool(&s)) {
            self.behavior.notify = v;
        }
        if let Some(v) = env_lookup("TASKVOICE_FINDING_TAG").filter(|s| !s.trim().is_empty()) {
            self.behavior.finding_tag = v;
        }
        if let Some(v) = env_lookup("TASKVOICE_ANNOTATE_TRANSCRIPT").and_then(|s| parse_bool(&s)) {
            self.behavior.annotate_transcript = v;
        }
        if let Some(v) = env_lookup("TASKVOICE_RECORD_METRICS").and_then(|s| parse_bool(&s)) {
            self.behavior.record_metrics = v;
        }
        if let Some(v) = env_lookup("TASKVOICE_ATTACH_GIT_CONTEXT").and_then(|s| parse_bool(&s)) {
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
        if let Some(v) = env_lookup("TASKVOICE_MEETING_CHUNK_SECS")
            && let Ok(secs) = v.trim().parse::<u64>()
        {
            self.meeting.chunk_secs = secs;
        }
        if let Some(v) = env_lookup("TASKVOICE_MEETING_MAX_DURATION_SECS")
            && let Ok(secs) = v.trim().parse::<u64>()
        {
            self.meeting.max_duration_secs = secs;
        }
        if let Some(v) =
            env_lookup("TASKVOICE_MEETING_LIVE_TRANSCRIBE").and_then(|s| parse_bool(&s))
        {
            self.meeting.live_transcribe = v;
        }
        if let Some(v) = env_lookup("TASKVOICE_MEETING_KEEP_AUDIO").and_then(|s| parse_bool(&s)) {
            self.meeting.keep_audio = v;
        }
        if let Some(v) = env_lookup("TASKVOICE_MEETING_LLM_TIMEOUT_SECS")
            && let Ok(secs) = v.trim().parse::<u64>()
        {
            self.meeting.llm_timeout_secs = secs;
        }
        self.normalize();
    }
}

/// Format a TOML parse error with line/column and message ONLY — never echoing the raw TOML
/// source snippet so inline `api_key` secrets can never leak to stderr or desktop notifications.
fn sanitize_toml_parse_error(raw: &str, err: &toml::de::Error) -> String {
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
    let msg = err.message();
    // Redact quoted literal values if toml ever echoes them inside the message.
    if msg.to_ascii_lowercase().contains("api_key") {
        format!("{loc}invalid `api_key` entry (value redacted)")
    } else {
        format!("{loc}{msg}")
    }
}

/// Atomically write a file, creating the temporary file with `0600` permissions *before*
/// writing any bytes on Unix when `restrict_0600` is true (eliminating the write-then-chmod window).
pub fn write_private_file_atomic(
    target: &Path,
    content: &[u8],
    restrict_0600: bool,
) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp = target.with_file_name(format!(".{name}.tmp.{}", uuid::Uuid::new_v4()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if restrict_0600 {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut file = opts.open(&tmp)?;
    if let Err(e) = file.write_all(content).and_then(|_| file.sync_data()) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    drop(file);
    if let Err(e) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    #[cfg(unix)]
    if let Some(parent) = target.parent()
        && let Ok(dir) = fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Atomically write `content` to `target`, creating the temporary file with `0600` when
/// `force_0600` is true OR when an existing `target` already has owner-only (`mode & 0o077 == 0`)
/// permissions, and preserving any existing file mode across replacement.
pub fn write_file_atomic_preserving_mode(
    target: &Path,
    content: &[u8],
    force_0600: bool,
) -> std::io::Result<()> {
    #[cfg(unix)]
    let existing_mode: Option<u32> = {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(target)
            .ok()
            .map(|m| m.permissions().mode() & 0o777)
    };
    #[cfg(unix)]
    let restrict = force_0600 || existing_mode.is_some_and(|m| (m & 0o077) == 0);
    #[cfg(not(unix))]
    let restrict = force_0600;

    write_private_file_atomic(target, content, restrict)?;

    #[cfg(unix)]
    if !force_0600
        && let Some(mode) = existing_mode
        && (mode & 0o077) != 0
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(target, fs::Permissions::from_mode(mode));
    }
    Ok(())
}

/// Ensure a private directory exists with owner-only `0700` permissions on Unix.
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Open an append-only private file created with `0600` permissions on Unix.
pub fn open_private_append(path: &Path) -> std::io::Result<fs::File> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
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

        cfg.apply_env_with(|k| env.get(k).map(|s| (*s).to_string()));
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
        cfg.apply_env_with(|k| meeting_env.get(k).map(|s| (*s).to_string()));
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
        assert_eq!(loaded.audio.sample_rate, MIN_AUDIO_SAMPLE_RATE);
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
}
