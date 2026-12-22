//! Durable queue transitions for existing saved inputs. Retry and drop hold
//! retry.lock. Producers publish new, uniquely named inputs independently.
pub(crate) mod imported;
pub(crate) mod inbox;
pub(crate) mod store;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::domain::StructuredItem;
use crate::state::write_private_file_atomic;
use store::{FailedItemsPayload, failed_dir, meta_path_for, new_failed_capture_path};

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

/// The hint that captures wait in `failed/`, or `None` when there are none.
pub(crate) fn failed_captures_hint(count: usize) -> Option<String> {
    match count {
        0 => None,
        1 => Some("1 failed capture waiting — run `taskvoice retry`".to_string()),
        n => Some(format!(
            "{n} failed captures waiting — run `taskvoice retry`"
        )),
    }
}

/// The line `status` shows while captures wait in the inbox.
pub(crate) fn inbox_hint(count: usize) -> Option<String> {
    match count {
        0 => None,
        1 => Some("1 capture waits in the inbox — run `taskvoice inbox`".to_string()),
        n => Some(format!(
            "{n} captures wait in the inbox — run `taskvoice inbox`"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use store::{list_failed_captures, save_failed_transcript};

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
