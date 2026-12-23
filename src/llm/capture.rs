//! Capture-specific validation, repair instructions and preservation of the original note.

use crate::domain::{ItemKind, StructuredItem};
use crate::http::ConnectFailure;

use super::prompt::{STATIC_STRUCTURING_SYSTEM_PROMPT, capture_prompt};
use super::schema::ReplyShape;
use super::transport::{ChatPrompt, RequestStats};
use super::validation::{parse_and_validate_items_allowing_empty, parse_and_validate_items_opt};
use super::{LlmClient, LlmError, StructureOutcome, WorkspaceSnapshot};

/// Sampling temperature of the first structuring request.
const STRUCTURING_TEMPERATURE: f32 = 0.1;

impl LlmClient {
    /// Structure raw transcript into Taskwarrior items with one targeted repair retry
    /// and a safe fallback preserving the raw transcript if the LLM fails.
    pub async fn structure_with_fallback(
        &self,
        transcript: &str,
        ctx: &WorkspaceSnapshot,
    ) -> StructureOutcome {
        self.structure_capture(transcript, ctx, false).await
    }

    /// Like [`Self::structure_with_fallback`], but accepts an empty `{"items": []}` reply when
    /// the model decides nothing is worth keeping (used by `taskvoice harvest`).
    pub async fn structure_optional_with_fallback(
        &self,
        transcript: &str,
        ctx: &WorkspaceSnapshot,
    ) -> StructureOutcome {
        self.structure_capture(transcript, ctx, true).await
    }

    async fn structure_capture(
        &self,
        transcript: &str,
        ctx: &WorkspaceSnapshot,
        allow_empty: bool,
    ) -> StructureOutcome {
        let prompt = capture_prompt(transcript, ctx);
        let mut stats = RequestStats::default();
        let reply = self.complete_validated(
            ChatPrompt {
                system: &STATIC_STRUCTURING_SYSTEM_PROMPT,
                user: &prompt.user,
                temperature: STRUCTURING_TEMPERATURE,
                shape: Some(ReplyShape::Capture),
            },
            |reply| {
                if allow_empty {
                    parse_and_validate_items_allowing_empty(
                        reply,
                        &ctx.default_due_time,
                        Some(&prompt.targets),
                    )
                } else {
                    parse_and_validate_items_opt(
                        reply,
                        &ctx.default_due_time,
                        Some(&prompt.targets),
                    )
                }
            },
            |err| format!(
                "Your previous JSON output failed validation: {err}\n\
                 Return ONLY a valid JSON object `{{\"items\": [...]}}` matching the schema with valid ISO dates (YYYY-MM-DD or YYYY-MM-DDTHH:MM:SS or null) and targets ONLY from workspace.open_tasks."
            ),
            &mut stats
        ).await;
        match reply {
            Ok(items) => StructureOutcome::Structured {
                items,
                repaired: stats.repaired,
                usage: stats.usage,
            },
            Err(err) => StructureOutcome::Fallback {
                items: vec![fallback_item(transcript, ctx.active_project.clone())],
                warning: format!("LLM structuring failed ({err}). Kept raw transcript as a todo."),
                usage: stats.usage,
                error: err,
            },
        }
    }
}

impl LlmError {
    /// What went wrong with the LLM, in one short line for people (it fits Review's warning line
    /// on an 80-column terminal with a suffix): no URL path, key or provider text. The full error
    /// stays available for `--json` and `caused by:`.
    pub fn summary(&self) -> String {
        match self {
            Self::Unauthorized { .. } => "The language model rejected the API key".into(),
            Self::NotFound { model, .. } => format!("The server has no language model `{model}`"),
            Self::Timeout { timeout_secs, .. } => {
                format!("The language model did not answer within {timeout_secs}s")
            }
            Self::ConnectionFailed {
                failure: ConnectFailure::InvalidAddress,
                ..
            } => "`llm.base_url` is not an http:// or https:// address".into(),
            Self::ConnectionFailed { url, .. } => {
                let host = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
                format!("The language model is not reachable ({host})")
            }
            Self::HttpStatus { status, .. } => {
                format!("The language model's server had an error (HTTP {status})")
            }
            Self::Interrupted { .. } => {
                "The language model stopped before its answer was complete".into()
            }
            Self::InvalidSchema(_) => "The language model's reply could not be used".into(),
        }
    }
}

fn fallback_item(transcript: &str, project: Option<String>) -> StructuredItem {
    StructuredItem {
        kind: ItemKind::Todo,
        description: transcript.trim().to_string(),
        target: None,
        project,
        due: None,
        wait: None,
        priority: None,
        tags: Vec::new(),
    }
}
