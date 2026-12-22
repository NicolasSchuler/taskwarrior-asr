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

/// The file `path` names: the file a symbolic link points to (followed to the end), so that a
/// replacement written there keeps the link, or `path` itself when it is not a link. The file a
/// link points to need not exist yet, but its folder must: a missing one is more likely a drive
/// that is not there than a folder to create, so that is an error, and the link stays as it is.
pub(crate) fn resolve_link(path: &Path) -> io::Result<std::path::PathBuf> {
    /// As many links as the systems taskvoice runs on follow at most.
    const MAX_LINKS: usize = 40;
    let mut file = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        match fs::symlink_metadata(&file) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = fs::read_link(&file)?;
                file = file.parent().unwrap_or(Path::new("")).join(target);
            }
            _ if file == path => return Ok(file),
            _ => {
                let folder = file.parent().filter(|p| !p.as_os_str().is_empty());
                if folder.is_none_or(Path::is_dir) {
                    return Ok(file);
                }
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "it is a link to {}, whose folder does not exist",
                        file.display()
                    ),
                ));
            }
        }
    }
    Err(io::Error::other("it is a link that leads back to itself"))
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
    if durability == Durability::PowerLoss {
        sync_parent_dir(target);
    }
    Ok(())
}

/// Sync the parent directory of `path` so a newly created or renamed directory entry survives a
/// power cut. Filesystems that cannot sync directories are ignored so callers do not replay an
/// already-visible write.
pub(crate) fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }
    #[cfg(not(unix))]
    let _ = path;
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

/// What [`open_regular`] does with a symbolic link at the path's last component.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Links {
    /// Open what the link points to (still only a regular file).
    Follow,
    /// Refuse it with [`RegularFileError::SymbolicLink`].
    Refuse,
}

/// Why [`open_regular`] or [`read_regular`] did not read a file. The messages complete a
/// sentence that names the file ("`.taskvoice.toml` is a symbolic link").
#[derive(Debug, thiserror::Error)]
pub enum RegularFileError {
    #[error("does not exist")]
    NotFound,
    #[error("is a symbolic link")]
    SymbolicLink,
    /// A folder, named pipe, socket or device.
    #[error("is not a regular file")]
    NotRegular,
    #[error("is larger than {} KiB", limit / 1024)]
    TooLarge { limit: u64 },
    #[error("could not be read: {0}")]
    Io(io::Error),
}

impl From<io::Error> for RegularFileError {
    fn from(err: io::Error) -> Self {
        if err.kind() == io::ErrorKind::NotFound {
            Self::NotFound
        } else {
            Self::Io(err)
        }
    }
}

/// Open `path` for reading if it is a regular file, and return the handle with its metadata.
///
/// A file someone else controls (a cloned repository's `.taskvoice.toml`, a folder that syncs
/// from a phone) can be a named pipe, which would block the open, or a device, which never ends.
/// The path is checked before it is opened, so a pipe or device is normally not opened at all;
/// it is opened without blocking (`O_NONBLOCK`, `O_NOCTTY`, and `O_NOFOLLOW` for
/// [`Links::Refuse`]) and checked again on the open handle, so a file swapped in between is caught
/// too. Reads from a regular file are unaffected by `O_NONBLOCK`.
pub fn open_regular(path: &Path, links: Links) -> Result<(File, fs::Metadata), RegularFileError> {
    let seen = match links {
        Links::Follow => fs::metadata(path)?,
        Links::Refuse => fs::symlink_metadata(path)?,
    };
    if seen.file_type().is_symlink() {
        return Err(RegularFileError::SymbolicLink);
    }
    if !seen.is_file() {
        return Err(RegularFileError::NotRegular);
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(
        libc::O_NONBLOCK
            | libc::O_NOCTTY
            | match links {
                Links::Follow => 0,
                Links::Refuse => libc::O_NOFOLLOW,
            },
    );
    let file = match opts.open(path) {
        Ok(file) => file,
        #[cfg(unix)]
        Err(err) if links == Links::Refuse && err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(RegularFileError::SymbolicLink);
        }
        #[cfg(unix)]
        Err(err) if err.raw_os_error() == Some(libc::ENXIO) => {
            return Err(RegularFileError::NotRegular);
        }
        Err(err) => return Err(err.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(RegularFileError::NotRegular);
    }
    Ok((file, meta))
}

/// Read all of `file`, refusing it once it holds more than `limit` bytes; never reads more than
/// one byte past the limit, also when the file grows while it is read.
pub fn read_to_limit(file: &File, limit: u64) -> Result<Vec<u8>, RegularFileError> {
    let mut bytes = Vec::new();
    io::Read::read_to_end(
        &mut io::Read::take(file, limit.saturating_add(1)),
        &mut bytes,
    )
    .map_err(RegularFileError::Io)?;
    if bytes.len() as u64 > limit {
        return Err(RegularFileError::TooLarge { limit });
    }
    Ok(bytes)
}

/// The contents of the regular file at `path`, at most `limit` bytes, read through one checked
/// handle ([`open_regular`]).
pub fn read_regular(path: &Path, links: Links, limit: u64) -> Result<Vec<u8>, RegularFileError> {
    let (file, meta) = open_regular(path, links)?;
    if meta.len() > limit {
        return Err(RegularFileError::TooLarge { limit });
    }
    read_to_limit(&file, limit)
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

    #[test]
    fn only_regular_files_are_read_and_never_past_the_limit() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("settings.toml");
        fs::write(&file, "project = \"x\"\n").unwrap();
        assert_eq!(
            read_regular(&file, Links::Refuse, 64).unwrap(),
            b"project = \"x\"\n"
        );
        assert!(matches!(
            read_regular(&file, Links::Refuse, 4),
            Err(RegularFileError::TooLarge { limit: 4 })
        ));
        let link = dir.path().join("link.toml");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(matches!(
            read_regular(&link, Links::Refuse, 64),
            Err(RegularFileError::SymbolicLink)
        ));
        assert!(read_regular(&link, Links::Follow, 64).is_ok());
        // A link to a device is refused before anything is opened, also when links are followed.
        let zero = dir.path().join("zero.toml");
        std::os::unix::fs::symlink("/dev/zero", &zero).unwrap();
        assert!(matches!(
            read_regular(&zero, Links::Refuse, 64),
            Err(RegularFileError::SymbolicLink)
        ));
        assert!(matches!(
            read_regular(&zero, Links::Follow, 64),
            Err(RegularFileError::NotRegular)
        ));
        // A named pipe without a writer would block a plain open.
        let pipe = dir.path().join("pipe.toml");
        let name = std::ffi::CString::new(pipe.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `mkfifo` only reads the NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(matches!(
            read_regular(&pipe, Links::Follow, 64),
            Err(RegularFileError::NotRegular)
        ));
        assert!(matches!(
            read_regular(dir.path(), Links::Refuse, 64),
            Err(RegularFileError::NotRegular)
        ));
        assert!(matches!(
            read_regular(&dir.path().join("gone"), Links::Refuse, 64),
            Err(RegularFileError::NotFound)
        ));
    }

    #[test]
    fn a_file_growing_while_it_is_read_is_refused_at_the_limit() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("growing");
        fs::write(&path, "small").unwrap();
        let (file, meta) = open_regular(&path, Links::Refuse).unwrap();
        assert_eq!(meta.len(), 5);
        fs::write(&path, "x".repeat(100)).unwrap();
        assert!(matches!(
            read_to_limit(&file, 10),
            Err(RegularFileError::TooLarge { limit: 10 })
        ));
    }
}
