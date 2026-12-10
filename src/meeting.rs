//! Meeting mode (`taskvoice meeting`, alias `meet`): record or ingest a long conversation,
//! transcribe it in chunks, have the LLM summarize it and propose tasks, write a Markdown note,
//! and commit the reviewed tasks. Also `meeting list | show | reprocess | delete`.
//!
//! Each meeting is a session directory `meeting_sessions/<id>/` in the state directory, owned by
//! this module:
//! - `session.json`: the full [`MeetingRecord`], rewritten atomically after every change;
//! - `meta.json`: the [`MeetingListEntry`] summary, so listing does not parse transcripts;
//! - `transcript.txt`: the assembled transcript, once there is one;
//! - `chunks/chunk_NNNN.wav` (or `chunk_0000_<name>` for a non-WAV `--file`): chunk audio,
//!   deleted after a clean transcription unless the session keeps audio.
//!
//! Live recording runs a pipeline of the audio callback, a disk spooler and a live ASR task (see
//! `LivePipelineHandles`). Every chunk is recorded in `session.json` before it is transcribed,
//! so an interrupted meeting can be finished with `meeting reprocess`.
//!
//! This module does not build the summary prompt ([`LlmClient::analyze_meeting_with_fallback`]
//! does) and commits only through [`commit_capture`]. Invariants: session IDs and chunk file
//! names are single path components; a loaded record takes its ID from its directory name;
//! symlinked session directories and chunk files are skipped or refused; `committed_uuids`
//! changes only through [`MeetingRecord::record_committed`], so `reprocess` without
//! `--recommit` never commits a meeting's tasks twice.

use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use chrono::{DateTime, Local, Utc};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::asr::{AsrClient, build_http_client};
use crate::audio::{
    ChunkReceiver, ChunkedAudioCapture, ChunkedCaptureSummary, is_wav_file, load_audio_file,
    split_wav_file_into_chunks,
};
use crate::capture_commit::{CaptureCommitFailure, CaptureOrigin, CaptureReview, commit_capture};
use crate::cli::{
    Cli, MeetingArgs, MeetingCommand, MeetingDeleteArgs, MeetingListArgs, MeetingReprocessArgs,
    MeetingShowArgs,
};
use crate::commands::{emit_context_warning, sync_markdown_warn};
use crate::config::{
    Config, ensure_private_dir, home_dir, write_file_atomic_preserving_mode,
    write_private_file_atomic,
};
use crate::context::{ResolvedContext, merge_instructions, resolve_context};
use crate::llm::{
    LlmClient, MeetingAnalysis, MeetingAnalysisContext, MeetingAnalysisOutcome, MeetingBookmark,
};
use crate::notify::{send_notification, summarize_committed_items};
use crate::perf::{
    RunMetrics, format_receipt_perf_badge, format_timings_waterfall, load_perf_records, record_perf,
};
use crate::taskwarrior::{
    CommitOptions, CommittedItem, ItemKind, StructuredItem, TaskwarriorClient,
    project_matches_scope, sanitize_project,
};
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{
    MeetingRecordingStatus, render_markdown_answer, render_meeting_recording_frame,
    render_meeting_summarizing_frame, render_meeting_summary_card,
    render_meeting_transcribing_frame, render_meetings_table, render_permanent_receipt,
    responsive_waveform_width,
};
use crate::ui::waveform::WaveformMeter;
use crate::ui::{TerminalGuard, UiContext, sanitize_display_text, style, usable_size};
use crate::{
    LastCancelKey, MIN_SPEECH_DURATION_MS, MIN_SPEECH_PEAK_RMS, ReviewDecision, is_separate_press,
    poll_cancel_key, review_items_interactive, spawn_workspace_prefetch_at, termination_requested,
};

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
    /// At least one chunk failed transcription; its audio is kept for `meeting reprocess`. Kept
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
}

/// A meeting session: `meeting_sessions/<id>/session.json` in the state directory, also printed
/// by `meeting show --json`. The MCP `get_meeting` tool returns a subset of its fields.
///
/// Compatibility: every field added after the first sessions were written carries
/// `#[serde(default)]`, so older `session.json` files still load; new fields must do the same.
/// Fields that are absent on old sessions are documented with how `None` is treated.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingRecord {
    /// `YYYYMMDD-HHMMSS-<6 hex>` from [`generate_meeting_id`]; also the session directory name,
    /// which wins over this field when the two differ.
    pub id: String,
    pub created_at: DateTime<Utc>,
    /// Last time the session was saved.
    pub updated_at: DateTime<Utc>,
    /// `--title`, or a dated placeholder until the LLM summary replaces it with its own title.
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
    /// Where the Markdown note was written. [`write_meeting_markdown`] always stores an absolute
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
}

impl MeetingRecord {
    /// Count tasks committed from this meeting and remember their UUIDs, so `reprocess` without
    /// `--recommit` never creates them again. The only place either field changes.
    pub fn record_committed(&mut self, items: &[CommittedItem]) {
        self.committed_task_count += items.len();
        for item in items {
            if let Some(ref u) = item.uuid
                && !self.committed_uuids.contains(u)
            {
                self.committed_uuids.push(u.clone());
            }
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

/// Entrypoint for `taskvoice meeting` (and alias `taskvoice meet`).
#[allow(clippy::too_many_arguments)]
pub async fn run_meeting_command(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &MeetingArgs,
    cli: &Cli,
    ui: UiContext,
    notify_enabled: bool,
    process_start: Instant,
) -> anyhow::Result<()> {
    match &args.action {
        Some(MeetingCommand::List(list_args)) => {
            run_meeting_list(cfg, state_dir, cwd, list_args, cli, ui)
        }
        Some(MeetingCommand::Show(show_args)) => {
            run_meeting_show(cfg, state_dir, cwd, show_args, cli, ui)
        }
        Some(MeetingCommand::Reprocess(re_args)) => {
            run_meeting_reprocess(
                cfg,
                state_dir,
                cwd,
                re_args,
                cli,
                ui,
                notify_enabled,
                process_start,
            )
            .await
        }
        Some(MeetingCommand::Delete(del_args)) => {
            run_meeting_delete(cfg, state_dir, cwd, del_args, cli, ui)
        }
        None => {
            run_meeting_capture_flow(
                cfg,
                state_dir,
                cwd,
                args,
                cli,
                ui,
                notify_enabled,
                process_start,
            )
            .await
        }
    }
}

pub fn meeting_sessions_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("meeting_sessions")
}

pub fn session_dir(state_dir: &Path, id: &str) -> PathBuf {
    meeting_sessions_dir(state_dir).join(id)
}

pub fn session_chunks_dir(state_dir: &Path, id: &str) -> PathBuf {
    session_dir(state_dir, id).join("chunks")
}

/// Validate that a session ID or chunk filename is a single safe path component (no `/`, `..`, NUL).
fn is_safe_single_component(raw: &str) -> bool {
    if raw.is_empty() || raw.contains('\0') {
        return false;
    }
    let mut comps = Path::new(raw).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

pub fn generate_meeting_id(now: DateTime<Utc>) -> String {
    let short = &Uuid::new_v4().simple().to_string()[..6];
    format!("{}-{short}", now.format("%Y%m%d-%H%M%S"))
}

/// Parse repeatable/comma-separated attendee strings into a deduplicated clean list.
pub fn parse_attendees(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for entry in raw {
        for part in entry.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty()
                && !out
                    .iter()
                    .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
            {
                out.push(trimmed.to_string());
            }
        }
    }
    out
}

/// Atomically persist `session.json`, lightweight `meta.json`, and `transcript.txt` inside
/// `<state_dir>/meeting_sessions/<id>/` with private `0700`/`0600` permissions on Unix.
pub fn save_meeting_session(state_dir: &Path, record: &MeetingRecord) -> anyhow::Result<()> {
    if !is_safe_single_component(&record.id) {
        bail!("invalid meeting session id `{}`", record.id);
    }
    let dir = session_dir(state_dir, &record.id);
    ensure_private_dir(&dir)?;
    let json_bytes = serde_json::to_vec_pretty(record)?;
    write_private_file_atomic(&dir.join("session.json"), &json_bytes, true)?;
    let meta = MeetingListEntry::from(record);
    let meta_bytes = serde_json::to_vec(&meta)?;
    write_private_file_atomic(&dir.join("meta.json"), &meta_bytes, true)?;
    if !record.transcript.is_empty() {
        write_private_file_atomic(
            &dir.join("transcript.txt"),
            record.transcript.as_bytes(),
            true,
        )?;
    }
    Ok(())
}

/// Read lightweight meeting metadata entries (avoiding deserializing multi-MB transcripts),
/// falling back to `session.json` for legacy sessions that predate `meta.json`.
pub fn list_meeting_entries(
    state_dir: &Path,
    project_filter: Option<&str>,
    limit: usize,
) -> Vec<MeetingListEntry> {
    let root = meeting_sessions_dir(state_dir);
    let Ok(entries) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for entry in entries.flatten() {
        let dir_path = entry.path();
        if let Ok(md) = fs::symlink_metadata(&dir_path)
            && (md.file_type().is_symlink() || !md.is_dir())
        {
            continue;
        }
        let Some(dir_name) = dir_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_safe_single_component(dir_name) {
            continue;
        }
        let meta_opt = fs::read_to_string(dir_path.join("meta.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<MeetingListEntry>(&s).ok())
            .filter(|m| m.id == dir_name)
            .or_else(|| {
                load_verified_session_file(&dir_path, dir_name).map(|r| MeetingListEntry::from(&r))
            });
        if let Some(m) = meta_opt {
            if let Some(proj) = project_filter
                && !project_matches_scope(m.project.as_deref(), proj)
            {
                continue;
            }
            rows.push(m);
        }
    }
    rows.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    if limit > 0 && rows.len() > limit {
        rows.truncate(limit);
    }
    rows
}

fn load_verified_session_file(dir_path: &Path, expected_id: &str) -> Option<MeetingRecord> {
    let session_file = dir_path.join("session.json");
    if let Ok(md) = fs::symlink_metadata(&session_file)
        && md.file_type().is_symlink()
    {
        return None;
    }
    let raw = fs::read_to_string(&session_file).ok()?;
    let mut rec: MeetingRecord = serde_json::from_str(&raw).ok()?;
    // Bind session identity to the enumerated directory name (never trust tampered internal ID).
    rec.id = expected_id.to_string();
    // Sanitize chunk filenames against path traversal.
    for c in &mut rec.chunks {
        if let Some(ref fname) = c.audio_filename
            && !is_safe_single_component(fname)
        {
            c.audio_filename = None;
        }
    }
    Some(rec)
}

/// List full saved meeting sessions sorted newest-first, optionally filtered by exact project scope.
pub fn list_meeting_sessions(
    state_dir: &Path,
    project_filter: Option<&str>,
    limit: usize,
) -> Vec<MeetingRecord> {
    let entries = list_meeting_entries(state_dir, project_filter, limit);
    entries
        .into_iter()
        .filter_map(|e| load_verified_session_file(&session_dir(state_dir, &e.id), &e.id))
        .collect()
}

/// Load a saved meeting session by `"latest"`, exact ID (O(1) direct open), or unique ID prefix,
/// optionally constrained to `project_scope`.
pub fn load_meeting_session_scoped(
    state_dir: &Path,
    id_or_latest: &str,
    project_scope: Option<&str>,
) -> anyhow::Result<MeetingRecord> {
    let query = id_or_latest.trim();
    if query.is_empty() {
        bail!("meeting ID cannot be empty (pass `latest` or an ID from `taskvoice meeting list`)");
    }

    // An exact ID opens its directory directly instead of listing every session.
    if !query.eq_ignore_ascii_case("latest") && is_safe_single_component(query) {
        let candidate_dir = session_dir(state_dir, query);
        if candidate_dir.is_dir()
            && !fs::symlink_metadata(&candidate_dir)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(true)
            && let Some(rec) = load_verified_session_file(&candidate_dir, query)
        {
            if let Some(proj) = project_scope
                && !project_matches_scope(rec.project.as_deref(), proj)
            {
                bail!(
                    "meeting `{query}` belongs to project `{}` (outside active scope `{proj}`; pass `--all` to access)",
                    rec.project.as_deref().unwrap_or("global")
                );
            }
            return Ok(rec);
        }
    }

    let entries = list_meeting_entries(state_dir, project_scope, 0);
    if entries.is_empty() {
        if let Some(proj) = project_scope {
            bail!(
                "no meetings recorded in project `{proj}` (pass `--all` or start one with `taskvoice meeting`)"
            );
        }
        bail!("no meetings recorded yet (start one with `taskvoice meeting`)");
    }

    if query.eq_ignore_ascii_case("latest") {
        let first = &entries[0];
        return load_verified_session_file(&session_dir(state_dir, &first.id), &first.id)
            .ok_or_else(|| anyhow::anyhow!("failed to read session `{}`", first.id));
    }

    // Prefix match ONLY (no substring `.contains()` matching across unrelated IDs).
    let matches: Vec<&MeetingListEntry> =
        entries.iter().filter(|m| m.id.starts_with(query)).collect();
    match matches.len() {
        0 => {
            bail!("no meeting matching prefix `{query}` (run `taskvoice meeting list` to view IDs)")
        }
        1 => {
            let id = &matches[0].id;
            load_verified_session_file(&session_dir(state_dir, id), id)
                .ok_or_else(|| anyhow::anyhow!("failed to read session `{id}`"))
        }
        n => {
            let sample: Vec<&str> = matches.iter().take(5).map(|m| m.id.as_str()).collect();
            bail!(
                "ambiguous meeting ID prefix `{query}` matched {n} sessions ({}); pass a longer prefix",
                sample.join(", ")
            );
        }
    }
}

/// Load a saved meeting session across all projects (convenience wrapper).
pub fn load_meeting_session(state_dir: &Path, id_or_latest: &str) -> anyhow::Result<MeetingRecord> {
    load_meeting_session_scoped(state_dir, id_or_latest, None)
}

/// Delete a saved meeting session directory (and optionally its exported Markdown file if absolute).
/// Returns `(deleted_record, markdown_removed)`.
pub fn delete_meeting_session_scoped(
    state_dir: &Path,
    id_or_prefix: &str,
    project_scope: Option<&str>,
    delete_markdown: bool,
) -> anyhow::Result<(MeetingRecord, bool)> {
    let record = load_meeting_session_scoped(state_dir, id_or_prefix, project_scope)?;
    if !is_safe_single_component(&record.id) {
        bail!("refusing to delete invalid session id `{}`", record.id);
    }
    let dir = session_dir(state_dir, &record.id);
    if let Ok(md) = fs::symlink_metadata(&dir)
        && md.file_type().is_symlink()
    {
        bail!(
            "refusing to delete symlinked session directory {}",
            dir.display()
        );
    }

    let mut markdown_removed = false;
    if delete_markdown && let Some(ref md_path) = record.markdown_path {
        if !md_path.is_absolute() {
            bail!(
                "refusing to delete legacy relative markdown path `{}` from a different working directory; remove it manually or omit `--delete-markdown`",
                md_path.display()
            );
        }
        if let Ok(meta) = fs::symlink_metadata(md_path) {
            if meta.file_type().is_symlink() {
                bail!(
                    "refusing to delete symlinked markdown path {}",
                    md_path.display()
                );
            }
            fs::remove_file(md_path).with_context(|| {
                format!("failed removing meeting markdown {}", md_path.display())
            })?;
            markdown_removed = true;
        }
    }

    if dir.exists() {
        fs::remove_dir_all(&dir)
            .with_context(|| format!("failed removing session directory {}", dir.display()))?;
    }
    Ok((record, markdown_removed))
}

pub fn delete_meeting_session(
    state_dir: &Path,
    id_or_prefix: &str,
    delete_markdown: bool,
) -> anyhow::Result<MeetingRecord> {
    let (rec, _) = delete_meeting_session_scoped(state_dir, id_or_prefix, None, delete_markdown)?;
    Ok(rec)
}

/// Resolve the user-facing directory where Markdown meeting notes should be written.
/// Priority:
/// 1. Repository `.taskvoice.toml` `meetings_dir` (validated repo-local)
/// 2. Global `config.toml` `[meeting].dir` (tilde-expanded)
/// 3. Default `<state_dir>/meetings`
pub fn resolve_meetings_output_dir(
    cfg: &Config,
    ctx: &ResolvedContext,
    state_dir: &Path,
) -> PathBuf {
    if let Some(ref repo_dir) = ctx.meetings_dir {
        return repo_dir.clone();
    }
    if let Some(ref raw_dir) = cfg.meeting.dir
        && !raw_dir.trim().is_empty()
    {
        return expand_tilde(raw_dir.trim());
    }
    state_dir.join("meetings")
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~"
        && let Ok(home) = home_dir()
    {
        return home;
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn absolutize_path(path: &Path, cwd: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    cwd.join(path)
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

/// Slugify a meeting title into a safe ASCII filename stem.
pub fn slugify_title(title: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in title.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "meeting".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Render a clean, ANSI-free GFM Markdown document for a meeting record.
pub fn render_meeting_markdown(record: &MeetingRecord, include_transcript: bool) -> String {
    let mut out = String::new();
    let title = sanitize_display_text(&record.title);
    out.push_str(&format!("# {title}\n\n"));

    let local_dt = record.created_at.with_timezone(&Local);
    let mut meta = vec![format!("Date: {}", local_dt.format("%Y-%m-%d %H:%M %Z"))];
    if let Some(dur) = record.duration_secs {
        meta.push(format!("Duration: {}", format_human_duration(dur)));
    }
    if let Some(ref proj) = record.project {
        meta.push(format!("Project: {}", sanitize_display_text(proj)));
    }
    if !record.attendees.is_empty() {
        let names: Vec<String> = record
            .attendees
            .iter()
            .map(|a| sanitize_display_text(a))
            .collect();
        meta.push(format!("Attendees: {}", names.join(", ")));
    }
    meta.push(format!("ID: {}", record.id));
    out.push_str(&format!("_{}_\n\n", meta.join(" · ")));

    if let Some(ref warn) = record.warning {
        out.push_str(&format!("> **Note:** {}\n\n", sanitize_display_text(warn)));
    }

    if let Some(ref analysis) = record.analysis {
        out.push_str("## Executive Summary\n\n");
        out.push_str(&format!("{}\n\n", sanitize_display_text(&analysis.summary)));

        if !analysis.key_decisions.is_empty() {
            out.push_str("## Key Decisions\n\n");
            for d in &analysis.key_decisions {
                out.push_str(&format!("- {}\n", sanitize_display_text(d)));
            }
            out.push('\n');
        }

        if !analysis.discussion_topics.is_empty() {
            out.push_str("## Discussion Topics\n\n");
            for topic in &analysis.discussion_topics {
                out.push_str(&format!("### {}\n\n", sanitize_display_text(&topic.topic)));
                for bullet in &topic.bullets {
                    out.push_str(&format!("- {}\n", sanitize_display_text(bullet)));
                }
                out.push('\n');
            }
        }

        if !analysis.items.is_empty() {
            out.push_str("## Action Items & Findings\n\n");
            for item in &analysis.items {
                let mut pills = Vec::new();
                if let Some(ref due) = item.due {
                    let short = due.get(..10).unwrap_or(due);
                    pills.push(format!("due:{short}"));
                }
                if let Some(ref wait) = item.wait {
                    let short = wait.get(..10).unwrap_or(wait);
                    pills.push(format!("wait:{short}"));
                }
                if let Some(prio) = item.priority {
                    pills.push(format!("P:{}", prio.as_str()));
                }
                if let Some(ref proj) = item.project
                    && !proj.is_empty()
                {
                    pills.push(format!("proj:{}", sanitize_display_text(proj)));
                }
                for tag in &item.tags {
                    pills.push(format!("#{}", sanitize_display_text(tag)));
                }
                let suffix = if pills.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", pills.join(" · "))
                };
                let desc = sanitize_display_text(&item.description);
                let line = match item.kind {
                    ItemKind::Todo => format!("- [ ] {desc}{suffix}\n"),
                    ItemKind::Finding => format!("- **[Finding]** {desc}{suffix}\n"),
                    ItemKind::Complete => {
                        let target = item.target.as_deref().unwrap_or("?");
                        format!("- [x] Done #{target}: {desc}\n")
                    }
                    ItemKind::Update => {
                        let target = item.target.as_deref().unwrap_or("?");
                        format!("- **[Update #{target}]** {desc}{suffix}\n")
                    }
                    ItemKind::Annotate => {
                        let target = item.target.as_deref().unwrap_or("?");
                        format!("- **[Note #{target}]** {desc}\n")
                    }
                    ItemKind::Start => {
                        let target = item.target.as_deref().unwrap_or("?");
                        format!("- **[Start #{target}]** {desc}\n")
                    }
                    ItemKind::Stop => {
                        let target = item.target.as_deref().unwrap_or("?");
                        format!("- **[Stop #{target}]** {desc}\n")
                    }
                };
                out.push_str(&line);
            }
            out.push('\n');
        }

        if !analysis.open_questions.is_empty() {
            out.push_str("## Open Questions\n\n");
            for q in &analysis.open_questions {
                out.push_str(&format!("- {}\n", sanitize_display_text(q)));
            }
            out.push('\n');
        }
    }

    if !record.bookmarks.is_empty() {
        out.push_str("## Bookmarks\n\n");
        for b in &record.bookmarks {
            let ts = format_offset_ts(b.offset_secs);
            let note = b
                .note
                .as_deref()
                .map(sanitize_display_text)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Marked key moment".to_string());
            out.push_str(&format!("- `[{ts}]` {note}\n"));
        }
        out.push('\n');
    }

    if include_transcript && !record.transcript.trim().is_empty() {
        out.push_str("## Transcript\n\n");
        for line in record.transcript.trim().lines() {
            out.push_str(&sanitize_display_text(line));
            out.push('\n');
        }
    }

    out
}

/// Reserve a unique filename inside `target_dir` atomically via `create_new(true)` so concurrent
/// same-title meetings can never race and overwrite each other's export.
fn reserve_unique_markdown_path(
    target_dir: &Path,
    date_str: &str,
    slug: &str,
    restrict_0600: bool,
) -> std::io::Result<PathBuf> {
    fs::create_dir_all(target_dir)?;
    for suffix in 1usize..10_000 {
        let name = if suffix == 1 {
            format!("{date_str}_{slug}.md")
        } else {
            format!("{date_str}_{slug}-{suffix}.md")
        };
        let candidate = target_dir.join(name);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if restrict_0600 {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(_) => return Ok(candidate),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate unique meeting markdown filename",
    ))
}

/// Atomically write the rendered meeting Markdown note to `explicit_output`, existing absolute
/// `record.markdown_path`, or a newly reserved file inside `target_dir`; relative paths are taken
/// relative to `cwd`. Always returns an absolute canonical path and enforces `0600` when
/// `private_default` is true.
pub fn write_meeting_markdown(
    record: &MeetingRecord,
    cwd: &Path,
    target_dir: &Path,
    explicit_output: Option<&Path>,
    repo_root_guard: Option<&Path>,
    private_default: bool,
) -> anyhow::Result<PathBuf> {
    let md = render_meeting_markdown(record, true);

    let (target, force_0600) = if let Some(explicit) = explicit_output {
        (absolutize_path(explicit, cwd), false)
    } else if let Some(ref existing) = record.markdown_path
        && existing.is_absolute()
    {
        (existing.clone(), private_default)
    } else {
        let abs_dir = absolutize_path(target_dir, cwd);
        if private_default {
            ensure_private_dir(&abs_dir)?;
        } else {
            fs::create_dir_all(&abs_dir)
                .with_context(|| format!("failed creating meetings dir {}", abs_dir.display()))?;
        }
        let date_str = record
            .created_at
            .with_timezone(&Local)
            .format("%Y-%m-%d")
            .to_string();
        let slug = slugify_title(&record.title);
        let reserved = reserve_unique_markdown_path(&abs_dir, &date_str, &slug, private_default)?;
        (reserved, private_default)
    };

    if let Some(root) = repo_root_guard
        && explicit_output.is_none()
        && record.markdown_path.is_none()
    {
        let canon_root = root.canonicalize()?;
        if let Ok(meta) = fs::symlink_metadata(&target)
            && meta.file_type().is_symlink()
        {
            bail!(
                "refusing to write meeting note through symlink {}",
                target.display()
            );
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
            let canon_parent = parent.canonicalize()?;
            if !canon_parent.starts_with(&canon_root) {
                bail!(
                    "refusing to write repo-configured meeting note outside repository root: {}",
                    target.display()
                );
            }
        }
    }

    write_file_atomic_preserving_mode(&target, md.as_bytes(), force_0600)?;
    Ok(target.canonicalize().unwrap_or(target))
}

#[derive(Debug, Default, Clone)]
pub(crate) struct LiveProgress {
    pub(crate) chunks_saved: usize,
    pub(crate) chunks_transcribed: usize,
    pub(crate) chunks_silent: usize,
    pub(crate) chunks_failed: usize,
    pub(crate) in_flight: bool,
    pub(crate) word_count: usize,
    pub(crate) last_snippet: Option<String>,
    pub(crate) last_error: Option<String>,
    pub(crate) total_asr_ms: u64,
}

/// Handle to the live meeting pipeline behind the audio callback:
/// - Disk spooler, a closure on Tokio's blocking thread pool (`spawn_blocking`): encodes each
///   chunk, writes its WAV and records it in `session.json` right away, hands the emptied sample
///   buffer back to the audio callback, and queues the chunk's index and file name for ASR. The
///   ASR queue is unbounded and holds no audio, so the spooler never waits on transcription
///   however slow it is.
/// - Live ASR, an async Tokio task: reads each queued WAV back from disk and transcribes it while
///   recording continues. Chunks it does not reach stay `Pending` on disk, for the
///   post-recording pass or `meeting reprocess`.
///
/// Both update `shared_record` and save it after each chunk.
pub(crate) struct LivePipelineHandles {
    pub(crate) shared_record: Arc<Mutex<MeetingRecord>>,
    pub(crate) progress: Arc<Mutex<LiveProgress>>,
    pub(crate) skip_asr: Arc<AtomicBool>,
    pub(crate) spool_handle: tokio::task::JoinHandle<()>,
    pub(crate) asr_handle: tokio::task::JoinHandle<()>,
}

/// Spawn the disk spooler and live ASR task over a chunked capture's receiver. With
/// `live_transcribe` off, chunks are only written and stay `Pending`.
pub(crate) fn spawn_live_chunk_pipeline(
    mut chunks: ChunkReceiver,
    asr: AsrClient,
    state_dir: PathBuf,
    initial_record: MeetingRecord,
    vocabulary: Vec<String>,
    live_transcribe: bool,
) -> LivePipelineHandles {
    let progress = Arc::new(Mutex::new(LiveProgress::default()));
    let skip_asr = Arc::new(AtomicBool::new(false));

    let meeting_id = initial_record.id.clone();
    let shared_record = Arc::new(Mutex::new(initial_record));
    // `(chunk index, WAV file name)` of each chunk written to disk and waiting for live ASR.
    let (asr_tx, mut asr_rx) = mpsc::unbounded_channel::<(usize, String)>();

    // Disk spooler (Tokio blocking thread pool; never waits on ASR).
    let rec_spool = Arc::clone(&shared_record);
    let prog_spool = Arc::clone(&progress);
    let chunks_dir = session_chunks_dir(&state_dir, &meeting_id);
    let state_spool = state_dir.clone();
    let spool_handle = tokio::task::spawn_blocking(move || {
        while let Some(raw_chunk) = chunks.blocking_recv() {
            let idx = raw_chunk.index;
            let start_secs = raw_chunk.start_secs;
            let end_secs = raw_chunk.end_secs;
            let peak_rms = raw_chunk.peak_rms;

            let _ = ensure_private_dir(&chunks_dir);
            let wav_name = format!("chunk_{idx:04}.wav");

            let encoded_res = raw_chunk.encode_wav();
            chunks.recycle(raw_chunk.mono_samples);
            let (chunk_rec, queue_for_asr) = match encoded_res {
                Ok(encoded) => {
                    match write_private_file_atomic(
                        &chunks_dir.join(&wav_name),
                        &encoded.wav_bytes,
                        true,
                    ) {
                        Ok(()) => {
                            if let Ok(mut p) = prog_spool.lock() {
                                p.chunks_saved += 1;
                            }
                            let is_silent = encoded.duration
                                < Duration::from_millis(MIN_SPEECH_DURATION_MS)
                                || peak_rms < MIN_SPEECH_PEAK_RMS;
                            if is_silent {
                                if let Ok(mut p) = prog_spool.lock() {
                                    p.chunks_silent += 1;
                                }
                                (
                                    MeetingChunkRecord {
                                        index: idx,
                                        start_secs,
                                        end_secs,
                                        audio_filename: Some(wav_name),
                                        status: ChunkStatus::Silent,
                                        transcript: None,
                                        error: None,
                                    },
                                    false,
                                )
                            } else {
                                (
                                    MeetingChunkRecord {
                                        index: idx,
                                        start_secs,
                                        end_secs,
                                        audio_filename: Some(wav_name.clone()),
                                        status: ChunkStatus::Pending,
                                        transcript: None,
                                        error: None,
                                    },
                                    true,
                                )
                            }
                        }
                        Err(e) => {
                            let msg = format!("failed writing audio chunk: {e}");
                            if let Ok(mut p) = prog_spool.lock() {
                                p.chunks_failed += 1;
                                p.last_error = Some(msg.clone());
                            }
                            (
                                MeetingChunkRecord {
                                    index: idx,
                                    start_secs,
                                    end_secs,
                                    audio_filename: None,
                                    status: ChunkStatus::Failed,
                                    transcript: None,
                                    error: Some(msg),
                                },
                                false,
                            )
                        }
                    }
                }
                Err(e) => {
                    let msg = format!("failed encoding audio chunk: {e}");
                    if let Ok(mut p) = prog_spool.lock() {
                        p.chunks_failed += 1;
                        p.last_error = Some(msg.clone());
                    }
                    (
                        MeetingChunkRecord {
                            index: idx,
                            start_secs,
                            end_secs,
                            audio_filename: None,
                            status: ChunkStatus::Failed,
                            transcript: None,
                            error: Some(msg),
                        },
                        false,
                    )
                }
            };

            let asr_job = queue_for_asr
                .then(|| chunk_rec.audio_filename.clone())
                .flatten();

            // Record the chunk in session.json before it is queued for ASR, so it survives a
            // crash or cancel during transcription.
            if let Ok(mut rec) = rec_spool.lock() {
                rec.chunks.push(chunk_rec);
                rec.updated_at = Utc::now();
                let _ = save_meeting_session(&state_spool, &rec);
            }

            if live_transcribe && let Some(wav_name) = asr_job {
                // The ASR worker is gone only after a cancel; the chunk is on disk either way.
                let _ = asr_tx.send((idx, wav_name));
            }
        }
    });

    // Live ASR task (updates chunk records in place inside shared_record).
    let rec_asr = Arc::clone(&shared_record);
    let prog_asr = Arc::clone(&progress);
    let skip_flag = Arc::clone(&skip_asr);
    let chunks_dir = session_chunks_dir(&state_dir, &meeting_id);
    let asr_handle = tokio::spawn(async move {
        let mut previous_tail: Option<String> = None;
        while let Some((idx, wav_name)) = asr_rx.recv().await {
            if skip_flag.load(Ordering::Relaxed) {
                // Leave remaining queued chunks durable as `Pending` on disk for `reprocess`.
                continue;
            }
            let attendees = rec_asr
                .lock()
                .map(|r| r.attendees.clone())
                .unwrap_or_default();
            if let Ok(mut p) = prog_asr.lock() {
                p.in_flight = true;
            }
            let prompt =
                AsrClient::format_meeting_prompt(&vocabulary, &attendees, previous_tail.as_deref());
            let t0 = Instant::now();
            let res = match fs::read(chunks_dir.join(&wav_name)) {
                Ok(wav_bytes) => asr
                    .transcribe_with_prompt(wav_bytes, &wav_name, prompt.as_deref())
                    .await
                    .map_err(|err| err.to_string()),
                Err(err) => Err(format!("could not read audio chunk {wav_name}: {err}")),
            };
            let elapsed_ms = t0.elapsed().as_millis() as u64;

            match res {
                Ok(text) => {
                    previous_tail = Some(text.clone());
                    let words = text.split_whitespace().count();
                    let snippet = last_chars(&text, 72);
                    if let Ok(mut p) = prog_asr.lock() {
                        p.in_flight = false;
                        p.chunks_transcribed += 1;
                        p.word_count += words;
                        p.last_snippet = Some(snippet);
                        p.last_error = None;
                        p.total_asr_ms = p.total_asr_ms.saturating_add(elapsed_ms);
                    }
                    if let Ok(mut rec) = rec_asr.lock() {
                        if let Some(slot) = rec.chunks.iter_mut().find(|c| c.index == idx) {
                            slot.status = ChunkStatus::Transcribed;
                            slot.transcript = Some(text);
                            slot.error = None;
                        }
                        rec.transcript = assemble_chunks_transcript(&rec.chunks);
                        rec.updated_at = Utc::now();
                        let _ = save_meeting_session(&state_dir, &rec);
                    }
                }
                Err(msg) => {
                    if let Ok(mut p) = prog_asr.lock() {
                        p.in_flight = false;
                        p.chunks_failed += 1;
                        p.last_error = Some(msg.clone());
                        p.total_asr_ms = p.total_asr_ms.saturating_add(elapsed_ms);
                    }
                    if let Ok(mut rec) = rec_asr.lock() {
                        if let Some(slot) = rec.chunks.iter_mut().find(|c| c.index == idx) {
                            slot.status = ChunkStatus::Failed;
                            slot.error = Some(msg);
                        }
                        rec.updated_at = Utc::now();
                        let _ = save_meeting_session(&state_dir, &rec);
                    }
                }
            }
        }
    });

    LivePipelineHandles {
        shared_record,
        progress,
        skip_asr,
        spool_handle,
        asr_handle,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_meeting_capture_flow(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &MeetingArgs,
    cli: &Cli,
    ui: UiContext,
    notify_enabled: bool,
    process_start: Instant,
) -> anyhow::Result<()> {
    let mut metrics = RunMetrics::new("meeting", process_start);
    metrics.asr_model = Some(cfg.asr.model.clone());
    metrics.llm_model = Some(cfg.llm.model.clone());

    let ctx_t0 = Instant::now();
    let ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, true);
    metrics.ms.context = Some(ctx_t0.elapsed().as_millis() as u64);
    metrics.project = ctx.project.clone();
    emit_context_warning(&ctx, cli, ui);

    let attendees = parse_attendees(&args.attendees);
    let chunk_secs = args.chunk_secs.unwrap_or(cfg.meeting.chunk_secs).max(15);
    let live_transcribe = cfg.meeting.live_transcribe && !args.no_live_transcribe;
    let keep_audio = cfg.meeting.keep_audio || args.keep_audio;

    let http_timeout = cfg
        .asr
        .timeout_secs
        .max(cfg.llm.timeout_secs)
        .max(cfg.meeting.llm_timeout_secs);
    let shared_http = build_http_client(http_timeout)?;
    let asr = AsrClient::with_http_client(cfg.asr.clone(), shared_http.clone());
    let llm = LlmClient::with_http_client(cfg.llm.clone(), shared_http)
        .with_timeout_secs(cfg.meeting.llm_timeout_secs);
    let tw = TaskwarriorClient::default();

    let now = Utc::now();
    let meeting_id = generate_meeting_id(now);
    let initial_title = args
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("Meeting ({})", Local::now().format("%Y-%m-%d %H:%M")));

    let source_label = if args.transcript.is_some() {
        "transcript"
    } else if args.file.is_some() {
        "file"
    } else {
        "mic"
    };

    let target_meetings_dir = resolve_meetings_output_dir(cfg, &ctx, state_dir);
    let mut record = MeetingRecord {
        id: meeting_id.clone(),
        created_at: now,
        updated_at: now,
        title: initial_title,
        project: ctx.project.clone(),
        attendees: attendees.clone(),
        duration_secs: None,
        source: source_label.to_string(),
        status: MeetingStatus::Recording,
        bookmarks: Vec::new(),
        chunks: Vec::new(),
        transcript: String::new(),
        analysis: None,
        markdown_path: None,
        committed_task_count: 0,
        committed_uuids: Vec::new(),
        warning: None,
        keep_audio: Some(keep_audio),
        source_cwd: Some(ctx.repo_root.clone().unwrap_or_else(|| cwd.to_path_buf())),
        source_meetings_dir: Some(target_meetings_dir),
        instructions: cli
            .instructions
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
    };

    let mut renderer = InlineRenderer::new(ui);
    let mut guard = TerminalGuard::enter(ui)?;

    // Recording and transcription: obtain the transcript from --transcript, --file, or the
    // live chunked microphone.
    if let Some(ref transcript_path) = args.transcript {
        let text = read_transcript_input(transcript_path)?;
        if text.trim().is_empty() {
            renderer.clear()?;
            guard.restore();
            bail!("meeting transcript cannot be empty");
        }
        record.transcript = text.trim().to_string();
        record.status = MeetingStatus::Transcribed;
        save_meeting_session(state_dir, &record)?;
    } else if let Some(ref audio_path) = args.file {
        save_meeting_session(state_dir, &record)?;
        let chunks_dir = session_chunks_dir(state_dir, &record.id);
        ensure_private_dir(&chunks_dir)?;

        let asr_t0 = Instant::now();
        let max_dur = (cfg.meeting.max_duration_secs > 0).then_some(cfg.meeting.max_duration_secs);
        let cancelled = transcribe_audio_file_into_record(
            &mut renderer,
            &asr,
            audio_path,
            chunk_secs,
            cfg.audio.sample_rate,
            max_dur,
            &ctx,
            &mut record,
            state_dir,
            &cfg.asr.model,
            ui,
        )
        .await?;
        if cancelled {
            renderer.clear()?;
            guard.restore();
            if !cli.json && !cli.plain {
                eprintln!(
                    "{}",
                    style::dim(
                        ui.color,
                        &format!(
                            "Cancelled. Partial session saved (`taskvoice meeting reprocess {}`).",
                            record.id
                        )
                    )
                );
            }
            return Ok(());
        }
        metrics.ms.asr = Some(asr_t0.elapsed().as_millis() as u64);
        metrics.audio_secs = record.duration_secs;
        finalize_chunks_and_cleanup(state_dir, &mut record, keep_audio)?;
    } else {
        // Live chunked microphone capture with concurrent disk spooling & background ASR.
        let preferred_device = args.device.as_deref().or(cfg.audio.device.as_deref());
        let max_dur = (cfg.meeting.max_duration_secs > 0)
            .then(|| Duration::from_secs(cfg.meeting.max_duration_secs));

        let mic_t0 = Instant::now();
        let (capture, mut level_rx, chunk_rx) = ChunkedAudioCapture::start(
            preferred_device,
            cfg.audio.sample_rate,
            chunk_secs,
            max_dur,
        )?;
        metrics.ms.mic_open = Some(mic_t0.elapsed().as_millis() as u64);

        save_meeting_session(state_dir, &record)?;
        let chunks_dir = session_chunks_dir(state_dir, &record.id);
        ensure_private_dir(&chunks_dir)?;

        let pipeline = spawn_live_chunk_pipeline(
            chunk_rx,
            asr.clone(),
            state_dir.to_path_buf(),
            record.clone(),
            ctx.vocabulary.clone(),
            live_transcribe,
        );

        let title_for_ui = record.title.clone();
        let progress_ui = Arc::clone(&pipeline.progress);
        // Blocking loop: `block_in_place` keeps other runtime tasks (live ASR) running.
        let loop_res = tokio::task::block_in_place(|| {
            run_live_meeting_recording_loop(
                &mut renderer,
                capture,
                &mut level_rx,
                &ctx,
                &title_for_ui,
                live_transcribe,
                &progress_ui,
                ui,
            )
        })?;

        match loop_res {
            LiveRecordingResult::Discarded => {
                pipeline.skip_asr.store(true, Ordering::Relaxed);
                pipeline.asr_handle.abort();
                let _ = pipeline.spool_handle.await;
                let _ = fs::remove_dir_all(session_dir(state_dir, &record.id));
                renderer.clear()?;
                guard.restore();
                if !cli.json && !cli.plain {
                    eprintln!("{}", style::dim(ui.color, "Meeting recording discarded."));
                }
                return Ok(());
            }
            LiveRecordingResult::Finished { capture, bookmarks } => {
                let duration_secs = capture.active_secs;
                // Wait for the disk spooler first so every queued chunk is on disk.
                let _ = pipeline.spool_handle.await;

                if let Ok(mut rec) = pipeline.shared_record.lock() {
                    rec.duration_secs = Some(duration_secs);
                    rec.bookmarks = bookmarks;
                    rec.updated_at = Utc::now();
                    let _ = save_meeting_session(state_dir, &rec);
                }
                metrics.audio_secs = Some(duration_secs);

                let warns = live_capture_warnings(&capture, cfg.meeting.max_duration_secs);

                // Wait for live ASR task to finish any in-flight chunk; on cancel, set skip_asr
                // and abort it; untranscribed chunks stay `Pending` for `reprocess`.
                let drain_t0 = Instant::now();
                let mut tick = 0usize;
                let mut interval = tokio::time::interval(Duration::from_millis(80));
                interval.tick().await;
                let mut asr_fut = pipeline.asr_handle;
                let drain_cancelled = loop {
                    tokio::select! {
                        _ = &mut asr_fut => break false,
                        _ = interval.tick() => {
                            if poll_cancel_key(ui) {
                                pipeline.skip_asr.store(true, Ordering::Relaxed);
                                asr_fut.abort();
                                break true;
                            }
                            if ui.animations {
                                tick = tick.wrapping_add(1);
                            }
                            let p = pipeline.progress.lock().map(|g| g.clone()).unwrap_or_default();
                            let frame = render_meeting_transcribing_frame(
                                tick,
                                p.chunks_transcribed + p.chunks_silent,
                                p.chunks_saved.max(1),
                                &cfg.asr.model,
                                drain_t0.elapsed(),
                                ctx.badge_label().as_deref(),
                                ui.color,
                                ui.animations,
                            );
                            let _ = renderer.render(&frame);
                        }
                    }
                };

                // The shared record holds the chunk list the pipeline built.
                record = pipeline
                    .shared_record
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or(record);
                record.transcript = assemble_chunks_transcript(&record.chunks);
                record.updated_at = Utc::now();
                save_meeting_session(state_dir, &record)?;

                if drain_cancelled {
                    renderer.clear()?;
                    guard.restore();
                    if !cli.json {
                        eprintln!(
                            "{} Interrupted while transcribing final chunk. All audio chunks saved — recover with `taskvoice meeting reprocess {}`.",
                            style::amber(ui.color, "⚠"),
                            record.id
                        );
                    }
                    return Ok(());
                }

                // Transcribe any Pending chunks (`--no-live-transcribe`) or retry any Failed chunks once.
                let extra_asr_t0 = Instant::now();
                let cancelled = transcribe_pending_or_failed_chunks(
                    &mut renderer,
                    &asr,
                    state_dir,
                    &mut record,
                    &ctx,
                    &cfg.asr.model,
                    ui,
                )
                .await?;
                if cancelled {
                    renderer.clear()?;
                    guard.restore();
                    save_meeting_session(state_dir, &record)?;
                    eprintln!(
                        "{} Cancelled during transcription. Resume with `taskvoice meeting reprocess {}`.",
                        style::amber(ui.color, "⚠"),
                        record.id
                    );
                    return Ok(());
                }

                let live_asr_ms = pipeline
                    .progress
                    .lock()
                    .map(|g| g.total_asr_ms)
                    .unwrap_or(0);
                let post_asr_ms = extra_asr_t0.elapsed().as_millis() as u64;
                metrics.ms.asr = Some(live_asr_ms.saturating_add(post_asr_ms));

                if !warns.is_empty() {
                    record.warning = Some(warns.join("; "));
                }

                finalize_chunks_and_cleanup(state_dir, &mut record, keep_audio)?;
            }
        }
    }

    // Summary, Markdown note, Review and commit.
    summarize_review_and_commit_meeting(
        &mut renderer,
        &mut guard,
        cfg,
        &llm,
        &tw,
        state_dir,
        cwd,
        &ctx,
        &mut record,
        args.title.as_deref(),
        args.output.as_deref(),
        args.no_tasks,
        args.log_summary,
        false,
        false,
        metrics,
        cli,
        ui,
        notify_enabled,
    )
    .await
}

fn read_transcript_input(path: &Path) -> anyhow::Result<String> {
    if path.as_os_str() == "-" {
        if io::stdin().is_terminal() {
            bail!("`--transcript -` requires piped stdin input");
        }
        let mut buf = String::new();
        io::stdin().read_to_string(&mut buf)?;
        return Ok(buf);
    }
    fs::read_to_string(path)
        .with_context(|| format!("failed reading transcript file {}", path.display()))
}

#[allow(clippy::too_many_arguments)]
async fn transcribe_audio_file_into_record(
    renderer: &mut InlineRenderer,
    asr: &AsrClient,
    audio_path: &Path,
    chunk_secs: u64,
    target_sample_rate: u32,
    max_duration_secs: Option<u64>,
    ctx: &ResolvedContext,
    record: &mut MeetingRecord,
    state_dir: &Path,
    asr_model: &str,
    ui: UiContext,
) -> anyhow::Result<bool> {
    let chunks_dir = session_chunks_dir(state_dir, &record.id);
    ensure_private_dir(&chunks_dir)?;

    if is_wav_file(audio_path) {
        // Stream the WAV from disk one chunk at a time, so memory does not grow with its length.
        let path_owned = audio_path.to_path_buf();
        let chunks_dir_bg = chunks_dir.clone();
        let (chunk_records, total_secs) = tokio::task::spawn_blocking(move || {
            let mut created = Vec::new();
            let secs = split_wav_file_into_chunks(
                &path_owned,
                chunk_secs,
                target_sample_rate,
                max_duration_secs,
                |ec| {
                    let wav_name = format!("chunk_{:04}.wav", ec.index);
                    write_private_file_atomic(&chunks_dir_bg.join(&wav_name), &ec.wav_bytes, true)
                        .map_err(|e| crate::audio::AudioError::EncodeError(e.to_string()))?;
                    let is_silent = (ec.end_secs - ec.start_secs) * 1000.0
                        < (MIN_SPEECH_DURATION_MS as f64)
                        || ec.peak_rms < MIN_SPEECH_PEAK_RMS;
                    created.push(MeetingChunkRecord {
                        index: ec.index,
                        start_secs: ec.start_secs,
                        end_secs: ec.end_secs,
                        audio_filename: Some(wav_name),
                        status: if is_silent {
                            ChunkStatus::Silent
                        } else {
                            ChunkStatus::Pending
                        },
                        transcript: None,
                        error: None,
                    });
                    Ok(())
                },
            )?;
            Ok::<_, crate::audio::AudioError>((created, secs))
        })
        .await??;

        record.duration_secs = Some(total_secs);
        record.chunks = chunk_records;
        save_meeting_session(state_dir, record)?;
        return transcribe_pending_or_failed_chunks(
            renderer, asr, state_dir, record, ctx, asr_model, ui,
        )
        .await;
    }

    // Non-WAV audio formats (mp3, m4a, ogg, flac): preserve file & transcribe directly in one call.
    let (bytes, filename) = load_audio_file(audio_path)?;
    let saved_name = format!("chunk_0000_{}", sanitize_filename(&filename));
    write_private_file_atomic(&chunks_dir.join(&saved_name), &bytes, true)?;
    record.chunks.push(MeetingChunkRecord {
        index: 0,
        start_secs: 0.0,
        end_secs: 0.0,
        audio_filename: Some(saved_name),
        status: ChunkStatus::Pending,
        transcript: None,
        error: None,
    });
    save_meeting_session(state_dir, record)?;
    transcribe_pending_or_failed_chunks(renderer, asr, state_dir, record, ctx, asr_model, ui).await
}

fn sanitize_filename(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("audio.wav");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "audio.wav".to_string()
    } else {
        cleaned
    }
}

fn last_chars(text: &str, max: usize) -> String {
    let cleaned = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = cleaned.chars().collect();
    if chars.len() <= max {
        cleaned
    } else {
        format!("…{}", chars[chars.len() - max..].iter().collect::<String>())
    }
}

enum LiveRecordingResult {
    Finished {
        capture: ChunkedCaptureSummary,
        bookmarks: Vec<MeetingBookmark>,
    },
    Discarded,
}

/// Whether a meeting recording must end without the user asking: a termination signal, the length
/// cap, or a microphone that stopped working.
fn meeting_capture_must_stop(capture: &ChunkedAudioCapture) -> bool {
    termination_requested() || capture.is_limit_hit() || capture.microphone_lost()
}

/// Warnings about how a live meeting recording went, for the meeting record.
fn live_capture_warnings(capture: &ChunkedCaptureSummary, max_duration_secs: u64) -> Vec<String> {
    let mut warns = Vec::new();
    if capture.truncated_by_limit {
        warns.push(format!(
            "recording stopped at {max_duration_secs}s meeting safety limit"
        ));
    }
    match (&capture.stream_error, capture.microphone_lost) {
        (Some(se), true) => warns.push(format!(
            "recording stopped early because the microphone stopped working ({se}); the {} recorded until then were kept",
            format_human_duration(capture.active_secs)
        )),
        (Some(se), false) => warns.push(format!("mic warning: {se}")),
        (None, _) => {}
    }
    if capture.lost_secs > 0.0 {
        warns.push(format!(
            "{:.1}s of audio could not be saved because the chunk writer had stopped",
            capture.lost_secs
        ));
    } else if capture.handoff_overrun {
        warns.push(
            "writing audio chunks to disk fell behind during the recording; the audio was held in memory until it caught up, and none was lost".to_string(),
        );
    }
    warns
}

/// Esc or Ctrl-C, the keys that ask before discarding a meeting recording, other than a release.
fn is_meeting_cancel_key(key: &KeyEvent) -> bool {
    key.kind != KeyEventKind::Release
        && matches!(
            (key.code, key.modifiers),
            (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL)
        )
}

/// What a key press does while the "Press Esc again to discard recording" notice shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfirmDiscardKey {
    Discard,
    Finish,
    /// A cancel key inside [`HELD_KEY_GAP`](crate::HELD_KEY_GAP) of the previous one: the same key held down, so the
    /// notice stays and nothing is discarded.
    StillHeld,
    Dismiss,
}

/// Decide a key press while the discard notice shows. Esc or Ctrl-C discards only as a separate
/// press, more than [`HELD_KEY_GAP`](crate::HELD_KEY_GAP) after the previous Esc / Ctrl-C event
/// (`since_previous_cancel_key`), so holding the key that showed the notice does not discard.
/// Enter finishes and saves; any other key dismisses the notice.
fn confirm_discard_key(
    key: &KeyEvent,
    since_previous_cancel_key: Option<Duration>,
) -> ConfirmDiscardKey {
    if is_meeting_cancel_key(key) {
        if is_separate_press(since_previous_cancel_key) {
            ConfirmDiscardKey::Discard
        } else {
            ConfirmDiscardKey::StillHeld
        }
    } else if key.code == KeyCode::Enter {
        ConfirmDiscardKey::Finish
    } else {
        ConfirmDiscardKey::Dismiss
    }
}

#[allow(clippy::too_many_arguments)]
fn run_live_meeting_recording_loop(
    renderer: &mut InlineRenderer,
    capture: ChunkedAudioCapture,
    level_rx: &mut mpsc::UnboundedReceiver<crate::audio::AudioLevel>,
    ctx: &ResolvedContext,
    title: &str,
    live_transcribe: bool,
    progress: &Arc<Mutex<LiveProgress>>,
    ui: UiContext,
) -> anyhow::Result<LiveRecordingResult> {
    let wave_width = responsive_waveform_width(ui.current_width());
    let mut meter = WaveformMeter::new(wave_width);
    let repo_badge = ctx.badge_label();
    let started_at = Instant::now();
    let mut paused_duration = Duration::ZERO;
    let mut pause_started: Option<Instant> = None;
    let mut bookmarks: Vec<MeetingBookmark> = Vec::new();
    // `(offset_secs, draft_text)`: the offset is taken when note entry opens, not when it ends.
    let mut bookmark_input: Option<(f64, String)> = None;
    let mut confirm_discard = false;
    let mut last_cancel_key = LastCancelKey::default();
    let mut status_flash: Option<(String, Instant)> = None;

    if !ui.is_tty {
        eprintln!("Recording meeting… press Enter to finish or send SIGTERM/Ctrl+C.");
        let stdin_done = Arc::new(AtomicBool::new(false));
        let mut stdin_reader_started = false;
        loop {
            if stdin_done.load(Ordering::Relaxed) || meeting_capture_must_stop(&capture) {
                let capture = capture.stop();
                if capture.microphone_lost {
                    eprintln!("Recording stopped: the microphone stopped working.");
                }
                return Ok(LiveRecordingResult::Finished { capture, bookmarks });
            }
            if !stdin_reader_started {
                stdin_reader_started = true;
                let done_clone = Arc::clone(&stdin_done);
                std::thread::spawn(move || {
                    let mut line = String::new();
                    let _ = io::stdin().read_line(&mut line);
                    done_clone.store(true, Ordering::Relaxed);
                });
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    let mut rendered_static = false;
    loop {
        if meeting_capture_must_stop(&capture) {
            return Ok(LiveRecordingResult::Finished {
                capture: capture.stop(),
                bookmarks,
            });
        }

        while let Ok(level) = level_rx.try_recv() {
            meter.push(level.rms, level.paused);
        }

        let paused = capture.is_paused();
        let active_elapsed = if let Some(ps) = pause_started {
            ps.saturating_duration_since(started_at)
                .saturating_sub(paused_duration)
        } else {
            started_at.elapsed().saturating_sub(paused_duration)
        };

        if let Some((_, ts)) = &status_flash
            && ts.elapsed() > Duration::from_secs(4)
        {
            status_flash = None;
        }

        let stream_warn = capture.stream_error();
        let p = progress.lock().map(|g| g.clone()).unwrap_or_default();

        if ui.animations || !rendered_static {
            let status_view = MeetingRecordingStatus {
                title,
                elapsed: active_elapsed,
                paused,
                live_transcribe,
                chunks_saved: p.chunks_saved,
                chunks_transcribed: p.chunks_transcribed,
                chunks_failed: p.chunks_failed,
                in_flight: p.in_flight,
                word_count: p.word_count,
                bookmark_count: bookmarks.len(),
                last_snippet: p.last_snippet.as_deref(),
                last_error: p.last_error.as_deref(),
                stream_warning: stream_warn.as_deref(),
                disk_writer_behind: capture.handoff_overrun(),
                bookmark_input: bookmark_input.as_ref().map(|(_, s)| s.as_str()),
                confirm_discard,
                flash_message: status_flash.as_ref().map(|(m, _)| m.as_str()),
            };
            let frame = render_meeting_recording_frame(
                &meter,
                &status_view,
                repo_badge.as_deref(),
                ui.color,
            );
            renderer.render(&frame)?;
            rendered_static = true;
        }

        if event::poll(Duration::from_millis(33))? {
            let key = match event::read()? {
                Event::Key(key) => key,
                Event::Resize(cols, rows) => {
                    meter.set_width(responsive_waveform_width(usable_size(cols, rows).0));
                    rendered_static = false;
                    continue;
                }
                _ => continue,
            };
            let since_previous_cancel_key =
                last_cancel_key.since_previous(is_meeting_cancel_key(&key), Instant::now());
            // Bookmark note entry; recording continues meanwhile.
            if let Some((captured_offset, ref mut draft)) = bookmark_input {
                if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                    continue;
                }
                match (key.code, key.modifiers) {
                    (KeyCode::Enter, _) if key.kind == KeyEventKind::Press => {
                        let note = draft.trim().to_string();
                        bookmarks.push(MeetingBookmark {
                            offset_secs: captured_offset,
                            note: (!note.is_empty()).then_some(note.clone()),
                        });
                        let ts = format_offset_ts(captured_offset);
                        let label = if note.is_empty() {
                            format!("★ Bookmarked {ts}")
                        } else {
                            format!("★ Bookmarked {ts}: {note}")
                        };
                        status_flash = Some((label, Instant::now()));
                        bookmark_input = None;
                        rendered_static = false;
                    }
                    (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                        bookmark_input = None;
                        rendered_static = false;
                    }
                    (KeyCode::Backspace, _) => {
                        draft.pop();
                        rendered_static = false;
                    }
                    (KeyCode::Char(c), mods)
                        if !mods.contains(KeyModifiers::CONTROL)
                            && !mods.contains(KeyModifiers::ALT)
                            && draft.chars().count() < 120 =>
                    {
                        draft.push(c);
                        rendered_static = false;
                    }
                    _ => {}
                }
                continue;
            }

            // Controls and discarding act on presses only. Most terminals report a held key's
            // auto-repeats as presses too; the confirmation below tells those apart by timing.
            if key.kind != KeyEventKind::Press {
                continue;
            }

            // Recordings of 10 s or more need a second, separate Esc / Ctrl-C to discard.
            if confirm_discard {
                match confirm_discard_key(&key, since_previous_cancel_key) {
                    ConfirmDiscardKey::Discard => {
                        capture.cancel();
                        return Ok(LiveRecordingResult::Discarded);
                    }
                    ConfirmDiscardKey::Finish => {
                        return Ok(LiveRecordingResult::Finished {
                            capture: capture.stop(),
                            bookmarks,
                        });
                    }
                    ConfirmDiscardKey::StillHeld => {}
                    ConfirmDiscardKey::Dismiss => {
                        confirm_discard = false;
                        rendered_static = false;
                    }
                }
                continue;
            }

            match (key.code, key.modifiers) {
                (KeyCode::Enter, _) => {
                    return Ok(LiveRecordingResult::Finished {
                        capture: capture.stop(),
                        bookmarks,
                    });
                }
                (KeyCode::Char(' '), _) => {
                    let now_paused = capture.toggle_pause();
                    rendered_static = false;
                    if now_paused {
                        pause_started = Some(Instant::now());
                    } else if let Some(ps) = pause_started.take() {
                        paused_duration += ps.elapsed();
                    }
                }
                (KeyCode::Char('m'), KeyModifiers::NONE) => {
                    let offset = active_elapsed.as_secs_f64();
                    bookmarks.push(MeetingBookmark {
                        offset_secs: offset,
                        note: None,
                    });
                    status_flash = Some((
                        format!("★ Bookmarked {}", format_offset_ts(offset)),
                        Instant::now(),
                    ));
                    rendered_static = false;
                }
                (KeyCode::Char('M'), _) | (KeyCode::Char('b'), _) | (KeyCode::Char('B'), _) => {
                    bookmark_input = Some((active_elapsed.as_secs_f64(), String::new()));
                    rendered_static = false;
                }
                (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                    if active_elapsed < Duration::from_secs(10) {
                        capture.cancel();
                        return Ok(LiveRecordingResult::Discarded);
                    }
                    confirm_discard = true;
                    rendered_static = false;
                }
                _ => {}
            }
        }
    }
}

/// Rebuild any missing chunk records by scanning `chunks/chunk_*` on disk (crash recovery).
fn rebuild_orphan_chunks_if_needed(state_dir: &Path, record: &mut MeetingRecord) {
    let chunks_dir = session_chunks_dir(state_dir, &record.id);
    let Ok(entries) = fs::read_dir(&chunks_dir) else {
        return;
    };
    let existing: std::collections::HashSet<String> = record
        .chunks
        .iter()
        .filter_map(|c| c.audio_filename.clone())
        .collect();
    let mut files: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if fs::symlink_metadata(&p)
                .map(|m| m.file_type().is_symlink() || !m.is_file())
                .unwrap_or(true)
            {
                return None;
            }
            let name = p.file_name()?.to_str()?.to_string();
            (is_safe_single_component(&name)
                && name.starts_with("chunk_")
                && !existing.contains(&name))
            .then_some(name)
        })
        .collect();
    if files.is_empty() {
        return;
    }
    files.sort();
    let mut next_idx = record.chunks.iter().map(|c| c.index + 1).max().unwrap_or(0);
    for fname in files {
        let parsed_idx = fname
            .strip_prefix("chunk_")
            .and_then(|s| s.split('.').next())
            .and_then(|num| num.parse::<usize>().ok());
        let idx = match parsed_idx {
            Some(n) if !record.chunks.iter().any(|c| c.index == n) => n,
            _ => {
                let n = next_idx;
                next_idx += 1;
                n
            }
        };
        record.chunks.push(MeetingChunkRecord {
            index: idx,
            start_secs: 0.0,
            end_secs: 0.0,
            audio_filename: Some(fname),
            status: ChunkStatus::Pending,
            transcript: None,
            error: None,
        });
    }
    record.chunks.sort_by_key(|c| c.index);
}

/// Transcribe all `Pending` and `Failed` chunks in `record` sequentially with prompt continuity.
/// Returns `Ok(true)` if cancelled mid-way by user keypress, `Ok(false)` when finished.
async fn transcribe_pending_or_failed_chunks(
    renderer: &mut InlineRenderer,
    asr: &AsrClient,
    state_dir: &Path,
    record: &mut MeetingRecord,
    ctx: &ResolvedContext,
    asr_model: &str,
    ui: UiContext,
) -> anyhow::Result<bool> {
    let total_chunks = record.chunks.len();
    if total_chunks == 0 {
        return Ok(false);
    }

    let needs_work = record
        .chunks
        .iter()
        .any(|c| matches!(c.status, ChunkStatus::Pending | ChunkStatus::Failed));
    if !needs_work {
        return Ok(false);
    }

    let chunks_dir = session_chunks_dir(state_dir, &record.id);
    let started = Instant::now();
    let mut tick = 0usize;
    let mut previous_tail: Option<String> = None;

    for idx in 0..total_chunks {
        if record.chunks[idx].status == ChunkStatus::Transcribed {
            previous_tail = record.chunks[idx].transcript.clone();
            continue;
        }
        if record.chunks[idx].status == ChunkStatus::Silent {
            continue;
        }

        let Some(wav_name) = record.chunks[idx].audio_filename.clone() else {
            continue;
        };
        if !is_safe_single_component(&wav_name) {
            record.chunks[idx].status = ChunkStatus::Failed;
            record.chunks[idx].error = Some("invalid chunk filename".to_string());
            continue;
        }
        let wav_path = chunks_dir.join(&wav_name);
        if fs::symlink_metadata(&wav_path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            record.chunks[idx].status = ChunkStatus::Failed;
            record.chunks[idx].error = Some("refusing symlinked chunk file".to_string());
            continue;
        }
        let Ok(bytes) = fs::read(&wav_path) else {
            record.chunks[idx].status = ChunkStatus::Failed;
            record.chunks[idx].error = Some(format!("missing audio chunk {}", wav_path.display()));
            continue;
        };

        let prompt = AsrClient::format_meeting_prompt(
            &ctx.vocabulary,
            &record.attendees,
            previous_tail.as_deref(),
        );

        let done_count = record
            .chunks
            .iter()
            .filter(|c| matches!(c.status, ChunkStatus::Transcribed | ChunkStatus::Silent))
            .count();

        let initial = render_meeting_transcribing_frame(
            tick,
            done_count,
            total_chunks,
            asr_model,
            started.elapsed(),
            ctx.badge_label().as_deref(),
            ui.color,
            ui.animations,
        );
        let _ = renderer.render(&initial);

        let mut fut = Box::pin(asr.transcribe_with_prompt(bytes, &wav_name, prompt.as_deref()));
        let mut interval = tokio::time::interval(Duration::from_millis(80));
        interval.tick().await;

        let res = loop {
            tokio::select! {
                r = &mut fut => break r,
                _ = interval.tick() => {
                    if poll_cancel_key(ui) {
                        record.transcript = assemble_chunks_transcript(&record.chunks);
                        record.updated_at = Utc::now();
                        let _ = save_meeting_session(state_dir, record);
                        return Ok(true);
                    }
                    if ui.animations {
                        tick = tick.wrapping_add(1);
                        let frame = render_meeting_transcribing_frame(
                            tick,
                            done_count,
                            total_chunks,
                            asr_model,
                            started.elapsed(),
                            ctx.badge_label().as_deref(),
                            ui.color,
                            true,
                        );
                        let _ = renderer.render(&frame);
                    }
                }
            }
        };

        match res {
            Ok(text) => {
                previous_tail = Some(text.clone());
                record.chunks[idx].status = ChunkStatus::Transcribed;
                record.chunks[idx].transcript = Some(text);
                record.chunks[idx].error = None;
            }
            Err(err) => {
                record.chunks[idx].status = ChunkStatus::Failed;
                record.chunks[idx].error = Some(err.to_string());
            }
        }
        record.transcript = assemble_chunks_transcript(&record.chunks);
        record.updated_at = Utc::now();
        save_meeting_session(state_dir, record)?;
    }

    Ok(false)
}

fn finalize_chunks_and_cleanup(
    state_dir: &Path,
    record: &mut MeetingRecord,
    keep_audio: bool,
) -> anyhow::Result<()> {
    record.transcript = assemble_chunks_transcript(&record.chunks);
    let failed_count = record
        .chunks
        .iter()
        .filter(|c| c.status == ChunkStatus::Failed)
        .count();
    let transcribed_count = record
        .chunks
        .iter()
        .filter(|c| c.status == ChunkStatus::Transcribed)
        .count();

    if failed_count > 0 {
        record.status = MeetingStatus::PartialAsrError;
        let msg = format!(
            "{failed_count} of {} audio chunk(s) failed ASR and were preserved on disk (recover with `taskvoice meeting reprocess {}`)",
            record.chunks.len(),
            record.id
        );
        record.warning = Some(match record.warning.take() {
            Some(prev) => format!("{prev}; {msg}"),
            None => msg,
        });
        record.updated_at = Utc::now();
        save_meeting_session(state_dir, record)?;
        if transcribed_count == 0 {
            let first_err = record
                .chunks
                .iter()
                .find_map(|c| c.error.as_deref())
                .unwrap_or("ASR failed");
            bail!(
                "transcription failed for all audio chunks ({first_err}); audio preserved in session {} (run `taskvoice meeting reprocess {}`)",
                record.id,
                record.id
            );
        }
        return Ok(());
    }

    if record.transcript.trim().is_empty() {
        record.status = MeetingStatus::Transcribed;
        save_meeting_session(state_dir, record)?;
        bail!("nothing heard (all recorded audio chunks were silent)");
    }

    record.status = MeetingStatus::Transcribed;

    // Delete chunk audio once every chunk transcribed cleanly, unless the caller or the session's
    // stored preference keeps it (`None` keeps it).
    let effective_keep = keep_audio || record.keep_audio.unwrap_or(true);
    if !effective_keep {
        let chunks_dir = session_chunks_dir(state_dir, &record.id);
        for c in &mut record.chunks {
            if let Some(fname) = c.audio_filename.take()
                && is_safe_single_component(&fname)
            {
                let p = chunks_dir.join(fname);
                if !fs::symlink_metadata(&p)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(true)
                {
                    let _ = fs::remove_file(p);
                }
            }
        }
        let _ = fs::remove_dir(&chunks_dir);
    }

    record.updated_at = Utc::now();
    save_meeting_session(state_dir, record)?;
    Ok(())
}

fn is_fallback_meeting_analysis(analysis: &MeetingAnalysis) -> bool {
    analysis
        .summary
        .contains("LLM summarization was unavailable.")
        && analysis.key_decisions.is_empty()
        && analysis.discussion_topics.is_empty()
        && analysis.open_questions.is_empty()
        && analysis.items.is_empty()
}

fn has_prior_good_summary(record: &MeetingRecord) -> bool {
    record.status != MeetingStatus::LlmFallback
        && record
            .analysis
            .as_ref()
            .is_some_and(|a| !is_fallback_meeting_analysis(a))
}

#[allow(clippy::too_many_arguments)]
async fn summarize_review_and_commit_meeting(
    renderer: &mut InlineRenderer,
    guard: &mut TerminalGuard,
    cfg: &Config,
    llm: &LlmClient,
    tw: &TaskwarriorClient,
    state_dir: &Path,
    cwd: &Path,
    ctx: &ResolvedContext,
    record: &mut MeetingRecord,
    title_hint: Option<&str>,
    explicit_output: Option<&Path>,
    no_tasks: bool,
    log_summary: bool,
    is_reprocess: bool,
    recommit: bool,
    mut metrics: RunMetrics,
    cli: &Cli,
    ui: UiContext,
    notify_enabled: bool,
) -> anyhow::Result<()> {
    // Anchor the LLM calendar to the meeting's creation time, so relative deadlines ("tomorrow",
    // "by Friday") resolve the same when the meeting is reprocessed later.
    let anchor_now = record.created_at.with_timezone(&Local);
    let prefetch_handle = spawn_workspace_prefetch_at(
        tw.clone(),
        ctx.clone(),
        cfg.behavior.default_due_time.clone(),
        anchor_now,
    );

    let repo_badge = ctx.badge_label();
    let word_count = record.transcript.split_whitespace().count();
    let started = Instant::now();
    let mut tick = 0usize;

    let initial = render_meeting_summarizing_frame(
        0,
        word_count,
        &cfg.llm.model,
        Duration::ZERO,
        repo_badge.as_deref(),
        ui.color,
        ui.animations,
    );
    let _ = renderer.render(&initial);

    let wait_snap_t0 = Instant::now();
    let prefetched = prefetch_handle.await?;
    metrics.ms.snapshot = Some(
        wait_snap_t0
            .elapsed()
            .as_millis()
            .min(prefetched.elapsed_ms as u128) as u64,
    );
    metrics.task_calls += prefetched.task_calls;
    let mut snapshot = prefetched.snapshot;
    snapshot.custom_instructions =
        merge_instructions(&[ctx.instructions.as_deref(), record.instructions.as_deref()]);
    let recent_findings = prefetched.recent_findings;

    let meeting_ctx = MeetingAnalysisContext {
        title_hint: title_hint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
        attendees: record.attendees.clone(),
        bookmarks: record.bookmarks.clone(),
        duration_secs: record.duration_secs,
    };

    let llm_t0 = Instant::now();
    let mut fut =
        Box::pin(llm.analyze_meeting_with_fallback(&record.transcript, &meeting_ctx, &snapshot));
    let mut interval = tokio::time::interval(Duration::from_millis(80));
    interval.tick().await;

    let outcome = loop {
        tokio::select! {
            res = &mut fut => break res,
            _ = interval.tick() => {
                if poll_cancel_key(ui) {
                    renderer.clear()?;
                    guard.restore();
                    record.updated_at = Utc::now();
                    let _ = save_meeting_session(state_dir, record);
                    if !cli.json {
                        eprintln!(
                            "{} Cancelled LLM summary. Transcript preserved (reprocess with `taskvoice meeting reprocess {}`).",
                            style::amber(ui.color, "⚠"),
                            record.id
                        );
                    }
                    return Ok(());
                }
                if ui.animations {
                    tick = tick.wrapping_add(1);
                    let frame = render_meeting_summarizing_frame(
                        tick,
                        word_count,
                        &cfg.llm.model,
                        started.elapsed(),
                        repo_badge.as_deref(),
                        ui.color,
                        true,
                    );
                    let _ = renderer.render(&frame);
                }
            }
        }
    };
    // Release the future's borrow of `record.transcript` before the record is updated below.
    drop(fut);
    metrics.ms.llm = Some(llm_t0.elapsed().as_millis() as u64);

    let had_prior_good_summary = is_reprocess && has_prior_good_summary(record);

    let (analysis, llm_warning) = match outcome {
        MeetingAnalysisOutcome::Analyzed {
            analysis,
            repaired,
            map_reduced: _,
            usage,
        } => {
            metrics.llm_repaired = repaired;
            metrics.prompt_tokens = usage.prompt_tokens;
            metrics.completion_tokens = usage.completion_tokens;
            if record.status != MeetingStatus::PartialAsrError {
                record.status = MeetingStatus::Summarized;
            }
            (analysis, None)
        }
        MeetingAnalysisOutcome::Fallback {
            analysis,
            warning,
            usage,
        } => {
            metrics.llm_fallback = true;
            metrics.prompt_tokens = usage.prompt_tokens;
            metrics.completion_tokens = usage.completion_tokens;
            if had_prior_good_summary {
                // An LLM outage during reprocess keeps the previous summary and Markdown note.
                renderer.clear()?;
                guard.restore();
                bail!(
                    "reprocess aborted ({warning}); preserved previous summary and Markdown export intact"
                );
            }
            if record.status != MeetingStatus::PartialAsrError {
                record.status = MeetingStatus::LlmFallback;
            }
            (analysis, Some(warning))
        }
    };

    record.title = analysis.title.clone();
    if let Some(ref w) = llm_warning {
        record.warning = Some(match record.warning.take() {
            Some(prev) => format!("{prev}; {w}"),
            None => w.clone(),
        });
    }
    record.analysis = Some(analysis.clone());
    record.updated_at = Utc::now();

    // Write the note to the directory fixed when the meeting was created (or its saved
    // markdown_path), so `reprocess` from another repository does not write into that one.
    let default_state_meetings = state_dir.join("meetings");
    let target_dir = record
        .source_meetings_dir
        .clone()
        .unwrap_or_else(|| resolve_meetings_output_dir(cfg, ctx, state_dir));
    let private_default = explicit_output.is_none() && target_dir == default_state_meetings;
    let repo_root_guard = if !is_reprocess {
        ctx.meetings_dir.as_ref().and(ctx.repo_root.as_deref())
    } else {
        None
    };

    let md_path = write_meeting_markdown(
        record,
        cwd,
        &target_dir,
        explicit_output,
        repo_root_guard,
        private_default,
    )?;
    record.markdown_path = Some(md_path.clone());
    save_meeting_session(state_dir, record)?;

    // Clear the spinner before printing the permanent Meeting Summary card.
    renderer.clear()?;

    if !cli.json {
        let card = render_meeting_summary_card(record, &md_path, ui.stdout_color);
        println!("{card}");
    }

    let mut proposed_items = analysis.items.clone();
    if log_summary && !analysis.summary.trim().is_empty() {
        let summary_desc = format!("{}: {}", analysis.title, analysis.summary);
        proposed_items.push(StructuredItem {
            kind: ItemKind::Finding,
            description: summary_desc,
            target: None,
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec!["meeting".to_string()],
        });
    }

    let already_committed_skip = is_reprocess && !record.committed_uuids.is_empty() && !recommit;
    if already_committed_skip && !no_tasks && !proposed_items.is_empty() && !cli.json {
        eprintln!(
            "{}",
            style::dim(
                ui.color,
                &format!(
                    "  Skipped Taskwarrior commit ({} task(s) already committed for this meeting; pass `--recommit` to re-run).",
                    record.committed_uuids.len()
                )
            )
        );
    }

    let md_label = md_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("meeting.md");
    let provenance = format!("meeting: {} ({md_label})", record.title);

    // After an LLM fallback there is no structured analysis (only the optional summary finding),
    // so whatever is committed counts as unreviewed, like other fallback output.
    let preview_review = if llm_warning.is_some() {
        CaptureReview::Unreviewed
    } else {
        CaptureReview::Confirmed
    };
    // Meetings never annotate tasks with the (long) meeting transcript; they link the note instead.
    let preview_opts = CommitOptions {
        source_annotation: Some(provenance.clone()),
        ..CommitOptions::for_capture(cfg, ctx, preview_review, None)
    };

    let mut committed_batch = None;
    if !no_tasks && !already_committed_skip && !proposed_items.is_empty() {
        let decision = review_items_interactive(
            renderer,
            guard,
            cfg,
            state_dir,
            ctx,
            proposed_items,
            &preview_opts,
            &snapshot.open_tasks,
            &recent_findings,
            None,
            record.warning.as_deref(),
            cli,
            ui,
            false,
            record.source != "transcript",
        )?;

        match decision {
            ReviewDecision::Commit {
                items: selected_items,
                review,
                ..
            } => {
                guard.restore();
                let review = if llm_warning.is_some() {
                    CaptureReview::Unreviewed
                } else {
                    review
                };
                let commit_opts = CommitOptions {
                    source_annotation: Some(provenance),
                    ..CommitOptions::for_capture(cfg, ctx, review, None)
                };
                let origin = CaptureOrigin {
                    project: ctx.project.clone(),
                    cwd: record
                        .source_cwd
                        .clone()
                        .or_else(|| ctx.repo_root.clone())
                        .unwrap_or_else(|| cwd.to_path_buf()),
                    instructions: record.instructions.clone(),
                    meeting_id: Some(record.id.clone()),
                };
                tw.reset_call_count();
                let commit_t0 = Instant::now();
                // Nothing is saved on total failure: the meeting session itself is the copy,
                // and `meeting reprocess` proposes its tasks again.
                let committed = commit_capture(
                    tw,
                    state_dir,
                    &selected_items,
                    &commit_opts,
                    "meeting",
                    &origin,
                    None,
                );
                metrics.ms.commit = Some(commit_t0.elapsed().as_millis() as u64);
                metrics.task_calls += tw.call_count();
                let batch = match committed {
                    Ok(batch) => batch,
                    Err(failure) => {
                        return Err(report_meeting_commit_failure(
                            renderer, state_dir, ctx, record, failure, metrics, cfg, cli, ui,
                        ));
                    }
                };
                metrics.items = batch.items.len();

                record.record_committed(&batch.items);
                record.updated_at = Utc::now();
                save_meeting_session(state_dir, record)?;

                let recent_perf = load_perf_records(state_dir);
                let preview = metrics.clone().into_record("ok");
                let perf_badge = format_receipt_perf_badge(&preview, &recent_perf, ui.stdout_color);
                renderer.clear()?;

                if !cli.json {
                    let receipt = render_permanent_receipt(
                        &batch.items,
                        &ctx.finding_tag,
                        Some(&perf_badge),
                        Local::now(),
                        ui.stdout_color,
                    );
                    println!("\n{receipt}");
                }

                let (title, body) = summarize_committed_items(&batch.items, ctx.project.as_deref());
                send_notification(notify_enabled, &title, &body);

                let sync_t0 = Instant::now();
                sync_markdown_warn(ctx, tw, cli, ui);
                metrics.ms.sync_md = Some(sync_t0.elapsed().as_millis() as u64);
                committed_batch = Some(batch);
            }
            ReviewDecision::Cancel | ReviewDecision::ReRecord => {
                renderer.clear()?;
                guard.restore();
                if !cli.json {
                    eprintln!(
                        "{}",
                        style::dim(
                            ui.color,
                            "Skipped Taskwarrior commit (meeting summary Markdown remains saved)."
                        )
                    );
                }
            }
        }
    } else {
        guard.restore();
        send_notification(
            notify_enabled,
            &format!("taskvoice meeting · {}", record.title),
            &format!("Saved summary to {}", md_path.display()),
        );
    }

    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "meeting": record,
                "markdown_path": md_path,
                "committed_batch": committed_batch,
            }))?
        );
    }

    let final_record = metrics.into_record("ok");
    record_perf(state_dir, cfg.behavior.record_metrics, &final_record);
    if cli.timings && !cli.json {
        eprintln!("\n{}", format_timings_waterfall(&final_record, ui.color));
    }

    crate::kitty::handle_overlay_exit(cli.overlay, cfg.ui.overlay_exit, cli.plain);
    Ok(())
}

/// Record tasks committed outside the meeting flow (by `taskvoice retry` of a meeting's saved
/// remainder) in the meeting's session, so `meeting reprocess` does not propose them again.
pub(crate) fn record_committed_in_session(
    state_dir: &Path,
    meeting_id: &str,
    items: &[CommittedItem],
) -> anyhow::Result<()> {
    let mut record = load_meeting_session(state_dir, meeting_id)?;
    record.record_committed(items);
    record.updated_at = Utc::now();
    save_meeting_session(state_dir, &record)
}

/// After a meeting commit failed: record in the session what did reach Taskwarrior, show it, and
/// build the error that says what was not committed and how to recover.
#[allow(clippy::too_many_arguments)]
fn report_meeting_commit_failure(
    renderer: &mut InlineRenderer,
    state_dir: &Path,
    ctx: &ResolvedContext,
    record: &mut MeetingRecord,
    failure: CaptureCommitFailure,
    metrics: RunMetrics,
    cfg: &Config,
    cli: &Cli,
    ui: UiContext,
) -> anyhow::Error {
    let committed = failure.committed_items().to_vec();
    record.record_committed(&committed);
    record.updated_at = Utc::now();
    let session_saved = save_meeting_session(state_dir, record);

    let outcome = if committed.is_empty() {
        "commit_error"
    } else {
        "commit_partial_error"
    };
    record_perf(
        state_dir,
        cfg.behavior.record_metrics,
        &metrics.into_record(outcome),
    );

    let _ = renderer.clear();
    if !cli.json && !committed.is_empty() {
        let receipt = render_permanent_receipt(
            &committed,
            &ctx.finding_tag,
            None,
            Local::now(),
            ui.stdout_color,
        );
        println!("\n{receipt}");
    }

    let id = &record.id;
    let n = committed.len();
    let recovery = match session_saved {
        _ if committed.is_empty() => format!(
            "meeting `{id}`: no tasks were committed; the summary is saved (run `taskvoice meeting reprocess {id}` to propose the tasks again)"
        ),
        Ok(()) => format!(
            "meeting `{id}`: {n} task(s) were committed and recorded in the session, so `taskvoice meeting reprocess {id}` will not create them again"
        ),
        Err(e) => format!(
            "meeting `{id}`: {n} task(s) were committed, but the session could NOT be updated ({e}); `taskvoice meeting reprocess {id}` would propose them again"
        ),
    };
    anyhow::Error::new(failure).context(recovery)
}

fn run_meeting_list(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &MeetingListArgs,
    cli: &Cli,
    ui: UiContext,
) -> anyhow::Result<()> {
    let ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, false);
    emit_context_warning(&ctx, cli, ui);

    let scope_project = if args.all {
        None
    } else {
        ctx.project.as_deref()
    };
    let entries = list_meeting_entries(state_dir, scope_project, args.limit);

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(());
    }

    let scope_label = scope_project.unwrap_or("all projects");
    println!(
        "{}",
        render_meetings_table(
            &entries,
            scope_label,
            scope_project.is_none(),
            ui.stdout_color
        )
    );
    Ok(())
}

fn run_meeting_show(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &MeetingShowArgs,
    cli: &Cli,
    ui: UiContext,
) -> anyhow::Result<()> {
    let ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, false);
    let scope_project = if args.all {
        None
    } else {
        ctx.project.as_deref()
    };
    let record = load_meeting_session_scoped(state_dir, &args.id, scope_project)?;
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&record)?);
        return Ok(());
    }
    let md = render_meeting_markdown(&record, args.transcript);
    if args.raw || !ui.stdout_color {
        print!("{md}");
    } else {
        let scope = record.project.as_deref().unwrap_or("global");
        println!("{}", render_markdown_answer(&md, scope, true));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_meeting_reprocess(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &MeetingReprocessArgs,
    cli: &Cli,
    ui: UiContext,
    notify_enabled: bool,
    process_start: Instant,
) -> anyhow::Result<()> {
    let mut metrics = RunMetrics::new("meeting_reprocess", process_start);
    metrics.asr_model = Some(cfg.asr.model.clone());
    metrics.llm_model = Some(cfg.llm.model.clone());

    let lookup_ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, false);
    let lookup_scope = if args.all {
        None
    } else {
        lookup_ctx.project.as_deref()
    };
    let mut record = load_meeting_session_scoped(state_dir, &args.id, lookup_scope)?;

    // Sanitize explicit `--project` override if provided.
    if let Some(ref raw_proj) = cli.project {
        let Some(clean) = sanitize_project(raw_proj) else {
            bail!("invalid project name `{raw_proj}`");
        };
        record.project = Some(clean);
    }

    // Resolve context in the originating workspace (`source_cwd`) when it still exists, so
    // reprocessing from another repository uses the meeting's own vocabulary and `meetings_dir`.
    let effective_cwd = record
        .source_cwd
        .as_deref()
        .filter(|p| p.is_dir())
        .unwrap_or(cwd);
    let explicit_project = record.project.as_deref();
    let ctx = resolve_context(
        cfg,
        effective_cwd,
        state_dir,
        explicit_project,
        false,
        false,
    );
    emit_context_warning(&ctx, cli, ui);
    metrics.project = ctx.project.clone();

    if !args.attendees.is_empty() {
        record.attendees = parse_attendees(&args.attendees);
    }
    if let Some(inst) = cli
        .instructions
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        record.instructions = Some(inst.to_string());
    }
    record.warning = None;

    // Recover orphan WAV chunks if a prior interruption wiped the chunk index.
    rebuild_orphan_chunks_if_needed(state_dir, &mut record);

    let http_timeout = cfg
        .asr
        .timeout_secs
        .max(cfg.llm.timeout_secs)
        .max(cfg.meeting.llm_timeout_secs);
    let shared_http = build_http_client(http_timeout)?;
    let asr = AsrClient::with_http_client(cfg.asr.clone(), shared_http.clone());
    let llm = LlmClient::with_http_client(cfg.llm.clone(), shared_http)
        .with_timeout_secs(cfg.meeting.llm_timeout_secs);
    let tw = TaskwarriorClient::default();

    let mut renderer = InlineRenderer::new(ui);
    let mut guard = TerminalGuard::enter(ui)?;

    // Retry any Pending or Failed ASR chunks if audio chunks still exist on disk.
    let has_pending_chunks = record
        .chunks
        .iter()
        .any(|c| matches!(c.status, ChunkStatus::Pending | ChunkStatus::Failed));
    if has_pending_chunks {
        let asr_t0 = Instant::now();
        let cancelled = transcribe_pending_or_failed_chunks(
            &mut renderer,
            &asr,
            state_dir,
            &mut record,
            &ctx,
            &cfg.asr.model,
            ui,
        )
        .await?;
        if cancelled {
            renderer.clear()?;
            guard.restore();
            return Ok(());
        }
        metrics.ms.asr = Some(asr_t0.elapsed().as_millis() as u64);
        // The session's stored audio preference (`None` keeps audio) or the config keeps it.
        let keep_audio = record.keep_audio.unwrap_or(true) || cfg.meeting.keep_audio;
        finalize_chunks_and_cleanup(state_dir, &mut record, keep_audio)?;
    }

    // Rebuild transcript from transcribed chunks if top-level transcript is empty.
    if record.transcript.trim().is_empty() {
        record.transcript = assemble_chunks_transcript(&record.chunks);
    }
    if record.transcript.trim().is_empty() {
        renderer.clear()?;
        guard.restore();
        bail!("meeting `{}` has no transcript to summarize", record.id);
    }

    let title_hint = args.title.as_deref();
    summarize_review_and_commit_meeting(
        &mut renderer,
        &mut guard,
        cfg,
        &llm,
        &tw,
        state_dir,
        cwd,
        &ctx,
        &mut record,
        title_hint,
        args.output.as_deref(),
        args.no_tasks,
        args.log_summary,
        true,
        args.recommit,
        metrics,
        cli,
        ui,
        notify_enabled,
    )
    .await
}

fn run_meeting_delete(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &MeetingDeleteArgs,
    cli: &Cli,
    ui: UiContext,
) -> anyhow::Result<()> {
    let ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, false);
    let scope_project = if args.all {
        None
    } else {
        ctx.project.as_deref()
    };
    let target = load_meeting_session_scoped(state_dir, &args.id, scope_project)?;

    if !cli.yes {
        if !ui.can_prompt || cli.json {
            return Err(crate::ConfirmationRequired(format!(
                "refusing to delete meeting `{}` ({}) without confirmation in non-interactive mode (pass --yes)",
                target.id,
                sanitize_display_text(&target.title)
            ))
            .into());
        }
        eprint!(
            "Delete meeting `{}` ({})? [y/N]: ",
            target.id,
            sanitize_display_text(&target.title)
        );
        let _ = io::stderr().flush();
        let mut answer = String::new();
        let n = io::stdin().read_line(&mut answer)?;
        let trimmed = answer.trim().to_ascii_lowercase();
        if n == 0 || (trimmed != "y" && trimmed != "yes") {
            eprintln!("{}", style::dim(ui.color, "Cancelled."));
            return Ok(());
        }
    }

    let (deleted, md_deleted) =
        delete_meeting_session_scoped(state_dir, &target.id, scope_project, args.delete_markdown)?;
    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "deleted_id": deleted.id,
                "title": deleted.title,
                "markdown_deleted": md_deleted,
            }))?
        );
    } else {
        println!(
            "{} Deleted meeting {} ({})",
            style::green(ui.stdout_color, "✓"),
            deleted.id,
            sanitize_display_text(&deleted.title)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holding_esc_or_ctrl_c_never_confirms_discarding_a_meeting_recording() {
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        for key in [esc, ctrl_c] {
            for &(initial, interval) in &crate::HELD_KEY_TIMINGS {
                let times = crate::held_key_press_times(
                    Duration::from_millis(initial),
                    Duration::from_millis(interval),
                    Duration::from_secs(5),
                );
                // As the recording loop does: the first press shows the notice (recording longer
                // than 10 s), every later one goes through the confirmation.
                let start = Instant::now();
                let mut last = LastCancelKey::default();
                last.since_previous(true, start);
                for &at in &times[1..] {
                    let since = last.since_previous(is_meeting_cancel_key(&key), start + at);
                    assert_eq!(
                        confirm_discard_key(&key, since),
                        ConfirmDiscardKey::StillHeld,
                        "{key:?} at {at:?}"
                    );
                }
                // Released, then pressed again after a pause: discarded.
                let again = *times.last().unwrap() + crate::HELD_KEY_GAP + Duration::from_millis(1);
                let since = last.since_previous(true, start + again);
                assert_eq!(confirm_discard_key(&key, since), ConfirmDiscardKey::Discard);
            }
        }

        // A quick second tap inside the gap keeps the notice; a separate press discards.
        let ms = Duration::from_millis;
        assert_eq!(
            confirm_discard_key(&esc, Some(ms(250))),
            ConfirmDiscardKey::StillHeld
        );
        assert_eq!(
            confirm_discard_key(&esc, Some(crate::HELD_KEY_GAP + ms(1))),
            ConfirmDiscardKey::Discard
        );
        assert_eq!(confirm_discard_key(&esc, None), ConfirmDiscardKey::Discard);
        // Enter still finishes and other keys still dismiss, whatever the timing.
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let space = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE);
        assert_eq!(
            confirm_discard_key(&enter, Some(ms(10))),
            ConfirmDiscardKey::Finish
        );
        assert_eq!(
            confirm_discard_key(&space, Some(ms(10))),
            ConfirmDiscardKey::Dismiss
        );
        // A plain `c` is not a cancel key.
        let c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE);
        assert!(!is_meeting_cancel_key(&c));
        assert_eq!(
            confirm_discard_key(&c, Some(ms(10))),
            ConfirmDiscardKey::Dismiss
        );
    }
    use crate::llm::MeetingTopic;
    use crate::taskwarrior::Priority;
    use tempfile::TempDir;

    #[test]
    fn parse_attendees_splits_commas_and_deduplicates() {
        let raw = vec!["Alice, Bob ".into(), "bob".into(), "Charlie, ".into()];
        assert_eq!(parse_attendees(&raw), vec!["Alice", "Bob", "Charlie"]);
    }

    #[test]
    fn slugify_and_offset_formatting_are_clean() {
        assert_eq!(
            slugify_title("Weekly ML Sync: FlashAttention-3 / RoPE!"),
            "weekly-ml-sync-flashattention-3-rope"
        );
        assert_eq!(slugify_title("   !!!  "), "meeting");
        assert_eq!(format_offset_ts(65.0), "01:05");
        assert_eq!(format_offset_ts(3725.0), "01:02:05");
        assert_eq!(format_human_duration(45.0), "45s");
        assert_eq!(format_human_duration(754.0), "12m 34s");
        assert_eq!(format_human_duration(3900.0), "1h 05m");
    }

    #[test]
    fn session_persistence_lookup_markdown_and_delete_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        let md_dir = tmp.path().join("notes");

        let now = Utc::now();
        let mut rec = MeetingRecord {
            id: "20261206-120000-abc123".into(),
            created_at: now,
            updated_at: now,
            title: "ICML Architecture Sync".into(),
            project: Some("paper.icml".into()),
            attendees: vec!["Alice".into(), "Bob".into()],
            duration_secs: Some(1520.0),
            source: "mic".into(),
            status: MeetingStatus::Summarized,
            bookmarks: vec![MeetingBookmark {
                offset_secs: 420.0,
                note: Some("switch to cosine schedule".into()),
            }],
            chunks: vec![MeetingChunkRecord {
                index: 0,
                start_secs: 0.0,
                end_secs: 120.0,
                audio_filename: None,
                status: ChunkStatus::Transcribed,
                transcript: Some("Alice will run the ablation by Friday.".into()),
                error: None,
            }],
            transcript: "Alice will run the ablation by Friday.".into(),
            analysis: Some(MeetingAnalysis {
                title: "ICML Architecture Sync".into(),
                summary: "Aligned on cosine LR schedule and Friday ablation deadline.".into(),
                key_decisions: vec!["Adopt cosine LR schedule for all 7B runs".into()],
                discussion_topics: vec![MeetingTopic {
                    topic: "Training stability".into(),
                    bullets: vec!["Gradient spikes disappeared below lr=3e-4".into()],
                }],
                open_questions: vec!["Do we have 8xH100 quota for next week?".into()],
                items: vec![StructuredItem {
                    kind: ItemKind::Todo,
                    description: "[Alice] Run cosine ablation".into(),
                    target: None,
                    project: None,
                    due: Some("2026-12-11T23:59:59".into()),
                    wait: None,
                    priority: Some(Priority::H),
                    tags: vec!["ablation".into()],
                }],
            }),
            markdown_path: None,
            committed_task_count: 1,
            committed_uuids: vec![],
            warning: None,
            keep_audio: Some(false),
            source_cwd: None,
            source_meetings_dir: Some(md_dir.clone()),
            instructions: None,
        };

        let md_path = write_meeting_markdown(&rec, tmp.path(), &md_dir, None, None, false).unwrap();
        assert!(md_path.exists());
        assert!(md_path.is_absolute());
        rec.markdown_path = Some(md_path.clone());
        save_meeting_session(&state, &rec).unwrap();

        let md_text = fs::read_to_string(&md_path).unwrap();
        assert!(md_text.contains("# ICML Architecture Sync"));
        assert!(md_text.contains("## Executive Summary"));
        assert!(md_text.contains("Adopt cosine LR schedule"));
        assert!(md_text.contains("[Alice] Run cosine ablation"));
        assert!(md_text.contains("`[07:00]` switch to cosine schedule"));
        assert!(md_text.contains("## Transcript"));

        // Lookup by latest, exact ID, and prefix (a substring that is not a prefix does not match).
        assert_eq!(load_meeting_session(&state, "latest").unwrap().id, rec.id);
        assert_eq!(load_meeting_session(&state, "20261206").unwrap().id, rec.id);
        assert!(load_meeting_session(&state, "abc123").is_err());
        assert_eq!(list_meeting_sessions(&state, Some("paper"), 10).len(), 1);
        assert_eq!(
            list_meeting_sessions(&state, Some("paper-other"), 10).len(),
            0
        );

        // Delete by prefix removes session dir and optionally markdown
        delete_meeting_session(&state, "20261206", true).unwrap();
        assert!(list_meeting_sessions(&state, None, 10).is_empty());
        assert!(!md_path.exists());
    }

    #[tokio::test]
    async fn live_chunk_pipeline_persists_wav_immediately_and_survives_skip_asr_cancel() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let asr_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(250))
                    .set_body_json(serde_json::json!({"text": "Chunk zero transcribed"})),
            )
            .mount(&asr_server)
            .await;

        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        let now = Utc::now();
        let id = "20261206-150000-live01".to_string();
        let rec = MeetingRecord {
            id: id.clone(),
            created_at: now,
            updated_at: now,
            title: "Live Pipeline Test".into(),
            project: Some("paper".into()),
            attendees: vec!["Alice".into()],
            duration_secs: None,
            source: "mic".into(),
            status: MeetingStatus::Recording,
            bookmarks: vec![],
            chunks: vec![],
            transcript: String::new(),
            analysis: None,
            markdown_path: None,
            committed_task_count: 0,
            committed_uuids: vec![],
            warning: None,
            keep_audio: Some(true),
            source_cwd: None,
            source_meetings_dir: None,
            instructions: None,
        };
        save_meeting_session(&state, &rec).unwrap();

        let (tx, rx, _spent_buffers) = crate::audio::chunk_channel(16);
        let asr = AsrClient::new(crate::config::AsrConfig {
            base_url: format!("{}/v1", asr_server.uri()),
            ..Default::default()
        })
        .unwrap();

        let pipeline =
            spawn_live_chunk_pipeline(rx, asr, state.clone(), rec, vec!["RoPE".into()], true);

        let tone: Vec<f32> = (0..16_000).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
        tx.send(crate::audio::RawAudioChunk {
            index: 0,
            start_secs: 0.0,
            end_secs: 1.0,
            source_sample_rate: 16_000,
            target_sample_rate: 16_000,
            mono_samples: tone.clone(),
            peak_rms: 0.25,
        })
        .await
        .unwrap();

        // The disk spooler writes chunk_0000.wav and session.json while ASR is still sleeping.
        let chunk0_path = session_chunks_dir(&state, &id).join("chunk_0000.wav");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !chunk0_path.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            chunk0_path.exists(),
            "chunk_0000.wav must be persisted before recording stops"
        );

        // Send chunk 1 and flip `skip_asr` so chunk 1 is spooled to disk without ASR.
        pipeline.skip_asr.store(true, Ordering::Relaxed);
        tx.send(crate::audio::RawAudioChunk {
            index: 1,
            start_secs: 1.0,
            end_secs: 2.0,
            source_sample_rate: 16_000,
            target_sample_rate: 16_000,
            mono_samples: tone,
            peak_rms: 0.25,
        })
        .await
        .unwrap();
        drop(tx);

        pipeline.spool_handle.await.unwrap();
        pipeline.asr_handle.await.unwrap();

        let reloaded = load_meeting_session(&state, &id).unwrap();
        assert_eq!(reloaded.chunks.len(), 2);
        assert!(
            session_chunks_dir(&state, &id)
                .join("chunk_0001.wav")
                .exists()
        );
        assert_eq!(reloaded.chunks[1].status, ChunkStatus::Pending);

        // Also verify orphan chunk reconciliation recovers WAVs absent from `chunks`.
        let mut orphan_rec = reloaded;
        orphan_rec.chunks.pop();
        rebuild_orphan_chunks_if_needed(&state, &mut orphan_rec);
        assert_eq!(orphan_rec.chunks.len(), 2);
        assert_eq!(
            orphan_rec.chunks[1].audio_filename.as_deref(),
            Some("chunk_0001.wav")
        );
    }

    fn live_test_record(id: &str) -> MeetingRecord {
        let now = Utc::now();
        MeetingRecord {
            id: id.into(),
            created_at: now,
            updated_at: now,
            title: "Live Pipeline Test".into(),
            project: Some("paper".into()),
            attendees: vec![],
            duration_secs: None,
            source: "mic".into(),
            status: MeetingStatus::Recording,
            bookmarks: vec![],
            chunks: vec![],
            transcript: String::new(),
            analysis: None,
            markdown_path: None,
            committed_task_count: 0,
            committed_uuids: vec![],
            warning: None,
            keep_audio: Some(true),
            source_cwd: None,
            source_meetings_dir: None,
            instructions: None,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_pipeline_writes_every_chunk_to_disk_while_asr_lags_and_stop_returns_promptly() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Each transcription takes 20 times longer than recording a chunk does here, and there
        // are more chunks than the chunk queue and the former 8-slot ASR queue held together.
        const ASR_DELAY: Duration = Duration::from_millis(400);
        const CHUNK_PERIOD: Duration = Duration::from_millis(20);
        const CHUNKS: usize = 30;
        const RATE: u32 = 8_000;

        let asr_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(ASR_DELAY)
                    .set_body_json(serde_json::json!({"text": "words"})),
            )
            .mount(&asr_server)
            .await;
        let asr = AsrClient::new(crate::config::AsrConfig {
            base_url: format!("{}/v1", asr_server.uri()),
            ..Default::default()
        })
        .unwrap()
        .with_test_timing(crate::http::tests::FAST_RETRIES, Duration::from_secs(10));

        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        let rec = live_test_record("20261210-100000-slow01");
        save_meeting_session(&state, &rec).unwrap();

        let (capture, callback, _levels, chunks) =
            ChunkedAudioCapture::without_stream("Test Microphone".into(), 1, RATE, RATE, 15, None);
        let pipeline =
            spawn_live_chunk_pipeline(chunks, asr, state.clone(), rec.clone(), vec![], true);

        // Continuous sound: a chunk is handed over every 30 s of audio, i.e. every period here.
        let second = vec![0.3_f32; RATE as usize];
        for _ in 0..CHUNKS {
            for _ in 0..30 {
                callback.ingest(&second, |s| s);
            }
            tokio::time::sleep(CHUNK_PERIOD).await;
        }
        callback.ingest(&second[..RATE as usize / 2], |s| s);
        drop(callback);
        let fed = CHUNKS * 30 * RATE as usize + RATE as usize / 2;

        let stop_t0 = Instant::now();
        let summary = tokio::task::spawn_blocking(move || capture.stop())
            .await
            .unwrap();
        let stop_took = stop_t0.elapsed();
        pipeline.spool_handle.await.unwrap();
        let spooled_after = stop_t0.elapsed();

        // Transcribing everything would take CHUNKS × ASR_DELAY = 12 s.
        assert!(
            stop_took < Duration::from_secs(2),
            "stop waited {stop_took:?}"
        );
        assert!(
            spooled_after < Duration::from_secs(6),
            "spooler finished after {spooled_after:?}"
        );
        assert_eq!(summary.lost_secs, 0.0);
        assert_eq!(summary.active_secs, fed as f64 / RATE as f64);

        // Every chunk is on disk with a valid header, contiguous, and together they hold every
        // sample recorded.
        let record = pipeline.shared_record.lock().unwrap().clone();
        let chunks_dir = session_chunks_dir(&state, &record.id);
        let mut samples_on_disk = 0usize;
        let mut expected_start = 0.0;
        for (i, chunk) in record.chunks.iter().enumerate() {
            assert_eq!(chunk.index, i);
            assert_eq!(chunk.start_secs, expected_start);
            expected_start = chunk.end_secs;
            let name = chunk.audio_filename.as_deref().expect("chunk written");
            let reader = hound::WavReader::open(chunks_dir.join(name)).unwrap();
            assert_eq!(reader.spec().sample_rate, RATE);
            assert_eq!(reader.spec().channels, 1);
            samples_on_disk += reader.duration() as usize;
        }
        assert_eq!(samples_on_disk, fed, "no recorded sample may be dropped");
        assert!(record.chunks.len() > 16, "{} chunks", record.chunks.len());

        // Live ASR is far behind; the chunks it has not reached wait on disk as `Pending`, which
        // the post-recording pass and `meeting reprocess` transcribe.
        pipeline.skip_asr.store(true, Ordering::Relaxed);
        pipeline.asr_handle.await.unwrap();
        let reloaded = load_meeting_session(&state, &record.id).unwrap();
        assert_eq!(reloaded.chunks.len(), record.chunks.len());
        let pending = reloaded
            .chunks
            .iter()
            .filter(|c| c.status == ChunkStatus::Pending)
            .count();
        assert!(pending > 0, "the ASR worker cannot have kept up");
        assert!(
            reloaded
                .chunks
                .iter()
                .all(|c| matches!(c.status, ChunkStatus::Pending | ChunkStatus::Transcribed))
        );
    }

    #[test]
    fn a_lost_microphone_ends_the_meeting_recording_and_keeps_what_was_recorded() {
        let tmp = TempDir::new().unwrap();
        let cfg = Config::default();
        let ctx = resolve_context(&cfg, tmp.path(), tmp.path(), Some("paper"), false, false);
        let ui = UiContext::plain_for_tests(80);
        let mut renderer = InlineRenderer::new(ui);

        let (capture, callback, mut levels, mut chunks) = ChunkedAudioCapture::without_stream(
            "Test Microphone".into(),
            1,
            8_000,
            8_000,
            15,
            None,
        );
        // One second of speech, then the headset disappears.
        callback.ingest(&[0.3_f32; 8_000], |s| s);
        drop(callback);
        capture.report_stream_error_for_tests(cpal::StreamError::DeviceNotAvailable);

        let progress = Arc::new(Mutex::new(LiveProgress::default()));
        let t0 = Instant::now();
        let result = run_live_meeting_recording_loop(
            &mut renderer,
            capture,
            &mut levels,
            &ctx,
            "Sync",
            true,
            &progress,
            ui,
        )
        .unwrap();
        assert!(t0.elapsed() < Duration::from_secs(2));
        let LiveRecordingResult::Finished {
            capture: summary, ..
        } = result
        else {
            panic!("a lost microphone must not discard the meeting");
        };
        assert!(summary.microphone_lost);
        assert_eq!(summary.active_secs, 1.0);
        let last = chunks.blocking_recv().expect("the recorded second is kept");
        assert_eq!(last.mono_samples.len(), 8_000);
        assert!(chunks.blocking_recv().is_none());

        let warns = live_capture_warnings(&summary, 0);
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert!(
            warns[0].contains("microphone stopped working") && warns[0].contains("1s"),
            "{warns:?}"
        );

        let behind = ChunkedCaptureSummary {
            handoff_overrun: true,
            ..Default::default()
        };
        assert!(live_capture_warnings(&behind, 0)[0].contains("none was lost"));
        let lost = ChunkedCaptureSummary {
            handoff_overrun: true,
            lost_secs: 2.5,
            ..Default::default()
        };
        assert!(live_capture_warnings(&lost, 0)[0].contains("2.5s of audio could not be saved"));
    }

    #[test]
    fn meeting_markdown_isolation_concurrent_titles_and_scoped_lookup() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        let md_dir = tmp.path().join("notes");
        let now = Utc::now();

        let make_rec = |id: &str, project: &str, title: &str| MeetingRecord {
            id: id.into(),
            created_at: now,
            updated_at: now,
            title: title.into(),
            project: Some(project.into()),
            attendees: vec![],
            duration_secs: Some(60.0),
            source: "transcript".into(),
            status: MeetingStatus::Summarized,
            bookmarks: vec![],
            chunks: vec![],
            transcript: "hello".into(),
            analysis: None,
            markdown_path: None,
            committed_task_count: 0,
            committed_uuids: vec![],
            warning: None,
            keep_audio: Some(false),
            source_cwd: None,
            source_meetings_dir: Some(md_dir.clone()),
            instructions: None,
        };

        let mut rec_a = make_rec("20261206-100000-aaa111", "alpha", "Weekly Sync");
        let mut rec_b = make_rec("20261206-110000-bbb222", "beta", "Weekly Sync");

        // Relative output paths resolve against the `cwd` passed in, not the process directory.
        let rel = write_meeting_markdown(
            &rec_a,
            tmp.path(),
            Path::new("relative-notes"),
            Some(Path::new("relative-notes/sync.md")),
            None,
            true,
        )
        .unwrap();
        let canonical_tmp = tmp.path().canonicalize().unwrap();
        assert_eq!(rel, canonical_tmp.join("relative-notes/sync.md"));
        assert!(rel.exists());
        let rel_dir =
            write_meeting_markdown(&rec_a, tmp.path(), Path::new("rel-dir"), None, None, true)
                .unwrap();
        assert!(
            rel_dir.starts_with(canonical_tmp.join("rel-dir")),
            "{rel_dir:?}"
        );

        // Committing records the count and the UUIDs together, without duplicating UUIDs.
        let committed = |uuid: &str| crate::taskwarrior::CommittedItem {
            kind: crate::taskwarrior::CommittedKind::Todo,
            id: None,
            uuid: Some(uuid.into()),
            description: "t".into(),
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
            annotation: None,
            warning: None,
            prior_state: None,
        };
        let mut counted = rec_a.clone();
        counted.record_committed(&[committed("u1"), committed("u2")]);
        counted.record_committed(&[committed("u2")]);
        assert_eq!(counted.committed_task_count, 3);
        assert_eq!(counted.committed_uuids, ["u1", "u2"]);

        // Same title writes two distinct files without clobbering.
        let p1 = write_meeting_markdown(&rec_a, tmp.path(), &md_dir, None, None, true).unwrap();
        let p2 = write_meeting_markdown(&rec_b, tmp.path(), &md_dir, None, None, true).unwrap();
        assert_ne!(p1, p2);
        assert!(p1.exists() && p2.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&p1).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // A relative `markdown_path` from an older session is not deleted by `delete_meeting_session_scoped`.
        rec_a.markdown_path = Some(PathBuf::from("relative-notes.md"));
        rec_b.markdown_path = Some(p2.clone());
        save_meeting_session(&state, &rec_a).unwrap();
        save_meeting_session(&state, &rec_b).unwrap();

        // Scoped lookup isolates `latest` and prefix/exact IDs by project.
        assert_eq!(
            load_meeting_session_scoped(&state, "latest", Some("alpha"))
                .unwrap()
                .id,
            rec_a.id
        );
        assert!(load_meeting_session_scoped(&state, &rec_b.id, Some("alpha")).is_err());
        assert_eq!(
            load_meeting_session_scoped(&state, &rec_b.id, None)
                .unwrap()
                .id,
            rec_b.id
        );

        let err =
            delete_meeting_session_scoped(&state, &rec_a.id, Some("alpha"), true).unwrap_err();
        assert!(
            err.to_string().contains("relative markdown path"),
            "unexpected err: {err}"
        );
    }

    #[test]
    fn has_prior_good_summary_protects_partial_asr_and_recovered_sessions() {
        let now = Utc::now();
        let mut rec = MeetingRecord {
            id: "rec-good".into(),
            created_at: now,
            updated_at: now,
            title: "Sprint Sync".into(),
            project: Some("alpha".into()),
            attendees: vec![],
            duration_secs: Some(60.0),
            source: "audio".into(),
            status: MeetingStatus::Recording,
            bookmarks: vec![],
            chunks: vec![],
            transcript: "hello".into(),
            analysis: None,
            markdown_path: None,
            committed_task_count: 0,
            committed_uuids: vec![],
            warning: None,
            keep_audio: Some(false),
            source_cwd: None,
            source_meetings_dir: None,
            instructions: None,
        };
        assert!(!has_prior_good_summary(&rec));

        // Real summary with Summarized, PartialAsrError, or recovered Transcribed status.
        rec.analysis = Some(MeetingAnalysis {
            title: "Sprint Sync".into(),
            summary: "Aligned on release scope.".into(),
            key_decisions: vec!["Ship Friday".into()],
            discussion_topics: vec![],
            open_questions: vec![],
            items: vec![],
        });
        for status in [
            MeetingStatus::Summarized,
            MeetingStatus::PartialAsrError,
            MeetingStatus::Transcribed,
        ] {
            rec.status = status;
            assert!(
                has_prior_good_summary(&rec),
                "expected good summary to be preserved for status {status:?}"
            );
        }

        // LlmFallback status or fallback placeholder analysis is NOT a good summary.
        rec.status = MeetingStatus::LlmFallback;
        assert!(!has_prior_good_summary(&rec));

        rec.status = MeetingStatus::PartialAsrError;
        rec.analysis = Some(MeetingAnalysis {
            title: "Meeting Notes (2026-12-10 10:00)".into(),
            summary: "Raw transcript preserved (42 words); LLM summarization was unavailable. Re-run `taskvoice meeting reprocess` once your LLM is online.".into(),
            key_decisions: vec![],
            discussion_topics: vec![],
            open_questions: vec![],
            items: vec![],
        });
        assert!(!has_prior_good_summary(&rec));
    }
}
