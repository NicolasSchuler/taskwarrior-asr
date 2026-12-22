//! Answer a question from the compact task snapshot assembled by the QA workflow.

use chrono::{DateTime, Local};

use super::transport::ChatPrompt;
use super::{LlmClient, LlmError, TokenUsage, strip_think_blocks};

const ANSWER_TEMPERATURE: f32 = 0.2;

impl LlmClient {
    /// Answer a conversational question (`taskvoice ask`) given a compact JSON snapshot of tasks.
    pub async fn answer_question(
        &self,
        question: &str,
        context_json: &str,
        scope_label: &str,
        now: DateTime<Local>,
    ) -> Result<(String, TokenUsage), LlmError> {
        let system = format!(
            "You are a concise, precise assistant answering questions about a user's Taskwarrior todos and logged findings.\n\
             Current local date/time: {} ({}). Scope: {scope_label}.\n\
             Guidelines:\n\
             - Base every claim strictly on the JSON task data provided.\n\
             - Cite Taskwarrior IDs (e.g. `#42`) for open todos and dates (e.g. `2026-12-06`) for logged findings.\n\
             - Format clearly with short Markdown bullet points; stay crisp and scannable.\n\
             - Note `shown` vs `total` counts in the JSON: if `shown < total` and nothing matched, say that no match was found in the shown subset.",
            now.format("%Y-%m-%d %H:%M %Z"),
            now.format("%A"),
        );

        let user_msg = format!(
            "Question: {question}\n\nTaskwarrior JSON export:\n```json\n{context_json}\n```"
        );

        let (reply, usage) = self
            .complete(ChatPrompt {
                system: &system,
                user: &user_msg,
                temperature: ANSWER_TEMPERATURE,
                shape: None,
            })
            .await?;
        let visible = strip_think_blocks(&reply);
        let answer = visible.trim();
        if answer.is_empty() {
            return Err(LlmError::InvalidSchema(
                "no answer after removing reasoning blocks".into(),
            ));
        }
        Ok((answer.to_owned(), usage))
    }
}
