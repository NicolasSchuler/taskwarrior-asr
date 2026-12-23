//! The inbox: captures that wait for a person to review them instead of being written to
//! Taskwarrior at once (`behavior.hotkey_inbox`, `toggle --inbox`, `taskvoice import`,
//! `taskvoice harvest`).
//!
//! An entry lives in the retry store's `failed/` folder as `<name>.inbox.json` with the usual
//! `.meta.json` sidecar (stage `inbox`), so it shares its claims (`RetryClaim`), its lock
//! (`retry.lock`) and its checks after a crash, without being a second store. The suffix keeps
//! entries out of `retry`: every version, 0.1.1 included, lists only `.wav`, `.txt` and
//! `.items.json` there, so an older taskvoice never shows, counts, retries or drops one.
//! `taskvoice inbox` lists them together with those (see [`super::waiting_captures`]).
//!
//! The payload is versioned ([`INBOX_FORMAT`], see [`crate::state::format`]): an entry a newer
//! taskvoice wrote is refused, never opened with fields this one would lose.
//!
//! `taskvoice import` writes an entry first under the suffix `.inbox.json.importing`, which
//! nothing lists, and publishes it only once its ledger records the file ([`stage_entry`],
//! [`publish_staged`]): a crash in between can neither lose a file nor import it twice.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::inbox_command;
use super::store::{FailedCaptureMeta, failed_dir, meta_path_for, new_failed_capture_path};
use crate::domain::{LeftOut, StructuredItem};
use crate::state::format::{NewerFormat, ReadError, from_json, to_json_pretty};
use crate::state::write_private_file_atomic;

/// Format version of the inbox payload this build writes and reads.
pub(crate) const INBOX_FORMAT: u32 = 1;

/// File name suffix of an inbox entry in `failed/`.
const ENTRY_SUFFIX: &str = ".inbox.json";

/// File name suffix of an entry `taskvoice import` wrote but has not published yet.
const STAGED_SUFFIX: &str = ".inbox.json.importing";

/// How the note on the new tasks of an agent's session starts; its name and time follow.
pub(crate) const SOURCE_NOTE: &str = "source: ";

/// Where an inbox entry came from. A source this version does not know (a newer version wrote
/// it) is kept as [`InboxSource::Other`] and shown as it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum InboxSource {
    /// The global hotkey in inbox mode.
    Hotkey,
    /// An audio file `taskvoice import` took from a folder.
    Import,
    /// A coding agent's session, proposed by `taskvoice harvest`.
    Agent,
    /// A source a newer version wrote.
    Other(String),
}

impl InboxSource {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Hotkey => "hotkey",
            Self::Import => "import",
            Self::Agent => "agent",
            Self::Other(source) => source,
        }
    }
}

impl From<String> for InboxSource {
    fn from(source: String) -> Self {
        match source.as_str() {
            "hotkey" => Self::Hotkey,
            "import" => Self::Import,
            "agent" => Self::Agent,
            _ => Self::Other(source),
        }
    }
}

impl From<InboxSource> for String {
    fn from(source: InboxSource) -> Self {
        match source {
            InboxSource::Other(source) => source,
            known => known.as_str().to_string(),
        }
    }
}

/// An existing task a queued item acts on, as it was when the capture was made, so opening the
/// entry can say that it changed since.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetState {
    pub uuid: String,
    /// Its working ID then, to name it in the warning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    /// Taskwarrior's `modified` then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<String>,
}

/// Contents of a `failed/*.inbox.json` entry (pretty JSON, `"v"` first).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InboxPayload {
    pub source: InboxSource,
    /// The words, shown as the preview and in Review; for an agent's session, of which no words
    /// are kept, its name (`Claude Code session`).
    pub transcript: String,
    /// What the model proposed, with every existing task pinned to its UUID; `None` when the
    /// words were not structured yet (the model was unavailable, or an import), which opening
    /// the entry does first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<StructuredItem>>,
    /// What else the model proposed and cannot be saved, shown when the entry is opened.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<LeftOut>,
    /// The tasks `items` act on, as they were at capture.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<TargetState>,
    /// The file an import took the words from (its name only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_file: Option<String>,
}

impl InboxPayload {
    fn to_json(&self) -> serde_json::Result<Vec<u8>> {
        to_json_pretty(self, INBOX_FORMAT)
    }
}

/// Why an inbox entry could not be read.
#[derive(Debug, thiserror::Error)]
pub enum InboxReadError {
    #[error(transparent)]
    Newer(#[from] NewerFormat),
    #[error("could not read the inbox entry at {} ({source})", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("the inbox entry at {} is damaged. Discard it with `{} --drop`", path.display(), inbox_command(path))]
    Invalid { path: PathBuf },
}

/// Read the entry at `path`, refusing one a newer taskvoice wrote.
pub fn read_entry(path: &Path) -> Result<InboxPayload, InboxReadError> {
    let raw = fs::read(path).map_err(|source| InboxReadError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    from_json(&raw, INBOX_FORMAT).map_err(|err| match err {
        ReadError::Newer(found) => InboxReadError::Newer(NewerFormat::version(
            path,
            "the inbox entry",
            found,
            INBOX_FORMAT,
        )),
        ReadError::Invalid => InboxReadError::Invalid {
            path: path.to_path_buf(),
        },
    })
}

/// Write a new entry, preceded by its sidecar, and return its path.
pub fn save_entry(
    state_dir: &Path,
    payload: &InboxPayload,
    meta: &FailedCaptureMeta,
) -> io::Result<PathBuf> {
    let path = new_failed_capture_path(state_dir, Utc::now(), "inbox.json")?;
    write_entry(&path, payload, meta)?;
    Ok(path)
}

/// Write a new entry under its staged name, which nothing lists until [`publish_staged`].
pub(crate) fn stage_entry(
    state_dir: &Path,
    payload: &InboxPayload,
    meta: &FailedCaptureMeta,
) -> io::Result<PathBuf> {
    let path = new_failed_capture_path(state_dir, Utc::now(), "inbox.json")?;
    let staged = staged_path(&path);
    write_entry(&staged, payload, meta)?;
    Ok(staged)
}

/// Give a staged entry its listed name, sidecar first. Returns the entry's path.
pub(crate) fn publish_staged(staged: &Path) -> io::Result<PathBuf> {
    let entry = published_path(staged)?;
    let staged_meta = meta_path_for(staged);
    if staged_meta.exists() {
        let entry_meta = meta_path_for(&entry);
        fs::rename(&staged_meta, &entry_meta)?;
        crate::state::sync_parent_dir(&entry_meta);
    }
    fs::rename(staged, &entry)?;
    crate::state::sync_parent_dir(&entry);
    Ok(entry)
}

/// Remove a staged entry and its sidecar.
pub(crate) fn discard_staged(staged: &Path) -> io::Result<()> {
    remove_if_present(&meta_path_for(staged))?;
    remove_if_present(staged)
}

/// The staged entries in `failed/`, by name.
pub(crate) fn staged_entries(state_dir: &Path) -> Vec<PathBuf> {
    files_ending_with(state_dir, STAGED_SUFFIX)
}

fn write_entry(path: &Path, payload: &InboxPayload, meta: &FailedCaptureMeta) -> io::Result<()> {
    let body = payload.to_json()?;
    let sidecar = meta_path_for(path);
    write_private_file_atomic(&sidecar, &meta.to_json()?, true)?;
    if let Err(err) = write_private_file_atomic(path, &body, true) {
        let _ = fs::remove_file(sidecar);
        return Err(err);
    }
    Ok(())
}

fn staged_path(entry: &Path) -> PathBuf {
    let mut name = entry.as_os_str().to_os_string();
    name.push(".importing");
    PathBuf::from(name)
}

fn published_path(staged: &Path) -> io::Result<PathBuf> {
    staged
        .to_str()
        .and_then(|path| path.strip_suffix(".importing"))
        .map(PathBuf::from)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a staged inbox entry", staged.display()),
            )
        })
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// The queued entries, oldest first (names sort by time).
pub fn list_entries(state_dir: &Path) -> Vec<PathBuf> {
    files_ending_with(state_dir, ENTRY_SUFFIX)
}

/// How many entries are queued. One directory listing, cheap enough for `status`.
pub fn count_entries(state_dir: &Path) -> usize {
    list_entries(state_dir).len()
}

/// Regular files in `failed/` whose name ends with `suffix` (not their sidecars), sorted by name.
fn files_ending_with(state_dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(failed_dir(state_dir)) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.ends_with(suffix)))
        .map(|e| e.path())
        .collect();
    paths.sort();
    paths
}

/// The file name of a waiting capture of either kind, which `taskvoice inbox NAME` accepts.
pub fn entry_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ItemKind;
    use crate::recovery::store::{CaptureStage, list_failed_captures, load_metadata};

    fn meta() -> FailedCaptureMeta {
        FailedCaptureMeta {
            project: Some("paper".into()),
            cwd: PathBuf::from("/tmp"),
            stage: CaptureStage::Inbox,
            created_at: Utc::now(),
            instructions: None,
            meeting_id: None,
            source_annotation: None,
            clipboard: None,
            captured_at: None,
            kind: Default::default(),
        }
    }

    fn payload() -> InboxPayload {
        InboxPayload {
            left_out: Vec::new(),
            source: InboxSource::Hotkey,
            transcript: "mark the ablation done".into(),
            items: Some(vec![StructuredItem {
                kind: ItemKind::Complete,
                description: String::new(),
                target: Some("8e7f6a1c-0000-4000-8000-000000000001".into()),
                project: None,
                due: None,
                wait: None,
                priority: None,
                tags: Vec::new(),
            }]),
            targets: vec![TargetState {
                uuid: "8e7f6a1c-0000-4000-8000-000000000001".into(),
                id: Some(3),
                modified: Some("20261222T101500Z".into()),
            }],
            source_file: None,
        }
    }

    #[test]
    fn an_entry_round_trips_and_stays_out_of_the_retry_queue() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = save_entry(tmp.path(), &payload(), &meta()).unwrap();
        assert!(entry_name(&path).ends_with(".inbox.json"));
        assert_eq!(list_entries(tmp.path()), vec![path.clone()]);
        assert_eq!(count_entries(tmp.path()), 1);
        assert_eq!(read_entry(&path).unwrap(), payload());
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.trim_start().starts_with("{\n  \"v\": 1"), "{raw}");
        assert_eq!(
            load_metadata(&meta_path_for(&path)).unwrap().unwrap().stage,
            CaptureStage::Inbox
        );
        // Neither this version's retry nor 0.1.1's file filter sees it.
        assert!(list_failed_captures(tmp.path()).is_empty());
        let name = entry_name(&path);
        assert!(
            !(name.ends_with(".wav") || name.ends_with(".txt") || name.ends_with(".items.json"))
        );
    }

    #[test]
    fn an_entry_from_a_newer_taskvoice_is_refused_and_an_unknown_source_kept() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = save_entry(tmp.path(), &payload(), &meta()).unwrap();
        fs::write(
            &path,
            r#"{"v": 2, "source": "hotkey", "transcript": "x", "plan": {}}"#,
        )
        .unwrap();
        assert!(matches!(read_entry(&path), Err(InboxReadError::Newer(_))));
        fs::write(&path, r#"{"v": 1, "source": "watch", "transcript": "x"}"#).unwrap();
        let read = read_entry(&path).unwrap();
        assert_eq!(read.source, InboxSource::Other("watch".into()));
        assert_eq!(read.items, None);
        fs::write(&path, "{not json").unwrap();
        assert!(matches!(
            read_entry(&path),
            Err(InboxReadError::Invalid { .. })
        ));
    }

    #[test]
    fn a_staged_entry_is_listed_only_once_published() {
        let tmp = tempfile::TempDir::new().unwrap();
        let staged = stage_entry(tmp.path(), &payload(), &meta()).unwrap();
        assert!(list_entries(tmp.path()).is_empty());
        assert_eq!(staged_entries(tmp.path()), vec![staged.clone()]);
        let entry = publish_staged(&staged).unwrap();
        assert_eq!(list_entries(tmp.path()), vec![entry.clone()]);
        assert!(staged_entries(tmp.path()).is_empty());
        assert!(meta_path_for(&entry).exists());

        let staged = stage_entry(tmp.path(), &payload(), &meta()).unwrap();
        discard_staged(&staged).unwrap();
        assert!(staged_entries(tmp.path()).is_empty());
        assert!(!meta_path_for(&staged).exists());
        assert_eq!(list_entries(tmp.path()).len(), 1);
    }
}
