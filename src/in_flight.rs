//! Captures that are still being processed (transcribed, structured, reviewed or committed).
//!
//! Each one is a directory `processing/<id>/` in the state directory holding:
//! - `owner.lock`: locked (`flock`) by the process handling the capture for as long as it runs;
//! - `meta.json`: the [`FailedCaptureMeta`] it will be saved with if processing fails (its
//!   `stage` replaced by the stage that failed). Older captures may lack metadata. A damaged
//!   file stops promotion so the original project and capture type are not lost.
//! - `audio.wav`: the recording (none for typed text);
//! - `transcript.txt`: the transcript, once transcription succeeded, or the typed text.
//! - `commit-started`: the owner may have issued an external write.
//!
//! The owner deletes the directory when the capture is committed or the user discards it, and
//! moves the furthest-along artefact (the transcript if there is one, else the recording) into
//! `failed/` when processing fails. To delete a directory it first renames it to
//! `processing/<id>.consumed/`, still holding the lock, and deletes `owner.lock` last.
//! [`promote_orphaned_captures`] deletes such a directory that a failure or crash left behind
//! once its lock is free, or, without a lock file, once it has not changed for ten minutes. `taskvoice inbox` only ever looks at `failed/`, so it cannot
//! pick up a capture that is still in flight. A capture whose lock is free has lost its owner
//! (crash, SIGKILL, power loss). [`promote_orphaned_captures`] moves unmarked orphans
//! into `failed/` and reports marked ones for manual inspection.
//!
//! The owner takes the lock before writing any artefact, so a capture that has an artefact and a
//! free lock is always orphaned. A directory without an artefact is left alone: its owner may
//! not have taken the lock yet.
//!
//! Non-Unix builds take no file locks (the lock helpers are no-ops there), so ownership cannot be
//! detected: every in-flight capture looks orphaned, and a concurrent `taskvoice inbox` may move
//! a capture into `failed/` (and retry it) while its owner is still processing it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::Utc;
use uuid::Uuid;

use crate::recovery::store::{
    CaptureStage, FailedCapture, FailedCaptureMeta, load_metadata, meta_path_for,
    new_failed_capture_path,
};
use crate::state::{LockGuard, acquire_blocking_lock, try_lock_existing};
use crate::state::{ensure_private_dir, write_private_file_atomic};

const COMMIT_MARKER: &str = "commit-started";
const LOCK_FILE: &str = "owner.lock";
const META_FILE: &str = "meta.json";
const AUDIO_FILE: &str = "audio.wav";
const TRANSCRIPT_FILE: &str = "transcript.txt";
const SUPERSEDED_AUDIO_FILE: &str = "audio.wav.superseded";
/// Extension of a capture directory taken out of the scan to be deleted.
const RETIRED_EXTENSION: &str = "consumed";
/// How long a retired capture without a lock file is left alone, as its owner may still be
/// deleting it. Deleting a directory touches it, so only an abandoned one gets this old.
const ABANDONED_AFTER: std::time::Duration = std::time::Duration::from_secs(10 * 60);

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
        Self::begin(state_dir, AUDIO_FILE, wav_bytes, meta)
    }

    /// Save typed text as a new in-flight capture owned by this process, as if it had been
    /// transcribed already.
    pub fn begin_with_transcript(
        state_dir: &Path,
        text: &str,
        meta: &FailedCaptureMeta,
    ) -> io::Result<Self> {
        Self::begin(state_dir, TRANSCRIPT_FILE, text.as_bytes(), meta)
    }

    fn begin(
        state_dir: &Path,
        file: &str,
        contents: &[u8],
        meta: &FailedCaptureMeta,
    ) -> io::Result<Self> {
        let meta_bytes = meta.to_json()?;
        let root = processing_dir(state_dir);
        ensure_private_dir(&root)?;
        let stamp = Utc::now().format("%Y%m%d-%H%M%S-%3f");
        let suffix = &Uuid::new_v4().simple().to_string()[..6];
        let dir = root.join(format!("{stamp}-{suffix}"));
        ensure_private_dir(&dir)?;
        let written = acquire_blocking_lock(&dir.join(LOCK_FILE)).and_then(|lock| {
            write_private_file_atomic(&dir.join(META_FILE), &meta_bytes, true)?;
            write_private_file_atomic(&dir.join(file), contents, true)?;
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

    /// Delete the capture: it was committed, or the user discarded it. Whatever a failure leaves
    /// behind is deleted by a later [`promote_orphaned_captures`].
    pub fn remove(mut self) -> io::Result<()> {
        let result = retire(&self.dir);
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
    pub fn move_to_failed(mut self, stage: CaptureStage) -> io::Result<FailedCapture> {
        self.resolve_failed(stage)
    }

    fn resolve_failed(&mut self, stage: CaptureStage) -> io::Result<FailedCapture> {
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
            let _ = self.resolve_failed(CaptureStage::Error);
        }
    }
}

/// Move every orphaned in-flight capture (its owner gone) into `failed/` so `taskvoice inbox`
/// can recover it, and delete what earlier deletions left behind. Captures whose owner is alive
/// are left untouched. Returns one result per capture moved, or that could not be moved or
/// deleted.
pub fn promote_orphaned_captures(state_dir: &Path) -> Vec<io::Result<FailedCapture>> {
    let Ok(entries) = fs::read_dir(processing_dir(state_dir)) else {
        return Vec::new();
    };
    let mut results = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let dir = entry.path();
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        if dir.extension().is_some_and(|ext| ext == RETIRED_EXTENSION) {
            if let Err(err) = ignore_not_found(sweep_retired(&dir)) {
                results.push(Err(io::Error::new(
                    err.kind(),
                    format!(
                        "could not delete the finished capture {}: {err}",
                        dir.display()
                    ),
                )));
            }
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
            // Superseded audio means the transcript already went to `failed/` and its owner died
            // before deleting the rest; otherwise the owner may still be setting it up.
            if dir
                .join(SUPERSEDED_AUDIO_FILE)
                .try_exists()
                .unwrap_or(false)
                && let Err(err) = retire(&dir)
            {
                results.push(Err(io::Error::new(
                    err.kind(),
                    format!(
                        "could not delete the finished capture {}: {err}",
                        dir.display()
                    ),
                )));
            }
            continue;
        }
        if !matches!(dir.join(COMMIT_MARKER).try_exists(), Ok(false)) {
            results.push(Err(io::Error::other(format!(
                "a task write may have started. Check Taskwarrior before recovering {} manually",
                dir.display()
            ))));
            continue;
        }
        match move_capture_to_failed(state_dir, &dir, CaptureStage::Interrupted) {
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
    stage: CaptureStage,
) -> io::Result<Option<FailedCapture>> {
    let transcript = dir.join(TRANSCRIPT_FILE);
    let audio = dir.join(AUDIO_FILE);
    let (source, extension) = if transcript.try_exists()? {
        // If a process dies after publishing the transcript but before
        // directory cleanup, its superseded audio must not become a second retry.
        if audio.try_exists()? {
            fs::rename(&audio, dir.join(SUPERSEDED_AUDIO_FILE))?;
        }
        (transcript, "txt")
    } else if audio.try_exists()? {
        (audio, "wav")
    } else {
        return Ok(None);
    };
    let meta = load_metadata(&dir.join(META_FILE))?.map(|meta| FailedCaptureMeta { stage, ..meta });
    let created_at = meta.as_ref().map_or_else(Utc::now, |m| m.created_at);
    let target = new_failed_capture_path(state_dir, created_at, extension)?;
    if let Some(meta) = &meta {
        write_private_file_atomic(&meta_path_for(&target), &meta.to_json()?, true)?;
    }
    if let Err(err) = fs::rename(&source, &target) {
        let _ = fs::remove_file(meta_path_for(&target));
        return Err(err);
    }
    // Persist the new directory entry in `failed/` before retiring the in-flight copy.
    crate::state::sync_parent_dir(&target);
    // The artefact is safe in `failed/`; a later pass deletes whatever this leaves behind.
    let _ = retire(dir);
    Ok(Some(match extension {
        "txt" => FailedCapture::Transcript(target),
        _ => FailedCapture::AudioWav(target),
    }))
}

/// Take a capture directory out of the scan, then delete it. A partially failed deletion never
/// leaves a recording eligible for replay, and [`sweep_retired`] deletes what it leaves.
fn retire(dir: &Path) -> io::Result<()> {
    let retired = dir.with_extension(RETIRED_EXTENSION);
    fs::rename(dir, &retired)?;
    delete_retired(&retired)
}

/// Delete a retired capture directory with its lock file last, so a directory that still has
/// its lock file tells by that lock whether its owner is still at work. Entries that are
/// already gone are fine; everything else is attempted before the first error is returned.
fn delete_retired(dir: &Path) -> io::Result<()> {
    let mut first_error = None;
    for entry in fs::read_dir(dir)? {
        let removed = entry.and_then(|entry| {
            if entry.file_name() == LOCK_FILE {
                Ok(())
            } else if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())
            } else {
                fs::remove_file(entry.path())
            }
        });
        if let Err(err) = ignore_not_found(removed) {
            first_error.get_or_insert(err);
        }
    }
    if let Some(err) = first_error {
        return Err(err);
    }
    ignore_not_found(fs::remove_file(dir.join(LOCK_FILE)))?;
    ignore_not_found(fs::remove_dir(dir))
}

/// Delete a retired capture whose owner did not finish deleting it. One whose owner still holds
/// its lock is left alone, and one without a lock file until it is [`ABANDONED_AFTER`] old.
fn sweep_retired(dir: &Path) -> io::Result<()> {
    let _lock = match try_lock_existing(&dir.join(LOCK_FILE)) {
        Ok(Some(lock)) => Some(lock),
        Ok(None) => return Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let touched = fs::metadata(dir)?.modified()?;
            if touched.elapsed().unwrap_or_default() < ABANDONED_AFTER {
                return Ok(());
            }
            None
        }
        Err(err) => return Err(err),
    };
    delete_retired(dir)
}

fn ignore_not_found(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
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
            clipboard: None,
            captured_at: Some(
                chrono::DateTime::parse_from_rfc3339("2026-12-10T09:30:00+01:00").unwrap(),
            ),
            kind: Default::default(),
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
                stage: CaptureStage::Interrupted,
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
        let moved = failed.move_to_failed(CaptureStage::Asr).unwrap();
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
        let err = capture.move_to_failed(CaptureStage::Asr).unwrap_err();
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
        // The superseded recording left behind is deleted rather than kept forever.
        assert!(in_flight_dirs(tmp.path()).is_empty());
    }

    /// A retired capture as a removal that failed half-way leaves it, holding a recording.
    fn retired_capture(state: &Path, name: &str, with_lock: bool) -> PathBuf {
        let dir = processing_dir(state).join(format!("{name}.consumed"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(AUDIO_FILE), b"RIFFsecret").unwrap();
        fs::write(dir.join(TRANSCRIPT_FILE), "private words").unwrap();
        if with_lock {
            fs::write(dir.join(LOCK_FILE), "").unwrap();
        }
        dir
    }

    fn age_by(dir: &Path, age: std::time::Duration) {
        let then = std::time::SystemTime::now() - age;
        fs::File::open(dir).unwrap().set_modified(then).unwrap();
    }

    #[test]
    fn leftover_retired_captures_are_deleted_but_never_one_still_being_deleted() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path();
        let abandoned = retired_capture(state, "abandoned", true);
        let in_use = retired_capture(state, "in-use", true);
        let owner = acquire_blocking_lock(&in_use.join(LOCK_FILE)).unwrap();
        // Without a lock file, only the age tells a leftover from one being deleted right now.
        let lockless_old = retired_capture(state, "lockless-old", false);
        age_by(&lockless_old, ABANDONED_AFTER * 2);
        let lockless_fresh = retired_capture(state, "lockless-fresh", false);

        assert!(promote_orphaned_captures(state).is_empty());
        assert!(!abandoned.exists());
        assert!(!lockless_old.exists());
        assert!(in_use.join(AUDIO_FILE).exists() && in_use.join(LOCK_FILE).exists());
        assert!(lockless_fresh.join(AUDIO_FILE).exists());
        assert!(list_failed_captures(state).is_empty());

        // Once its owner is gone, the next pass deletes it.
        drop(owner);
        assert!(promote_orphaned_captures(state).is_empty());
        assert!(!in_use.exists());
    }

    #[cfg(unix)]
    #[test]
    fn removing_a_capture_deletes_its_lock_file_last() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let state = tmp.path();
        // SAFETY: geteuid() has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return; // Permissions do not stop root, so the removal cannot be made to fail.
        }
        let capture = InFlightCapture::begin_with_audio(state, b"RIFFdemo", &meta()).unwrap();
        // A subdirectory that cannot be emptied makes the removal fail half-way.
        let stuck = capture.path().join("stuck");
        fs::create_dir(&stuck).unwrap();
        fs::write(stuck.join("file"), "").unwrap();
        fs::set_permissions(&stuck, fs::Permissions::from_mode(0o500)).unwrap();

        assert!(capture.remove().is_err());
        let [retired] = in_flight_dirs(state).try_into().unwrap();
        assert_eq!(retired.extension().unwrap(), "consumed");
        assert!(!retired.join(AUDIO_FILE).exists());
        // The lock file stays until everything else is gone, so a sweep can tell whether the
        // owner is still deleting the directory.
        assert!(retired.join(LOCK_FILE).exists());

        fs::set_permissions(retired.join("stuck"), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(promote_orphaned_captures(state).is_empty());
        assert!(in_flight_dirs(state).is_empty());
    }
}
