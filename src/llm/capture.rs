//! Capture-specific validation, repair instructions and preservation of the original note.

use crate::domain::{ItemKind, StructuredItem};
use crate::http::ConnectFailure;

use super::prompt::{STATIC_STRUCTURING_SYSTEM_PROMPT, capture_prompt};
use super::schema::ReplyShape;
use super::transport::{ChatPrompt, RequestStats};
use super::validation::{Validated, parse_and_validate_items_opt};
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
            |reply, attempt| parse_and_validate_items_opt(
                reply,
                &ctx.default_due_time,
                Some(&prompt.targets),
                attempt,
            ),
            |first, repaired| {
                (!first.items.is_empty() && repaired.items.is_empty())
                    || (first.items.is_empty()
                        && !first.left_out.is_empty()
                        && repaired.items.is_empty()
                        && repaired.left_out.is_empty())
            },
            |err| format!(
                "Your previous JSON output failed validation: {err}\n\
                 Return ONLY a valid JSON object `{{\"items\": [...]}}` matching the schema with valid ISO dates (YYYY-MM-DD or YYYY-MM-DDTHH:MM:SS or null) and targets ONLY from workspace.open_tasks."
            ),
            &mut stats
        ).await;
        let fallback = |left_out, warning, error| StructureOutcome::Fallback {
            items: vec![fallback_item(transcript, ctx.active_project.clone())],
            left_out,
            warning,
            usage: stats.usage.clone(),
            error,
        };
        match reply {
            Ok(Validated { items, left_out }) if allow_empty || !items.is_empty() => {
                StructureOutcome::Structured {
                    items,
                    left_out,
                    repaired: stats.repaired,
                    usage: stats.usage,
                }
            }
            Ok(Validated { left_out, .. }) => fallback(
                left_out,
                "No task or finding in these words. Kept them as one task.".to_string(),
                LlmError::NothingToSave,
            ),
            Err(err) => fallback(
                Vec::new(),
                format!(
                    "Your words could not be sorted into tasks: {err}. They are kept word for word as one task."
                ),
                err,
            ),
        }
    }
}

impl LlmError {
    /// [`Self::brief`] for the terminal, where an unreachable server is named by its host.
    pub fn summary(&self) -> String {
        match self {
            Self::ConnectionFailed {
                failure: ConnectFailure::InvalidAddress,
                ..
            } => self.brief(),
            Self::ConnectionFailed { url, .. } => {
                let host = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
                format!("{} ({host})", self.brief())
            }
            _ => self.brief(),
        }
    }

    /// What went wrong with the language model, in one short line for people (it fits Review's
    /// warning line on an 80-column terminal with a suffix) and for notifications: no address,
    /// key or server text. The full error stays available for `--json` and `caused by:`.
    pub fn brief(&self) -> String {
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
            Self::ConnectionFailed { .. } => "The language model is not reachable".into(),
            Self::HttpStatus { status: 429, .. } => {
                "The language model's server gets too many requests".into()
            }
            Self::HttpStatus { status, .. } => {
                format!("The language model's server had an error (HTTP {status})")
            }
            Self::Interrupted { .. } => {
                "The language model stopped before its answer was complete".into()
            }
            Self::InvalidSchema(_) => "The language model's reply could not be used".into(),
            Self::NothingToSave => "No task or finding in these words".into(),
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
