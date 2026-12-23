//! Chat completions for captures, meetings and questions.
//!
//! The request code owns the provider protocol and a single repair attempt. Capture and
//! meeting workflows decide what to preserve on failure. Prompts and validation share
//! the exact same target selection. Nothing here runs Taskwarrior or writes files.

mod capture;
mod meeting;
mod prompt;
mod question;
mod schema;
mod stream;
mod transport;
mod validation;

#[cfg(test)]
mod tests;

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::domain::{LeftOut, StructuredItem, TwTask};
use crate::http::{ConnectFailure, attempts_note};

pub(crate) use meeting::NO_SUMMARY_YET;

#[cfg(test)]
pub use meeting::split_transcript_segments;
#[cfg(test)]
pub(crate) use question::ANSWER_SYSTEM_PROMPT as ANSWER_SYSTEM_PROMPT_FOR_TESTS;
pub use question::AnswerPrompt;
pub use transport::{LlmClient, StructuredOutput};
pub use validation::{Validated, extract_json_object, strip_think_blocks};
#[cfg(test)]
pub use validation::{
    parse_and_validate_items, parse_and_validate_items_in_snapshot,
    parse_and_validate_meeting_analysis, parse_and_validate_meeting_analysis_in_snapshot,
};
// Preserve the original public imports for clients of the library.

/// Why a chat-completion request failed or its reply was unusable.
#[derive(Debug, Clone, Error)]
pub enum LlmError {
    /// The server answered HTTP 401 or 403. `hint` says where the API key was expected to come
    /// from, without revealing it.
    #[error("the language model server refused the API key (HTTP 401/403): {hint}")]
    Unauthorized { hint: String },

    /// The server answered HTTP 404 for the chat-completions URL.
    #[error(
        "the language model server has no such address or model (HTTP 404): `{url}` (model `{model}`)"
    )]
    NotFound { url: String, model: String },

    /// The overall deadline (`llm.timeout_secs`, at least 5 s, covering all attempts) ran out
    /// while sending or reading the response. Not retried.
    #[error("the language model at `{url}` did not answer within {timeout_secs}s")]
    Timeout { url: String, timeout_secs: u64 },

    /// The request could not be delivered (connection refused, DNS, TLS, connect timeout, broken
    /// send), or the HTTP client could not be built. `attempts` counts the sends made.
    #[error("could not connect to the language model server at `{url}`{}: {details}", attempts_note(*attempts))]
    ConnectionFailed {
        url: String,
        failure: ConnectFailure,
        details: String,
        attempts: u32,
    },

    /// Any other non-success status. `body` is a fixed diagnostic, never provider text.
    #[error("the language model server at `{url}` answered HTTP {status}{}: {body}", attempts_note(*attempts))]
    HttpStatus {
        status: u16,
        url: String,
        body: String,
        attempts: u32,
    },

    /// A streamed answer stopped before its end: the connection broke, or the server reported an
    /// error in the stream. What arrived before was already shown.
    #[error("the language model server at `{url}` stopped before the answer was complete")]
    Interrupted { url: String },

    /// The reply was unusable: unreadable body, malformed envelope, empty content, no JSON
    /// found, or JSON that fails validation. The message names the field but never quotes
    /// model-written strings.
    #[error("the language model's reply was not usable: {0}")]
    InvalidSchema(String),

    /// The reply was usable, and it holds nothing to save: the words name no task, finding or
    /// change to an open task.
    #[error("No task or finding in these words")]
    NothingToSave,
}

/// Token counts the server reported, summed over every request one operation made (repair and
/// map-reduce requests included). `None` when the server did not report them. Part of the
/// `ask --json` output and copied into perf records.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct WorkspaceSnapshot {
    pub now: DateTime<Local>,
    pub active_project: Option<String>,
    pub default_tags: Vec<String>,
    pub finding_tag: String,
    pub default_due_time: String,
    pub vocabulary: Vec<String>,
    pub existing_projects: Vec<String>,
    pub existing_tags: Vec<String>,
    pub open_tasks: Vec<TwTask>,
    pub custom_instructions: Option<String>,
    /// The language descriptions should be written in (`language` in `.taskvoice.toml`), sent as
    /// `workspace.language`; `None` keeps them in the language of the input.
    pub language: Option<String>,
}

impl Default for WorkspaceSnapshot {
    fn default() -> Self {
        Self {
            now: Local::now(),
            active_project: None,
            default_tags: Vec::new(),
            finding_tag: "finding".to_string(),
            default_due_time: "23:59:59".to_string(),
            vocabulary: Vec::new(),
            existing_projects: Vec::new(),
            existing_tags: Vec::new(),
            open_tasks: Vec::new(),
            custom_instructions: None,
            language: None,
        }
    }
}

/// A moment the user marked during a live meeting. Stored in the `bookmarks` array of a meeting's
/// `session.json`; `note` is optional, so bookmarks without one still load.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct MeetingBookmark {
    /// Seconds of recorded audio (pauses excluded) before the mark.
    pub offset_secs: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// One discussion topic of a [`MeetingAnalysis`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MeetingTopic {
    pub topic: String,
    #[serde(default)]
    pub bullets: Vec<String>,
}

/// A validated meeting summary, or the summary-less fallback when the LLM failed. Stored as
/// `analysis` in a meeting's `session.json`; every list is `#[serde(default)]` so a record
/// missing one still loads, and fields added later must be too.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MeetingAnalysis {
    pub title: String,
    pub summary: String,
    #[serde(default)]
    pub key_decisions: Vec<String>,
    #[serde(default)]
    pub discussion_topics: Vec<MeetingTopic>,
    #[serde(default)]
    pub open_questions: Vec<String>,
    #[serde(default)]
    pub items: Vec<StructuredItem>,
    /// Proposals that cannot be saved, shown in Review with the reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<LeftOut>,
    /// Seconds into the recording at which each of `key_decisions` was made, in the same order;
    /// `None` where the transcript and bookmarks show no such time. Empty when no decision has one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decision_times: Vec<Option<u32>>,
    /// Attendees the model recognised behind speaker labels of the transcript, kept only where
    /// the meeting supports them (see [`SpeakerName`]). Empty without speaker labels.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speakers: Vec<SpeakerName>,
}

/// An attendee behind a speaker label: `label` (`Speaker 1`) in the part of the transcript that
/// starts `at_secs` into the recording. Labels are numbered within each part, so the same
/// person can have another label in the next part.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SpeakerName {
    pub at_secs: u32,
    pub label: String,
    pub name: String,
}

/// A recording time as the transcript and the model write it, `mm:ss` or `h:mm:ss`, in seconds.
/// Minutes and seconds are below 60, except a leading minute count (`125:00`).
pub fn parse_recording_time(text: &str) -> Option<u32> {
    let parts: Vec<&str> = text.trim().split(':').collect();
    if !(2..=3).contains(&parts.len())
        || parts
            .iter()
            .any(|p| p.is_empty() || p.len() > 3 || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let numbers: Vec<u32> = parts
        .iter()
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    let (h, m, s) = match numbers[..] {
        [m, s] => (0, m, s),
        [h, m, s] if m < 60 => (h, m, s),
        _ => return None,
    };
    (s < 60).then(|| h * 3600 + m * 60 + s)
}

impl MeetingAnalysis {
    /// Seconds into the recording at which decision `index` was made, when known.
    pub fn decision_time(&self, index: usize) -> Option<u32> {
        self.decision_times.get(index).copied().flatten()
    }
}

#[derive(Debug, Clone, Default)]
pub struct MeetingAnalysisContext {
    pub title_hint: Option<String>,
    /// The user's name (`meeting.my_name`), so that their own tasks get no owner prefix.
    pub my_name: Option<String>,
    pub attendees: Vec<String>,
    pub bookmarks: Vec<MeetingBookmark>,
    pub duration_secs: Option<f64>,
}

#[derive(Debug, Clone)]
pub enum MeetingAnalysisOutcome {
    Analyzed {
        analysis: MeetingAnalysis,
        repaired: bool,
        #[cfg_attr(not(test), expect(dead_code, reason = "read only by tests"))]
        map_reduced: bool,
        usage: TokenUsage,
    },
    Fallback {
        analysis: MeetingAnalysis,
        warning: String,
        usage: TokenUsage,
        /// Why the model produced no summary.
        error: LlmError,
    },
}

impl MeetingAnalysisOutcome {}

#[derive(Debug, Clone)]
pub enum StructureOutcome {
    /// At least one item can be saved.
    Structured {
        items: Vec<StructuredItem>,
        /// What else the model proposed, which cannot be saved.
        left_out: Vec<LeftOut>,
        repaired: bool,
        usage: TokenUsage,
    },
    /// The model could not structure the capture, or found nothing to save: `items` is the raw
    /// transcript as one todo.
    Fallback {
        items: Vec<StructuredItem>,
        /// What the model proposed instead, when it answered and none of it can be saved.
        left_out: Vec<LeftOut>,
        warning: String,
        usage: TokenUsage,
        /// Why: unreachable, rejected, timed out, a reply still unusable after the repair request,
        /// or [`LlmError::NothingToSave`].
        error: LlmError,
    },
}

impl StructureOutcome {
    #[cfg(test)]
    pub fn items(&self) -> &[StructuredItem] {
        match self {
            Self::Structured { items, .. } | Self::Fallback { items, .. } => items,
        }
    }
}
