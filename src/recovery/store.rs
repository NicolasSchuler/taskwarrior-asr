//! Failed input formats, sidecars and retry selection.
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, Local, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::StructuredItem;
use crate::state::{
    LockGuard, acquire_interruptible_lock, ensure_private_dir, try_acquire_exclusive_lock,
    write_private_file_atomic,
};

/// A capture saved in `failed/` for `taskvoice retry`, by how far processing got.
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
}

/// [`FailedCaptureMeta::stage`] of a spoken `taskvoice ask` question whose transcription failed:
/// `retry` asks it again rather than structuring it into tasks.
pub const ASK_ASR_STAGE: &str = "ask_asr";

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
    /// Where processing stopped, for `retry --list`: `processing` while in flight, then `asr`,
    /// `review`, `commit`, `commit_partial`, `ASK_ASR_STAGE`, `error` or
    /// [`crate::in_flight::INTERRUPTED_STAGE`]. The capture's file extension decides how `retry`
    /// resumes, except that a recording at `ASK_ASR_STAGE` is answered as a question again
    /// instead of being turned into tasks.
    pub stage: String,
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
    /// When the capture was made, with the UTC offset of the machine that made it, so `retry`
    /// resolves "tomorrow" from the speaker's own date and time. Kept when the capture is saved
    /// again. Missing in captures saved by taskvoice 0.1.1 or earlier, which `retry` dates by
    /// `created_at`, then the time stamp in the file name, then the file's modification time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_at: Option<DateTime<FixedOffset>>,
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
/// so `taskvoice retry` commits only the outstanding items and never repeats committed ones.
pub fn save_failed_items_with_meta(
    state_dir: &Path,
    items: &[StructuredItem],
    meta: Option<&FailedCaptureMeta>,
) -> std::io::Result<PathBuf> {
    let payload = FailedItemsPayload {
        items: items.to_vec(),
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
    let meta_bytes = meta.map(serde_json::to_vec_pretty).transpose()?;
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
    let raw = fs::read_to_string(capture_path)?;
    let payload: FailedItemsPayload = serde_json::from_str(&raw)?;
    Ok(payload.items)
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
    let meta: FailedCaptureMeta = serde_json::from_slice(&raw).map_err(|_| invalid())?;
    if meta
        .project
        .as_deref()
        .is_some_and(|p| crate::taskwarrior::sanitize_project(p).is_none())
    {
        return Err(invalid());
    }
    Ok(Some(meta))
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

/// How many captures wait in `failed/` for `taskvoice retry`. Cheap enough for `status`: one
/// directory listing, and unlike `retry` it never moves orphaned in-flight captures.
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

/// Serialize concurrent `taskvoice retry` invocations so two processes cannot double-commit the same capture.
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
