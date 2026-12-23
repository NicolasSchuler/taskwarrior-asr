//! Chat request and response envelopes, usage accounting and a single repair attempt.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::{LlmConfig, ResponseFormat, merge_extra_body};
use crate::http::{
    ConnectFailure, MIN_TIMEOUT_SECS, RequestError, RetryPolicy, build_http_client,
    diagnostic_origin, open_stream, request,
};

use super::schema::ReplyShape;
use super::stream::{SseEvents, StreamChunk};
use super::validation::Attempt;
use super::{LlmError, TokenUsage, extract_json_object};

/// One message of a chat-completions request (`role` is `system`, `user` or `assistant`).
#[derive(Serialize)]
struct ChatMessage<'a> {
    role: &'static str,
    content: &'a str,
}

/// Variables for the model's chat template, honoured by servers that support this extension;
/// sent only to turn off thinking when `llm.disable_thinking` is set.
#[derive(Debug, Serialize)]
struct ChatTemplateKwargs {
    enable_thinking: bool,
}

/// Body of `POST /chat/completions`.
#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: &'a [ChatMessage<'a>],
    temperature: f32,
    /// `llm.reasoning_effort`, sent only when configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_template_kwargs: Option<ChatTemplateKwargs>,
    /// Sent only when `llm.response_format` is on and the server has not refused it.
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<serde_json::Value>,
    /// Sent with `response_format`; see [`reply_token_bound`].
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    /// `true` for an answer read as it arrives ([`LlmClient::complete_streaming`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
}

/// One chat request's prompt: the messages' text, the sampling temperature and, for replies
/// with a known JSON shape, that shape.
pub(super) struct ChatPrompt<'a> {
    pub system: &'a str,
    pub user: &'a str,
    pub temperature: f32,
    pub shape: Option<ReplyShape>,
}

/// What a server refused of the structured-output fields, learned from 400 and 422 answers and
/// kept for the life of the process: each step leaves out one more field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum OutputFields {
    /// `response_format` and `max_tokens`.
    Both = 0,
    /// `response_format` only.
    WithoutBound = 1,
    /// Neither, as with `llm.response_format = "off"`.
    Neither = 2,
}

impl OutputFields {
    fn load(level: &AtomicU8) -> Self {
        match level.load(Ordering::Relaxed) {
            0 => Self::Both,
            1 => Self::WithoutBound,
            _ => Self::Neither,
        }
    }

    fn next(self) -> Option<Self> {
        match self {
            Self::Both => Some(Self::WithoutBound),
            Self::WithoutBound => Some(Self::Neither),
            Self::Neither => None,
        }
    }
}

/// What `taskvoice doctor` found out about `llm.response_format`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StructuredOutput {
    /// The reply followed the requested format although the prompt asked for plain text.
    Followed,
    /// The server accepted the field but answered in plain text.
    Ignored,
    /// The server answered 400 or 422.
    Refused,
}

/// A generous `max_tokens` for a reply to `messages`: never below 4,096 tokens, and growing with
/// the prompt (a reply restates at most a part of it) up to 16,384. A reply that still reaches it
/// is requested again without the bound, so the bound stops runaway generation but never cuts
/// off a valid reply.
fn reply_token_bound(messages: &[ChatMessage<'_>]) -> u32 {
    let chars: usize = messages.iter().map(|m| m.content.chars().count()).sum();
    u32::try_from(chars.saturating_add(2_048))
        .unwrap_or(u32::MAX)
        .clamp(4_096, 16_384)
}

/// The parts of a chat-completions response that are read: the first choice's content and the
/// optional usage. Other fields are ignored.
#[derive(Debug, Deserialize)]
struct ChatResponse {
    #[serde(default)]
    choices: Vec<ChatChoice>,
    #[serde(default)]
    usage: Option<TokenUsage>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatChoiceMessage,
    /// `length` when the reply stopped at `max_tokens`.
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatChoiceMessage {
    content: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LlmClient {
    http: reqwest::Client,
    config: LlmConfig,
    retry: RetryPolicy,
    /// An [`OutputFields`] step, shared by clones.
    output_fields: Arc<AtomicU8>,
}

/// The local servers suggested when a local LLM address refuses the connection.
const LOCAL_LLM_SERVERS: &str = "llama.cpp/LLM";

/// Sampling temperature of every repair request sent after a reply failed validation.
const REPAIR_TEMPERATURE: f32 = 0.0;
/// Sampling temperature of the `taskvoice doctor` probe.
const DOCTOR_PROBE_TEMPERATURE: f32 = 0.0;

impl LlmClient {
    pub fn new(config: LlmConfig) -> Result<Self, LlmError> {
        let http =
            build_http_client(config.timeout_secs).map_err(|_| LlmError::ConnectionFailed {
                url: diagnostic_origin(&config.base_url),
                failure: ConnectFailure::Other,
                details: "could not set up the HTTP client".into(),
                attempts: 1,
            })?;
        Ok(Self::with_http_client(config, http))
    }

    pub fn with_http_client(config: LlmConfig, http: reqwest::Client) -> Self {
        Self {
            http,
            config,
            retry: RetryPolicy::default(),
            output_fields: Arc::new(AtomicU8::new(OutputFields::Both as u8)),
        }
    }

    /// A client whose request deadline is at least `timeout_secs` (it never shortens the
    /// configured one).
    pub fn with_timeout_secs(&self, timeout_secs: u64) -> Self {
        let mut cfg = self.config.clone();
        cfg.timeout_secs = timeout_secs.max(cfg.timeout_secs);
        Self {
            http: self.http.clone(),
            config: cfg,
            retry: self.retry,
            output_fields: Arc::clone(&self.output_fields),
        }
    }

    /// Shrink the retry waits so retry tests stay fast.
    #[cfg(test)]
    pub(crate) fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Normalized origin (`scheme://host[:port]`) of the configured LLM endpoint, for cache keys
    /// and diagnostics without credentials or query strings.
    pub(crate) fn origin(&self) -> String {
        diagnostic_origin(&self.config.base_url)
    }

    /// `GET {base_url}/models`, used only to open a connection early (see
    /// [`crate::providers::Providers::warm_up`]).
    pub(crate) fn models_url(&self) -> String {
        crate::http::endpoint_url(&self.config.base_url, "models")
    }

    pub fn chat_url(&self) -> String {
        crate::http::endpoint_url(&self.config.base_url, "chat/completions")
    }

    fn request_error(&self, err: RequestError, url: &str, deadline: Duration) -> LlmError {
        let url = diagnostic_origin(url);
        match err {
            RequestError::Timeout => LlmError::Timeout {
                url,
                timeout_secs: deadline.as_secs(),
            },
            RequestError::Connection {
                failure,
                details,
                attempts,
            } => LlmError::ConnectionFailed {
                url,
                failure,
                details,
                attempts,
            },
            RequestError::Status {
                status: 401 | 403, ..
            } => LlmError::Unauthorized {
                hint: self.config.api_key_hint(),
            },
            RequestError::Status { status: 404, .. } => LlmError::NotFound {
                url,
                model: crate::config::shown_model(&self.config.model).to_string(),
            },
            RequestError::Status {
                status,
                diagnostic,
                attempts,
            } => LlmError::HttpStatus {
                url,
                status,
                body: diagnostic,
                attempts,
            },
            RequestError::Invalid(reason) => LlmError::InvalidSchema(reason.into()),
            RequestError::Interrupted => LlmError::Interrupted { url },
        }
    }

    /// Send `messages` and return the reply's text. With `llm.response_format` on and a known
    /// `shape`, the request carries `response_format` and `max_tokens` as far as the server has
    /// not refused them (see [`OutputFields`]).
    async fn send_chat(
        &self,
        messages: &[ChatMessage<'_>],
        temperature: f32,
        shape: Option<ReplyShape>,
        usage: &mut TokenUsage,
    ) -> Result<String, LlmError> {
        let format = self.config.response_format;
        let shaped = shape.filter(|_| format != ResponseFormat::Off);
        let mut fields = match shaped {
            Some(_) => OutputFields::load(&self.output_fields),
            None => OutputFields::Neither,
        };
        let mut bound = Some(reply_token_bound(messages));
        loop {
            let body = ChatRequest {
                model: &self.config.model,
                messages,
                temperature,
                reasoning_effort: self.config.reasoning_effort.as_deref(),
                chat_template_kwargs: self.config.disable_thinking.then_some(ChatTemplateKwargs {
                    enable_thinking: false,
                }),
                response_format: shaped
                    .filter(|_| fields < OutputFields::Neither)
                    .and_then(|shape| shape.response_format(format)),
                max_tokens: bound.filter(|_| fields == OutputFields::Both),
                stream: None,
            };
            let bounded = body.max_tokens.is_some();
            let result = self.post_chat(&body, usage).await;
            if let Err(LlmError::HttpStatus {
                status: 400 | 422, ..
            }) = &result
                && shaped.is_some()
                && let Some(next) = fields.next()
            {
                fields = next;
                self.output_fields.fetch_max(next as u8, Ordering::Relaxed);
                continue;
            }
            let choice = result?;
            if bounded && choice.finish_reason.as_deref() == Some("length") {
                bound = None;
                continue;
            }
            return choice
                .message
                .content
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    LlmError::InvalidSchema("LLM returned empty choices or null content".into())
                });
        }
    }

    /// Post one chat request and return its first choice; usage is counted even when the
    /// choice turns out to be unusable.
    async fn post_chat(
        &self,
        body: &ChatRequest<'_>,
        usage: &mut TokenUsage,
    ) -> Result<ChatChoice, LlmError> {
        let url = self.chat_url();
        let body = self.encode_body(body)?;
        let deadline = Duration::from_secs(self.config.timeout_secs.max(MIN_TIMEOUT_SECS));
        let api_key = self.config.resolve_api_key();
        let response = request(
            &url,
            LOCAL_LLM_SERVERS,
            api_key.as_deref(),
            self.retry,
            deadline,
            || {
                Ok(self
                    .http
                    .post(&url)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body.clone()))
            },
        )
        .await
        .map_err(|err| self.request_error(err, &url, deadline))?;

        let parsed: ChatResponse = serde_json::from_str(&response.text).map_err(|err| {
            LlmError::InvalidSchema(format!(
                "malformed chat completion envelope at line {}, column {}",
                err.line(),
                err.column()
            ))
        })?;
        // Count billable requests even if the answer is empty or fails validation.
        if let Some(reported) = parsed.usage {
            usage.add(reported);
        }
        parsed.choices.into_iter().next().ok_or_else(|| {
            LlmError::InvalidSchema("LLM returned empty choices or null content".into())
        })
    }

    /// `body` as JSON, with the fields of `llm.extra_body` added when there are any (without
    /// them the bytes are exactly the serialized `body`).
    fn encode_body(&self, body: &impl Serialize) -> Result<Vec<u8>, LlmError> {
        let failed = |_| LlmError::InvalidSchema("could not encode the chat request".into());
        if self.config.extra_body.is_empty() {
            return serde_json::to_vec(body).map_err(failed);
        }
        let mut value = serde_json::to_value(body).map_err(failed)?;
        if let Some(object) = value.as_object_mut() {
            merge_extra_body(object, &self.config.extra_body);
        }
        serde_json::to_vec(&value).map_err(failed)
    }

    pub(super) async fn complete(
        &self,
        prompt: ChatPrompt<'_>,
    ) -> Result<(String, TokenUsage), LlmError> {
        let mut usage = TokenUsage::default();
        let content = self
            .send_chat(
                &messages(prompt.system, prompt.user),
                prompt.temperature,
                prompt.shape,
                &mut usage,
            )
            .await?;
        Ok((content, usage))
    }

    /// Like [`Self::complete`], but ask the server to stream the reply and pass each piece of
    /// text to `on_text` as it arrives. A server that answers all at once (ignoring `stream`)
    /// gives one piece; one that refuses `stream` (HTTP 400 or 422) is asked again without it.
    /// Returns the whole reply. A stream that ends before the server said it was complete is
    /// [`LlmError::Interrupted`], after `on_text` got what arrived.
    pub(super) async fn complete_streaming(
        &self,
        prompt: ChatPrompt<'_>,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<(String, TokenUsage), LlmError> {
        let history = messages(prompt.system, prompt.user);
        let body = ChatRequest {
            model: &self.config.model,
            messages: &history,
            temperature: prompt.temperature,
            reasoning_effort: self.config.reasoning_effort.as_deref(),
            chat_template_kwargs: self.config.disable_thinking.then_some(ChatTemplateKwargs {
                enable_thinking: false,
            }),
            response_format: None,
            max_tokens: None,
            stream: Some(true),
        };
        let mut usage = TokenUsage::default();
        match self.post_chat_streaming(&body, on_text, &mut usage).await {
            Err(LlmError::HttpStatus {
                status: 400 | 422, ..
            }) => {
                let (content, plain_usage) = self.complete(prompt).await?;
                usage.add(plain_usage);
                on_text(&content);
                Ok((content, usage))
            }
            result => result.map(|content| (content, usage)),
        }
    }

    async fn post_chat_streaming(
        &self,
        body: &ChatRequest<'_>,
        on_text: &mut (dyn FnMut(&str) + Send),
        usage: &mut TokenUsage,
    ) -> Result<String, LlmError> {
        let url = self.chat_url();
        let encoded = self.encode_body(body)?;
        let deadline = Duration::from_secs(self.config.timeout_secs.max(MIN_TIMEOUT_SECS));
        let api_key = self.config.resolve_api_key();
        let failed = |err| self.request_error(err, &url, deadline);
        let mut response = open_stream(
            &url,
            LOCAL_LLM_SERVERS,
            api_key.as_deref(),
            self.retry,
            deadline,
            || {
                Ok(self
                    .http
                    .post(&url)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .header(reqwest::header::ACCEPT, "text/event-stream")
                    .body(encoded.clone()))
            },
        )
        .await
        .map_err(failed)?;

        if !response.content_type.starts_with("text/event-stream") {
            // The server ignored `stream` and answered all at once.
            let text = response.into_text().await.map_err(failed)?;
            let parsed: ChatResponse = serde_json::from_str(&text).map_err(|err| {
                LlmError::InvalidSchema(format!(
                    "malformed chat completion envelope at line {}, column {}",
                    err.line(),
                    err.column()
                ))
            })?;
            if let Some(reported) = parsed.usage {
                usage.add(reported);
            }
            let content = parsed
                .choices
                .into_iter()
                .next()
                .and_then(|choice| choice.message.content)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    LlmError::InvalidSchema("LLM returned empty choices or null content".into())
                })?;
            on_text(&content);
            return Ok(content);
        }

        let mut events = SseEvents::default();
        let mut content = String::new();
        let mut finished = false;
        let mut done = false;
        let mut stream_usage: Option<TokenUsage> = None;
        let interrupted = || LlmError::Interrupted {
            url: diagnostic_origin(&url),
        };
        let mut handle = |data: String, finished: &mut bool| -> Result<bool, LlmError> {
            if data.trim() == "[DONE]" {
                return Ok(true);
            }
            let chunk: StreamChunk = serde_json::from_str(&data).map_err(|_| {
                LlmError::InvalidSchema("malformed chat completion stream event".into())
            })?;
            if chunk.error.is_some() {
                return Err(interrupted());
            }
            // OpenAI-compatible servers may emit running/cumulative usage on multiple chunks;
            // keep the latest reported totals for this completion instead of summing duplicates.
            if let Some(reported) = chunk.usage {
                stream_usage = Some(reported);
            }
            if let Some(choice) = chunk.choices.into_iter().next() {
                if let Some(text) = choice.delta.content.filter(|text| !text.is_empty()) {
                    content.push_str(&text);
                    on_text(&text);
                }
                *finished |= choice.finish_reason.is_some_and(|r| !r.is_empty());
            }
            Ok(false)
        };
        while !done {
            let Some(piece) = response.next_chunk().await.map_err(failed)? else {
                break;
            };
            for data in events.push(&piece) {
                if handle(data, &mut finished)? {
                    done = true;
                    break;
                }
            }
        }
        if !done && let Some(data) = events.finish() {
            done = handle(data, &mut finished)?;
        }
        if let Some(reported) = stream_usage {
            usage.add(reported);
        }
        if !done && !finished {
            return Err(interrupted());
        }
        if content.trim().is_empty() {
            return Err(LlmError::InvalidSchema(
                "LLM returned empty choices or null content".into(),
            ));
        }
        Ok(content)
    }

    /// Send `prompt` and check the reply, asking the model once to repair a reply that fails. The
    /// caller supplies one validator for every reply, so a repair can never widen scope; it says
    /// itself what [`Attempt::Last`] forgives. A repair that fails altogether does not undo what
    /// the first reply got right.
    pub(super) async fn complete_validated<T>(
        &self,
        prompt: ChatPrompt<'_>,
        validate: impl Fn(&str, Attempt) -> Result<T, LlmError>,
        repair_prompt: impl FnOnce(LlmError) -> String,
        stats: &mut RequestStats,
    ) -> Result<T, LlmError> {
        let mut history = messages(prompt.system, prompt.user);
        let reply = self
            .send_chat(&history, prompt.temperature, prompt.shape, &mut stats.usage)
            .await?;
        let instruction = match validate(&reply, Attempt::First) {
            Ok(valid) => return Ok(valid),
            Err(err) => repair_prompt(err),
        };
        stats.repaired = true;
        history.push(ChatMessage {
            role: "assistant",
            content: &reply,
        });
        history.push(ChatMessage {
            role: "user",
            content: &instruction,
        });
        let repaired = self
            .send_chat(&history, REPAIR_TEMPERATURE, prompt.shape, &mut stats.usage)
            .await
            .and_then(|repaired| validate(&repaired, Attempt::Last));
        repaired.or_else(|err| validate(&reply, Attempt::Last).map_err(|_| err))
    }

    /// Verify LLM reachability and JSON schema compliance for `taskvoice doctor`.
    pub async fn doctor_check(&self) -> Result<String, LlmError> {
        let (reply, _) = self
            .complete(ChatPrompt {
                system: r#"Return ONLY valid JSON: {"ok": true}"#,
                user: "ping",
                temperature: DOCTOR_PROBE_TEMPERATURE,
                shape: None,
            })
            .await?;
        let json = extract_json_object(&reply).ok_or_else(|| {
            LlmError::InvalidSchema("no JSON object found in doctor probe".into())
        })?;
        let val: serde_json::Value = serde_json::from_str(&json)
            .map_err(|_| LlmError::InvalidSchema("doctor probe invalid JSON".into()))?;
        if val.get("ok") == Some(&serde_json::Value::Bool(true)) {
            Ok(format!(
                "reachable & JSON-compliant ({})",
                crate::config::shown_model(&self.config.model)
            ))
        } else {
            Err(LlmError::InvalidSchema(
                r#"doctor probe expected {"ok": true}"#.into(),
            ))
        }
    }

    /// For `taskvoice doctor`: whether the server follows `llm.response_format`, or `None` when
    /// it is off. The prompt asks for plain text, so only a server that applies the format
    /// answers with the JSON object; nothing is remembered from this request.
    pub async fn probe_structured_output(&self) -> Option<Result<StructuredOutput, LlmError>> {
        let shape = ReplyShape::DoctorProbe;
        let response_format = shape.response_format(self.config.response_format)?;
        let messages = messages(
            "Answer in one plain word, without JSON or quotes.",
            "Say pong.",
        );
        let body = ChatRequest {
            model: &self.config.model,
            messages: &messages,
            temperature: DOCTOR_PROBE_TEMPERATURE,
            reasoning_effort: self.config.reasoning_effort.as_deref(),
            chat_template_kwargs: self.config.disable_thinking.then_some(ChatTemplateKwargs {
                enable_thinking: false,
            }),
            response_format: Some(response_format),
            max_tokens: None,
            stream: None,
        };
        let mut usage = TokenUsage::default();
        let found = match self.post_chat(&body, &mut usage).await {
            Ok(choice) => {
                let reply = choice.message.content.unwrap_or_default();
                let followed = serde_json::from_str::<serde_json::Value>(reply.trim())
                    .is_ok_and(|value| value.is_object());
                Ok(if followed {
                    StructuredOutput::Followed
                } else {
                    StructuredOutput::Ignored
                })
            }
            Err(LlmError::HttpStatus {
                status: 400 | 422, ..
            }) => Ok(StructuredOutput::Refused),
            Err(err) => Err(err),
        };
        Some(found)
    }

    /// `POST {base_url}/embeddings`.
    fn embeddings_url(&self) -> String {
        crate::http::endpoint_url(&self.config.base_url, "embeddings")
    }

    /// One vector per input, in order, from `model` on the configured server
    /// (`POST {base_url}/embeddings` with `{"model", "input": [...]}`). `llm.extra_body` is not
    /// sent: its fields are chat options. A reply with a missing, extra, empty, non-finite or
    /// differently sized vector is [`LlmError::InvalidSchema`].
    pub(crate) async fn embed(
        &self,
        model: &str,
        inputs: &[&str],
    ) -> Result<Vec<Vec<f32>>, LlmError> {
        #[derive(Serialize)]
        struct EmbeddingRequest<'a> {
            model: &'a str,
            input: &'a [&'a str],
        }
        #[derive(Deserialize)]
        struct EmbeddingResponse {
            #[serde(default)]
            data: Vec<Embedding>,
        }
        #[derive(Deserialize)]
        struct Embedding {
            embedding: Vec<f32>,
            #[serde(default)]
            index: Option<usize>,
        }
        let invalid = |what: &str| LlmError::InvalidSchema(format!("embeddings reply {what}"));

        let url = self.embeddings_url();
        let body = serde_json::to_vec(&EmbeddingRequest {
            model,
            input: inputs,
        })
        .map_err(|_| invalid("request could not be encoded"))?;
        let deadline = Duration::from_secs(self.config.timeout_secs.max(MIN_TIMEOUT_SECS));
        let api_key = self.config.resolve_api_key();
        let response = request(
            &url,
            LOCAL_LLM_SERVERS,
            api_key.as_deref(),
            self.retry,
            deadline,
            || {
                Ok(self
                    .http
                    .post(&url)
                    .header(reqwest::header::CONTENT_TYPE, "application/json")
                    .body(body.clone()))
            },
        )
        .await
        .map_err(|err| match self.request_error(err, &url, deadline) {
            LlmError::NotFound { url, .. } => LlmError::NotFound {
                url,
                model: crate::config::shown_model(model).to_string(),
            },
            other => other,
        })?;
        let parsed: EmbeddingResponse = serde_json::from_str(&response.text)
            .map_err(|_| invalid("is not the expected JSON"))?;
        if parsed.data.len() != inputs.len() {
            return Err(invalid("has a different number of vectors than inputs"));
        }
        let mut vectors: Vec<Option<Vec<f32>>> = vec![None; inputs.len()];
        for (position, item) in parsed.data.into_iter().enumerate() {
            let slot = vectors
                .get_mut(item.index.unwrap_or(position))
                .filter(|slot| slot.is_none())
                .ok_or_else(|| invalid("has an unexpected index"))?;
            *slot = Some(item.embedding);
        }
        let vectors: Vec<Vec<f32>> = vectors.into_iter().flatten().collect();
        let dimensions = vectors.first().map_or(0, Vec::len);
        let usable = |vector: &Vec<f32>| {
            vector.len() == dimensions && vector.iter().all(|value| value.is_finite())
        };
        if vectors.len() != inputs.len() || dimensions == 0 || !vectors.iter().all(usable) {
            return Err(invalid("has an empty, invalid or differently sized vector"));
        }
        Ok(vectors)
    }
}

fn messages<'a>(system: &'a str, user: &'a str) -> Vec<ChatMessage<'a>> {
    vec![
        ChatMessage {
            role: "system",
            content: system,
        },
        ChatMessage {
            role: "user",
            content: user,
        },
    ]
}

#[derive(Default)]
pub(super) struct RequestStats {
    pub usage: TokenUsage,
    pub repaired: bool,
}

impl TokenUsage {
    pub(super) fn add(&mut self, next: TokenUsage) {
        let sum = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (Some(x), Some(y)) => Some(x.saturating_add(y)),
            (x, y) => x.or(y),
        };
        self.prompt_tokens = sum(self.prompt_tokens, next.prompt_tokens);
        self.completion_tokens = sum(self.completion_tokens, next.completion_tokens);
    }
}
