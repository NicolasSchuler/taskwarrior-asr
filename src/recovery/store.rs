//! Failed input formats, sidecars and retry selection.
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, Local, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::StructuredItem;
use crate::state::format::{NewerFormat, ReadError, from_json, to_json_pretty};
use crate::state::{
    LockGuard, acquire_interruptible_lock, ensure_private_dir, try_acquire_exclusive_lock,
    write_private_file_atomic,
};

/// A capture saved in `failed/` after a failure, by how far processing got. `taskvoice inbox`
/// opens it, as `retry` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailedCapture {
    /// `.wav`: the recording; retry starts with transcription.
    AudioWav(PathBuf),
    /// `.txt`: the transcript; retry starts with structuring.
    Transcript(PathBuf),
    /// `.items.json` ([`FailedItemsPayload`]): the items a partially committed batch did not
    /// commit; retry goes straight to Review with only those.
    Items(PathBuf),
}

impl FailedCapture {
    pub fn path(&self) -> &Path {
        match self {
            Self::AudioWav(p) | Self::Transcript(p) | Self::Items(p) => p,
        }
    }

    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::AudioWav(_) => "audio",
            Self::Transcript(_) => "transcript",
            Self::Items(_) => "items",
        }
    }
}

/// Contents of a `failed/*.items.json` file (pretty JSON). Unlike the metadata sidecar, a file
/// that does not parse makes `retry` fail with the parse error rather than being skipped.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailedItemsPayload {
    pub items: Vec<StructuredItem>,
    /// The words the items were made from, when they were saved after Review: shown as the
    /// retry's transcript and its `retry --list` preview. Absent in files from 0.1.1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
}

/// Where processing of a capture stopped ([`FailedCaptureMeta::stage`]), serialized as the
/// strings earlier versions wrote. A stage this version does not know (a newer version wrote it)
/// is kept as [`CaptureStage::Other`] and written back unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum CaptureStage {
    /// `processing`: still in flight (the `meta.json` of `processing/<id>/`).
    Processing,
    /// `asr`: transcription failed; retry starts with it.
    Asr,
    /// `ask_asr`: the transcription of a spoken `taskvoice ask` question failed. Older versions
    /// know a question only by this stage, so it is still written for questions.
    AskAsr,
    /// `llm`: the language model could not structure the words.
    Llm,
    /// `review`: Review failed.
    Review,
    /// `commit`: Taskwarrior refused the capture and nothing was written.
    Commit,
    /// `commit_partial`: the items a partially committed batch did not commit.
    CommitPartial,
    /// `error`: an unexpected error, or an owner that let go of the capture unresolved.
    Error,
    /// `interrupted`: cut short by a termination signal, or its process died.
    Interrupted,
    /// `inbox`: waiting in the inbox for Review (see [`crate::recovery::inbox`]).
    Inbox,
    /// A stage a newer version wrote, kept as it was.
    Other(String),
}

impl CaptureStage {
    /// The step that failed, in words, for `inbox --list` and `retry --list`.
    pub fn failed_step(&self) -> &str {
        match self {
            Self::Processing => "still being processed",
            Self::Asr | Self::AskAsr => "the speech server could not transcribe it",
            Self::Llm => "the language model could not sort it into tasks",
            Self::Review => "Review failed",
            Self::Commit => "Taskwarrior refused it",
            Self::CommitPartial => "Taskwarrior saved only part of it",
            Self::Error => "an unexpected error",
            Self::Interrupted => "interrupted",
            Self::Inbox => "waiting in the inbox",
            Self::Other(stage) => stage,
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Processing => "processing",
            Self::Asr => "asr",
            Self::AskAsr => "ask_asr",
            Self::Llm => "llm",
            Self::Review => "review",
            Self::Commit => "commit",
            Self::CommitPartial => "commit_partial",
            Self::Error => "error",
            Self::Interrupted => "interrupted",
            Self::Inbox => "inbox",
            Self::Other(stage) => stage,
        }
    }
}

impl From<String> for CaptureStage {
    fn from(stage: String) -> Self {
        match stage.as_str() {
            "processing" => Self::Processing,
            "asr" => Self::Asr,
            "ask_asr" => Self::AskAsr,
            "llm" => Self::Llm,
            "review" => Self::Review,
            "commit" => Self::Commit,
            "commit_partial" => Self::CommitPartial,
            "error" => Self::Error,
            "interrupted" => Self::Interrupted,
            "inbox" => Self::Inbox,
            _ => Self::Other(stage),
        }
    }
}

impl From<&str> for CaptureStage {
    fn from(stage: &str) -> Self {
        Self::from(stage.to_string())
    }
}

impl From<CaptureStage> for String {
    fn from(stage: CaptureStage) -> Self {
        match stage {
            CaptureStage::Other(stage) => stage,
            known => known.as_str().to_string(),
        }
    }
}

impl PartialEq<&str> for CaptureStage {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl std::fmt::Display for CaptureStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a saved capture is for ([`FailedCaptureMeta::kind`]). Missing in captures saved by
/// taskvoice 0.1.1 or earlier, which are tasks unless their stage is [`CaptureStage::AskAsr`].
/// A kind this version does not know (a newer version wrote it) is kept as
/// [`CaptureKind::Other`] and never replayed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum CaptureKind {
    /// `tasks`: words to turn into tasks.
    #[default]
    Tasks,
    /// `question`: a spoken `taskvoice ask` question; `retry` asks it again.
    Question,
    /// A kind a newer version wrote, kept as it was.
    Other(String),
}

impl CaptureKind {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Tasks => "tasks",
            Self::Question => "question",
            Self::Other(kind) => kind,
        }
    }
}

impl From<String> for CaptureKind {
    fn from(kind: String) -> Self {
        match kind.as_str() {
            "tasks" => Self::Tasks,
            "question" => Self::Question,
            _ => Self::Other(kind),
        }
    }
}

impl From<CaptureKind> for String {
    fn from(kind: CaptureKind) -> Self {
        match kind {
            CaptureKind::Other(kind) => kind,
            known => known.as_str().to_string(),
        }
    }
}

/// The `<capture>.meta.json` sidecar of a capture in `failed/`, and the `meta.json` of an
/// in-flight capture in `processing/<id>/` (see [`crate::in_flight`]). Pretty JSON.
///
/// `retry` restores the saved project, directory and instructions. A missing sidecar
/// uses current defaults for older captures. An unreadable sidecar blocks replay.
/// New optional fields need defaults to keep earlier captures readable.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FailedCaptureMeta {
    /// Project the capture resolved to (`None`: no project); `--project` on `retry` overrides it.
    pub project: Option<String>,
    /// Directory `retry` resolves context in (the repository root when there was one); ignored
    /// when it no longer exists.
    pub cwd: PathBuf,
    /// Where processing stopped, for `retry --list`. The capture's file extension decides how
    /// `retry` resumes, and [`Self::kind`] what it is for.
    pub stage: CaptureStage,
    pub created_at: DateTime<Utc>,
    /// Instructions given for this capture only; config and repository instructions are
    /// resolved again on retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// The meeting session the capture came from, so `retry` records committed tasks there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meeting_id: Option<String>,
    /// Annotation the original commit added to every task (e.g. `meeting: <title> (<file>)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_annotation: Option<String>,
    /// The `--clipboard` text of a capture kept before its commit, so `retry` shows it in Review
    /// and attaches it to the new tasks as the capture would have. Captures saved after a failed
    /// commit carry it in `source_annotation` instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard: Option<String>,
    /// When the capture was made, with the UTC offset of the machine that made it, so `retry`
    /// resolves "tomorrow" from the speaker's own date and time. Kept when the capture is saved
    /// again. Missing in captures saved by taskvoice 0.1.1 or earlier, which `retry` dates by
    /// `created_at`, then the time stamp in the file name, then the file's modification time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_at: Option<DateTime<FixedOffset>>,
    /// What the capture is for: tasks, or a question `retry` asks again. Read it with
    /// [`Self::is_question`], which also knows the questions older versions saved.
    #[serde(default)]
    pub kind: CaptureKind,
}

/// Format version of the capture metadata this build writes and reads (see
/// [`crate::state::format`]).
pub(crate) const CAPTURE_META_FORMAT: u32 = 1;

impl FailedCaptureMeta {
    /// The sidecar's contents: pretty JSON with the format version.
    pub(crate) fn to_json(&self) -> serde_json::Result<Vec<u8>> {
        to_json_pretty(self, CAPTURE_META_FORMAT)
    }

    /// A spoken `taskvoice ask` question, which `retry` answers again instead of turning it
    /// into tasks. Versions up to 0.1.1 marked one only with the stage `ask_asr`.
    pub fn is_question(&self) -> bool {
        self.kind == CaptureKind::Question || self.stage == CaptureStage::AskAsr
    }
}

/// When the capture at `path` was made: the saved capture time, else (captures saved by earlier
/// versions) the metadata's `created_at`, else the time stamp in the file name, else the file's
/// modification time, else now. The fallbacks carry the local UTC offset of this machine.
pub(crate) fn saved_capture_time(
    path: &Path,
    meta: Option<&FailedCaptureMeta>,
) -> DateTime<FixedOffset> {
    let local = |utc: DateTime<Utc>| utc.with_timezone(&Local).fixed_offset();
    meta.and_then(|m| m.captured_at)
        .or_else(|| meta.map(|m| local(m.created_at)))
        .or_else(|| {
            let name = path.file_name()?.to_str()?;
            let stamp = name.get(..19)?;
            NaiveDateTime::parse_from_str(stamp, "%Y%m%d-%H%M%S-%3f")
                .ok()
                .map(|naive| local(naive.and_utc()))
        })
        .or_else(|| {
            let modified = fs::metadata(path).and_then(|m| m.modified()).ok()?;
            Some(local(DateTime::<Utc>::from(modified)))
        })
        .unwrap_or_else(|| Local::now().fixed_offset())
}

pub fn failed_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("failed")
}

pub fn meta_path_for(capture_path: &Path) -> PathBuf {
    let mut name = capture_path
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    name.push(".meta.json");
    capture_path.with_file_name(name)
}

/// Persist raw WAV audio (mode `0600`) when ASR fails so offline captures are never lost.
#[cfg(test)]
pub(crate) fn save_failed_audio(state_dir: &Path, wav_bytes: &[u8]) -> std::io::Result<PathBuf> {
    save_failed_audio_with_meta(state_dir, wav_bytes, None)
}

pub fn save_failed_audio_with_meta(
    state_dir: &Path,
    wav_bytes: &[u8],
    meta: Option<&FailedCaptureMeta>,
) -> std::io::Result<PathBuf> {
    save_failed_capture(state_dir, "wav", wav_bytes, meta)
}

/// Persist raw transcript text (mode `0600`) when Taskwarrior or structuring fails.
#[cfg(test)]
pub(crate) fn save_failed_transcript(
    state_dir: &Path,
    transcript: &str,
) -> std::io::Result<PathBuf> {
    save_failed_transcript_with_meta(state_dir, transcript, None)
}

pub fn save_failed_transcript_with_meta(
    state_dir: &Path,
    transcript: &str,
    meta: Option<&FailedCaptureMeta>,
) -> std::io::Result<PathBuf> {
    save_failed_capture(state_dir, "txt", transcript.as_bytes(), meta)
}

/// Persist remaining uncommitted structured items (mode `0600`) after a partial batch failure
/// so opening it commits only the outstanding items and never repeats committed ones.
pub fn save_failed_items_with_meta(
    state_dir: &Path,
    items: &[StructuredItem],
    meta: Option<&FailedCaptureMeta>,
) -> std::io::Result<PathBuf> {
    save_reviewed_items(state_dir, items, None, meta)
}

/// Save `items` for later: opening them reopens Review with them as they are, together with the
/// `transcript` they were made from, if known.
pub fn save_reviewed_items(
    state_dir: &Path,
    items: &[StructuredItem],
    transcript: Option<&str>,
    meta: Option<&FailedCaptureMeta>,
) -> std::io::Result<PathBuf> {
    let payload = FailedItemsPayload {
        items: items.to_vec(),
        transcript: transcript.map(ToString::to_string),
    };
    let body = serde_json::to_vec_pretty(&payload)?;
    save_failed_capture(state_dir, "items.json", &body, meta)
}

/// Write `body` as a new capture under `failed/`, preceded by its `.meta.json` sidecar so a
/// capture listed by `list_failed_captures` always carries the project and directory it belongs
/// to. Any failure is returned; a sidecar left without its capture is ignored by the listing.
fn save_failed_capture(
    state_dir: &Path,
    extension: &str,
    body: &[u8],
    meta: Option<&FailedCaptureMeta>,
) -> std::io::Result<PathBuf> {
    let meta_bytes = meta.map(FailedCaptureMeta::to_json).transpose()?;
    let path = new_failed_capture_path(state_dir, Utc::now(), extension)?;
    if let Some(meta_bytes) = meta_bytes {
        write_private_file_atomic(&meta_path_for(&path), &meta_bytes, true)?;
    }
    if let Err(err) = write_private_file_atomic(&path, body, true) {
        let _ = fs::remove_file(meta_path_for(&path));
        return Err(err);
    }
    Ok(path)
}

/// A fresh path under `failed/` (created private if missing) for a capture made at `stamp`.
/// Names sort by time, so `list_failed_captures` lists the newest capture first.
pub(crate) fn new_failed_capture_path(
    state_dir: &Path,
    stamp: DateTime<Utc>,
    extension: &str,
) -> std::io::Result<PathBuf> {
    let dir = failed_dir(state_dir);
    ensure_private_dir(&dir)?;
    let stamp = stamp.format("%Y%m%d-%H%M%S-%3f");
    let suffix = &Uuid::new_v4().simple().to_string()[..6];
    Ok(dir.join(format!("{stamp}-{suffix}.{extension}")))
}

pub fn read_failed_items(capture_path: &Path) -> anyhow::Result<Vec<StructuredItem>> {
    Ok(read_failed_items_payload(capture_path)?.items)
}

/// The saved items and, when they were saved after Review, their transcript.
pub fn read_failed_items_payload(capture_path: &Path) -> anyhow::Result<FailedItemsPayload> {
    let raw = fs::read_to_string(capture_path)?;
    Ok(serde_json::from_str(&raw)?)
}

/// Characters of a saved capture's words `retry --list` shows.
const PREVIEW_CHARS: usize = 72;

/// The start of a saved capture's words for `retry --list`, flattened to one line: the transcript,
/// or the items' descriptions. `None` for a recording or an unreadable file.
pub fn failed_capture_preview(capture: &FailedCapture) -> Option<String> {
    let text = match capture {
        FailedCapture::AudioWav(_) => return None,
        FailedCapture::Transcript(path) => fs::read_to_string(path).ok()?,
        FailedCapture::Items(path) => {
            let payload = read_failed_items_payload(path).ok()?;
            payload.transcript.unwrap_or_else(|| {
                let descriptions: Vec<&str> = payload
                    .items
                    .iter()
                    .map(|item| item.description.as_str())
                    .collect();
                descriptions.join(" · ")
            })
        }
    };
    words_preview(&text)
}

/// The start of `text` on one line, at most [`PREVIEW_CHARS`] characters; `None` when blank.
pub fn words_preview(text: &str) -> Option<String> {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return None;
    }
    Some(if flat.chars().count() > PREVIEW_CHARS {
        let cut: String = flat.chars().take(PREVIEW_CHARS - 1).collect();
        format!("{}…", cut.trim_end())
    } else {
        flat
    })
}

/// A missing sidecar is valid for old captures. A present but unreadable
/// sidecar cannot safely be treated as a fresh capture in the current project.
pub(crate) fn load_metadata(path: &Path) -> std::io::Result<Option<FailedCaptureMeta>> {
    use std::io::{Error, ErrorKind};
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == ErrorKind::NotFound && !path.is_symlink() => return Ok(None),
        Err(err) => {
            return Err(Error::new(
                err.kind(),
                format!(
                    "could not read capture metadata at {} ({err})",
                    path.display()
                ),
            ));
        }
    };
    let invalid = || {
        Error::new(
            ErrorKind::InvalidData,
            format!(
                "invalid capture metadata at {}. Check the original project and capture type before retrying",
                path.display()
            ),
        )
    };
    let meta: FailedCaptureMeta = match from_json(&raw, CAPTURE_META_FORMAT) {
        Ok(meta) => meta,
        Err(ReadError::Newer(found)) => {
            return Err(Error::new(
                ErrorKind::InvalidData,
                NewerFormat::version(path, "the capture metadata", found, CAPTURE_META_FORMAT),
            ));
        }
        Err(ReadError::Invalid) => return Err(invalid()),
    };
    if meta
        .project
        .as_deref()
        .is_some_and(|p| crate::domain::sanitize_project(p).is_none())
    {
        return Err(invalid());
    }
    Ok(Some(meta))
}

/// A metadata error for the user, keeping a [`NewerFormat`] inside it findable by type (the
/// binary picks its hint that way).
pub(crate) fn metadata_error(err: std::io::Error) -> anyhow::Error {
    match newer_format(&err) {
        Some(newer) => anyhow::Error::new(newer.clone()),
        None => err.into(),
    }
}

/// The [`NewerFormat`] a metadata error carries, if a newer taskvoice wrote the sidecar.
pub(crate) fn newer_format(err: &std::io::Error) -> Option<&NewerFormat> {
    err.get_ref()?.downcast_ref::<NewerFormat>()
}

/// Test helper: a capture's metadata, or `None` when it has no sidecar. Panics on an unreadable
/// or invalid sidecar so a test never mistakes corrupt metadata for missing metadata.
#[cfg(test)]
pub(crate) fn read_failed_meta(capture_path: &Path) -> Option<FailedCaptureMeta> {
    load_metadata(&meta_path_for(capture_path)).expect("capture metadata should be readable")
}

/// Test helper: delete a capture and its sidecar, panicking when that fails.
#[cfg(test)]
pub(crate) fn remove_failed_capture(capture_path: &Path) {
    delete_failed_capture(capture_path).expect("saved capture should be deletable");
}

/// Remove a saved capture and its optional metadata sidecar, reporting an error if the capture
/// file itself cannot be deleted.
pub fn delete_failed_capture(capture_path: &Path) -> std::io::Result<()> {
    fs::remove_file(capture_path)?;
    match fs::remove_file(meta_path_for(capture_path)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Whether a file name in `failed/` is a capture (not a metadata sidecar or a stray file).
fn is_failed_capture_name(name: &str) -> bool {
    !name.ends_with(".meta.json")
        && (name.ends_with(".wav") || name.ends_with(".txt") || name.ends_with(".items.json"))
}

/// How many captures wait in `failed/` after a failure. Cheap enough for `status`: one
/// directory listing, and unlike `inbox` and `retry` it never moves orphaned in-flight captures.
pub fn count_failed_captures(state_dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(failed_dir(state_dir)) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| e.file_name().to_str().is_some_and(is_failed_capture_name))
        .count()
}

/// List all saved failed captures sorted newest-first.
pub fn list_failed_captures(state_dir: &Path) -> Vec<FailedCapture> {
    let dir = failed_dir(state_dir);
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut candidates: Vec<(String, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(is_failed_capture_name)
        })
        .filter_map(|p| {
            let name = p.file_name()?.to_str()?.to_string();
            Some((name, p))
        })
        .collect();

    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates
        .into_iter()
        .filter_map(|(name, path)| {
            if name.ends_with(".wav") {
                Some(FailedCapture::AudioWav(path))
            } else if name.ends_with(".txt") {
                Some(FailedCapture::Transcript(path))
            } else if name.ends_with(".items.json") {
                Some(FailedCapture::Items(path))
            } else {
                None
            }
        })
        .collect()
}

/// The newest capture in `failed/` (`.wav`, `.txt` or `.items.json`) for `taskvoice retry`.
pub fn find_latest_failed_capture(state_dir: &Path) -> Option<FailedCapture> {
    list_failed_captures(state_dir).into_iter().next()
}

pub struct RetryLockGuard {
    _lock: LockGuard,
}

/// Serialize concurrent `inbox` and `retry` invocations so two processes cannot double-commit the
/// same capture.
pub fn acquire_retry_lock(state_dir: &Path) -> std::io::Result<RetryLockGuard> {
    let lock = acquire_interruptible_lock(
        &state_dir.join("retry.lock"),
        crate::shutdown::termination_requested,
    )?;
    Ok(RetryLockGuard { _lock: lock })
}

/// A listing can continue during Review, but cannot distinguish an interrupted
/// claim from an active one until it acquires the retry lock.
pub(crate) fn try_retry_lock(state_dir: &Path) -> std::io::Result<Option<RetryLockGuard>> {
    Ok(try_acquire_exclusive_lock(&state_dir.join("retry.lock"))?
        .map(|lock| RetryLockGuard { _lock: lock }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stage or kind written by a newer version is read and written back unchanged, so an
    /// older version that moves the capture never changes what it is.
    #[test]
    fn unknown_stages_and_kinds_survive_a_rewrite() {
        let raw = r#"{
  "project": "paper",
  "cwd": "/tmp/repo",
  "stage": "inbox_review",
  "created_at": "2026-12-01T10:15:00Z",
  "kind": "inbox"
}"#;
        let meta: FailedCaptureMeta = serde_json::from_str(raw).unwrap();
        assert_eq!(meta.stage, CaptureStage::Other("inbox_review".into()));
        assert_eq!(meta.kind, CaptureKind::Other("inbox".into()));
        assert!(!meta.is_question());
        let written: serde_json::Value = serde_json::to_value(&meta).unwrap();
        assert_eq!(written["stage"], "inbox_review");
        assert_eq!(written["kind"], "inbox");

        for stage in [
            CaptureStage::Processing,
            CaptureStage::Asr,
            CaptureStage::AskAsr,
            CaptureStage::Llm,
            CaptureStage::Review,
            CaptureStage::Commit,
            CaptureStage::CommitPartial,
            CaptureStage::Error,
            CaptureStage::Interrupted,
        ] {
            let text = serde_json::to_string(&stage).unwrap();
            assert_eq!(text, format!("\"{}\"", stage.as_str()));
            assert_eq!(serde_json::from_str::<CaptureStage>(&text).unwrap(), stage);
        }
    }

    /// Questions saved by 0.1.1 carry only the stage `ask_asr`; new ones also say `question`,
    /// and still use that stage so 0.1.1 retries them as questions.
    #[test]
    fn questions_are_known_by_kind_or_by_the_stage_older_versions_wrote() {
        let old = r#"{"project":null,"cwd":"/tmp","stage":"ask_asr","created_at":"2026-12-01T10:15:00Z"}"#;
        let meta: FailedCaptureMeta = serde_json::from_str(old).unwrap();
        assert_eq!(meta.kind, CaptureKind::Tasks);
        assert!(meta.is_question());

        let new = FailedCaptureMeta {
            kind: CaptureKind::Question,
            stage: CaptureStage::AskAsr,
            ..meta
        };
        let written: serde_json::Value = serde_json::to_value(&new).unwrap();
        assert_eq!(written["stage"], "ask_asr");
        assert_eq!(written["kind"], "question");

        let tasks = r#"{"project":"paper","cwd":"/tmp","stage":"commit","created_at":"2026-12-01T10:15:00Z"}"#;
        let meta: FailedCaptureMeta = serde_json::from_str(tasks).unwrap();
        assert_eq!(meta.stage, CaptureStage::Commit);
        assert!(!meta.is_question());
    }
}
