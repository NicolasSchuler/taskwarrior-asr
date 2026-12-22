//! The references in an answer, checked against what was sent with the question.
//!
//! Every task and finding sent to the model carries a `ref`: `#ID` for an open task, the first
//! eight characters of its UUID otherwise. The model is asked to cite them in square brackets.
//! [`check`] finds the references in an answer, keeps those that name something that was sent
//! as its sources and marks the others `(unverified)` in the text, so an invented reference is
//! never presented as evidence.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use serde::Serialize;

/// What the answer's marker says after a reference that names nothing sent.
pub(crate) const UNVERIFIED: &str = " (unverified)";

/// One task or finding sent with the question, as an answer can cite it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct QaSource {
    /// How the answer refers to it: `#12` or a UUID prefix such as `1a2b3c4d`.
    #[serde(rename = "ref")]
    pub reference: String,
    pub uuid: String,
    /// `todo` (open), `completed` or `finding`.
    pub kind: &'static str,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
    /// When it was completed or logged (findings and completed tasks), else when it was added.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub annotations: Vec<String>,
}

/// Everything sent with one question, by reference.
#[derive(Debug, Clone, Default)]
pub(crate) struct SentSources {
    by_ref: BTreeMap<String, QaSource>,
    /// `#N` and eight-character hexadecimal words that occur in the sent text itself, so an
    /// answer quoting "Fix issue #123" is not taken to cite task 123.
    quoted: BTreeSet<String>,
}

impl SentSources {
    pub(crate) fn add(&mut self, source: QaSource) {
        let mut text = source.description.clone();
        for note in &source.annotations {
            text.push('\n');
            text.push_str(note);
        }
        for found in find_references(&text) {
            self.quoted.insert(found.key);
        }
        // An open task can be cited by its ID or its UUID prefix.
        let prefix = crate::taskwarrior::short_id(&source.uuid).to_ascii_lowercase();
        if source.reference != prefix {
            self.by_ref.insert(prefix, source.clone());
        }
        self.by_ref.insert(source.reference.clone(), source);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.by_ref.len()
    }
}

/// The outcome of checking an answer's references.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Checked {
    /// The answer, with `(unverified)` after each reference that names nothing sent.
    pub text: String,
    /// The sources cited, in the order first cited, each once.
    pub sources: Vec<QaSource>,
    /// The references that named nothing sent, as written, each once.
    pub unverified: Vec<String>,
}

/// Check the references in `answer` against `sent`.
pub(crate) fn check(answer: &str, sent: &SentSources) -> Checked {
    let mut checked = Checked::default();
    let mut text = String::with_capacity(answer.len());
    let mut copied = 0;
    for found in find_references(answer) {
        if let Some(source) = sent.by_ref.get(&found.key) {
            if !checked
                .sources
                .iter()
                .any(|known| known.uuid == source.uuid)
            {
                checked.sources.push(source.clone());
            }
            continue;
        }
        if !found.explicit && sent.quoted.contains(&found.key) {
            continue;
        }
        let written = &answer[found.range.clone()];
        if !checked.unverified.iter().any(|known| known == written) {
            checked.unverified.push(written.to_string());
        }
        text.push_str(&answer[copied..found.mark_at]);
        text.push_str(UNVERIFIED);
        copied = found.mark_at;
    }
    text.push_str(&answer[copied..]);
    checked.text = text;
    checked
}

/// `line` with `(unverified)` after each reference that names nothing sent, for showing a line
/// of an answer while it arrives.
pub(crate) fn mark_line(line: &str, sent: &SentSources) -> String {
    check(line, sent).text
}

/// A reference found in a text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    /// Where it is written.
    range: Range<usize>,
    /// Where a marker goes: after it, or after the backtick that closes it.
    mark_at: usize,
    /// `#12`, or eight lowercase hexadecimal characters.
    key: String,
    /// Written in square brackets or backticks, as the model is asked to cite.
    explicit: bool,
}

/// `#` and digits, or eight hexadecimal characters (the start of a UUID; the rest of a full UUID
/// may follow), standing alone. Eight hexadecimal characters that are all letters or all digits
/// count only in brackets or backticks, so words like `deadbeef` and dates like `20261206` are
/// left alone.
fn find_references(text: &str) -> Vec<Found> {
    let bytes = text.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let starts_word = i == 0 || !is_word(bytes[i - 1]);
        if !starts_word {
            i += 1;
            continue;
        }
        let (end, key) = if bytes[i] == b'#' && (i == 0 || bytes[i - 1] != b'&') {
            let digits = bytes[i + 1..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .count();
            if digits == 0 {
                i += 1;
                continue;
            }
            (i + 1 + digits, text[i..i + 1 + digits].to_string())
        } else if bytes[i].is_ascii_hexdigit() {
            let run = bytes[i..]
                .iter()
                .take_while(|b| b.is_ascii_hexdigit())
                .count();
            if run != 8 {
                i += run.max(1);
                continue;
            }
            (i + 8, text[i..i + 8].to_ascii_lowercase())
        } else {
            i += 1;
            continue;
        };
        let after = bytes.get(end).copied();
        let full_uuid = !key.starts_with('#')
            && after == Some(b'-')
            && bytes.get(end + 1).is_some_and(u8::is_ascii_hexdigit);
        if after.is_some_and(is_word) || (after == Some(b'-') && !full_uuid) {
            i = end;
            continue;
        }
        let token_end = if full_uuid {
            end + bytes[end..]
                .iter()
                .take_while(|b| b.is_ascii_hexdigit() || **b == b'-')
                .count()
        } else {
            end
        };
        let backticked = i > 0 && bytes[i - 1] == b'`' && bytes.get(token_end) == Some(&b'`');
        let explicit = backticked || in_brackets(&text[..i]);
        let mixed =
            key.bytes().any(|b| b.is_ascii_digit()) && key.bytes().any(|b| b.is_ascii_alphabetic());
        if key.starts_with('#') || mixed || explicit {
            out.push(Found {
                range: i..token_end,
                mark_at: if backticked { token_end + 1 } else { token_end },
                key,
                explicit,
            });
        }
        i = token_end;
    }
    out
}

/// Whether the text before a word leaves a `[` open on its line.
fn in_brackets(before: &str) -> bool {
    let line = before.rsplit('\n').next().unwrap_or(before);
    match (line.rfind('['), line.rfind(']')) {
        (Some(open), Some(close)) => open > close,
        (Some(_), None) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(reference: &str, uuid: &str, description: &str) -> QaSource {
        QaSource {
            reference: reference.into(),
            uuid: uuid.into(),
            kind: if reference.starts_with('#') {
                "todo"
            } else {
                "finding"
            },
            description: description.into(),
            project: None,
            due: None,
            date: None,
            annotations: vec!["see PR #123".into()],
        }
    }

    fn sent() -> SentSources {
        let mut sent = SentSources::default();
        sent.add(source(
            "#3",
            "0aa11bb2-0000-4000-8000-000000000003",
            "Send the draft",
        ));
        sent.add(source(
            "1a2b3c4d",
            "1a2b3c4d-1111-4111-8111-000000000001",
            "Kept v1 tokenizer because of BPE merges",
        ));
        sent
    }

    #[test]
    fn sent_references_become_sources_in_the_order_cited() {
        let checked = check(
            "- Kept v1 [1a2b3c4d].\n- Draft is due [#3, 1A2B3C4D] and `#3`.",
            &sent(),
        );
        assert!(checked.unverified.is_empty());
        let refs: Vec<&str> = checked
            .sources
            .iter()
            .map(|s| s.reference.as_str())
            .collect();
        assert_eq!(refs, ["1a2b3c4d", "#3"]);
        assert!(!checked.text.contains(UNVERIFIED));
        // An open task cited by its UUID prefix, or a full UUID, is the same source.
        let checked = check(
            "See 0aa11bb2 and 1a2b3c4d-1111-4111-8111-000000000001.",
            &sent(),
        );
        assert_eq!(checked.sources.len(), 2);
        assert_eq!(sent().len(), 3);
    }

    #[test]
    fn invented_references_are_marked_and_listed_once() {
        let checked = check(
            "- Done [#99]; also `#99` and [deadbeef] and 9f9f9f9f.",
            &sent(),
        );
        assert_eq!(checked.unverified, ["#99", "deadbeef", "9f9f9f9f"]);
        assert_eq!(
            checked.text,
            "- Done [#99 (unverified)]; also `#99` (unverified) and [deadbeef (unverified)] and 9f9f9f9f (unverified)."
        );
        assert!(checked.sources.is_empty());
    }

    /// Words that only look like references are left alone: quoted from the data, part of a
    /// longer word, HTML entities, or eight hexadecimal letters or digits outside brackets.
    #[test]
    fn quotes_words_and_numbers_are_not_references() {
        let text =
            "PR #123 is open; C#7 and &#39; and #x; abcdefab, 20261206, deadbeef0, a1b2c3d4e";
        let checked = check(text, &sent());
        assert_eq!(checked.text, text);
        assert!(checked.unverified.is_empty() && checked.sources.is_empty());
        // In brackets, a quoted number is still checked: it was cited, not quoted.
        assert_eq!(check("[#123]", &sent()).unverified, ["#123"]);
    }

    #[test]
    fn a_line_is_marked_on_its_own() {
        assert_eq!(
            mark_line("- Ship it [#4]", &sent()),
            "- Ship it [#4 (unverified)]"
        );
    }
}
