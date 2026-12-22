//! Private, locked JSON Lines storage for undo history.
use super::{CommittedItem, UndoBatch, UndoBatchReport};
use crate::state::format::{NewerFormat, ReadError, from_json, to_json_line};
use crate::state::{
    LockGuard, acquire_interruptible_lock, open_private_append, write_private_file_atomic,
};
use crate::taskwarrior::TaskwarriorError;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

fn read_regular_file(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(super) fn acquire_history_lock(state_dir: &Path) -> Result<LockGuard, TaskwarriorError> {
    acquire_interruptible_lock(
        &state_dir.join("history.lock"),
        crate::shutdown::termination_requested,
    )
    .map_err(|err| {
        if err.kind() == std::io::ErrorKind::Interrupted && crate::shutdown::termination_requested()
        {
            TaskwarriorError::Cancelled
        } else {
            err.into()
        }
    })
}

pub fn history_path(state_dir: &Path) -> PathBuf {
    state_dir.join("history.jsonl")
}

/// Format version of the `history.jsonl` lines this build writes and reads (see
/// [`crate::state::format`]). Raise it when an older taskvoice could misread a batch, for
/// example when `UndoStep` or `Field` gains a variant.
pub(crate) const HISTORY_FORMAT: u32 = 1;

/// One line of `history.jsonl` as a batch, unless it is damaged or a newer taskvoice wrote it.
fn read_batch(line: &str) -> Result<UndoBatch, ReadError> {
    from_json(line.as_bytes(), HISTORY_FORMAT)
}

/// Batches kept in `history.jsonl`; older ones can no longer be undone.
pub(crate) const MAX_HISTORY_LINES: usize = 2_000;
/// `append_undo_batch` lets the history grow this far past `MAX_HISTORY_LINES` before trimming
/// back to the cap, so the file is rewritten once per this many appends rather than every time.
pub(crate) const HISTORY_TRIM_MARGIN: usize = 200;

/// Append a caller-supplied batch under the history lock. First-party callers
/// hold this same lock across the read, write and journal append.
#[cfg_attr(
    not(test),
    deprecated(
        note = "Use commit_batch or apply_recorded_change to record the mutation under one lock"
    )
)]
#[cfg(test)]
pub fn append_undo_batch(state_dir: &Path, batch: &UndoBatch) -> Result<(), TaskwarriorError> {
    let _lock = acquire_history_lock(state_dir)?;
    let mut batch = batch.clone();
    for item in &mut batch.items {
        if let Some(effect) = &mut item.undo {
            effect.recorded = true;
        }
    }
    append_unlocked(state_dir, &batch)
}

pub(super) fn append_unlocked(state_dir: &Path, batch: &UndoBatch) -> Result<(), TaskwarriorError> {
    let path = history_path(state_dir);

    let existing = match read_regular_file(&path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let existing_lines = existing.as_deref().map_or(0, |bytes| {
        bytes
            .split(|&b| b == b'\n')
            .filter(|line| !line.trim_ascii().is_empty())
            .count()
    });
    if existing_lines >= MAX_HISTORY_LINES + HISTORY_TRIM_MARGIN {
        let mut kept = bytes_to_history_lines(existing.as_deref().unwrap_or_default());
        kept.push(to_json_line(batch, HISTORY_FORMAT)?);
        kept.drain(..kept.len().saturating_sub(MAX_HISTORY_LINES));
        let mut out = kept.join("\n");
        out.push('\n');
        write_private_file_atomic(&path, out.as_bytes(), true)?;
        return Ok(());
    }

    // If a crash left an unterminated fragment at the end of `history.jsonl`, start with a
    // newline so this batch is not glued onto the torn line.
    let needs_leading_newline = existing
        .as_deref()
        .and_then(|bytes| bytes.last())
        .is_some_and(|&b| b != b'\n');

    let mut file = open_private_append(&path)?;
    let mut line = String::new();
    if needs_leading_newline {
        line.push('\n');
    }
    line.push_str(&to_json_line(batch, HISTORY_FORMAT)?);
    line.push('\n');
    file.write_all(line.as_bytes())?;
    file.sync_all()?;
    if existing.is_none() {
        crate::state::sync_parent_dir(&path);
    }
    Ok(())
}

pub fn peek_last_undo_batch(state_dir: &Path) -> Result<Option<UndoBatchReport>, TaskwarriorError> {
    let _lock = acquire_history_lock(state_dir)?;
    peek_last_undo_batch_unlocked(state_dir)
}

fn bytes_to_history_lines(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|&b| b == b'\n')
        .map(|slice| String::from_utf8_lossy(slice).trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

pub(crate) fn read_history_lines(path: &Path) -> Result<Vec<String>, TaskwarriorError> {
    Ok(bytes_to_history_lines(&read_regular_file(path)?))
}

/// Return the newest parseable batch. Unreadable lines after it are skipped rather than wedging
/// undo permanently, but reported: they may be a newer batch that this undo will not touch. A
/// line a newer taskvoice wrote is never skipped: it is refused with
/// [`TaskwarriorError::NewerHistory`], so this version does not undo an older batch instead.
pub(super) fn peek_last_undo_batch_unlocked(
    state_dir: &Path,
) -> Result<Option<UndoBatchReport>, TaskwarriorError> {
    let path = history_path(state_dir);
    if !path.exists() {
        return Ok(None);
    }
    let lines = read_history_lines(&path)?;
    for (skipped, line) in lines.iter().rev().enumerate() {
        let batch = match read_batch(line) {
            Ok(batch) => batch,
            Err(ReadError::Newer(found)) => {
                let what = if skipped == 0 {
                    "the newest batch"
                } else {
                    "a batch newer than the last one this version can read"
                };
                return Err(TaskwarriorError::NewerHistory(NewerFormat::version(
                    &path,
                    what,
                    found,
                    HISTORY_FORMAT,
                )));
            }
            Err(ReadError::Invalid) => continue,
        };
        let mut history_warnings = Vec::new();
        if skipped > 0 {
            history_warnings.push(format!(
                "skipped {skipped} unreadable line(s) at the end of {}; they may hold a newer batch that this undo does not revert",
                path.display()
            ));
        }
        return Ok(Some(UndoBatchReport {
            batch,
            history_warnings,
            warnings: Vec::new(),
            reversals: Vec::new(),
        }));
    }
    Ok(None)
}

/// The batch `batch_id` names, wherever it is in the journal, or `None` once it is gone (undone,
/// or trimmed away). Lines this version cannot read, damaged or newer, are passed over: none of
/// them can be a batch this version wrote under that ID.
pub(super) fn find_undo_batch_unlocked(
    state_dir: &Path,
    batch_id: &str,
) -> Result<Option<UndoBatchReport>, TaskwarriorError> {
    let path = history_path(state_dir);
    if !path.exists() {
        return Ok(None);
    }
    let found = read_history_lines(&path)?
        .iter()
        .rev()
        .filter_map(|line| read_batch(line).ok())
        .find(|batch| batch.batch_id == batch_id);
    Ok(found.map(|batch| UndoBatchReport {
        batch,
        history_warnings: Vec::new(),
        warnings: Vec::new(),
        reversals: Vec::new(),
    }))
}

pub(crate) fn remove_undo_batch_unlocked(
    state_dir: &Path,
    target_batch_id: &str,
) -> Result<Option<UndoBatch>, TaskwarriorError> {
    let path = history_path(state_dir);
    if !path.exists() {
        return Ok(None);
    }
    let lines = read_history_lines(&path)?;
    let mut kept = Vec::new();
    let mut removed = None;

    for line in lines {
        match read_batch(&line) {
            Ok(batch) if removed.is_none() && batch.batch_id == target_batch_id => {
                removed = Some(batch);
            }
            Ok(_) | Err(_) => {
                // Preserve valid and unparseable lines alike so corrupt fragments don't lose data.
                kept.push(line);
            }
        }
    }

    if kept.len() > MAX_HISTORY_LINES {
        kept.drain(..kept.len() - MAX_HISTORY_LINES);
    }

    let mut remaining = kept.join("\n");
    if !remaining.is_empty() {
        remaining.push('\n');
    }
    write_private_file_atomic(&path, remaining.as_bytes(), true)?;
    Ok(removed)
}

pub(super) fn replace_undo_batch_unlocked(
    state_dir: &Path,
    target_batch_id: &str,
    remaining_items: &[CommittedItem],
) -> Result<(), TaskwarriorError> {
    let path = history_path(state_dir);
    if !path.exists() {
        return Ok(());
    }
    let lines = read_history_lines(&path)?;
    let mut kept = Vec::new();
    for line in lines {
        if let Ok(mut batch) = read_batch(&line)
            && batch.batch_id == target_batch_id
        {
            if !remaining_items.is_empty() {
                batch.items = remaining_items.to_vec();
                kept.push(to_json_line(&batch, HISTORY_FORMAT)?);
            }
            continue;
        }
        kept.push(line);
    }
    let mut out = kept.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    write_private_file_atomic(&path, out.as_bytes(), true)?;
    Ok(())
}

/// Remove the latest batch without reversing changes in Taskwarrior.
#[cfg_attr(
    not(test),
    deprecated(note = "Use undo_last_batch for a recorded reversal")
)]
#[cfg(test)]
pub fn pop_last_undo_batch(state_dir: &Path) -> Result<Option<UndoBatch>, TaskwarriorError> {
    let _lock = acquire_history_lock(state_dir)?;
    let Some(last) = peek_last_undo_batch_unlocked(state_dir)? else {
        return Ok(None);
    };
    remove_undo_batch_unlocked(state_dir, &last.batch.batch_id)
}
