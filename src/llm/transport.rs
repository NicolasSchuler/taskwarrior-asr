//! Chat request and response envelopes, usage accounting and a single repair attempt.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::{LlmConfig, merge_extra_body};
use crate::http::{
    ConnectFailure, RequestError, RetryPolicy, build_http_client, diagnostic_origin, request,
};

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
        }
    }

    /// Shrink the retry waits so retry tests stay fast.
    #[cfg(test)]
    pub(crate) fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    pub fn chat_url(&self) -> String {
        format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        )
    }

    pub fn model(&self) -> &str {
        &self.config.model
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
                model: self.config.model.clone(),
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
        }
    }

    async fn send_chat(
        &self,
        messages: &[ChatMessage<'_>],
        temperature: f32,
        usage: &mut TokenUsage,
    ) -> Result<String, LlmError> {
        let url = self.chat_url();
        let body = ChatRequest {
            model: &self.config.model,
            messages,
            temperature,
            reasoning_effort: self.config.reasoning_effort.as_deref(),
            chat_template_kwargs: self.config.disable_thinking.then_some(ChatTemplateKwargs {
                enable_thinking: false,
            }),
        };
        let body = self.encode_body(&body)?;
        let deadline = Duration::from_secs(self.config.timeout_secs.max(5));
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
        parsed
            .choices
            .into_iter()
            .next()
            .and_then(|c| c.message.content)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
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
        system: &str,
        user: &str,
        temperature: f32,
    ) -> Result<(String, TokenUsage), LlmError> {
        let mut usage = TokenUsage::default();
        let content = self
            .send_chat(&messages(system, user), temperature, &mut usage)
            .await?;
        Ok((content, usage))
    }

    /// The caller supplies one validator for both attempts so a repair can never widen scope.
    pub(super) async fn complete_validated<T>(
        &self,
        system: &str,
        user: &str,
        temperature: f32,
        validate: impl Fn(&str) -> Result<T, LlmError>,
        repair_prompt: impl FnOnce(LlmError) -> String,
        stats: &mut RequestStats,
    ) -> Result<T, LlmError> {
        let mut history = messages(system, user);
        let reply = self
            .send_chat(&history, temperature, &mut stats.usage)
            .await?;
        let instruction = match validate(&reply) {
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
            .send_chat(&history, REPAIR_TEMPERATURE, &mut stats.usage)
            .await?;
        validate(&repaired)
    }

    /// Verify LLM reachability and JSON schema compliance for `taskvoice doctor`.
    pub async fn doctor_check(&self) -> Result<String, LlmError> {
        let (reply, _) = self
            .complete(
                r#"Return ONLY valid JSON: {"ok": true}"#,
                "ping",
                DOCTOR_PROBE_TEMPERATURE,
            )
            .await?;
        let json = extract_json_object(&reply).ok_or_else(|| {
            LlmError::InvalidSchema("no JSON object found in doctor probe".into())
        })?;
        let val: serde_json::Value = serde_json::from_str(&json)
            .map_err(|_| LlmError::InvalidSchema("doctor probe invalid JSON".into()))?;
        if val.get("ok") == Some(&serde_json::Value::Bool(true)) {
            Ok(format!(
                "reachable & JSON-compliant ({})",
                self.config.model
            ))
        } else {
            Err(LlmError::InvalidSchema(
                r#"doctor probe expected {"ok": true}"#.into(),
            ))
        }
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
    fn add(&mut self, next: TokenUsage) {
        let sum = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (Some(x), Some(y)) => Some(x.saturating_add(y)),
            (x, y) => x.or(y),
        };
        self.prompt_tokens = sum(self.prompt_tokens, next.prompt_tokens);
        self.completion_tokens = sum(self.completion_tokens, next.completion_tokens);
    }
}
