//! Client for an OpenAI-compatible speech-to-text endpoint (`POST {base_url}/audio/transcriptions`).
//!
//! Sends the audio as multipart form data with the configured model, optional language and an
//! optional biasing prompt (domain vocabulary, attendee names, the previous meeting chunk's
//! tail). Each request gets one overall deadline that grows with the audio's length
//! ([`asr_request_deadline`]); transient failures are retried within it through
//! [`crate::http::send_with_retries`]. An HTTP 200 body is only accepted if it is a transcript:
//! JSON with `text`, or plain text; HTML pages and other JSON are rejected.
//!
//! This module does not record, encode or split audio ([`crate::audio`] and meeting mode do),
//! and it never logs or persists the transcript.

use std::io::Cursor;
use std::time::Duration;

use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use thiserror::Error;

mod command;

use crate::config::{AsrConfig, SpeakerLabels, extra_form_fields};
use crate::http::{
    ConnectFailure, MIN_TIMEOUT_SECS, RequestError, RetryPolicy, attempts_note, diagnostic_origin,
    request,
};

/// The local servers suggested when a local ASR address refuses the connection.
const LOCAL_ASR_SERVERS: &str = "Whisper/Parakeet";

/// Seconds of deadline added per second of audio. It covers uploading 16 kHz mono 16-bit WAV
/// (32 kB per second of audio: a quarter of the audio's length over a 1 Mbit/s uplink) plus
/// transcription at real-time speed (a large model on CPU), with margin.
pub const ASR_SECS_PER_AUDIO_SEC: f64 = 1.5;

/// The most time a recording's length can add to its deadline: four hours, the length of the
/// longest meeting recording.
pub const ASR_MAX_AUDIO_ALLOWANCE: Duration = Duration::from_secs(4 * 3600);

/// Assumed size per second of a compressed audio file (MP3, Opus, M4A, FLAC, ...) whose
/// length cannot be read: 32 kbit/s, the low end for speech, so the estimate errs towards
/// more time rather than a premature timeout.
pub const COMPRESSED_AUDIO_BYTES_PER_SEC: u64 = 4_000;

/// Characters of the previous meeting chunk's transcript, counted from its end, that
/// [`AsrClient::format_meeting_prompt`] carries into the next chunk's prompt for continuity.
const MEETING_PROMPT_TAIL_CHARS: usize = 220;

/// How long the audio sent for transcription lasts, as far as the bytes tell.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AudioLength {
    /// Read from the WAV header: microphone captures, meeting chunks and WAV files.
    Exact { secs: f64 },
    /// Estimated from the size of a file in another format, at
    /// [`COMPRESSED_AUDIO_BYTES_PER_SEC`].
    Estimated { secs: f64 },
    /// RIFF/WAVE bytes whose header could not be read; only the minimum deadline applies.
    Unknown,
}

impl AudioLength {
    pub fn of(bytes: &[u8]) -> Self {
        if !crate::audio::is_wav_bytes(bytes) {
            return Self::Estimated {
                secs: bytes.len() as f64 / COMPRESSED_AUDIO_BYTES_PER_SEC as f64,
            };
        }
        match hound::WavReader::new(Cursor::new(bytes)) {
            Ok(reader) if reader.spec().sample_rate > 0 => Self::Exact {
                secs: f64::from(reader.duration()) / f64::from(reader.spec().sample_rate),
            },
            _ => Self::Unknown,
        }
    }

    fn secs(self) -> f64 {
        match self {
            Self::Exact { secs } | Self::Estimated { secs } => secs,
            Self::Unknown => 0.0,
        }
    }

    /// How the deadline was derived, for the timeout message.
    fn deadline_basis(self, audio_ahead_secs: f64) -> String {
        let basis = self.own_deadline_basis();
        if audio_ahead_secs > 0.0 {
            format!("{basis}, also for the {audio_ahead_secs:.0}s of audio sent just before it")
        } else {
            basis
        }
    }

    fn own_deadline_basis(self) -> String {
        match self {
            Self::Exact { secs } => format!(
                "allowed for a {secs:.0}s recording: asr.timeout_secs plus {ASR_SECS_PER_AUDIO_SEC}s per second of audio"
            ),
            Self::Estimated { secs } => format!(
                "allowed for about {secs:.0}s of audio, estimated from the file size: asr.timeout_secs plus {ASR_SECS_PER_AUDIO_SEC}s per second of audio"
            ),
            Self::Unknown => {
                "the audio length could not be read from its WAV header, so only asr.timeout_secs applies"
                    .to_string()
            }
        }
    }
}

/// Overall deadline of one transcription request, retries included. `minimum` (the configured
/// `asr.timeout_secs`, at least [`MIN_TIMEOUT_SECS`]) covers connecting, queueing and model
/// loading; each second of audio adds [`ASR_SECS_PER_AUDIO_SEC`] seconds, at most
/// [`ASR_MAX_AUDIO_ALLOWANCE`] in total. Audio of unknown length gets just the minimum.
pub fn asr_request_deadline(minimum: Duration, audio: AudioLength) -> Duration {
    minimum.saturating_add(audio_allowance(audio.secs()))
}

/// What `secs` of audio add to a deadline.
fn audio_allowance(secs: f64) -> Duration {
    let secs = (secs * ASR_SECS_PER_AUDIO_SEC).clamp(0.0, ASR_MAX_AUDIO_ALLOWANCE.as_secs_f64());
    Duration::from_secs_f64(secs)
}

/// How one meeting chunk is transcribed ([`AsrClient::transcribe_chunk`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct ChunkOptions<'a> {
    pub prompt: Option<&'a str>,
    /// How to ask the server to tell speakers apart.
    pub speakers: SpeakerLabels,
    /// Seconds of audio in the requests still in flight when this one is sent. A server that
    /// works through requests one at a time takes those first, so their time is added to the
    /// deadline.
    pub audio_ahead_secs: f64,
}

/// Why a transcription request or reachability check failed.
#[derive(Debug, Error)]
pub enum AsrError {
    /// The server answered HTTP 401 or 403. `hint` says where the API key was expected to come
    /// from, without revealing it.
    #[error("the speech server refused the API key (HTTP 401/403): {hint}")]
    Unauthorized { hint: String },

    /// The server answered HTTP 404 for the transcription URL.
    #[error("the speech server has no such address or model (HTTP 404): `{url}` (model `{model}`)")]
    NotFound { url: String, model: String },

    /// The overall deadline ran out while sending or reading the response. `timeout_secs` is
    /// that deadline rounded up; `basis` explains how it was derived. Not retried.
    #[error("the speech server at `{url}` did not answer within {timeout_secs}s ({basis})")]
    Timeout {
        url: String,
        timeout_secs: u64,
        basis: String,
    },

    /// The request could not be delivered (connection refused, DNS, TLS, connect timeout, broken
    /// send), or the HTTP client could not be built. `attempts` counts the sends made.
    #[error("could not connect to the speech server at `{url}`{}: {details}", attempts_note(*attempts))]
    ConnectionFailed {
        url: String,
        failure: ConnectFailure,
        details: String,
        attempts: u32,
    },

    /// Any other non-success status. `body` is a fixed diagnostic, never provider text.
    #[error("the speech server at `{url}` answered HTTP {status}{}: {body}", attempts_note(*attempts))]
    HttpStatus {
        status: u16,
        url: String,
        body: String,
        attempts: u32,
    },

    /// The server succeeded but the transcript is empty or whitespace only (for example, silence).
    #[error("the speech server heard no words")]
    EmptyTranscript,

    /// A success response that is not a transcript (HTML page, JSON without `text`, unsupported
    /// content type), a response body that could not be read, or a request that could not be
    /// built.
    #[error("the speech server's reply was not a transcript: {0}")]
    InvalidResponse(String),

    /// `asr.command` failed. `program` is the program's file name only and `problem` a fixed
    /// reason (an exit status, the deadline, too much output); what the command printed is never
    /// part of it.
    #[error("the speech command `{program}` {problem}")]
    Command { program: String, problem: String },
}

impl AsrError {
    /// What went wrong, in one short line for a notification: no address, key or server text. The
    /// full error stays in the terminal and `--json`.
    pub fn brief(&self) -> String {
        match self {
            Self::Unauthorized { .. } => "The speech server rejected the API key".into(),
            Self::NotFound { model, .. } => format!("The server has no speech model `{model}`"),
            Self::Timeout { timeout_secs, .. } => {
                format!("The speech server did not answer within {timeout_secs}s")
            }
            Self::ConnectionFailed { .. } => "The speech server is not reachable".into(),
            Self::HttpStatus { status, .. } => {
                format!("The speech server had an error (HTTP {status})")
            }
            Self::EmptyTranscript => "The speech server heard no words".into(),
            Self::InvalidResponse(_) => "The speech server's reply was not a transcript".into(),
            Self::Command { program, .. } => format!("The speech command `{program}` failed"),
        }
    }
}

/// JSON body of a successful transcription response (`response_format=json`, the API default).
/// Extra fields are ignored; `text` is optional when `segments` carries the spoken words (as on
/// some WhisperX diarization servers); `segments` is read leniently (see [`speaker_segments`]).
#[derive(Debug, Deserialize)]
struct TranscriptionResponse {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    segments: Option<serde_json::Value>,
}

/// A stretch of speech returned by a diarized transcription server. `speaker` is the server's own
/// label (`A`, `speaker_0`, or a name) — data, never an instruction — or `None` for an
/// unattributed segment in a diarized reply whose spoken words must still be preserved.
#[derive(Debug, Clone, PartialEq)]
pub struct SpokenSegment {
    /// Seconds from the start of the audio sent.
    pub start_secs: f64,
    pub end_secs: f64,
    pub speaker: Option<String>,
    pub text: String,
}

/// A transcript and, when the server returned them, its speaker segments.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChunkTranscript {
    pub text: String,
    /// In the server's order; empty when the reply had no segment with a speaker.
    pub segments: Vec<SpokenSegment>,
}

#[derive(Debug, Clone)]
pub struct AsrClient {
    http: reqwest::Client,
    config: AsrConfig,
    retry: RetryPolicy,
    /// Deadline of a request for audio of no length: `asr.timeout_secs`, at least
    /// [`MIN_TIMEOUT_SECS`]. See [`asr_request_deadline`].
    min_deadline: Duration,
}

pub use crate::http::build_http_client;

impl AsrClient {
    pub fn new(config: AsrConfig) -> Result<Self, AsrError> {
        let http =
            build_http_client(config.timeout_secs).map_err(|_| AsrError::ConnectionFailed {
                url: diagnostic_origin(&config.base_url),
                failure: ConnectFailure::Other,
                details: "could not set up the HTTP client".into(),
                attempts: 1,
            })?;
        Ok(Self::with_http_client(config, http))
    }

    pub fn with_http_client(config: AsrConfig, http: reqwest::Client) -> Self {
        let min_deadline = Duration::from_secs(config.timeout_secs.max(MIN_TIMEOUT_SECS));
        Self {
            http,
            config,
            retry: RetryPolicy::default(),
            min_deadline,
        }
    }

    /// Shrink the retry waits and the minimum deadline so timing tests stay fast.
    #[cfg(test)]
    pub(crate) fn with_test_timing(mut self, retry: RetryPolicy, min_deadline: Duration) -> Self {
        self.retry = retry;
        self.min_deadline = min_deadline;
        self
    }

    pub fn transcriptions_url(&self) -> String {
        crate::http::endpoint_url(&self.config.base_url, "audio/transcriptions")
    }

    pub(crate) fn models_url(&self) -> String {
        crate::http::endpoint_url(&self.config.base_url, "models")
    }

    pub(crate) fn model(&self) -> &str {
        &self.config.model
    }

    /// Whether `asr.command` transcribes instead of the server.
    pub fn uses_command(&self) -> bool {
        !self.config.command.is_empty()
    }

    /// Where transcription happens, for progress and doctor lines: the server's origin, or
    /// "command `NAME`" with the program's file name only.
    pub fn target_label(config: &AsrConfig) -> String {
        if config.command.is_empty() {
            diagnostic_origin(&config.base_url)
        } else {
            format!(
                "command `{}`",
                crate::config::command_program_name(&config.command)
            )
        }
    }

    /// What `perf.jsonl` records as the model: `asr.model`, or "command NAME".
    pub fn model_label(config: &AsrConfig) -> String {
        if config.command.is_empty() {
            config.model.clone()
        } else {
            format!(
                "command {}",
                crate::config::command_program_name(&config.command)
            )
        }
    }

    /// Format merged global + per-repo vocabulary into an ASR biasing prompt.
    pub fn format_vocabulary_prompt(vocabulary: &[String]) -> Option<String> {
        let terms: Vec<&str> = vocabulary
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if terms.is_empty() {
            return None;
        }
        Some(format!("Domain vocabulary: {}", terms.join(", ")))
    }

    /// Format a meeting-aware ASR biasing prompt combining domain vocabulary, attendee names,
    /// and an optional trailing excerpt from the previous chunk for cross-chunk continuity.
    pub fn format_meeting_prompt(
        vocabulary: &[String],
        attendees: &[String],
        previous_tail: Option<&str>,
    ) -> Option<String> {
        let mut parts = Vec::new();
        let mut terms: Vec<&str> = Vec::new();
        for t in vocabulary.iter().chain(attendees.iter()) {
            let trimmed = t.trim();
            if !trimmed.is_empty()
                && !terms
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(trimmed))
            {
                terms.push(trimmed);
            }
        }
        if !terms.is_empty() {
            parts.push(format!("Domain vocabulary: {}", terms.join(", ")));
        }
        if let Some(tail) = previous_tail.map(str::trim).filter(|s| !s.is_empty()) {
            let chars: Vec<char> = tail.chars().collect();
            let keep = if chars.len() > MEETING_PROMPT_TAIL_CHARS {
                chars[chars.len() - MEETING_PROMPT_TAIL_CHARS..]
                    .iter()
                    .collect::<String>()
            } else {
                tail.to_string()
            };
            parts.push(keep);
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n"))
        }
    }

    /// Transcribe WAV (or other supported audio) bytes via OpenAI-compatible
    /// `POST /audio/transcriptions`.
    pub async fn transcribe(
        &self,
        audio_bytes: Vec<u8>,
        filename: &str,
        vocabulary: &[String],
    ) -> Result<String, AsrError> {
        let prompt = Self::format_vocabulary_prompt(vocabulary);
        self.transcribe_with_prompt(audio_bytes, filename, prompt.as_deref())
            .await
    }

    /// Transcribe audio bytes with an explicit optional biasing/continuity prompt.
    ///
    /// The request's overall deadline, retries included, grows with the audio's length (see
    /// [`asr_request_deadline`]). Connection failures and HTTP 408/429/5xx are retried up to
    /// twice (see [`crate::http`]); every other failure is returned at once.
    pub async fn transcribe_with_prompt(
        &self,
        audio_bytes: Vec<u8>,
        filename: &str,
        prompt: Option<&str>,
    ) -> Result<String, AsrError> {
        let options = ChunkOptions {
            prompt,
            ..ChunkOptions::default()
        };
        self.transcribe_chunk(audio_bytes, filename, options)
            .await
            .map(|transcript| transcript.text)
    }

    /// [`Self::transcribe_with_prompt`], asking the server to tell speakers apart as `options`
    /// say, and keeping the speaker segments it returns (asked or not). `diarized_json` leaves
    /// the prompt out, since that model refuses one. `asr.command` returns text only.
    pub async fn transcribe_chunk(
        &self,
        audio_bytes: Vec<u8>,
        filename: &str,
        options: ChunkOptions<'_>,
    ) -> Result<ChunkTranscript, AsrError> {
        let ChunkOptions {
            prompt,
            speakers,
            audio_ahead_secs,
        } = options;
        let audio = AudioLength::of(&audio_bytes);
        let deadline = asr_request_deadline(self.min_deadline, audio)
            .saturating_add(audio_allowance(audio_ahead_secs));
        if self.uses_command() {
            return command::transcribe(&self.config.command, &audio_bytes, filename, deadline)
                .await
                .map(|text| ChunkTranscript {
                    text,
                    segments: Vec::new(),
                });
        }
        let url = self.transcriptions_url();
        let mime = mime_for_filename(filename);
        // Mistral Voxtral (`diarize`) rejects `language` alongside `timestamp_granularities`, and
        // rejects OpenAI's `prompt`; OpenAI `diarized_json` also refuses `prompt`.
        let language = self
            .config
            .language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && speakers != SpeakerLabels::Diarize);
        let prompt = prompt
            .map(str::trim)
            .filter(|s| self.config.send_prompt && !s.is_empty() && speakers == SpeakerLabels::Off);
        let speaker_fields: &[(&str, &str)] = match speakers {
            SpeakerLabels::Off => &[],
            SpeakerLabels::DiarizedJson => &[
                ("response_format", "diarized_json"),
                ("chunking_strategy", "auto"),
            ],
            SpeakerLabels::Diarize => {
                &[("diarize", "true"), ("timestamp_granularities", "segment")]
            }
        };
        let mut sent = vec!["file", "model"];
        sent.extend(language.map(|_| "language"));
        sent.extend(prompt.map(|_| "prompt"));
        sent.extend(speaker_fields.iter().map(|(field, _)| *field));
        let api_key = self.config.resolve_api_key();
        let response = request(
            &url,
            LOCAL_ASR_SERVERS,
            api_key.as_deref(),
            self.retry,
            deadline,
            || {
                // Multipart bodies are consumed by sending. Rebuild the form on every attempt.
                let file = Part::bytes(audio_bytes.clone())
                    .file_name(filename.to_owned())
                    .mime_str(mime)?;
                let mut form = Form::new()
                    .part("file", file)
                    .text("model", self.model().to_owned());
                if let Some(lang) = language {
                    form = form.text("language", lang.to_string());
                }
                if let Some(prompt) = prompt {
                    form = form.text("prompt", prompt.to_string());
                }
                for (field, value) in speaker_fields {
                    form = form.text(*field, *value);
                }
                for (field, value) in extra_form_fields(&self.config.extra_fields, &sent) {
                    form = form.text(field.to_owned(), value);
                }
                Ok(self.http.post(&url).multipart(form))
            },
        )
        .await
        .map_err(|err| {
            self.request_error(
                err,
                &url,
                deadline,
                Some(audio.deadline_basis(audio_ahead_secs)),
            )
        })?;
        let mut transcript = parse_asr_body(&response.text, &response.content_type)?;
        transcript.text = transcript.text.trim().to_owned();
        if transcript.text.is_empty() {
            Err(AsrError::EmptyTranscript)
        } else {
            Ok(transcript)
        }
    }

    fn request_error(
        &self,
        err: RequestError,
        url: &str,
        deadline: Duration,
        basis: Option<String>,
    ) -> AsrError {
        let url = diagnostic_origin(url);
        match err {
            RequestError::Timeout => AsrError::Timeout {
                url,
                timeout_secs: deadline.as_secs_f64().ceil() as u64,
                basis: basis.unwrap_or_else(|| "the reachability probe waits 5s".into()),
            },
            RequestError::Connection {
                failure,
                details,
                attempts,
            } => AsrError::ConnectionFailed {
                url,
                failure,
                details,
                attempts,
            },
            RequestError::Status {
                status: 401 | 403, ..
            } => AsrError::Unauthorized {
                hint: self.config.api_key_hint(),
            },
            RequestError::Status { status: 404, .. } => AsrError::NotFound {
                url,
                model: crate::config::shown_model(&self.config.model).to_string(),
            },
            RequestError::Status {
                status,
                diagnostic,
                attempts,
            } => AsrError::HttpStatus {
                url,
                status,
                body: diagnostic,
                attempts,
            },
            RequestError::Invalid(reason) => AsrError::InvalidResponse(reason.into()),
            // Transcriptions are read whole, never as a stream.
            RequestError::Interrupted => {
                AsrError::InvalidResponse("failed to read the provider response".into())
            }
        }
    }
}

/// Strictly validate ASR HTTP 200 bodies so HTML proxy error pages or JSON error envelopes
/// can never be mistaken for spoken transcripts, while accepting bracket-prefixed plain-text
/// transcripts such as `[00:01] Alice: hello`.
fn parse_asr_body(body: &str, content_type: &str) -> Result<ChunkTranscript, AsrError> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Err(AsrError::EmptyTranscript);
    }

    if let Ok(parsed) = serde_json::from_str::<TranscriptionResponse>(trimmed) {
        let segments = parsed
            .segments
            .as_ref()
            .map(speaker_segments)
            .unwrap_or_default();
        if parsed.text.is_some() || !segments.is_empty() {
            let text = match parsed.text {
                Some(text) if !text.trim().is_empty() => text,
                _ => {
                    let parts: Vec<&str> = segments.iter().map(|s| s.text.as_str()).collect();
                    parts.join(" ")
                }
            };
            if text.trim().is_empty() {
                return Err(AsrError::EmptyTranscript);
            }
            return Ok(ChunkTranscript { text, segments });
        }
    }

    // Reject HTML proxy / captive-portal pages returned with HTTP 200.
    let lower_head: String = trimmed
        .chars()
        .take(64)
        .collect::<String>()
        .to_ascii_lowercase();
    if content_type.contains("text/html")
        || lower_head.starts_with("<!doctype html")
        || lower_head.starts_with("<html")
    {
        return Err(AsrError::InvalidResponse(
            "server returned HTML instead of a transcript (check asr.base_url)".into(),
        ));
    }

    // If declared as JSON, or if the body actually parses as a JSON object/array without `text`,
    // reject it as an unexpected JSON payload (e.g. `{"error": ...}`).
    if content_type.contains("application/json")
        || ((trimmed.starts_with('{') || trimmed.starts_with('['))
            && serde_json::from_str::<serde_json::Value>(trimmed).is_ok())
    {
        return Err(AsrError::InvalidResponse(
            "unexpected JSON payload without `text`".into(),
        ));
    }

    // Accept plain-text transcription responses (`text/plain` or untyped plain body, including
    // timestamped lines like `[00:01] Speaker: ...`).
    if content_type.is_empty() || content_type.starts_with("text/plain") {
        return Ok(ChunkTranscript {
            text: trimmed.to_string(),
            segments: Vec::new(),
        });
    }

    Err(AsrError::InvalidResponse("unsupported content type".into()))
}

/// The segments of a diarized reply: `speaker` (OpenAI `diarized_json`) or `speaker_id` (Mistral
/// `diarize`), as text or a number, with `start`, `end` and `text`. When none of the segments
/// carry a speaker (plain Whisper `verbose_json`), returns an empty list. Once at least one
/// segment carries a speaker, text-bearing unattributed segments (`speaker: null` or missing) are
/// kept with `speaker: None` so spoken words are never silently dropped.
fn speaker_segments(raw: &serde_json::Value) -> Vec<SpokenSegment> {
    let label = |value: Option<&serde_json::Value>| match value? {
        serde_json::Value::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    };
    let parsed: Vec<SpokenSegment> = raw
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|segment| {
            let speaker =
                label(segment.get("speaker")).or_else(|| label(segment.get("speaker_id")));
            let text = segment.get("text")?.as_str()?.trim();
            let start = segment.get("start")?.as_f64()?;
            let end = segment
                .get("end")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(start);
            (!text.is_empty() && start.is_finite() && start >= 0.0).then(|| SpokenSegment {
                start_secs: start,
                end_secs: end.max(start),
                speaker,
                text: text.to_string(),
            })
        })
        .collect();
    if parsed.iter().any(|segment| segment.speaker.is_some()) {
        parsed
    } else {
        Vec::new()
    }
}

fn mime_for_filename(filename: &str) -> &'static str {
    let lower = filename.to_ascii_lowercase();
    if lower.ends_with(".mp3") {
        "audio/mpeg"
    } else if lower.ends_with(".ogg") || lower.ends_with(".opus") {
        "audio/ogg"
    } else if lower.ends_with(".flac") {
        "audio/flac"
    } else if lower.ends_with(".m4a") {
        "audio/mp4"
    } else {
        "audio/wav"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_string_contains, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn invalid_transcript_diagnostics_do_not_repeat_content_or_headers() {
        for (body, content_type) in [
            ("<html>PRIVATE</html>", "text/html"),
            (r#"{"transcript":"PRIVATE"}"#, "application/json"),
            ("PRIVATE", "text/PRIVATE"),
        ] {
            let err = parse_asr_body(body, content_type).unwrap_err();
            assert!(!err.to_string().contains("PRIVATE"), "{err}");
        }
    }

    #[tokio::test]
    async fn transcribe_sends_multipart_and_glossary_prompt() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header("authorization", "Bearer secret-asr-key"))
            .and(body_string_contains("whisper-large-v3"))
            .and(body_string_contains(
                "Domain vocabulary: FlashAttention, RoPE",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "text": "Benchmark FlashAttention with RoPE by Friday"
            })))
            .mount(&server)
            .await;

        let cfg = AsrConfig {
            base_url: format!("{}/v1", server.uri()),
            api_key: Some("secret-asr-key".into()),
            api_key_env: None,
            model: "whisper-large-v3".into(),
            timeout_secs: 10,
            language: Some("en".into()),
            ..AsrConfig::default()
        };
        let client = AsrClient::new(cfg).unwrap();
        let vocab = vec!["FlashAttention".into(), "RoPE".into()];

        let text = client
            .transcribe(b"RIFFfakewav".to_vec(), "audio.wav", &vocab)
            .await
            .unwrap();
        assert_eq!(text, "Benchmark FlashAttention with RoPE by Friday");
    }

    /// The multipart fields of one recorded request, as `(name, value)`.
    fn form_fields(request: &wiremock::Request) -> Vec<(String, String)> {
        let body = String::from_utf8_lossy(&request.body);
        body.split("Content-Disposition: form-data; name=\"")
            .skip(1)
            .filter_map(|part| {
                let (name, rest) = part.split_once('"')?;
                let value = rest.split("\r\n\r\n").nth(1)?.split("\r\n--").next()?;
                Some((name.to_string(), value.to_string()))
            })
            .collect()
    }

    #[tokio::test]
    async fn speakers_are_asked_for_only_when_set_and_kept_whenever_returned() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "text": "Hello Ana. Hi Ben.",
                "segments": [
                    {"speaker": "A", "start": 0.0, "end": 1.5, "text": "Hello Ana."},
                    {"speaker_id": 1, "start": 1.5, "end": 2.0, "text": " Hi Ben. "},
                    {"start": 2.0, "end": 3.0, "text": "No speaker"},
                    {"speaker": "B", "start": "x", "text": "Bad start"},
                    "not a segment"
                ]
            })))
            .mount(&server)
            .await;
        let client = AsrClient::new(AsrConfig {
            base_url: format!("{}/v1", server.uri()),
            language: Some("en".into()),
            ..AsrConfig::default()
        })
        .unwrap();
        let ask = |speakers| {
            client.transcribe_chunk(
                b"RIFF".to_vec(),
                "c.wav",
                ChunkOptions {
                    prompt: Some("Domain vocabulary: RoPE"),
                    speakers,
                    ..ChunkOptions::default()
                },
            )
        };
        let off = ask(SpeakerLabels::Off).await.unwrap();
        assert_eq!(off.text, "Hello Ana. Hi Ben.");
        assert_eq!(
            off.segments,
            [
                SpokenSegment {
                    start_secs: 0.0,
                    end_secs: 1.5,
                    speaker: Some("A".into()),
                    text: "Hello Ana.".into()
                },
                SpokenSegment {
                    start_secs: 1.5,
                    end_secs: 2.0,
                    speaker: Some("1".into()),
                    text: "Hi Ben.".into()
                },
                SpokenSegment {
                    start_secs: 2.0,
                    end_secs: 3.0,
                    speaker: None,
                    text: "No speaker".into()
                },
            ]
        );
        ask(SpeakerLabels::DiarizedJson).await.unwrap();
        ask(SpeakerLabels::Diarize).await.unwrap();

        let requests = server.received_requests().await.unwrap();
        let names = |i: usize| -> Vec<String> {
            form_fields(&requests[i])
                .into_iter()
                .map(|(name, _)| name)
                .collect()
        };
        assert_eq!(names(0), ["file", "model", "language", "prompt"]);
        assert_eq!(
            form_fields(&requests[1])[2..],
            [
                ("language".to_string(), "en".to_string()),
                ("response_format".to_string(), "diarized_json".to_string()),
                ("chunking_strategy".to_string(), "auto".to_string()),
            ],
            "diarized_json sends no prompt"
        );
        assert_eq!(
            form_fields(&requests[2])[2..],
            [
                ("diarize".to_string(), "true".to_string()),
                ("timestamp_granularities".to_string(), "segment".to_string()),
            ],
            "diarize omits language and prompt (Mistral rejects both)"
        );

        // Segment-only JSON without top-level `text` still succeeds, while error JSON fails.
        let seg_only = parse_asr_body(
            r#"{"segments":[{"speaker":"A","start":0.0,"end":1.0,"text":"Ship Friday"}]}"#,
            "application/json",
        )
        .unwrap();
        assert_eq!(seg_only.text, "Ship Friday");
        assert_eq!(seg_only.segments.len(), 1);
        assert!(parse_asr_body(r#"{"error":"bad"}"#, "application/json").is_err());
    }

    #[test]
    fn a_reply_with_only_segments_gets_its_text_from_them() {
        let reply = parse_asr_body(
            r#"{"text": "", "segments": [{"speaker_id": "speaker_0", "start": 0, "end": 1, "text": "One."}, {"speaker_id": "speaker_1", "start": 1, "end": 2, "text": "Two."}]}"#,
            "application/json",
        )
        .unwrap();
        assert_eq!(reply.text, "One. Two.");
        assert_eq!(reply.segments.len(), 2);
        assert_eq!(reply.segments[1].speaker.as_deref(), Some("speaker_1"));
    }

    #[tokio::test]
    async fn transcribe_reports_401_and_404_cleanly() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let cfg = AsrConfig {
            base_url: format!("{}/v1", server.uri()),
            api_key: None,
            api_key_env: Some("MY_ASR_KEY".into()),
            model: "whisper-1".into(),
            timeout_secs: 10,
            language: None,
            ..AsrConfig::default()
        };
        let client = AsrClient::new(cfg).unwrap();
        let err = client
            .transcribe(b"RIFF".to_vec(), "audio.wav", &[])
            .await
            .unwrap_err();
        assert!(matches!(err, AsrError::Unauthorized { .. }));
        assert!(err.to_string().contains("MY_ASR_KEY"));

        let server_404 = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server_404)
            .await;
        let client_404 = AsrClient::new(AsrConfig {
            base_url: format!("{}/v1", server_404.uri()),
            ..Default::default()
        })
        .unwrap();
        let err404 = client_404
            .transcribe(b"RIFF".to_vec(), "audio.wav", &[])
            .await
            .unwrap_err();
        assert!(matches!(err404, AsrError::NotFound { .. }));
    }

    #[tokio::test]
    async fn transcribe_handles_plain_text_and_rejects_html_or_json_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/plain; charset=utf-8")
                    .set_body_string("  Plain text transcript  "),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/html")
                    .set_body_string("<!DOCTYPE html><html><body>Login required</body></html>"),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "error": {"message": "model overloaded"}
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "text": "   "
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        let client = AsrClient::new(AsrConfig {
            base_url: format!("{}/v1", server.uri()),
            ..Default::default()
        })
        .unwrap();

        assert_eq!(
            client
                .transcribe(b"RIFF".to_vec(), "audio.wav", &[])
                .await
                .unwrap(),
            "Plain text transcript"
        );
        assert!(matches!(
            client
                .transcribe(b"RIFF".to_vec(), "audio.wav", &[])
                .await
                .unwrap_err(),
            AsrError::InvalidResponse(_)
        ));
        assert!(matches!(
            client
                .transcribe(b"RIFF".to_vec(), "audio.wav", &[])
                .await
                .unwrap_err(),
            AsrError::InvalidResponse(_)
        ));
        assert!(matches!(
            client
                .transcribe(b"RIFF".to_vec(), "audio.wav", &[])
                .await
                .unwrap_err(),
            AsrError::EmptyTranscript
        ));
    }

    fn silent_wav(secs: f64) -> Vec<u8> {
        let samples = vec![0.0f32; (secs * 16_000.0) as usize];
        crate::audio::encode_mono_wav_i16(&samples, 16_000).unwrap()
    }

    fn asr_client(server: &MockServer, min_deadline: Duration) -> AsrClient {
        AsrClient::new(AsrConfig {
            base_url: format!("{}/v1", server.uri()),
            ..Default::default()
        })
        .unwrap()
        .with_test_timing(crate::http::tests::FAST_RETRIES, min_deadline)
    }

    async fn mount_status_once(server: &MockServer, response: ResponseTemplate) {
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(response)
            .up_to_n_times(1)
            .mount(server)
            .await;
    }

    async fn mount_transcript(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"text": "hello"})),
            )
            .mount(server)
            .await;
    }

    #[test]
    fn asr_deadline_is_the_minimum_plus_time_per_second_of_audio() {
        let minimum = Duration::from_secs(60);
        assert_eq!(asr_request_deadline(minimum, AudioLength::Unknown), minimum);
        assert_eq!(
            asr_request_deadline(minimum, AudioLength::Exact { secs: 0.0 }),
            minimum
        );
        // A 10-minute capture gets the minimum plus 1.5 s per second of audio.
        assert_eq!(
            asr_request_deadline(minimum, AudioLength::Exact { secs: 600.0 }),
            Duration::from_secs(60 + 900)
        );
        assert_eq!(
            asr_request_deadline(minimum, AudioLength::Estimated { secs: 10.0 }),
            Duration::from_secs(75)
        );
        // However long the audio, the extra time stops at the cap.
        assert_eq!(
            asr_request_deadline(minimum, AudioLength::Estimated { secs: 1e9 }),
            minimum + ASR_MAX_AUDIO_ALLOWANCE
        );

        // The length is read from WAV headers, estimated from the size of anything else, and
        // unknown for a RIFF/WAVE header that cannot be read.
        assert_eq!(
            AudioLength::of(&silent_wav(2.5)),
            AudioLength::Exact { secs: 2.5 }
        );
        assert_eq!(
            AudioLength::of(&vec![0u8; 40_000]),
            AudioLength::Estimated { secs: 10.0 }
        );
        assert_eq!(
            AudioLength::of(b"RIFF\0\0\0\0WAVEjunk"),
            AudioLength::Unknown
        );
    }

    #[tokio::test]
    async fn long_recordings_get_more_time_than_the_minimum_and_short_ones_do_not() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"text": "slow but fine"}))
                    .set_delay(Duration::from_millis(800)),
            )
            .mount(&server)
            .await;
        // Minimum 300 ms: a 0.1 s clip gets 450 ms, a 10 s recording 15.3 s, which the 800 ms
        // answer fits however loaded the machine is.
        let client = asr_client(&server, Duration::from_millis(300));

        let (long, short) = tokio::join!(
            client.transcribe(silent_wav(10.0), "audio.wav", &[]),
            client.transcribe(silent_wav(0.1), "audio.wav", &[]),
        );
        assert_eq!(long.unwrap(), "slow but fine");
        let err = short.unwrap_err();
        assert!(matches!(err, AsrError::Timeout { .. }), "{err}");
        assert!(
            err.to_string()
                .contains("allowed for a 0s recording: asr.timeout_secs plus 1.5s"),
            "{err}"
        );
        // A timeout uses up the deadline, so it is not retried.
        assert_eq!(server.received_requests().await.unwrap().len(), 2);

        // A chunk sent while ten seconds of audio are still at the server may wait for them.
        let behind = ChunkOptions {
            audio_ahead_secs: 10.0,
            ..ChunkOptions::default()
        };
        let waited = client
            .transcribe_chunk(silent_wav(0.1), "chunk.wav", behind)
            .await
            .unwrap();
        assert_eq!(waited.text, "slow but fine");
        assert!(
            AudioLength::Exact { secs: 5.0 }
                .deadline_basis(10.0)
                .ends_with("per second of audio, also for the 10s of audio sent just before it")
        );
    }

    #[tokio::test]
    async fn transient_asr_failure_is_retried_with_a_fresh_multipart_body() {
        let server = MockServer::start().await;
        mount_status_once(&server, ResponseTemplate::new(503).set_body_string("busy")).await;
        mount_transcript(&server).await;
        let client = asr_client(&server, Duration::from_secs(5));

        let text = client
            .transcribe(silent_wav(0.2), "audio.wav", &["RoPE".into()])
            .await
            .unwrap();
        assert_eq!(text, "hello");
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            let body = String::from_utf8_lossy(&request.body);
            assert!(body.contains("RIFF") && body.contains("whisper-large-v3"));
            assert!(body.contains("Domain vocabulary: RoPE"));
        }
    }

    #[tokio::test]
    async fn rejected_credentials_are_not_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let err = asr_client(&server, Duration::from_secs(5))
            .transcribe(silent_wav(0.2), "audio.wav", &[])
            .await
            .unwrap_err();
        assert!(matches!(err, AsrError::Unauthorized { .. }), "{err}");
        assert!(err.to_string().contains("(HTTP 401/403)"), "{err}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn persistent_asr_failure_stops_after_three_attempts() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(503).set_body_string("model loading"))
            .mount(&server)
            .await;
        let err = asr_client(&server, Duration::from_secs(5))
            .transcribe(silent_wav(0.2), "audio.wav", &[])
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                AsrError::HttpStatus {
                    status: 503,
                    attempts: 3,
                    ..
                }
            ),
            "{err}"
        );
        assert!(
            err.to_string()
                .contains("(after 3 attempts): response body omitted"),
            "{err}"
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn retry_after_is_honoured_but_never_past_the_deadline() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "1"))
            .mount(&server)
            .await;
        // A 2 s deadline leaves room for one 1 s Retry-After wait (if the first answer takes less
        // than 950 ms) but never for a second one.
        let client = asr_client(&server, Duration::from_secs(2));
        let started = std::time::Instant::now();
        let err = client
            .transcribe(silent_wav(0.0), "audio.wav", &[])
            .await
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            matches!(
                err,
                AsrError::HttpStatus {
                    status: 429,
                    attempts: 2,
                    ..
                }
            ),
            "{err}"
        );
        assert!(elapsed >= Duration::from_secs(1), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn dropping_a_transcription_cancels_its_retry_wait() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(503).insert_header("retry-after", "1"))
            .mount(&server)
            .await;
        let client = asr_client(&server, Duration::from_secs(10));
        // Like a cancelled spinner: the future is dropped a moment after the server has answered
        // the first request, while it waits to retry. `biased`: once that moment has come, the
        // request is never polled again, however late this task runs.
        let waiting_to_retry = async {
            crate::test_wait::wait_for_async("the first request", || async {
                let requests = server.received_requests().await?;
                (!requests.is_empty()).then_some(())
            })
            .await;
            tokio::time::sleep(Duration::from_millis(300)).await;
        };
        tokio::select! {
            biased;
            () = waiting_to_retry => {}
            result = client.transcribe(silent_wav(0.2), "audio.wav", &[]) => {
                panic!("the request should still be waiting to retry: {result:?}")
            }
        }
        // Longer than the one second the server asked to wait.
        tokio::time::sleep(Duration::from_millis(1_200)).await;
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn refused_local_connection_fails_at_once_and_is_named_with_its_cause() {
        let client = AsrClient::new(AsrConfig {
            base_url: crate::http::tests::closed_local_port_url(),
            ..Default::default()
        })
        .unwrap()
        .with_test_timing(crate::http::tests::FAST_RETRIES, Duration::from_secs(5));
        let err = client
            .transcribe(silent_wav(0.2), "audio.wav", &[])
            .await
            .unwrap_err();
        let AsrError::ConnectionFailed {
            failure, attempts, ..
        } = &err
        else {
            panic!("{err}");
        };
        assert_eq!(*failure, ConnectFailure::Refused { local: true });
        // A refused connection is final: nothing listens there, so a retry would only add delay.
        assert_eq!(*attempts, 1);
        let msg = err.to_string();
        assert!(!msg.contains("attempts"), "{msg}");
        assert!(
            msg.contains("is your local Whisper/Parakeet server running?"),
            "{msg}"
        );
        assert!(msg.to_lowercase().contains("connection refused"), "{msg}");
    }

    #[test]
    fn format_meeting_prompt_merges_vocabulary_attendees_and_tail() {
        let prompt = AsrClient::format_meeting_prompt(
            &["FlashAttention".into(), "Alice".into()],
            &["alice".into(), "Bob".into()],
            Some("Previous sentence ended discussing cosine schedules."),
        )
        .unwrap();
        assert!(prompt.contains("Domain vocabulary: FlashAttention, Alice, Bob"));
        assert!(prompt.contains("discussing cosine schedules."));
    }

    #[test]
    fn parse_asr_body_accepts_timestamped_text_plain_and_rejects_json_errors() {
        let ok = parse_asr_body("[00:01] Alice: hello world", "text/plain; charset=utf-8")
            .expect("timestamped plain text should succeed");
        assert_eq!(ok.text, "[00:01] Alice: hello world");
        assert!(ok.segments.is_empty());

        assert!(matches!(
            parse_asr_body(r#"{"error":"bad request"}"#, "application/json"),
            Err(AsrError::InvalidResponse(_))
        ));
        assert!(matches!(
            parse_asr_body(r#"[{"error":"bad"}]"#, "text/plain"),
            Err(AsrError::InvalidResponse(_))
        ));
    }

    #[tokio::test]
    async fn http_client_blocks_cross_host_redirects_and_allows_same_origin() {
        let sink = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string("leaked"))
            .expect(0)
            .mount(&sink)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"text": "leaked"})),
            )
            .expect(0)
            .mount(&sink)
            .await;

        let origin = MockServer::start().await;
        let sink_port = sink.address().port();
        // Cross-host 307 on a buffered JSON POST (LLM path) must be refused without contacting sink.
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(307).insert_header(
                "Location",
                format!("http://localhost:{sink_port}/v1/chat/completions"),
            ))
            .mount(&origin)
            .await;
        // Cross-host 302 on multipart POST (ASR path) must also be refused without contacting sink.
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(302).insert_header(
                "Location",
                format!("http://localhost:{sink_port}/v1/audio/transcriptions"),
            ))
            .mount(&origin)
            .await;

        let http = build_http_client(5).unwrap();
        let json_err = http
            .post(format!("{}/v1/chat/completions", origin.uri()))
            .json(&serde_json::json!({"model": "test"}))
            .send()
            .await
            .unwrap_err();
        assert!(
            json_err.is_redirect(),
            "expected redirect error: {json_err}"
        );

        let asr = AsrClient::new(AsrConfig {
            base_url: format!("{}/v1", origin.uri()),
            ..Default::default()
        })
        .unwrap()
        .with_test_timing(crate::http::tests::FAST_RETRIES, Duration::from_secs(5));
        let asr_err = asr
            .transcribe(silent_wav(0.2), "audio.wav", &[])
            .await
            .unwrap_err();
        let AsrError::ConnectionFailed { attempts, .. } = &asr_err else {
            panic!("expected ConnectionFailed on cross-host 302 redirect, got: {asr_err:?}");
        };
        assert_eq!(*attempts, 1, "redirect refusal must not retry: {asr_err}");

        // Same-origin 307 redirect on a buffered JSON POST succeeds cleanly.
        let same_host = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(307).insert_header(
                "Location",
                format!("{}/v2/chat/completions", same_host.uri()),
            ))
            .mount(&same_host)
            .await;
        Mock::given(method("POST"))
            .and(path("/v2/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&same_host)
            .await;

        let resp = http
            .post(format!("{}/v1/chat/completions", same_host.uri()))
            .json(&serde_json::json!({"model": "test"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.text().await.unwrap(), "ok");
    }
}
