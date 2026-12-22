//! What `taskvoice harvest` takes from a coding agent's session transcript: the newest messages
//! of the user and the agent as plain text, without tool calls, tool output, reasoning or context
//! the agent inserted, and with the known forms of keys and passwords replaced (see
//! [`crate::text::secrets`]). Pure: the caller reads the file.
//!
//! Both agents write JSON Lines, one event per line, and Codex says its format "isn't a stable
//! interface for hooks", so the reader accepts the shapes below and skips every other line:
//!
//! - Claude Code: `{"type": "user" | "assistant", "message": {"role": …, "content": "text" |
//!   [{"type": "text", "text": …}, …]}}`. Lines marked `isMeta` (inserted by Claude Code) or
//!   `isSidechain` (a subagent's conversation) are skipped, and so are `tool_use`,
//!   `tool_result` and `thinking` blocks.
//! - Codex: `{"type": "response_item", "payload": {"type": "message", "role": …, "content":
//!   [{"type": "input_text" | "output_text", "text": …}]}}`; function calls, their output and
//!   reasoning are other payload types and are skipped.

use serde_json::Value;

use crate::text::secrets;

/// Who wrote a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Speaker {
    User,
    Agent,
}

/// One message of the conversation, as cleaned text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Turn {
    pub(crate) speaker: Speaker,
    pub(crate) text: String,
}

/// Extract the newest messages from `jsonl` directly from the end of the file, stopping once
/// `budget` characters are filled so older lines in a multi-megabyte transcript are neither
/// parsed nor scanned for secrets.
pub(crate) fn conversation_tail_from_jsonl(jsonl: &str, budget: usize) -> String {
    if budget == 0 {
        return String::new();
    }
    let mut kept: Vec<String> = Vec::new();
    let mut used = 0;
    for line in jsonl.lines().rev() {
        let Some(turn) = turn(line) else {
            continue;
        };
        let label = match turn.speaker {
            Speaker::User => "User: ",
            Speaker::Agent => "Agent: ",
        };
        let paragraph = format!("{label}{}", turn.text);
        let separator = if kept.is_empty() { 0 } else { 2 };
        let length = paragraph.chars().count();
        if used + separator + length <= budget {
            used += separator + length;
            kept.push(paragraph);
            continue;
        }
        if kept.is_empty() {
            let skip = length - budget;
            kept.push(paragraph.chars().skip(skip).collect());
        }
        break;
    }
    kept.reverse();
    kept.join("\n\n")
}

/// The messages in `jsonl`, oldest first. Lines that are not a message of the user or the agent,
/// or hold nothing but tool traffic or inserted context, are skipped.
#[cfg(test)]
pub(crate) fn turns(jsonl: &str) -> Vec<Turn> {
    jsonl.lines().filter_map(turn).collect()
}

/// The newest `turns` as `User: …` and `Agent: …` paragraphs, oldest first, in at most `budget`
/// characters. A newest message longer than the budget keeps its end.
#[cfg(test)]
pub(crate) fn conversation_tail(turns: &[Turn], budget: usize) -> String {
    let mut kept: Vec<String> = Vec::new();
    let mut used = 0;
    for turn in turns.iter().rev() {
        let label = match turn.speaker {
            Speaker::User => "User: ",
            Speaker::Agent => "Agent: ",
        };
        let paragraph = format!("{label}{}", turn.text);
        let separator = if kept.is_empty() { 0 } else { 2 };
        let length = paragraph.chars().count();
        if used + separator + length <= budget {
            used += separator + length;
            kept.push(paragraph);
            continue;
        }
        if kept.is_empty() {
            let skip = length - budget;
            kept.push(paragraph.chars().skip(skip).collect());
        }
        break;
    }
    kept.reverse();
    kept.join("\n\n")
}

/// The message on one transcript line, if it is one worth keeping.
fn turn(line: &str) -> Option<Turn> {
    let event: Value = serde_json::from_str(line).ok()?;
    let flagged = |key: &str| event.get(key).and_then(Value::as_bool) == Some(true);
    if flagged("isMeta") || flagged("isSidechain") {
        return None;
    }
    let message = event.get("message").or_else(|| {
        event
            .get("payload")
            .filter(|payload| payload.get("type").and_then(Value::as_str) == Some("message"))
    })?;
    let speaker = match message.get("role").and_then(Value::as_str)? {
        "user" => Speaker::User,
        "assistant" => Speaker::Agent,
        _ => return None,
    };
    let raw_text = match message.get("content")? {
        Value::String(text) => strip_tagged_blocks(text).trim().to_string(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| {
                matches!(
                    block.get("type").and_then(Value::as_str),
                    Some("text" | "input_text" | "output_text")
                )
            })
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .map(|text| strip_tagged_blocks(text).trim().to_string())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    let text = secrets::redact(&raw_text);
    (!text.is_empty()).then_some(Turn { speaker, text })
}

/// Known wrapper tags injected by Claude Code and Codex transcripts. Limiting removal to these
/// tags keeps ordinary HTML/JSX/XML discussed in coding sessions (`<div>`, `<details>`, etc.)
/// intact while also stripping Codex's uppercase/spaced wrapper blocks in linear time.
const AGENT_WRAPPER_TAGS: &[&str] = &[
    "system-reminder",
    "local-command-caveat",
    "local-command-stdout",
    "command-name",
    "command-message",
    "command-args",
    "user-prompt-submit-hook",
    "environment_context",
    "user_instructions",
    "turn_aborted",
    "INSTRUCTIONS",
    "permissions instructions",
    "collaboration_mode",
    "AGENTS.md",
];

/// `text` without the known wrapper blocks an agent inserts (a block left open is kept).
fn strip_tagged_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        let after = &rest[open + 1..];
        let matched = AGENT_WRAPPER_TAGS
            .iter()
            .find(|&&tag| after.starts_with(tag) && after[tag.len()..].starts_with('>'));
        let block_end = matched.and_then(|&tag| {
            let body_start = tag.len() + 1;
            let close_tag = format!("</{tag}>");
            after[body_start..]
                .find(&close_tag)
                .map(|pos| body_start + pos + close_tag.len())
        });
        match block_end {
            Some(end) => {
                out.push_str(&rest[..open]);
                rest = &after[end..];
            }
            None => {
                out.push_str(&rest[..=open]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(value: serde_json::Value) -> String {
        value.to_string()
    }

    #[test]
    fn claude_code_lines_keep_only_what_the_user_and_the_agent_wrote() {
        let jsonl = [
            line(serde_json::json!({"type": "summary", "summary": "old session"})),
            line(serde_json::json!({"type": "user", "message": {"role": "user", "content": "Why does the tokenizer test fail?<system-reminder>Today is Monday.</system-reminder>"}})),
            line(serde_json::json!({"type": "assistant", "message": {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "private reasoning"},
                {"type": "text", "text": "Let me run it."},
                {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "cargo test"}}
            ]}})),
            line(serde_json::json!({"type": "user", "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "TOOL OUTPUT: 3 failed"}
            ]}})),
            line(serde_json::json!({"type": "user", "isMeta": true, "message": {"role": "user", "content": "Caveat: inserted by the agent"}})),
            line(serde_json::json!({"type": "user", "message": {"role": "user", "content": "<command-name>/clear</command-name>"}})),
            line(serde_json::json!({"type": "assistant", "isSidechain": true, "message": {"role": "assistant", "content": [{"type": "text", "text": "SUBAGENT"}]}})),
            line(serde_json::json!({"type": "assistant", "message": {"role": "assistant", "content": [
                {"type": "text", "text": "The BPE merges changed; pinning v1 fixed it."}
            ]}})),
            "not json".to_string(),
        ]
        .join("\n");
        assert_eq!(
            turns(&jsonl),
            [
                Turn {
                    speaker: Speaker::User,
                    text: "Why does the tokenizer test fail?".into()
                },
                Turn {
                    speaker: Speaker::Agent,
                    text: "Let me run it.".into()
                },
                Turn {
                    speaker: Speaker::Agent,
                    text: "The BPE merges changed; pinning v1 fixed it.".into()
                },
            ]
        );
    }

    #[test]
    fn codex_lines_keep_messages_and_skip_calls_output_and_reasoning() {
        let jsonl = [
            line(serde_json::json!({"type": "session_meta", "payload": {"id": "s", "cwd": "/w"}})),
            line(serde_json::json!({"type": "response_item", "payload": {"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "<environment_context>cwd /w</environment_context>"}
            ]}})),
            line(serde_json::json!({"type": "response_item", "payload": {"type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "Rerun the ablation with lr=1e-3"}
            ]}})),
            line(serde_json::json!({"type": "response_item", "payload": {"type": "reasoning", "summary": [{"type": "summary_text", "text": "REASONING"}]}})),
            line(serde_json::json!({"type": "response_item", "payload": {"type": "function_call", "name": "shell", "arguments": "{\"command\":[\"ls\"]}"}})),
            line(serde_json::json!({"type": "response_item", "payload": {"type": "function_call_output", "output": "FUNCTION OUTPUT"}})),
            line(serde_json::json!({"type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [
                {"type": "output_text", "text": "Diverged after 300 steps."}
            ]}})),
            line(serde_json::json!({"type": "response_item", "payload": {"type": "message", "role": "developer", "content": [
                {"type": "input_text", "text": "DEVELOPER"}
            ]}})),
        ]
        .join("\n");
        let text = conversation_tail(&turns(&jsonl), 10_000);
        assert_eq!(
            text,
            "User: Rerun the ablation with lr=1e-3\n\nAgent: Diverged after 300 steps."
        );
    }

    #[test]
    fn values_that_look_like_keys_are_replaced_and_ordinary_words_kept() {
        // Key-like fixtures are assembled with `concat!` so that secret scanners run on this
        // public repository don't take them for real keys.
        let text = secrets::redact(&strip_tagged_blocks(concat!(
            "Use OPENAI_API_KEY=sk",
            "-proj-abcdefghijklmnopqrstuvwx1234 and \"api_key\": \"hunter2hunter2\" then\n",
            "password: correct-horse with token ghp",
            "_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 and\n",
            "Bearer eyJhbGciOiJIUzI1NiJ9.",
            "eyJzdWIiOiIxMjM0NTY3ODkwIn0.",
            "dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U\n",
            "-----BEGIN OPENSSH PRIVATE",
            " KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\n-----END OPENSSH PRIVATE KEY-----\n",
            "a2V5LXdpdGgtbWFueS1jaGFy",
            "YWN0ZXJzLTEyMzQ1Njc4OTA and commit 3f2c1a9 of 0123456789abcdef0123456789abcdef01234567, ",
            "task 9b1deb4d-3b7d-4bad-9bdd-2b0d7b3dcb6d, https://example.com/a/very/long/path/that/is/not/a/key123456",
        )));
        for secret in [
            "sk-proj",
            "hunter2",
            "correct-horse",
            "ghp_",
            "eyJhbGci",
            "b3BlbnNz",
            "a2V5LXdp",
        ] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        for kept in [
            "OPENAI_API_KEY=[redacted]",
            "Use",
            "3f2c1a9",
            "0123456789abcdef0123456789abcdef01234567",
            "9b1deb4d-3b7d-4bad-9bdd-2b0d7b3dcb6d",
            "https://example.com/a/very/long/path/that/is/not/a/key123456",
        ] {
            assert!(text.contains(kept), "{kept} missing from {text}");
        }
    }

    #[test]
    fn the_tail_keeps_the_newest_messages_within_the_budget() {
        let turns: Vec<Turn> = (1..=5)
            .map(|n| Turn {
                speaker: if n % 2 == 1 {
                    Speaker::User
                } else {
                    Speaker::Agent
                },
                text: format!("message {n}"),
            })
            .collect();
        // "User: message 5" is 15 characters, "Agent: message 4" 16, with 2 between.
        assert_eq!(
            conversation_tail(&turns, 33),
            "Agent: message 4\n\nUser: message 5"
        );
        assert_eq!(conversation_tail(&turns, 32), "User: message 5");
        // A newest message longer than the budget keeps its end.
        assert_eq!(conversation_tail(&turns, 9), "message 5");
        assert_eq!(conversation_tail(&[], 100), "");
    }
}
