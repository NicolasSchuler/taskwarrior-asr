//! Capture-specific validation, repair instructions and preservation of the original note.

use crate::domain::{ItemKind, StructuredItem};

use super::prompt::{STATIC_STRUCTURING_SYSTEM_PROMPT, capture_prompt};
use super::transport::RequestStats;
use super::validation::parse_and_validate_items_opt;
use super::{LlmClient, StructureOutcome, WorkspaceSnapshot};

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
        let prompt = capture_prompt(transcript, ctx);
        let mut stats = RequestStats::default();
        let reply = self.complete_validated(
            STATIC_STRUCTURING_SYSTEM_PROMPT,
            &prompt.user,
            STRUCTURING_TEMPERATURE,
            |reply| parse_and_validate_items_opt(reply, &ctx.default_due_time, Some(&prompt.targets)),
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
            },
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
