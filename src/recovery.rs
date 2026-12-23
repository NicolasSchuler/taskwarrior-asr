//! Durable queue transitions for existing saved inputs. Retry and drop hold
//! retry.lock. Producers publish new, uniquely named inputs independently.
//!
//! `failed/` holds two kinds of captures: those queued on purpose ([`inbox`]) and those saved
//! after a failure ([`store`]). [`waiting_captures`] is the one list of both that
//! `taskvoice inbox` shows and numbers.
pub(crate) mod imported;
pub(crate) mod inbox;
pub(crate) mod store;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::config::shell_arg;
use crate::domain::StructuredItem;
use crate::state::write_private_file_atomic;
use store::{
    FailedCapture, FailedItemsPayload, failed_dir, list_failed_captures, meta_path_for,
    new_failed_capture_path,
};

/// A capture that waits in `failed/` for a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WaitingCapture {
    /// Queued on purpose, by the hotkey, an import or a harvest (`*.inbox.json`).
    Queued(PathBuf),
    /// Saved after a failure: what `retry` lists and replays.
    Failed(FailedCapture),
}

impl WaitingCapture {
    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::Queued(path) => path,
            Self::Failed(capture) => capture.path(),
        }
    }

    /// The `kind` of `inbox --json`.
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Queued(_) => "queued",
            Self::Failed(_) => "failed",
        }
    }
}

/// Every waiting capture, oldest first. File names start with the time a capture was saved, so
/// sorting by name keeps the order while captures come and go: a new one goes to the end.
pub(crate) fn waiting_captures(state_dir: &Path) -> Vec<WaitingCapture> {
    let queued = inbox::list_entries(state_dir)
        .into_iter()
        .map(WaitingCapture::Queued);
    let failed = list_failed_captures(state_dir)
        .into_iter()
        .map(WaitingCapture::Failed);
    let mut captures: Vec<WaitingCapture> = queued.chain(failed).collect();
    captures.sort_by(|a, b| a.path().cmp(b.path()));
    captures
}

/// The command that opens the capture saved at `path`. It gives the whole file name, which means
/// the same capture however the list changes; a number does not.
pub(crate) fn inbox_command(path: &Path) -> String {
    let name = inbox::entry_name(path);
    format!("taskvoice inbox {}", shell_arg(Path::new(&name)))
}

/// A claim is made only after Review. If the process disappears during the
/// external command, the original is retained outside the retryable suffixes.
pub(crate) struct RetryClaim<'a> {
    original: &'a Path,
    held: PathBuf,
}

impl<'a> RetryClaim<'a> {
    pub(crate) fn begin(original: &'a Path) -> io::Result<Self> {
        let mut name = original.as_os_str().to_os_string();
        name.push(".committing");
        let held = PathBuf::from(name);
        if held.try_exists()? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "an earlier write needs reconciliation",
            ));
        }
        fs::rename(original, &held)?;
        #[cfg(unix)]
        if let Some(parent) = original.parent()
            && let Err(error) = fs::File::open(parent).and_then(|dir| dir.sync_all())
        {
            // No external command has run yet. Restore the input if the
            // claim could not be made durable.
            fs::rename(&held, original).map_err(|restore| {
                let message = format!(
                    "could not restore the saved input at {} ({restore}). No tasks were written",
                    held.display()
                );
                io::Error::new(restore.kind(), message)
            })?;
            return Err(error);
        }
        Ok(Self { original, held })
    }

    /// Restore only when the attempt definitely made no changes.
    pub(crate) fn restore(self) -> io::Result<()> {
        fs::rename(self.held, self.original)
    }

    pub(crate) fn finish(self) -> io::Result<()> {
        fs::remove_file(self.held)?;
        match fs::remove_file(meta_path_for(self.original)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }
}

/// Keep uncertain writes out of normal retry, even if the caller did not
/// have a microphone safety copy (typed text or a supplied audio file).
pub(crate) fn save_uncertain(state: &Path, item: StructuredItem) -> io::Result<PathBuf> {
    let path = new_failed_capture_path(state, chrono::Utc::now(), "items.json.uncertain")?;
    let payload = FailedItemsPayload {
        items: vec![item],
        transcript: None,
    };
    write_private_file_atomic(&path, &serde_json::to_vec_pretty(&payload)?, true)?;
    Ok(path)
}

pub(crate) fn pending_checks(state: &Path) -> Vec<PathBuf> {
    let Ok(files) = fs::read_dir(failed_dir(state)) else {
        return vec![];
    };
    files
        .flatten()
        .map(|f| f.path())
        .filter(|p| {
            p.extension()
                .is_some_and(|ext| ext == "committing" || ext == "uncertain")
        })
        .collect()
}

/// The hint that captures saved after a failure wait, or `None` when there are none. It names the
/// list, because `taskvoice inbox` alone opens the oldest capture, which may be a queued one.
pub(crate) fn failed_captures_hint(count: usize) -> Option<String> {
    match count {
        0 => None,
        1 => Some("1 failed capture waits: run `taskvoice inbox --list`".to_string()),
        n => Some(format!(
            "{n} failed captures wait: run `taskvoice inbox --list`"
        )),
    }
}

/// The line `status` and `today` show while captures wait, queued and failed ones counted together.
pub(crate) fn inbox_hint(count: usize) -> Option<String> {
    match count {
        0 => None,
        1 => Some("1 capture waits in the inbox: run `taskvoice inbox`".to_string()),
        n => Some(format!(
            "{n} captures wait in the inbox: run `taskvoice inbox`"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use store::save_failed_transcript;

    /// The two kinds share one list, oldest first; a claimed capture, a staged import and a
    /// sidecar are not in it.
    #[test]
    fn queued_and_failed_captures_wait_in_one_list_oldest_first() {
        let state = tempfile::tempdir().unwrap();
        let dir = failed_dir(state.path());
        fs::create_dir_all(&dir).unwrap();
        for name in [
            "20261222-101500-000-cccccc.wav",
            "20261222-091500-000-aaaaaa.txt",
            "20261222-093000-000-bbbbbb.inbox.json",
            "20261222-093000-000-bbbbbb.inbox.json.meta.json",
            "20261222-080000-000-dddddd.inbox.json.committing",
            "20261222-080000-000-eeeeee.items.json.uncertain",
            "20261222-080000-000-ffffff.inbox.json.importing",
        ] {
            fs::write(dir.join(name), "").unwrap();
        }
        let waiting = waiting_captures(state.path());
        let shown: Vec<(&str, String)> = waiting
            .iter()
            .map(|capture| (capture.kind(), inbox_command(capture.path())))
            .collect();
        assert_eq!(
            shown,
            [
                (
                    "failed",
                    "taskvoice inbox 20261222-091500-000-aaaaaa.txt".to_string()
                ),
                (
                    "queued",
                    "taskvoice inbox 20261222-093000-000-bbbbbb.inbox.json".to_string()
                ),
                (
                    "failed",
                    "taskvoice inbox 20261222-101500-000-cccccc.wav".to_string()
                ),
            ]
        );
    }

    #[test]
    fn a_retry_claim_is_restored_only_for_a_definite_failure() {
        let state = tempfile::tempdir().unwrap();
        let path = save_failed_transcript(state.path(), "sample").unwrap();
        let claim = RetryClaim::begin(&path).unwrap();
        assert!(list_failed_captures(state.path()).is_empty());
        claim.restore().unwrap();
        assert_eq!(list_failed_captures(state.path()).len(), 1);
        let claim = RetryClaim::begin(&path).unwrap();
        drop(claim);
        assert_eq!(pending_checks(state.path()).len(), 1);
        assert!(list_failed_captures(state.path()).is_empty());
    }

    #[test]
    fn cleanup_failure_does_not_make_saved_input_eligible_again() {
        let state = tempfile::tempdir().unwrap();
        let path = save_failed_transcript(state.path(), "sample").unwrap();
        fs::create_dir(meta_path_for(&path)).unwrap();
        assert!(RetryClaim::begin(&path).unwrap().finish().is_err());
        assert!(list_failed_captures(state.path()).is_empty());
    }
}
