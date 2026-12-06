use std::time::Duration;

use reqwest::header::CONTENT_TYPE;
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use thiserror::Error;

use crate::config::AsrConfig;

#[derive(Debug, Error)]
pub enum AsrError {
    #[error("ASR authentication failed (HTTP 401): {hint}")]
    Unauthorized { hint: String },

    #[error("ASR endpoint or model not found (HTTP 404) at `{url}` (model `{model}`)")]
    NotFound { url: String, model: String },

    #[error("ASR request timed out after {timeout_secs}s against `{url}`")]
    Timeout { url: String, timeout_secs: u64 },

    #[error("could not connect to ASR server at `{url}`: {details}")]
    ConnectionFailed { url: String, details: String },

    #[error("ASR server returned HTTP {status} from `{url}`: {body}")]
    HttpStatus {
        status: u16,
        url: String,
        body: String,
    },

    #[error("ASR returned an empty transcript")]
    EmptyTranscript,

    #[error("failed to parse ASR response: {0}")]
    InvalidResponse(String),
}

#[derive(Debug, Deserialize)]
struct TranscriptionResponse {
    text: String,
}

#[derive(Debug, Clone)]
pub struct AsrClient {
    http: reqwest::Client,
    config: AsrConfig,
}

/// Build a shared HTTP client with a short TCP connect timeout so ASR and LLM requests
/// reuse TLS sessions and keep-alive connections across the pipeline.
pub fn build_http_client(timeout_secs: u64) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(timeout_secs.max(5)))
        .build()
}

impl AsrClient {
    pub fn new(config: AsrConfig) -> Result<Self, AsrError> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(config.timeout_secs.max(5)))
            .build()
            .map_err(|e| AsrError::ConnectionFailed {
                url: config.base_url.clone(),
                details: e.to_string(),
            })?;
        Ok(Self { http, config })
    }

    pub fn with_http_client(config: AsrConfig, http: reqwest::Client) -> Self {
        Self { http, config }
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
            let keep = if chars.len() > 220 {
                chars[chars.len() - 220..].iter().collect::<String>()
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
    pub async fn transcribe_with_prompt(
        &self,
        audio_bytes: Vec<u8>,
        filename: &str,
        prompt: Option<&str>,
    ) -> Result<String, AsrError> {
        let url = self.transcriptions_url();
        let mime = mime_for_filename(filename);

        let file_part = Part::bytes(audio_bytes)
            .file_name(filename.to_string())
            .mime_str(mime)
            .map_err(|e| AsrError::InvalidResponse(e.to_string()))?;

        let mut form = Form::new()
            .part("file", file_part)
            .text("model", self.config.model.clone());

        if let Some(lang) = self
            .config
            .language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            form = form.text("language", lang.to_string());
        }

        if let Some(prompt) = prompt.map(str::trim).filter(|s| !s.is_empty()) {
            form = form.text("prompt", prompt.to_string());
        }

        let mut req = self
            .http
            .post(&url)
            .timeout(Duration::from_secs(self.config.timeout_secs.max(5)))
            .multipart(form);
        if let Some(key) = self.config.resolve_api_key() {
            req = req.bearer_auth(key);
        }

        let resp = req.send().await.map_err(|e| {
            if e.is_timeout() {
                AsrError::Timeout {
                    url: url.clone(),
                    timeout_secs: self.config.timeout_secs,
                }
            } else {
                AsrError::ConnectionFailed {
                    url: url.clone(),
                    details: format_connect_hint(&e),
                }
            }
        })?;

        let status = resp.status();
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let body = resp.text().await.map_err(|e| {
            AsrError::InvalidResponse(format!("failed reading ASR response body: {e}"))
        })?;

        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(AsrError::Unauthorized {
                hint: self.config.api_key_hint(),
            });
        }
        if status.as_u16() == 404 {
            return Err(AsrError::NotFound {
                url,
                model: self.config.model.clone(),
            });
        }
        if !status.is_success() {
            return Err(AsrError::HttpStatus {
                status: status.as_u16(),
                url,
                body: truncate_body(&body, 240),
            });
        }

        let transcript = parse_asr_body(&body, &content_type)?;
        let cleaned = transcript.trim().to_string();
        if cleaned.is_empty() {
            return Err(AsrError::EmptyTranscript);
        }
        Ok(cleaned)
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
                        body: truncate_body(&body, 160),
                    })
                }
            }
            Err(e) if e.is_timeout() => Err(AsrError::Timeout {
                url: models_url,
                timeout_secs: 5,
            }),
            Err(e) => Err(AsrError::ConnectionFailed {
                url: models_url,
                details: format_connect_hint(&e),
            }),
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
            truncate_body(trimmed, 120)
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
            truncate_body(trimmed, 160)
        )));
    }

    // Accept plain-text transcription responses (`text/plain` or untyped plain body, including
    // timestamped lines like `[00:01] Speaker: ...`).
    if content_type.is_empty() || content_type.starts_with("text/plain") {
        return Ok(trimmed.to_string());
    }

    Err(AsrError::InvalidResponse(format!(
        "unsupported ASR content-type `{content_type}`: {}",
        truncate_body(trimmed, 120)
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

fn format_connect_hint(err: &reqwest::Error) -> String {
    if err.is_connect() {
        "connection refused (is your local Whisper/Parakeet server running?)".to_string()
    } else {
        err.to_string()
    }
}

fn truncate_body(body: &str, max_chars: usize) -> String {
    let cleaned = crate::ui::sanitize_display_text(body);
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let prefix: String = trimmed.chars().take(max_chars).collect();
        format!("{prefix}…")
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
}
