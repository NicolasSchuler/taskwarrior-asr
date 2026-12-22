//! Reading a streamed chat answer: the server-sent events of a `stream: true` response, and the
//! `<think>` blocks of reasoning models removed from text that arrives in pieces.

use serde::Deserialize;

use super::TokenUsage;

/// Splits a `text/event-stream` body, fed in arbitrary pieces, into the data of its events. An
/// event's `data:` lines are joined with line breaks; comments (`:`) and other fields are
/// ignored. Bytes are kept until a line is complete, so a piece may end anywhere, even inside
/// a UTF-8 character.
#[derive(Debug, Default)]
pub(super) struct SseEvents {
    line: Vec<u8>,
    data: Option<String>,
}

impl SseEvents {
    /// The events completed by `bytes`.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut events = Vec::new();
        for &byte in bytes {
            if byte == b'\n' {
                let line = std::mem::take(&mut self.line);
                self.end_line(&line, &mut events);
            } else {
                self.line.push(byte);
            }
        }
        events
    }

    /// The last event, when the body ended without the blank line that closes it.
    pub fn finish(&mut self) -> Option<String> {
        let line = std::mem::take(&mut self.line);
        let mut events = Vec::new();
        self.end_line(&line, &mut events);
        events.extend(self.data.take());
        events.pop()
    }

    fn end_line(&mut self, line: &[u8], events: &mut Vec<String>) {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            events.extend(self.data.take());
            return;
        }
        let Some(value) = line.strip_prefix(b"data:") else {
            return;
        };
        let value = value.strip_prefix(b" ").unwrap_or(value);
        let value = String::from_utf8_lossy(value);
        match &mut self.data {
            Some(data) => {
                data.push('\n');
                data.push_str(&value);
            }
            None => self.data = Some(value.into_owned()),
        }
    }
}

/// Deserialize `null` or missing values as `T::default()`, since OpenAI-compatible gateways
/// sometimes emit `"choices": null` or `"delta": null` on trailing usage/finish events.
fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// One event of a streamed chat completion. Only the first choice is read.
#[derive(Debug, Deserialize)]
pub(super) struct StreamChunk {
    #[serde(default, deserialize_with = "null_as_default")]
    pub choices: Vec<StreamChoice>,
    #[serde(default)]
    pub usage: Option<TokenUsage>,
    /// Some servers report a failure in the stream instead of a status; never shown.
    #[serde(default)]
    pub error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub(super) struct StreamChoice {
    #[serde(default, deserialize_with = "null_as_default")]
    pub delta: StreamDelta,
    /// Set on the last piece of the answer (`stop`, `length`).
    #[serde(default)]
    pub finish_reason: Option<String>,
}

/// New text of the answer. Reasoning sent in fields of its own (`reasoning_content`) is ignored.
#[derive(Debug, Default, Deserialize)]
pub(super) struct StreamDelta {
    #[serde(default)]
    pub content: Option<String>,
}

const THINK_OPEN: &str = "<think>";
const THINK_CLOSE: &str = "</think>";

/// Removes `<think>…</think>` blocks from text that arrives in pieces, the way
/// [`super::strip_think_blocks`] does for a whole reply: text inside a block never comes out,
/// even when a tag is split between pieces, and a block left open hides the rest.
#[derive(Debug, Default)]
pub(super) struct ThinkFilter {
    /// Text not yet passed on: a possible start of the next tag.
    held: String,
    thinking: bool,
}

impl ThinkFilter {
    /// The visible text that `piece` completes.
    pub fn push(&mut self, piece: &str) -> String {
        self.held.push_str(piece);
        let mut visible = String::new();
        loop {
            let tag = if self.thinking {
                THINK_CLOSE
            } else {
                THINK_OPEN
            };
            if let Some(at) = self.held.find(tag) {
                if !self.thinking {
                    visible.push_str(&self.held[..at]);
                }
                self.held.drain(..at + tag.len());
                self.thinking = !self.thinking;
                continue;
            }
            // Keep the longest end of the text that could still become `tag`.
            let keep = (1..tag.len())
                .rev()
                .find(|&n| self.held.ends_with(&tag[..n]))
                .unwrap_or(0);
            let cut = self.held.len() - keep;
            if !self.thinking {
                visible.push_str(&self.held[..cut]);
            }
            self.held.drain(..cut);
            return visible;
        }
    }

    /// Whatever is still held once the answer is complete: text that only looked like the start
    /// of a tag, unless a block is still open.
    pub fn finish(&mut self) -> String {
        let held = std::mem::take(&mut self.held);
        if self.thinking { String::new() } else { held }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::strip_think_blocks;

    #[test]
    fn events_survive_any_split_including_inside_a_character() {
        let body = "data: {\"a\":\"é\"}\r\n\r\n: keep-alive\n\ndata: [DONE]\n\n".as_bytes();
        for cut in 0..body.len() {
            let mut events = SseEvents::default();
            let mut out = events.push(&body[..cut]);
            out.extend(events.push(&body[cut..]));
            out.extend(events.finish());
            assert_eq!(out, ["{\"a\":\"é\"}", "[DONE]"], "cut at {cut}");
        }
    }

    #[test]
    fn multi_line_data_joins_and_an_unterminated_last_event_still_counts() {
        let mut events = SseEvents::default();
        assert_eq!(
            events.push(b"event: message\ndata: one\ndata:two\n\ndata: last"),
            ["one\ntwo"]
        );
        assert_eq!(events.finish().as_deref(), Some("last"));
        assert_eq!(events.finish(), None);
    }

    /// Whatever the split, the streamed text is what `strip_think_blocks` leaves of the whole.
    #[test]
    fn thinking_split_anywhere_is_never_shown() {
        let replies = [
            "<think>plan: say #9</think>Answer **bold**\n- item",
            "Before<think>hidden</think> after <thi no tag",
            "<think>never closed, all hidden",
            "a < b and </think> stays visible <",
            "x<think>1</think>y<think>2</think>z",
        ];
        for reply in replies {
            let expected = strip_think_blocks(reply);
            for cut in 0..=reply.len() {
                if !reply.is_char_boundary(cut) {
                    continue;
                }
                for second in cut..=reply.len() {
                    if !reply.is_char_boundary(second) {
                        continue;
                    }
                    let mut filter = ThinkFilter::default();
                    let mut shown = filter.push(&reply[..cut]);
                    shown.push_str(&filter.push(&reply[cut..second]));
                    shown.push_str(&filter.push(&reply[second..]));
                    shown.push_str(&filter.finish());
                    assert_eq!(shown, expected, "{reply:?} cut at {cut}, {second}");
                    assert!(!shown.contains("hidden") && !shown.contains("plan"));
                }
            }
        }
    }

    #[test]
    fn one_piece_per_character_shows_nothing_of_the_block() {
        let reply = "<think>secret</think>Visible";
        let mut filter = ThinkFilter::default();
        let mut pieces = Vec::new();
        for ch in reply.chars() {
            pieces.push(filter.push(&ch.to_string()));
        }
        pieces.push(filter.finish());
        assert_eq!(pieces.concat(), "Visible");
        assert!(pieces.iter().all(|piece| !piece.contains('<')));
    }
}
