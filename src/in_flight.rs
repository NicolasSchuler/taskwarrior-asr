//! Captures that are still being processed (transcribed, structured, reviewed or committed).
//!
//! Each one is a directory `processing/<id>/` in the state directory holding:
//! - `owner.lock`: locked (`flock`) by the process handling the capture for as long as it runs;
//! - `meta.json`: the [`FailedCaptureMeta`] it will be saved with if processing fails (its
//!   `stage` replaced by the stage that failed). Older captures may lack metadata. A damaged
//!   file stops promotion so the original project and capture type are not lost.
//! - `audio.wav`: the recording;
//! - `transcript.txt`: the transcript, once transcription succeeded.
//! - `commit-started`: the owner may have issued an external write.
//!
//! The owner deletes the directory when the capture is committed or the user discards it, and
//! moves the furthest-along artefact (the transcript if there is one, else the recording) into
//! `failed/` when processing fails. `taskvoice retry` only ever looks at `failed/`, so it cannot
//! pick up a capture that is still in flight. A capture whose lock is free has lost its owner
//! (crash, SIGKILL, power loss). [`promote_orphaned_captures`] moves unmarked orphans
//! into `failed/` and reports marked ones for manual inspection.
//!
//! The owner takes the lock before writing any artefact, so a capture that has an artefact and a
//! free lock is always orphaned. A directory without an artefact is left alone: its owner may
//! not have taken the lock yet.
//!
//! Non-Unix builds take no file locks (the lock helpers are no-ops there), so ownership cannot be
//! detected: every in-flight capture looks orphaned, and a concurrent `taskvoice retry` may move
//! a capture into `failed/` (and retry it) while its owner is still processing it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::Utc;
use uuid::Uuid;

use crate::recovery::store::{
    FailedCapture, FailedCaptureMeta, load_metadata, meta_path_for, new_failed_capture_path,
};
use crate::state::{LockGuard, acquire_blocking_lock, try_lock_existing};
use crate::state::{ensure_private_dir, write_private_file_atomic};

const COMMIT_MARKER: &str = "commit-started";
const LOCK_FILE: &str = "owner.lock";
const META_FILE: &str = "meta.json";
const AUDIO_FILE: &str = "audio.wav";
const TRANSCRIPT_FILE: &str = "transcript.txt";

/// Stage recorded for a capture whose processing was cut short: by a termination signal, or by
/// its process dying before it could finish.
pub const INTERRUPTED_STAGE: &str = "interrupted";

/// Directory of the captures that are still being processed.
pub fn processing_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("processing")
}

/// A capture owned by this process while it is being processed. Resolve it with
/// [`InFlightCapture::remove`] or [`InFlightCapture::move_to_failed`]; if it is dropped
/// unresolved before a write, it is moved into `failed/` with stage `error`. After a write
/// may have started, the copy is kept for inspection.
pub struct InFlightCapture {
    state_dir: PathBuf,
    dir: PathBuf,
    /// `Some` until the capture is resolved.
    lock: Option<LockGuard>,
}

impl InFlightCapture {
    /// Save a recording as a new in-flight capture owned by this process.
    pub fn begin_with_audio(
        state_dir: &Path,
        wav_bytes: &[u8],
        meta: &FailedCaptureMeta,
    ) -> io::Result<Self> {
        let meta_bytes = serde_json::to_vec_pretty(meta)?;
        let root = processing_dir(state_dir);
        ensure_private_dir(&root)?;
        let stamp = Utc::now().format("%Y%m%d-%H%M%S-%3f");
        let suffix = &Uuid::new_v4().simple().to_string()[..6];
        let dir = root.join(format!("{stamp}-{suffix}"));
        ensure_private_dir(&dir)?;
        let written = acquire_blocking_lock(&dir.join(LOCK_FILE)).and_then(|lock| {
            write_private_file_atomic(&dir.join(META_FILE), &meta_bytes, true)?;
            write_private_file_atomic(&dir.join(AUDIO_FILE), wav_bytes, true)?;
            Ok(lock)
        });
        match written {
            Ok(lock) => Ok(Self {
                state_dir: state_dir.to_path_buf(),
                dir,
                lock: Some(lock),
            }),
            Err(err) => {
                let _ = fs::remove_dir_all(&dir);
                Err(err)
            }
        }
    }

    /// Where the capture is kept while it is being processed.
    pub fn path(&self) -> &Path {
        &self.dir
    }

    /// Keep the transcript too, so recovery after a later failure need not transcribe again.
    pub fn save_transcript(&self, transcript: &str) -> io::Result<()> {
        write_private_file_atomic(&self.dir.join(TRANSCRIPT_FILE), transcript.as_bytes(), true)
    }

    /// Once the first external write can have started, a crash must not put
    /// the original transcript back into the ordinary retry queue.
    pub(crate) fn begin_commit(&self) -> io::Result<()> {
        write_private_file_atomic(&self.dir.join(COMMIT_MARKER), b"", true)
    }

    /// Delete the capture: it was committed, or the user discarded it.
    pub fn remove(mut self) -> io::Result<()> {
        // Move the whole directory out of the scan first. A partially failed
        // removal must never leave a recording eligible for replay.
        let result = (|| {
            let retired = self.dir.with_extension("consumed");
            fs::rename(&self.dir, &retired)?;
            fs::remove_dir_all(retired)
        })();
        self.lock = None;
        result
    }

    /// Remove `commit-started` after a write failure that is proven to have committed nothing,
    /// so falling back to `failed/` or later orphan promotion does not warn of an uncertain write.
    pub fn clear_commit_marker(&self) {
        let _ = fs::remove_file(self.dir.join(COMMIT_MARKER));
    }

    /// Move the furthest-along artefact into `failed/` with its metadata, recording `stage`.
    /// On error the capture stays where it is (the error says where) and, its lock released,
    /// is moved by the next [`promote_orphaned_captures`].
    pub fn move_to_failed(mut self, stage: &str) -> io::Result<FailedCapture> {
        self.resolve_failed(stage)
    }

    fn resolve_failed(&mut self, stage: &str) -> io::Result<FailedCapture> {
        let result = move_capture_to_failed(&self.state_dir, &self.dir, stage).and_then(|moved| {
            moved.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no saved artefact"))
        });
        self.lock = None;
        result.map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("{err}; the capture remains at {}", self.dir.display()),
            )
        })
    }

    /// Release the capture without resolving it, as if this process had died.
    #[cfg(test)]
    fn abandon(mut self) {
        self.lock = None;
    }
}

impl Drop for InFlightCapture {
    fn drop(&mut self) {
        if self.lock.is_some() && matches!(self.dir.join(COMMIT_MARKER).try_exists(), Ok(false)) {
            let _ = self.resolve_failed("error");
        }
    }
}

/// Move every orphaned in-flight capture (its owner gone) into `failed/` so `taskvoice retry`
/// can recover it. Captures whose owner is alive are left untouched. Returns one result per
/// capture moved or that could not be moved.
pub fn promote_orphaned_captures(state_dir: &Path) -> Vec<io::Result<FailedCapture>> {
    let Ok(entries) = fs::read_dir(processing_dir(state_dir)) else {
        return Vec::new();
    };
    let mut results = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let dir = entry.path();
        if dir.extension().is_some_and(|ext| ext == "consumed")
            || !entry.file_type().is_ok_and(|t| t.is_dir())
        {
            continue;
        }
        // A missing lock file means the owner has not set the capture up yet (or never will);
        // a held lock means it is still being processed.
        let Ok(Some(_lock)) = try_lock_existing(&dir.join(LOCK_FILE)) else {
            continue;
        };
        let has_artefact = dir.join(TRANSCRIPT_FILE).try_exists().unwrap_or(true)
            || dir.join(AUDIO_FILE).try_exists().unwrap_or(true);
        if !has_artefact {
            continue;
        }
        if !matches!(dir.join(COMMIT_MARKER).try_exists(), Ok(false)) {
            results.push(Err(io::Error::other(format!(
                "a task write may have started. Check Taskwarrior before recovering {} manually",
                dir.display()
            ))));
            continue;
        }
        match move_capture_to_failed(state_dir, &dir, INTERRUPTED_STAGE) {
            Ok(Some(moved)) => results.push(Ok(moved)),
            Ok(None) => {}
            Err(err) => results.push(Err(io::Error::new(
                err.kind(),
                format!(
                    "could not move interrupted capture {} into failed/: {err}",
                    dir.display()
                ),
            ))),
        }
    }
    results
}

/// Move the furthest-along artefact of the capture in `dir` into `failed/`, preceded by its
/// metadata sidecar, then delete `dir`. The caller holds the capture's lock. `Ok(None)` when the
/// capture has no artefact yet; on error nothing is deleted.
fn move_capture_to_failed(
    state_dir: &Path,
    dir: &Path,
    stage: &str,
) -> io::Result<Option<FailedCapture>> {
    let transcript = dir.join(TRANSCRIPT_FILE);
    let audio = dir.join(AUDIO_FILE);
    let (source, extension) = if transcript.try_exists()? {
        // If a process dies after publishing the transcript but before
        // directory cleanup, its superseded audio must not become a second retry.
        if audio.try_exists()? {
            fs::rename(&audio, dir.join("audio.wav.superseded"))?;
        }
        (transcript, "txt")
    } else if audio.try_exists()? {
        (audio, "wav")
    } else {
        return Ok(None);
    };
    let meta = load_metadata(&dir.join(META_FILE))?.map(|meta| FailedCaptureMeta {
        stage: stage.to_string(),
        ..meta
    });
    let created_at = meta.as_ref().map_or_else(Utc::now, |m| m.created_at);
    let target = new_failed_capture_path(state_dir, created_at, extension)?;
    if let Some(meta) = &meta {
        write_private_file_atomic(
            &meta_path_for(&target),
            &serde_json::to_vec_pretty(meta)?,
            true,
        )?;
    }
    if let Err(err) = fs::rename(&source, &target) {
        let _ = fs::remove_file(meta_path_for(&target));
        return Err(err);
    }
    let _ = fs::remove_dir_all(dir);
    Ok(Some(match extension {
        "txt" => FailedCapture::Transcript(target),
        _ => FailedCapture::AudioWav(target),
    }))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use chrono::Utc;
    use tempfile::TempDir;

    use super::*;
    use crate::recovery::store::{list_failed_captures, read_failed_meta};

    fn meta() -> FailedCaptureMeta {
        FailedCaptureMeta {
            project: Some("paper".into()),
            cwd: PathBuf::from("/tmp/repo"),
            stage: "asr".into(),
            created_at: Utc::now(),
            instructions: Some("focus on deadlines".into()),
            meeting_id: None,
            source_annotation: None,
            captured_at: Some(
                chrono::DateTime::parse_from_rfc3339("2026-12-10T09:30:00+01:00").unwrap(),
            ),
        }
    }

    fn in_flight_dirs(state: &Path) -> Vec<PathBuf> {
        fs::read_dir(processing_dir(state))
            .map(|rd| rd.filter_map(Result::ok).map(|e| e.path()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn a_live_in_flight_capture_is_invisible_to_retry_and_an_orphaned_one_is_promoted() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path();
        let original = meta();
        let capture = InFlightCapture::begin_with_audio(state, b"RIFFdemo", &original).unwrap();
        capture.save_transcript("buy milk").unwrap();

        // While its owner holds it, `retry` cannot see it and a promotion pass leaves it alone.
        assert!(list_failed_captures(state).is_empty());
        assert!(promote_orphaned_captures(state).is_empty());
        assert!(list_failed_captures(state).is_empty());
        assert_eq!(in_flight_dirs(state), [capture.path().to_path_buf()]);

        // The owner dies without resolving it: the next pass moves the transcript into failed/.
        capture.abandon();
        let promoted = promote_orphaned_captures(state);
        assert_eq!(promoted.len(), 1);
        let moved = promoted.into_iter().next().unwrap().unwrap();
        assert!(matches!(moved, FailedCapture::Transcript(_)));
        assert_eq!(list_failed_captures(state), std::slice::from_ref(&moved));
        assert_eq!(fs::read_to_string(moved.path()).unwrap(), "buy milk");
        let saved_meta = read_failed_meta(moved.path()).unwrap();
        assert_eq!(
            saved_meta,
            FailedCaptureMeta {
                stage: INTERRUPTED_STAGE.into(),
                ..original
            }
        );
        assert!(in_flight_dirs(state).is_empty());
        // Nothing is left to promote a second time.
        assert!(promote_orphaned_captures(state).is_empty());
        assert_eq!(list_failed_captures(state).len(), 1);
    }

    #[test]
    fn an_orphaned_recording_without_transcript_is_promoted_as_audio() {
        let tmp = TempDir::new().unwrap();
        let capture = InFlightCapture::begin_with_audio(tmp.path(), b"RIFFdemo", &meta()).unwrap();
        capture.abandon();
        let promoted = promote_orphaned_captures(tmp.path());
        let moved = promoted.into_iter().next().unwrap().unwrap();
        assert!(matches!(moved, FailedCapture::AudioWav(_)));
        assert_eq!(fs::read(moved.path()).unwrap(), b"RIFFdemo");
    }

    #[test]
    fn a_directory_without_artefact_is_not_promoted_or_deleted() {
        let tmp = TempDir::new().unwrap();
        let dir = processing_dir(tmp.path()).join("being-set-up");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(LOCK_FILE), "").unwrap();
        assert!(promote_orphaned_captures(tmp.path()).is_empty());
        assert!(dir.join(LOCK_FILE).exists());
    }

    #[test]
    fn removing_deletes_the_capture_and_failing_moves_it_into_failed() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path();

        let committed = InFlightCapture::begin_with_audio(state, b"RIFFone", &meta()).unwrap();
        committed.remove().unwrap();
        assert!(in_flight_dirs(state).is_empty());
        assert!(list_failed_captures(state).is_empty());

        let failed = InFlightCapture::begin_with_audio(state, b"RIFFtwo", &meta()).unwrap();
        let moved = failed.move_to_failed("asr").unwrap();
        assert!(in_flight_dirs(state).is_empty());
        assert_eq!(list_failed_captures(state), std::slice::from_ref(&moved));
        assert_eq!(fs::read(moved.path()).unwrap(), b"RIFFtwo");
        assert_eq!(read_failed_meta(moved.path()).unwrap().stage, "asr");

        // Dropped unresolved (an unexpected error): moved too, never deleted.
        let dropped = InFlightCapture::begin_with_audio(state, b"RIFFthree", &meta()).unwrap();
        dropped.save_transcript("half done").unwrap();
        drop(dropped);
        assert!(in_flight_dirs(state).is_empty());
        let failed = list_failed_captures(state);
        assert_eq!(failed.len(), 2);
        let transcript = failed
            .iter()
            .find(|c| matches!(c, FailedCapture::Transcript(_)))
            .unwrap();
        assert_eq!(read_failed_meta(transcript.path()).unwrap().stage, "error");
    }

    #[test]
    fn interrupted_write_cannot_be_promoted_or_replayed() {
        let tmp = TempDir::new().unwrap();
        let recording = InFlightCapture::begin_with_audio(tmp.path(), b"wav", &meta()).unwrap();
        recording.save_transcript("check manually").unwrap();
        recording.begin_commit().unwrap();
        let dir = recording.path().to_owned();
        drop(recording);
        let reports = promote_orphaned_captures(tmp.path());
        assert_eq!(reports.len(), 1);
        assert!(reports[0].is_err());
        assert!(dir.join(TRANSCRIPT_FILE).exists());
        assert!(list_failed_captures(tmp.path()).is_empty());
    }

    #[test]
    fn a_failed_move_keeps_the_capture_for_a_later_promotion() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path();
        // A file where the `failed/` directory belongs makes the move fail.
        fs::write(state.join("failed"), "not a directory").unwrap();
        let capture = InFlightCapture::begin_with_audio(state, b"RIFFdemo", &meta()).unwrap();
        let dir = capture.path().to_path_buf();
        let err = capture.move_to_failed("asr").unwrap_err();
        assert!(
            err.to_string().contains(&dir.display().to_string()),
            "{err}"
        );
        assert!(dir.join(AUDIO_FILE).exists());

        fs::remove_file(state.join("failed")).unwrap();
        let promoted = promote_orphaned_captures(state);
        assert_eq!(promoted.len(), 1);
        assert!(promoted[0].is_ok());
        assert!(!dir.exists());
    }

    #[test]
    fn damaged_origin_stops_promotion_without_exposing_a_second_recording() {
        let tmp = TempDir::new().unwrap();
        let recording = InFlightCapture::begin_with_audio(tmp.path(), b"wav", &meta()).unwrap();
        recording.save_transcript("only once").unwrap();
        let dir = recording.path().to_owned();
        fs::write(dir.join(META_FILE), b"{").unwrap();
        recording.abandon();
        assert!(promote_orphaned_captures(tmp.path())[0].is_err());
        assert!(list_failed_captures(tmp.path()).is_empty());
        assert!(dir.join(TRANSCRIPT_FILE).exists());
        fs::write(dir.join(META_FILE), serde_json::to_vec(&meta()).unwrap()).unwrap();
        // Simulate process death after the transcript rename and before cleanup.
        fs::rename(dir.join(TRANSCRIPT_FILE), tmp.path().join("published.txt")).unwrap();
        assert!(promote_orphaned_captures(tmp.path()).is_empty());
        assert!(list_failed_captures(tmp.path()).is_empty());
    }
}
