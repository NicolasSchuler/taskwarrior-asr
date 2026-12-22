//! What `taskvoice harvest` takes from a coding agent's session transcript: the newest messages
//! of the user and the agent as plain text, without tool calls, tool output, reasoning, context
//! the agent inserted, or anything that looks like a key. Pure: the caller reads the file.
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

/// What replaces a value that looks like a key.
const REDACTED: &str = "[redacted]";

/// The messages in `jsonl`, oldest first. Lines that are not a message of the user or the agent,
/// or hold nothing but tool traffic or inserted context, are skipped.
pub(crate) fn turns(jsonl: &str) -> Vec<Turn> {
    jsonl.lines().filter_map(turn).collect()
}

/// The newest `turns` as `User: …` and `Agent: …` paragraphs, oldest first, in at most `budget`
/// characters. A newest message longer than the budget keeps its end.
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
    let text = match message.get("content")? {
        Value::String(text) => clean(text),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| {
                matches!(
                    block.get("type").and_then(Value::as_str),
                    Some("text" | "input_text" | "output_text")
                )
            })
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .map(clean)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    (!text.is_empty()).then_some(Turn { speaker, text })
}

/// `text` without the blocks an agent inserts (`<system-reminder>…</system-reminder>`,
/// `<environment_context>…`, a slash command's `<command-name>…`), without private keys, and
/// with every value that looks like a key replaced.
fn clean(text: &str) -> String {
    let text = strip_tagged_blocks(text);
    let text = strip_private_keys(&text);
    redact_keys(text.trim())
}

/// `text` without each `<name>…</name>` block whose tag name is lowercase letters, digits, `-`
/// and `_` (what agents insert; a block left open is kept).
fn strip_tagged_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        let after = &rest[open + 1..];
        let name_len = after
            .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_'))
            .unwrap_or(after.len());
        let close_tag = format!("</{}>", &after[..name_len]);
        let block_end = (name_len > 0 && after[name_len..].starts_with('>'))
            .then(|| after.find(&close_tag))
            .flatten();
        match block_end {
            Some(end) => {
                out.push_str(&rest[..open]);
                rest = &after[end + close_tag.len()..];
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

/// `text` with each PEM private key block (`-----BEGIN … PRIVATE KEY-----` to its `END` line)
/// replaced; one without an end is cut off there.
fn strip_private_keys(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(begin) = rest.find("-----BEGIN") {
        let header_end = rest[begin..].find('\n').map_or(rest.len(), |n| begin + n);
        if !rest[begin..header_end].contains("PRIVATE KEY") {
            out.push_str(&rest[..header_end]);
            rest = &rest[header_end..];
            continue;
        }
        out.push_str(&rest[..begin]);
        out.push_str(REDACTED);
        rest = match rest[header_end..].find("-----END") {
            Some(end) => {
                let end = header_end + end;
                let line_end = rest[end..].find('\n').map_or(rest.len(), |n| end + n);
                &rest[line_end..]
            }
            None => "",
        };
    }
    out.push_str(rest);
    out
}

/// `text` with every word that looks like a key, and the value after a name such as
/// `api_key=` or `password:`, replaced by [`REDACTED`]. Line breaks are kept.
fn redact_keys(text: &str) -> String {
    text.lines()
        .map(|line| {
            let mut secret_follows = false;
            line.split(' ')
                .map(|word| {
                    let redacted = if secret_follows && !word.is_empty() {
                        Some(REDACTED.to_string())
                    } else {
                        redact_word(word)
                    };
                    if !word.is_empty() {
                        secret_follows = word.eq_ignore_ascii_case("bearer")
                            || (word.ends_with([':', '=']) && names_a_secret(word));
                    }
                    redacted.unwrap_or_else(|| word.to_string())
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `word` with the key it is or holds replaced, or `None` to keep it.
fn redact_word(word: &str) -> Option<String> {
    // `NAME=value` and `"name": "value"` within one word.
    if let Some((name, value)) = word.split_once(['=', ':'])
        && !value.is_empty()
        && names_a_secret(name)
        && !value.starts_with("//")
    {
        let separator = &word[name.len()..=name.len()];
        return Some(format!("{name}{separator}{REDACTED}"));
    }
    let core = word.trim_matches(|c: char| !(c.is_ascii_alphanumeric() || "-_+/=".contains(c)));
    looks_like_key(core).then(|| word.replace(core, REDACTED))
}

/// Whether `name` (a variable, setting or JSON key) names a secret.
fn names_a_secret(name: &str) -> bool {
    let name = name
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .to_ascii_lowercase();
    ["key", "token", "secret", "password", "passwd", "credential"]
        .iter()
        .any(|part| name.ends_with(part))
        || name == "authorization"
}

/// Whether `word` looks like a key: a known key prefix, or a long run of letters and digits as
/// keys are. Git commit hashes and UUIDs are kept: they name commits and tasks.
fn looks_like_key(word: &str) -> bool {
    const PREFIXES: [&str; 16] = [
        "sk-",
        "sk_",
        "pk_live_",
        "rk_live_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "AKIA",
        "AIza",
        "hf_",
    ];
    let length = word.chars().count();
    if length >= 16 && PREFIXES.iter().any(|prefix| word.starts_with(prefix)) {
        return true;
    }
    // A JSON Web Token: three base64 parts, the first an encoded `{"`.
    if word.starts_with("eyJ") && word.matches('.').count() == 2 && length >= 32 {
        return true;
    }
    let hex = word.chars().all(|c| c.is_ascii_hexdigit());
    let is_hash = hex && (length == 40 || length == 7 || length == 12);
    let is_uuid = length == 36
        && word.chars().enumerate().all(|(i, c)| {
            matches!(i, 8 | 13 | 18 | 23) == (c == '-') && (c == '-' || c.is_ascii_hexdigit())
        });
    if is_hash || is_uuid || length < 32 {
        return false;
    }
    word.chars().any(|c| c.is_ascii_digit())
        && word.chars().any(|c| c.is_ascii_alphabetic())
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_+/=".contains(c))
        && !word.contains("//")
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
        let text = clean(
            "Use OPENAI_API_KEY=sk-proj-abcdefghijklmnopqrstuvwx1234 and \"api_key\": \"hunter2hunter2\" then\n\
             password: correct-horse with token ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 and\n\
             Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U\n\
             -----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\n-----END OPENSSH PRIVATE KEY-----\n\
             a2V5LXdpdGgtbWFueS1jaGFyYWN0ZXJzLTEyMzQ1Njc4OTA and commit 3f2c1a9 of 0123456789abcdef0123456789abcdef01234567, \
             task 9b1deb4d-3b7d-4bad-9bdd-2b0d7b3dcb6d, https://example.com/a/very/long/path/that/is/not/a/key123456",
        );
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
