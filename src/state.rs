//! Local filesystem operations shared by Taskvoice stores.
use std::fs::{File, OpenOptions};
use std::path::Path;

mod files;
pub use files::*;

fn open_lock_file(path: &Path) -> std::io::Result<File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_dir(parent)?;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

/// An exclusive `flock` held until dropped. On non-Unix builds no lock is taken.
pub(crate) struct LockGuard {
    file: File,
}

impl LockGuard {
    /// Overwrite the locked file's contents in place while holding the exclusive lock.
    pub(crate) fn write_payload(&self, data: &[u8]) -> std::io::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = &self.file;
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(data)?;
        file.sync_data()
    }

    /// Clear the locked file's contents before releasing the lock.
    pub(crate) fn clear_payload(&self) -> std::io::Result<()> {
        self.file.set_len(0)
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            // Explicitly unlock before closing so any concurrent fork() in another thread
            // cannot briefly keep the flock held until exec() closes O_CLOEXEC descriptors.
            // SAFETY: file descriptor is valid and owned by this guard.
            unsafe {
                let _ = libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

#[cfg(unix)]
fn try_lock(file: File) -> std::io::Result<Option<LockGuard>> {
    use std::os::unix::io::AsRawFd;
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(Some(LockGuard { file }));
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) || err.raw_os_error() == Some(libc::EAGAIN)
        {
            return Ok(None);
        }
        return Err(err);
    }
}

#[cfg(not(unix))]
fn try_lock(file: File) -> std::io::Result<Option<LockGuard>> {
    Ok(Some(LockGuard { file }))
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
                std::io::ErrorKind::Interrupted,
                "cancelled before acquiring the lock",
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
    let mut opts = OpenOptions::new();
    opts.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    try_lock(opts.open(path)?)
}

#[cfg(unix)]
pub(crate) fn acquire_blocking_lock(path: &Path) -> std::io::Result<LockGuard> {
    use std::os::unix::io::AsRawFd;
    let file = open_lock_file(path)?;
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc == 0 {
            return Ok(LockGuard { file });
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(err);
    }
}

#[cfg(not(unix))]
pub(crate) fn acquire_blocking_lock(path: &Path) -> std::io::Result<LockGuard> {
    open_lock_file(path).map(|file| LockGuard { file })
}
