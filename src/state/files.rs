//! Shared file operations. Private writes and replacements start with a private temporary
//! file. The intended permissions are applied to that file before publication.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

/// Write via a temporary file in the same directory. With `restrict_0600`, only the owner
/// has access on Unix, even while the file is being written.
pub fn write_private_file_atomic(
    target: &Path,
    content: &[u8],
    restrict_0600: bool,
) -> io::Result<()> {
    write_atomic(target, content, restrict_0600.then_some(0o600))
}

/// Retain an existing file's permission bits. New non-private files follow the process umask.
/// Explicitly private output always uses mode `0600` on Unix.
pub fn write_file_atomic_preserving_mode(
    target: &Path,
    content: &[u8],
    force_0600: bool,
) -> io::Result<()> {
    let mut mode = force_0600.then_some(0o600);
    #[cfg(unix)]
    if !force_0600 {
        mode = match fs::symlink_metadata(target) {
            Ok(meta) if !meta.file_type().is_symlink() => Some(meta.permissions().mode() & 0o777),
            Ok(_) => None,
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };
    }
    write_atomic(target, content, mode)
}

fn write_atomic(target: &Path, content: &[u8], mode: Option<u32>) -> io::Result<()> {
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
        file.sync_all()?;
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
    if let Ok(dir) = File::open(parent) {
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
}
