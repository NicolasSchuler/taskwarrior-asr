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
use std::time::{Duration, SystemTime};

use reqwest::header::CONTENT_TYPE;
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use thiserror::Error;

use crate::config::AsrConfig;
use crate::http::{
    Attempt, CONNECT_TIMEOUT, ConnectFailure, RetryPolicy, attempts_note, describe_connect_error,
    error_body_excerpt, is_transient_send_error, is_transient_status, retry_after,
    send_with_retries,
};

/// The local servers suggested when a local ASR address refuses the connection.
const LOCAL_ASR_SERVERS: &str = "Whisper/Parakeet";

/// The shortest deadline any ASR request gets, whatever `asr.timeout_secs` says.
pub const ASR_MIN_TIMEOUT_SECS: u64 = 5;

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
    fn deadline_basis(self) -> String {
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
/// `asr.timeout_secs`, at least [`ASR_MIN_TIMEOUT_SECS`]) covers connecting, queueing and model
/// loading; each second of audio adds [`ASR_SECS_PER_AUDIO_SEC`] seconds, at most
/// [`ASR_MAX_AUDIO_ALLOWANCE`] in total. Audio of unknown length gets just the minimum.
pub fn asr_request_deadline(minimum: Duration, audio: AudioLength) -> Duration {
    let allowance_secs =
        (audio.secs() * ASR_SECS_PER_AUDIO_SEC).clamp(0.0, ASR_MAX_AUDIO_ALLOWANCE.as_secs_f64());
    minimum + Duration::from_secs_f64(allowance_secs)
}

/// Why a transcription request or reachability check failed.
#[derive(Debug, Error)]
pub enum AsrError {
    /// The server answered HTTP 401 or 403. `hint` says where the API key was expected to come
    /// from, without revealing it.
    #[error("ASR authentication failed (HTTP 401/403): {hint}")]
    Unauthorized { hint: String },

    /// The server answered HTTP 404 for the transcription URL.
    #[error("ASR endpoint or model not found (HTTP 404) at `{url}` (model `{model}`)")]
    NotFound { url: String, model: String },

    /// The overall deadline ran out while sending or reading the response. `timeout_secs` is
    /// that deadline rounded up; `basis` explains how it was derived. Not retried.
    #[error("ASR request timed out after {timeout_secs}s against `{url}` ({basis})")]
    Timeout {
        url: String,
        timeout_secs: u64,
        basis: String,
    },

    /// The request could not be delivered (connection refused, DNS, TLS, connect timeout, broken
    /// send), or the HTTP client could not be built. `attempts` counts the sends made.
    #[error("could not connect to ASR server at `{url}`{}: {details}", attempts_note(*attempts))]
    ConnectionFailed {
        url: String,
        failure: ConnectFailure,
        details: String,
        attempts: u32,
    },

    /// Any other non-success status. `body` is the sanitized response body, truncated.
    #[error("ASR server returned HTTP {status} from `{url}`{}: {body}", attempts_note(*attempts))]
    HttpStatus {
        status: u16,
        url: String,
        body: String,
        attempts: u32,
    },

    /// The server succeeded but the transcript is empty or whitespace only (for example, silence).
    #[error("ASR returned an empty transcript")]
    EmptyTranscript,

    /// A success response that is not a transcript (HTML page, JSON without `text`, unsupported
    /// content type), a response body that could not be read, or a request that could not be
    /// built.
    #[error("failed to parse ASR response: {0}")]
    InvalidResponse(String),
}

/// JSON body of a successful transcription response (`response_format=json`, the API default).
/// Extra fields are ignored.
#[derive(Debug, Deserialize)]
struct TranscriptionResponse {
    text: String,
}

#[derive(Debug, Clone)]
pub struct AsrClient {
    http: reqwest::Client,
    config: AsrConfig,
    retry: RetryPolicy,
    /// Deadline of a request for audio of no length: `asr.timeout_secs`, at least
    /// [`ASR_MIN_TIMEOUT_SECS`]. See [`asr_request_deadline`].
    min_deadline: Duration,
}

/// Build a shared HTTP client with a short TCP connect timeout so ASR and LLM requests
/// reuse TLS sessions and keep-alive connections across the pipeline. Transcription and chat
/// requests set their own overall deadline, which replaces `timeout_secs` for them.
///
/// Redirects are allowed only within the same host (preserving scheme+port, or upgrading `http`
/// to `https` on that same host), so audio, transcripts, and prompts are never redirected to a
/// different host.
pub fn build_http_client(timeout_secs: u64) -> Result<reqwest::Client, reqwest::Error> {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        let Some(prev) = attempt.previous().last() else {
            return attempt.follow();
        };
        let next = attempt.url();
        let same_host = prev.host() == next.host();
        let same_origin = same_host
            && prev.scheme() == next.scheme()
            && prev.port_or_known_default() == next.port_or_known_default();
        let safe_upgrade = same_host && prev.scheme() == "http" && next.scheme() == "https";
        if same_origin || safe_upgrade {
            attempt.follow()
        } else {
            attempt.error("refusing cross-host or scheme-downgrading HTTP redirect")
        }
    });
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(Duration::from_secs(timeout_secs.max(5)))
        .redirect(policy)
        .build()
}

impl AsrClient {
    pub fn new(config: AsrConfig) -> Result<Self, AsrError> {
        let http =
            build_http_client(config.timeout_secs).map_err(|e| AsrError::ConnectionFailed {
                url: config.base_url.clone(),
                failure: ConnectFailure::Other,
                details: format!("could not set up the HTTP client: {e}"),
                attempts: 1,
            })?;
        Ok(Self::with_http_client(config, http))
    }

    pub fn with_http_client(config: AsrConfig, http: reqwest::Client) -> Self {
        let min_deadline = Duration::from_secs(config.timeout_secs.max(ASR_MIN_TIMEOUT_SECS));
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
        format!(
            "{}/audio/transcriptions",
            self.config.base_url.trim_end_matches('/')
        )
    }

    pub fn models_url(&self) -> String {
        format!("{}/models", self.config.base_url.trim_end_matches('/'))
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
        let url = self.transcriptions_url();
        let mime = mime_for_filename(filename);
        let audio = AudioLength::of(&audio_bytes);
        let deadline = asr_request_deadline(self.min_deadline, audio);
        let language = self
            .config
            .language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let prompt = prompt.map(str::trim).filter(|s| !s.is_empty());
        let api_key = self.config.resolve_api_key();
        let (audio_bytes, url, api_key) = (&audio_bytes, &url, &api_key);

        send_with_retries(self.retry, deadline, |attempt, remaining| async move {
            // A multipart body is consumed by sending it, so every attempt builds its own.
            let file_part = match Part::bytes(audio_bytes.clone())
                .file_name(filename.to_string())
                .mime_str(mime)
            {
                Ok(part) => part,
                Err(e) => return Attempt::Finished(Err(AsrError::InvalidResponse(e.to_string()))),
            };
            let mut form = Form::new()
                .part("file", file_part)
                .text("model", self.config.model.clone());
            if let Some(lang) = language {
                form = form.text("language", lang.to_string());
            }
            if let Some(prompt) = prompt {
                form = form.text("prompt", prompt.to_string());
            }

            let mut req = self.http.post(url).timeout(remaining).multipart(form);
            if let Some(key) = api_key {
                req = req.bearer_auth(key);
            }
            let timeout = || AsrError::Timeout {
                url: url.clone(),
                timeout_secs: deadline.as_secs_f64().ceil() as u64,
                basis: audio.deadline_basis(),
            };

            let resp = match req.send().await {
                Ok(resp) => resp,
                Err(e) if e.is_timeout() && !e.is_connect() => {
                    return Attempt::Finished(Err(timeout()));
                }
                Err(e) => {
                    let (failure, details) = describe_connect_error(&e, url, LOCAL_ASR_SERVERS);
                    let error = AsrError::ConnectionFailed {
                        url: url.clone(),
                        failure,
                        details,
                        attempts: attempt,
                    };
                    return if is_transient_send_error(&e, failure) {
                        Attempt::Transient {
                            error,
                            retry_after: None,
                        }
                    } else {
                        Attempt::Finished(Err(error))
                    };
                }
            };

            let status = resp.status();
            let wait = retry_after(resp.headers(), SystemTime::now());
            let content_type = resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();
            let body = match resp.text().await {
                Ok(body) => body,
                Err(e) if e.is_timeout() => return Attempt::Finished(Err(timeout())),
                Err(e) => {
                    return Attempt::Finished(Err(AsrError::InvalidResponse(format!(
                        "failed reading ASR response body: {e}"
                    ))));
                }
            };

            if status.as_u16() == 401 || status.as_u16() == 403 {
                return Attempt::Finished(Err(AsrError::Unauthorized {
                    hint: self.config.api_key_hint(),
                }));
            }
            if status.as_u16() == 404 {
                return Attempt::Finished(Err(AsrError::NotFound {
                    url: url.clone(),
                    model: self.config.model.clone(),
                }));
            }
            if !status.is_success() {
                let error = AsrError::HttpStatus {
                    status: status.as_u16(),
                    url: url.clone(),
                    body: error_body_excerpt(&body, 240),
                    attempts: attempt,
                };
                return if is_transient_status(status) {
                    Attempt::Transient {
                        error,
                        retry_after: wait,
                    }
                } else {
                    Attempt::Finished(Err(error))
                };
            }

            Attempt::Finished(parse_asr_body(&body, &content_type).and_then(|transcript| {
                let cleaned = transcript.trim().to_string();
                if cleaned.is_empty() {
                    Err(AsrError::EmptyTranscript)
                } else {
                    Ok(cleaned)
                }
            }))
        })
        .await
    }

    /// Lightweight reachability check for `taskvoice doctor` (checks `/models`).
    pub async fn health_check(&self) -> Result<String, AsrError> {
        let models_url = self.models_url();
        let mut req = self.http.get(&models_url).timeout(Duration::from_secs(5));
        if let Some(key) = self.config.resolve_api_key() {
            req = req.bearer_auth(key);
        }

        match req.send().await {
            Ok(resp) => {
                let code = resp.status().as_u16();
                if code == 401 || code == 403 {
                    return Err(AsrError::Unauthorized {
                        hint: self.config.api_key_hint(),
                    });
                }
                if resp.status().is_success() {
                    Ok(format!("reachable ({models_url})"))
                } else if code == 404 || code == 405 {
                    Ok(format!(
                        "server reachable at {} (/models returned HTTP {code})",
                        self.config.base_url
                    ))
                } else {
                    let body = resp.text().await.unwrap_or_default();
                    Err(AsrError::HttpStatus {
                        status: code,
                        url: models_url,
                        body: error_body_excerpt(&body, 160),
                        attempts: 1,
                    })
                }
            }
            Err(e) if e.is_timeout() && !e.is_connect() => Err(AsrError::Timeout {
                url: models_url,
                timeout_secs: 5,
                basis: "the reachability probe waits 5s".to_string(),
            }),
            Err(e) => {
                let (failure, details) = describe_connect_error(&e, &models_url, LOCAL_ASR_SERVERS);
                Err(AsrError::ConnectionFailed {
                    url: models_url,
                    failure,
                    details,
                    attempts: 1,
                })
            }
        }
    }
}

/// Strictly validate ASR HTTP 200 bodies so HTML proxy error pages or JSON error envelopes
/// can never be mistaken for spoken transcripts, while accepting bracket-prefixed plain-text
/// transcripts such as `[00:01] Alice: hello`.
fn parse_asr_body(body: &str, content_type: &str) -> Result<String, AsrError> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Err(AsrError::EmptyTranscript);
    }

    if let Ok(parsed) = serde_json::from_str::<TranscriptionResponse>(trimmed) {
        return Ok(parsed.text);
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
        return Err(AsrError::InvalidResponse(format!(
            "server returned HTML instead of a transcript (check asr.base_url): {}",
            error_body_excerpt(trimmed, 120)
        )));
    }

    // If declared as JSON, or if the body actually parses as a JSON object/array without `text`,
    // reject it as an unexpected JSON payload (e.g. `{"error": ...}`).
    if content_type.contains("application/json")
        || ((trimmed.starts_with('{') || trimmed.starts_with('['))
            && serde_json::from_str::<serde_json::Value>(trimmed).is_ok())
    {
        return Err(AsrError::InvalidResponse(format!(
            "unexpected JSON payload without `text`: {}",
            error_body_excerpt(trimmed, 160)
        )));
    }

    // Accept plain-text transcription responses (`text/plain` or untyped plain body, including
    // timestamped lines like `[00:01] Speaker: ...`).
    if content_type.is_empty() || content_type.starts_with("text/plain") {
        return Ok(trimmed.to_string());
    }

    Err(AsrError::InvalidResponse(format!(
        "unsupported ASR content-type `{content_type}`: {}",
        error_body_excerpt(trimmed, 120)
    )))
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
        };
        let client = AsrClient::new(cfg).unwrap();
        let vocab = vec!["FlashAttention".into(), "RoPE".into()];

        let text = client
            .transcribe(b"RIFFfakewav".to_vec(), "audio.wav", &vocab)
            .await
            .unwrap();
        assert_eq!(text, "Benchmark FlashAttention with RoPE by Friday");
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
        // Minimum 300 ms: a 0.1 s clip gets 450 ms, a 2 s recording 3.3 s.
        let client = asr_client(&server, Duration::from_millis(300));

        let (long, short) = tokio::join!(
            client.transcribe(silent_wav(2.0), "audio.wav", &[]),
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
                .contains("(after 3 attempts): model loading"),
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
        // A 1.6 s deadline leaves room for one 1 s Retry-After wait but not a second.
        let client = asr_client(&server, Duration::from_millis(1_600));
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
        assert!(elapsed < Duration::from_millis(1_600), "{elapsed:?}");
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
        // Like a cancelled spinner: the future is dropped while it waits to retry.
        let waited = tokio::time::timeout(
            Duration::from_millis(300),
            client.transcribe(silent_wav(0.2), "audio.wav", &[]),
        )
        .await;
        assert!(
            waited.is_err(),
            "the request should still be waiting to retry"
        );
        tokio::time::sleep(Duration::from_millis(1_200)).await;
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn refused_local_connection_is_retried_and_named_with_its_cause() {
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
        assert_eq!(*attempts, 3);
        let msg = err.to_string();
        assert!(msg.contains("(after 3 attempts)"), "{msg}");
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
        assert_eq!(ok, "[00:01] Alice: hello world");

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
