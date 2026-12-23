//! Local filesystem operations shared by taskvoice stores.
use std::fs::{File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

mod files;
pub(crate) mod format;
pub use files::*;

fn open_lock_file(path: &Path) -> std::io::Result<File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_dir(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

/// An exclusive lock on a file, held until dropped.
///
/// The lock is the standard library's [`File::lock`], which on Linux and macOS is `flock(2)`
/// with `LOCK_EX`: the call taskvoice 0.1.1 made directly. Old and new versions running at the
/// same time during an upgrade therefore exclude each other (see the tests).
pub(crate) struct LockGuard {
    file: File,
}

impl LockGuard {
    /// Overwrite the locked file's contents in place while holding the exclusive lock. The
    /// payload describes the holder, which a power cut ends anyway, so it is flushed with
    /// [`Durability::Crash`].
    pub(crate) fn write_payload(&self, data: &[u8]) -> std::io::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = &self.file;
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(data)?;
        files::sync(file, Durability::Crash)
    }

    /// Clear the locked file's contents before releasing the lock.
    pub(crate) fn clear_payload(&self) -> std::io::Result<()> {
        self.file.set_len(0)
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        // Unlock before closing, so a concurrent fork() in another thread cannot keep the lock
        // held through its copy of the descriptor until exec() closes it.
        let _ = self.file.unlock();
    }
}

/// Take the exclusive lock on `file` without waiting. `Ok(None)` means another holder has it.
fn try_lock(file: File) -> std::io::Result<Option<LockGuard>> {
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(LockGuard { file })),
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(err)) if err.kind() == ErrorKind::Interrupted => continue,
            Err(TryLockError::Error(err)) => return Err(err),
        }
    }
}

pub(crate) fn try_acquire_exclusive_lock(path: &Path) -> std::io::Result<Option<LockGuard>> {
    try_lock(open_lock_file(path)?)
}

/// Wait for a contended workflow lock without stranding a user who has
/// already cancelled the operation. Ordinary uncontended locks never sleep.
pub(crate) fn acquire_interruptible_lock(
    path: &Path,
    cancelled: impl Fn() -> bool,
) -> std::io::Result<LockGuard> {
    loop {
        if cancelled() {
            return Err(std::io::Error::new(
                ErrorKind::Interrupted,
                "stopped while waiting for another taskvoice",
            ));
        }
        if let Some(lock) = try_acquire_exclusive_lock(path)? {
            return Ok(lock);
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
}

/// Lock an existing file through a read-only descriptor, so every payload write fails.
#[cfg(test)]
pub(crate) fn try_lock_read_only_for_tests(path: &Path) -> std::io::Result<Option<LockGuard>> {
    try_lock(File::open(path)?)
}

/// Try to lock an existing lock file without creating it (or its directory). `Ok(None)` means
/// another holder has it; a missing file is an error of kind `NotFound`.
pub(crate) fn try_lock_existing(path: &Path) -> std::io::Result<Option<LockGuard>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    try_lock(file)
}

/// Wait for the exclusive lock on `path`, creating the file (and its private directory) first.
pub(crate) fn acquire_blocking_lock(path: &Path) -> std::io::Result<LockGuard> {
    let file = open_lock_file(path)?;
    loop {
        match file.lock() {
            Ok(()) => return Ok(LockGuard { file }),
            // A signal handler ran while waiting; `flock` does not resume on its own.
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::time::Duration;
    use tempfile::TempDir;

    /// The lock taskvoice 0.1.1 took: `flock(fd, LOCK_EX | LOCK_NB)` on its own descriptor.
    /// `flock` locks belong to an open file description, so two `open` calls in one process
    /// contend exactly as two processes do.
    fn old_try_lock(file: &File) -> bool {
        // SAFETY: the descriptor is valid for the lifetime of `file`.
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
    }

    fn old_unlock(file: &File) {
        // SAFETY: as above.
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        assert_eq!(result, 0, "flock: {}", std::io::Error::last_os_error());
    }

    fn open_rw(path: &Path) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap()
    }

    #[test]
    fn this_lock_and_the_flock_of_older_versions_exclude_each_other() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("state").join("history.lock");

        // A new holder keeps an old contender out, until it lets go.
        let held = try_acquire_exclusive_lock(&path).unwrap().unwrap();
        let old = open_rw(&path);
        assert!(
            !old_try_lock(&old),
            "an old version got in beside a new holder"
        );
        assert!(try_acquire_exclusive_lock(&path).unwrap().is_none());
        assert!(try_lock_existing(&path).unwrap().is_none());
        drop(held);
        assert!(
            old_try_lock(&old),
            "the new holder's lock outlived its guard"
        );

        // An old holder keeps every new entry point out, until it lets go.
        assert!(try_acquire_exclusive_lock(&path).unwrap().is_none());
        assert!(try_lock_existing(&path).unwrap().is_none());
        let interrupted = acquire_interruptible_lock(&path, || true).err().unwrap();
        assert_eq!(interrupted.kind(), ErrorKind::Interrupted);
        old_unlock(&old);
        assert!(try_acquire_exclusive_lock(&path).unwrap().is_some());
    }

    #[test]
    fn a_blocking_wait_ends_when_an_older_version_releases_its_lock() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("retry.lock");
        drop(open_lock_file(&path).unwrap());
        let old = open_rw(&path);
        assert!(old_try_lock(&old));

        let waiter = {
            let path = path.clone();
            std::thread::spawn(move || acquire_blocking_lock(&path).map(|_| ()))
        };
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            !waiter.is_finished(),
            "the wait did not respect the old lock"
        );
        old_unlock(&old);
        waiter.join().unwrap().unwrap();
    }

    #[test]
    fn lock_files_are_private_and_never_followed_through_a_symlink() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("elsewhere");
        std::fs::write(&target, "keep").unwrap();
        let link = dir.path().join("capture.lock");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(try_acquire_exclusive_lock(&link).is_err());
        assert!(try_lock_existing(&link).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");

        let path = dir.path().join("new.lock");
        let _guard = try_acquire_exclusive_lock(&path).unwrap().unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
