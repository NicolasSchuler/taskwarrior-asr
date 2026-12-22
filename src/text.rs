//! Local keyword matching for queries, review hints and selecting context for a prompt.

// TODO(1d): drop once the findings filters and `done` matching use every item.
#[allow(dead_code)]
pub mod search;

use std::collections::HashSet;

use crate::taskwarrior::TwTask;

/// Rank open tasks by token overlap with `utterance`, then urgency, returning up to `limit`.
pub fn rank_relevant_tasks<'a>(
    tasks: &'a [TwTask],
    utterance: &str,
    limit: usize,
) -> Vec<&'a TwTask> {
    let query_tokens: HashSet<_> = tokenize_lower(utterance).into_iter().collect();
    let mut scored: Vec<(usize, f64, &'a TwTask)> = tasks
        .iter()
        .map(|t| {
            let task_tokens = tokenize_lower(&t.description);
            let overlap = task_tokens
                .iter()
                .filter(|token| query_tokens.contains(*token))
                .count();
            (overlap, t.urgency.unwrap_or(0.0), t)
        })
        .collect();

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| a.2.id.cmp(&b.2.id))
    });
    scored.into_iter().take(limit).map(|(_, _, t)| t).collect()
}

/// Distinct words in first-seen order, with ASCII case folded and short or common tokens skipped.
pub fn tokenize_lower(text: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "from", "have", "into", "about", "need",
        "should", "will", "been", "were", "when", "then", "also", "just", "make", "note", "todo",
    ];
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let folded = text.to_ascii_lowercase();
    for word in folded.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_') {
        if word.len() >= 3 && !STOP.contains(&word) && seen.insert(word) {
            out.push(word.to_owned());
        }
    }
    out
}

/// Strip ANSI CSI and OSC escape sequences so display width calculations are exact.
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && matches!(chars.peek(), Some('\\')) {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_preserve_order_and_distinct_hyphenated_names() {
        assert_eq!(
            tokenize_lower("The RoPE, LoRA_v2 -- RoPE for qwen-large"),
            ["rope", "lora_v2", "qwen-large"]
        );
    }
}
