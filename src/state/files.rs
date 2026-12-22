//! Shared file operations. Private writes and replacements start with a private temporary
//! file. The intended permissions are applied to that file before publication.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

/// What a completed write must survive. Nothing taskvoice finished writing is lost when
/// taskvoice itself crashes or is killed: the operating system still has it. The levels differ
/// in what a power cut (or a kernel panic) may undo.
///
/// Every replacement is atomic either way: a reader sees the old file or the new one, never a
/// mix. On Apple systems `sync_all` is `F_FULLFSYNC`, which also empties the drive's own cache
/// and costs several milliseconds per call; elsewhere both levels cost about the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Durability {
    /// On stable storage before the call returns, together with the rename: for records that
    /// cannot be rebuilt, such as the undo history, captures kept for `retry`, and the markers
    /// that claim a capture before Taskwarrior is written. The default of
    /// [`write_private_file_atomic`] and [`write_file_atomic_preserving_mode`].
    PowerLoss,
    /// Handed to the drive with a plain `fsync`, without emptying its cache or syncing the
    /// directory: a power cut may bring back the previous version (or, for a new file, no
    /// file). For files that are rebuilt or describe only a running process (`last_repo`, the
    /// hotkey worker's PID, the Markdown mirror, rotated diagnostics, editor drafts).
    Crash,
}

/// Who may read a file written by [`write_file_atomic_with`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileAccess {
    /// Mode `0600` on Unix, also while it is being written.
    Private,
    /// An existing file keeps its permission bits; a new one follows the process umask.
    PreserveExisting,
}

/// Write via a temporary file in the same directory. With `restrict_0600`, only the owner
/// has access on Unix, even while the file is being written. [`Durability::PowerLoss`].
pub fn write_private_file_atomic(
    target: &Path,
    content: &[u8],
    restrict_0600: bool,
) -> io::Result<()> {
    write_atomic(
        target,
        content,
        restrict_0600.then_some(0o600),
        Durability::PowerLoss,
    )
}

/// Retain an existing file's permission bits. New non-private files follow the process umask.
/// Explicitly private output always uses mode `0600` on Unix. [`Durability::PowerLoss`].
pub fn write_file_atomic_preserving_mode(
    target: &Path,
    content: &[u8],
    force_0600: bool,
) -> io::Result<()> {
    let access = if force_0600 {
        FileAccess::Private
    } else {
        FileAccess::PreserveExisting
    };
    write_file_atomic_with(target, content, access, Durability::PowerLoss)
}

/// Replace `target` atomically with the given access and durability.
pub fn write_file_atomic_with(
    target: &Path,
    content: &[u8],
    access: FileAccess,
    durability: Durability,
) -> io::Result<()> {
    let mode = match access {
        FileAccess::Private => Some(0o600),
        FileAccess::PreserveExisting => existing_mode(target)?,
    };
    write_atomic(target, content, mode, durability)
}

/// The permission bits of `target`, when it is an existing regular file (not a symlink).
fn existing_mode(target: &Path) -> io::Result<Option<u32>> {
    #[cfg(unix)]
    {
        match fs::symlink_metadata(target) {
            Ok(meta) if !meta.file_type().is_symlink() => {
                Ok(Some(meta.permissions().mode() & 0o777))
            }
            Ok(_) => Ok(None),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = target;
        Ok(None)
    }
}

/// Flush `file` as `durability` asks.
pub(super) fn sync(file: &File, durability: Durability) -> io::Result<()> {
    match durability {
        Durability::PowerLoss => file.sync_all(),
        Durability::Crash => {
            #[cfg(unix)]
            {
                use std::os::fd::AsRawFd;
                // SAFETY: `fsync` only flushes the open descriptor.
                if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            }
            #[cfg(not(unix))]
            {
                file.sync_all()
            }
        }
    }
}

fn write_atomic(
    target: &Path,
    content: &[u8],
    mode: Option<u32>,
    durability: Durability,
) -> io::Result<()> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        if mode == Some(0o600) {
            builder.mode(0o700);
        }
        builder.create(parent)?;
    }
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp = parent.join(format!(".{name}.tmp.{}", uuid::Uuid::new_v4()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if mode.is_some() {
        opts.mode(0o600);
    }

    let mut file = opts.open(&tmp)?;
    let publish = || -> io::Result<()> {
        file.write_all(content)?;
        #[cfg(unix)]
        if let Some(mode) = mode {
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        sync(&file, durability)?;
        drop(file);
        fs::rename(&tmp, target)
    };
    if let Err(err) = publish() {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }

    // Publication has succeeded. A filesystem that cannot sync directories must not cause
    // callers to replay a write that is already visible.
    #[cfg(unix)]
    if durability == Durability::PowerLoss
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Create a private directory and enforce owner-only access to the final directory on Unix.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(dir)?;
    #[cfg(unix)]
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Open a private append-only file, including old files created with broader permissions.
pub fn open_private_append(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_dir(parent)?;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    let file = opts.open(path)?;
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn private_append_refuses_a_symlink_without_modifying_its_target() {
        let dir = TempDir::new().unwrap();
        let other = dir.path().join("unrelated");
        fs::write(&other, "unchanged").unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o644)).unwrap();
        let link = dir.path().join("history");
        std::os::unix::fs::symlink(&other, &link).unwrap();
        assert!(open_private_append(&link).is_err());
        assert_eq!(
            fs::metadata(&other).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(fs::read_to_string(other).unwrap(), "unchanged");
    }

    #[test]
    fn atomic_replacement_preserves_exact_mode_and_private_append_restricts_existing_files() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("notes.md");
        let mode = || fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        fs::write(&path, "original").unwrap();
        for expected in [0o400, 0o600, 0o640, 0o644, 0o660] {
            fs::set_permissions(&path, fs::Permissions::from_mode(expected)).unwrap();
            write_file_atomic_preserving_mode(&path, b"changed", false).unwrap();
            assert_eq!(mode(), expected);
        }
        open_private_append(&path).unwrap();
        assert_eq!(mode(), 0o600);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        write_file_atomic_preserving_mode(&path, b"private", true).unwrap();
        assert_eq!(mode(), 0o600);
    }

    #[test]
    fn crash_safe_replacement_is_atomic_and_keeps_the_requested_access() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nested").join("last_repo");
        let mode = || fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        write_file_atomic_with(&path, b"first", FileAccess::Private, Durability::Crash).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first");
        assert_eq!(mode(), 0o600);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        write_file_atomic_with(
            &path,
            b"second",
            FileAccess::PreserveExisting,
            Durability::Crash,
        )
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert_eq!(mode(), 0o644);
        // No temporary file is left next to it.
        let names: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["last_repo"]);
    }
}
