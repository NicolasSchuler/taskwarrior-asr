//! Persistent session records, chunk metadata and public list rows.

use crate::domain::CommittedKind;
use crate::history::CommittedItem;
use crate::llm::{MeetingAnalysis, MeetingBookmark};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Format version of a meeting's `session.json` and `meta.json` this build writes and reads
/// (see [`crate::state::format`]).
pub(crate) const MEETING_FORMAT: u32 = 1;

/// Where a meeting session stands; stored as `status` in `session.json` and `meta.json`
/// (snake_case). Renaming a variant makes existing sessions unreadable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingStatus {
    /// Created; audio or transcript not yet complete (also what an interrupted session shows).
    Recording,
    /// Transcript complete, not yet summarized.
    Transcribed,
    /// Summarized by the LLM.
    Summarized,
    /// At least one chunk failed recording or transcription. Any available audio is kept. Kept
    /// even after a successful summary.
    PartialAsrError,
    /// The LLM summary failed; the stored analysis is a placeholder without decisions or items
    /// and the transcript is kept for `meeting reprocess`.
    LlmFallback,
}

impl MeetingStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Recording => "recording",
            Self::Transcribed => "transcribed",
            Self::Summarized => "done",
            Self::PartialAsrError => "partial-asr",
            Self::LlmFallback => "raw-only",
        }
    }
}

/// Transcription state of one audio chunk (snake_case in `session.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChunkStatus {
    /// Audio is on disk and not transcribed yet; `meeting reprocess` picks it up.
    Pending,
    Transcribed,
    /// Shorter than the minimum speech duration or below the minimum peak level; never sent to
    /// ASR.
    Silent,
    /// Writing, encoding or transcribing the chunk failed; see `error`. Retried by the
    /// post-recording pass and by `meeting reprocess` while its audio exists.
    Failed,
}

/// One chunk of a meeting's audio, as stored in the `chunks` array of `session.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingChunkRecord {
    /// Position in the recording, from 0. Unique within a session.
    pub index: usize,
    /// Offset of the chunk's start from the beginning of the recording, in seconds. Both offsets
    /// are 0 for a non-WAV `--file` and for chunks rebuilt from files found on disk.
    pub start_secs: f64,
    /// Offset of the chunk's end, in seconds.
    pub end_secs: f64,
    /// File name inside the session's `chunks/` directory; `None` once the audio was deleted or
    /// never written. Names that are not a single path component are dropped on load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_filename: Option<String>,
    pub status: ChunkStatus,
    /// ASR text, set when `status` is `Transcribed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
    /// Why the chunk failed, set when `status` is `Failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Who spoke when, when the speech-to-text server told speakers apart; `transcript` then has
    /// one `[mm:ss] Speaker N: ...` line per segment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub segments: Vec<SpeakerSegment>,
}

/// A stretch of a chunk spoken by one speaker. `speaker` is taskvoice's own label, `Speaker N`,
/// numbered within the chunk in order of first appearance; the server's label is not kept.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SpeakerSegment {
    /// Seconds from the start of the recording.
    pub start_secs: f64,
    pub end_secs: f64,
    pub speaker: String,
    pub text: String,
}

/// Independent outcomes. Older sessions only have the combined `status` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnalysisStatus {
    Summarized,
    Fallback,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MeetingProgress {
    /// Monotonic write counter incremented by session persistence to detect stale saves even
    /// when a caller updates `updated_at`.
    pub revision: u64,
    /// Distinguish an unavailable summary from a good one even with partial ASR.
    pub analysis: Option<AnalysisStatus>,
    /// Set before the first Taskwarrior write and left set if its outcome is unknown.
    pub commit_pending: bool,
    /// A separately saved remainder must be resolved through retry.
    pub pending_retry: bool,
    /// Confine notes selected by repository configuration on later reprocessing too.
    pub note_repository: Option<PathBuf>,
    pub explicit_note: bool,
    /// The title came from `--title`, so a later summary keeps it. Not set by 0.1.1.
    pub explicit_title: bool,
    /// A later successful transcription cannot undo a shortened recording.
    pub recording_warning: Option<String>,
}

/// A meeting session: `meeting_sessions/<id>/session.json` in the state directory, also printed
/// by `meeting show --json`. The MCP `get_meeting` tool returns a subset of its fields.
///
/// Compatibility: every field added after the first sessions were written carries
/// `#[serde(default)]`, so older `session.json` files still load; new fields must do the same.
/// Fields that are absent on old sessions are documented with how `None` is treated.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingRecord {
    /// `YYYYMMDD-HHMMSS-<6 hex>` from [`super::generate_meeting_id`]; also the session directory name,
    /// which wins over this field when the two differ.
    pub id: String,
    pub created_at: DateTime<Utc>,
    /// Last time the session was saved.
    pub updated_at: DateTime<Utc>,
    /// `--title`, which stays (see [`MeetingProgress::explicit_title`]), or a dated placeholder
    /// until the LLM summary replaces it with its own title.
    pub title: String,
    /// Project the meeting was captured in; scopes `meeting list/show/delete` unless `--all`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default)]
    pub attendees: Vec<String>,
    /// Recorded audio length in seconds, excluding pauses; `None` for `--transcript` input and
    /// non-WAV `--file` input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<f64>,
    /// How the transcript was obtained: `mic`, `file` or `transcript`.
    pub source: String,
    pub status: MeetingStatus,
    #[serde(default)]
    pub progress: MeetingProgress,
    #[serde(default)]
    pub bookmarks: Vec<MeetingBookmark>,
    #[serde(default)]
    pub chunks: Vec<MeetingChunkRecord>,
    /// Transcript assembled from the transcribed chunks (with `[mm:ss – mm:ss]` headers when
    /// there is more than one chunk), or the `--transcript` text.
    #[serde(default)]
    pub transcript: String,
    /// The LLM summary, or the fallback analysis when the LLM failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analysis: Option<MeetingAnalysis>,
    /// Where the Markdown note was written. [`crate::meeting::notes::write_meeting_markdown`] always stores an absolute
    /// path; a relative one (from older sessions) is never deleted by `meeting delete`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub markdown_path: Option<PathBuf>,
    /// Number of tasks committed from this meeting, across all commits.
    #[serde(default)]
    pub committed_task_count: usize,
    /// UUIDs of the tasks committed from this meeting. While non-empty, `reprocess` does not
    /// commit again unless `--recommit` is given. Changed only by [`Self::record_committed`].
    #[serde(default)]
    pub committed_uuids: Vec<String>,
    /// Problems to show with the summary (failed chunks, LLM fallback, recording cut short),
    /// joined with `; `.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// Whether chunk audio is kept after a clean transcription, as decided when the meeting
    /// started (`--keep-audio` or `meeting.keep_audio`). `None` (sessions written before this
    /// field existed) keeps the audio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_audio: Option<bool>,
    /// Speaker-diarization mode used when the meeting was captured (`--speakers` or
    /// `meeting.speakers`), so `meeting reprocess` keeps the same mode on retried chunks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speakers: Option<crate::config::SpeakerLabels>,
    /// Repository root, or the working directory outside a repository, where the meeting was
    /// created. `reprocess` resolves context there when it still exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_cwd: Option<PathBuf>,
    /// Directory the Markdown note goes to, fixed when the meeting was created so `reprocess`
    /// from another repository does not write into that repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_meetings_dir: Option<PathBuf>,
    /// Instructions given with `--instructions` / `--focus` for this meeting; replaced by new
    /// ones passed to `reprocess`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// The tasks saved from this meeting, in the order they were saved, so the note can tell
    /// them apart from actions that were only discussed. Sessions written before this field
    /// existed have none, though `committed_task_count` may say tasks were saved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub saved_tasks: Vec<SavedTask>,
}

/// A task saved from a meeting, as its note names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedTask {
    pub kind: CommittedKind,
    /// Taskwarrior's working ID when the task was saved (IDs shift later).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    /// The new task's text, or the changed task's text for changes to an existing task.
    pub description: String,
}

impl MeetingRecord {
    pub(crate) fn add_warning(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.warning = Some(match self.warning.take() {
            Some(prev) => format!("{prev}. {message}"),
            None => message,
        });
    }

    pub(crate) fn skip_commit(&self, recommit: bool) -> bool {
        self.progress.pending_retry
            || (!recommit
                && (self.committed_task_count > 0
                    || !self.committed_uuids.is_empty()
                    || self.progress.commit_pending))
    }

    /// Count tasks committed from this meeting and remember their UUIDs, so `reprocess` without
    /// `--recommit` never creates them again, and what the note shows of them. The only place
    /// these fields change.
    pub fn record_committed(&mut self, items: &[CommittedItem]) {
        self.committed_task_count += items.len();
        for item in items {
            if let Some(ref u) = item.uuid
                && !self.committed_uuids.contains(u)
            {
                self.committed_uuids.push(u.clone());
            }
            self.saved_tasks.push(SavedTask {
                kind: item.kind,
                id: item.id,
                uuid: item.uuid.clone(),
                description: item.description.clone(),
            });
        }
    }
}

/// Summary of a [`MeetingRecord`] stored as `meta.json` next to `session.json`, and the row
/// format of `meeting list --json`. Derived from the record on every save; when `meta.json` is
/// missing, unreadable or names another ID, listing derives it from `session.json` instead.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingListEntry {
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub title: String,
    pub project: Option<String>,
    pub attendees: Vec<String>,
    pub duration_secs: Option<f64>,
    pub status: MeetingStatus,
    pub word_count: usize,
    pub decision_count: usize,
    pub extracted_item_count: usize,
    pub committed_task_count: usize,
    pub markdown_path: Option<PathBuf>,
}

impl From<&MeetingRecord> for MeetingListEntry {
    fn from(r: &MeetingRecord) -> Self {
        Self {
            id: r.id.clone(),
            created_at: r.created_at,
            title: r.title.clone(),
            project: r.project.clone(),
            attendees: r.attendees.clone(),
            duration_secs: r.duration_secs,
            status: r.status,
            word_count: r.transcript.split_whitespace().count(),
            decision_count: r
                .analysis
                .as_ref()
                .map(|a| a.key_decisions.len())
                .unwrap_or(0),
            extracted_item_count: r.analysis.as_ref().map(|a| a.items.len()).unwrap_or(0),
            committed_task_count: r.committed_task_count,
            markdown_path: r.markdown_path.clone(),
        }
    }
}

/// Assemble the canonical transcript text from chunk records.
pub fn assemble_chunks_transcript(chunks: &[MeetingChunkRecord]) -> String {
    let transcribed: Vec<&MeetingChunkRecord> = chunks
        .iter()
        .filter(|c| c.status == ChunkStatus::Transcribed)
        .filter(|c| {
            c.transcript
                .as_deref()
                .is_some_and(|t| !t.trim().is_empty())
        })
        .collect();
    if transcribed.is_empty() {
        return String::new();
    }
    if chunks.len() <= 1 {
        return transcribed[0]
            .transcript
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_string();
    }
    transcribed
        .into_iter()
        .map(|c| {
            let start = format_offset_ts(c.start_secs);
            let end = format_offset_ts(c.end_secs);
            let body = c.transcript.as_deref().unwrap_or("").trim();
            format!("[{start} – {end}] {body}")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub fn format_offset_ts(secs: f64) -> String {
    let total = secs.max(0.0).round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

pub fn format_human_duration(secs: f64) -> String {
    let total = secs.max(0.0).round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}
