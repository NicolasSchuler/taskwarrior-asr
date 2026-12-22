//! What to change when the model could not structure a capture and Review offers the words as
//! one task: the settings that usually fix it, named under the warning (never a key or a value
//! the server sent).

use crate::config::{LlmConfig, ResponseFormat};
use crate::llm::LlmError;

/// The line under the fallback warning that names what to change, or `None` when the warning
/// alone says it.
pub(super) fn fallback_fix(error: &LlmError, llm: &LlmConfig) -> Option<String> {
    let mut settings = Vec::new();
    match error {
        LlmError::InvalidSchema(_) => {
            if llm.response_format != ResponseFormat::JsonSchema {
                settings.push("llm.response_format = \"json_schema\"");
            }
            if !llm.disable_thinking {
                settings.push("llm.disable_thinking = true");
            }
            Some(if settings.is_empty() {
                "JSON mode and thinking off are already set: try another llm.model; \
                 taskvoice doctor checks its replies"
                    .to_string()
            } else {
                format!(
                    "To get usable replies, set {} (taskvoice config edit)",
                    settings.join(" and ")
                )
            })
        }
        LlmError::Timeout { timeout_secs, .. } => Some(if llm.disable_thinking {
            format!("Raise llm.timeout_secs (now {timeout_secs}) or try a faster llm.model")
        } else {
            format!(
                "A reasoning model answers sooner with llm.disable_thinking = true; or raise \
                 llm.timeout_secs (now {timeout_secs})"
            )
        }),
        LlmError::Unauthorized { .. }
        | LlmError::NotFound { .. }
        | LlmError::ConnectionFailed { .. }
        | LlmError::HttpStatus { .. }
        | LlmError::Interrupted { .. } => {
            Some("taskvoice doctor checks the LLM server and says what to change".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unusable_reply_names_the_settings_not_yet_set() {
        let unusable = LlmError::InvalidSchema("no JSON found".into());
        let mut llm = LlmConfig::default();
        let fix = fallback_fix(&unusable, &llm).unwrap();
        assert!(
            fix.contains("llm.response_format = \"json_schema\""),
            "{fix}"
        );
        assert!(fix.contains("llm.disable_thinking = true"), "{fix}");

        llm.response_format = ResponseFormat::JsonSchema;
        let fix = fallback_fix(&unusable, &llm).unwrap();
        assert!(!fix.contains("response_format"), "{fix}");
        assert!(fix.contains("llm.disable_thinking = true"), "{fix}");

        llm.disable_thinking = true;
        let fix = fallback_fix(&unusable, &llm).unwrap();
        assert!(fix.contains("try another llm.model"), "{fix}");
    }

    #[test]
    fn a_timeout_suggests_thinking_off_then_more_time() {
        let late = LlmError::Timeout {
            url: "http://127.0.0.1:9/v1/chat/completions".into(),
            timeout_secs: 30,
        };
        let mut llm = LlmConfig::default();
        let fix = fallback_fix(&late, &llm).unwrap();
        assert!(fix.contains("llm.disable_thinking = true"), "{fix}");
        assert!(fix.contains("(now 30)"), "{fix}");
        assert!(!fix.contains("127.0.0.1"), "{fix}");
        llm.disable_thinking = true;
        assert!(
            fallback_fix(&late, &llm)
                .unwrap()
                .starts_with("Raise llm.timeout_secs")
        );
    }
}
