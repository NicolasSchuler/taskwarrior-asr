//! Pause notes (`taskvoice pause`, `taskvoice resume`): what you were doing in a project and what
//! comes next, kept while you work elsewhere and shown again when you come back.
//!
//! One note per project, in `paused/<digest>.json` in the state directory (folder `0700`, file
//! `0600`). The digest is the first 16 hexadecimal digits of the SHA-256 of the project name, so
//! every project name maps to a safe file name that differs from other projects' even on a
//! file system that ignores case; the file also names its project, which [`load`] checks. A new
//! pause replaces the project's note, `resume --clear` removes it. A note that cannot be read is
//! never replaced (it holds what the user typed). Notes are private and local: no other command,
//! the MCP server or a model reads them, and no log records their text.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Timelike, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::state::format::{self, NewerFormat, ReadError};
use crate::state::{ensure_private_dir, write_private_file_atomic};

const PAUSED_DIR: &str = "paused";
/// See [`crate::state::format`].
const FORMAT_VERSION: u32 = 1;
/// Longest note kept, in characters.
pub(crate) const MAX_NOTE_CHARS: usize = 2_000;

/// What `taskvoice pause` saved for one project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PauseNote {
    /// The project paused; the file is found by it.
    pub project: String,
    /// The user's note, as typed (line breaks kept, other control characters removed).
    pub note: String,
    pub paused_at: DateTime<Utc>,
    /// The repository the pause was taken in, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<PathBuf>,
    /// The checked-out branch then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The abbreviated commit `HEAD` named then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// The project's started tasks then.
    #[serde(default)]
    pub active: Vec<PausedTask>,
}

impl PauseNote {
    /// When changes since the pause start: the first whole second after it. Taskwarrior keeps
    /// times in whole seconds, so a change in the second of the pause itself, which most likely
    /// came before it, does not count as one since.
    pub(crate) fn changes_from(&self) -> DateTime<Utc> {
        let next = self.paused_at + chrono::Duration::seconds(1);
        next.with_nanosecond(0).unwrap_or(next)
    }
}

/// A task that was started when the project was paused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PausedTask {
    pub uuid: String,
    pub description: String,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PauseError {
    #[error("a pause note needs text: what you were doing and what comes next")]
    Empty,
    #[error("a pause note is longer than {MAX_NOTE_CHARS} characters")]
    TooLong,
    #[error("could not use the pause note in the state directory: {0}")]
    Io(#[from] io::Error),
    #[error(transparent)]
    Newer(#[from] NewerFormat),
    /// Replacing the file would lose what the user typed, so it is left as it is.
    #[error("{} is damaged, so it was left as it is; move it away to pause again", .0.display())]
    Damaged(PathBuf),
}

/// `raw` as a note: terminal sequences and control characters other than line breaks removed,
/// tabs as spaces, each line trimmed at its end, blank lines at either end dropped.
pub(crate) fn clean_note(raw: &str) -> Result<String, PauseError> {
    let stripped = crate::text::strip_ansi(raw);
    let lines: Vec<String> = stripped
        .lines()
        .map(|line| {
            line.chars()
                .filter_map(|c| match c {
                    '\t' => Some(' '),
                    c if c.is_control() => None,
                    c => Some(c),
                })
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect();
    let note = lines.join("\n").trim().to_owned();
    if note.is_empty() {
        return Err(PauseError::Empty);
    }
    if note.chars().count() > MAX_NOTE_CHARS {
        return Err(PauseError::TooLong);
    }
    Ok(note)
}

fn note_path(state_dir: &Path, project: &str) -> PathBuf {
    let digest = Sha256::digest(project.as_bytes());
    let name: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    state_dir.join(PAUSED_DIR).join(format!("{name}.json"))
}

/// The note saved for `project`, if any.
pub(crate) fn load(state_dir: &Path, project: &str) -> Result<Option<PauseNote>, PauseError> {
    let path = note_path(state_dir, project);
    let raw = match fs::read(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let note: PauseNote = format::from_json(&raw, FORMAT_VERSION).map_err(|err| match err {
        ReadError::Newer(found) => PauseError::from(NewerFormat::version(
            &path,
            "the pause note",
            found,
            FORMAT_VERSION,
        )),
        ReadError::Invalid => PauseError::Damaged(path.clone()),
    })?;
    // Another project whose name has the same digest prefix.
    Ok((note.project == project).then_some(note))
}

/// Save `note`, replacing the project's earlier one. Returns the file written.
pub(crate) fn save(state_dir: &Path, note: &PauseNote) -> Result<PathBuf, PauseError> {
    // Refuses a note this version cannot read, which would otherwise be lost.
    load(state_dir, &note.project)?;
    let path = note_path(state_dir, &note.project);
    ensure_private_dir(&state_dir.join(PAUSED_DIR))?;
    let body = format::to_json_pretty(note, FORMAT_VERSION).map_err(io::Error::other)?;
    write_private_file_atomic(&path, &body, true)?;
    Ok(path)
}

/// Remove the note saved for `project`; whether there was one.
pub(crate) fn remove(state_dir: &Path, project: &str) -> Result<bool, PauseError> {
    if load(state_dir, project)?.is_none() {
        return Ok(false);
    }
    fs::remove_file(note_path(state_dir, project))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn note(project: &str, text: &str) -> PauseNote {
        PauseNote {
            project: project.into(),
            note: text.into(),
            paused_at: "2026-12-20T09:30:00Z".parse().unwrap(),
            repo_root: Some("/work/paper".into()),
            branch: Some("main".into()),
            commit: Some("abc1234".into()),
            active: vec![PausedTask {
                uuid: "0b3e1f9a-8f0e-4c55-9d5c-1a2b3c4d5e6f".into(),
                description: "Compare the tokenizer outputs".into(),
            }],
        }
    }

    #[test]
    fn notes_are_kept_per_project_privately_and_replaced_by_the_next_pause() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path();
        assert_eq!(load(state, "paper").unwrap(), None);
        let path = save(state, &note("paper", "first")).unwrap();
        save(state, &note("Paper", "other case")).unwrap();
        save(state, &note("paper", "second")).unwrap();
        assert_eq!(load(state, "paper").unwrap().unwrap().note, "second");
        assert_eq!(load(state, "Paper").unwrap().unwrap().note, "other case");
        assert_eq!(load(state, "paper.ablation").unwrap(), None);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("{\n  \"v\": 1,"), "{text}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(path.parent().unwrap()), 0o700);
        }
        assert!(remove(state, "paper").unwrap());
        assert!(!remove(state, "paper").unwrap());
        assert_eq!(load(state, "paper").unwrap(), None);
        assert!(load(state, "Paper").unwrap().is_some());
    }

    #[test]
    fn changes_count_from_the_first_whole_second_after_the_pause() {
        let mut paused = note("paper", "x");
        paused.paused_at = "2026-12-20T09:30:00.250Z".parse().unwrap();
        assert_eq!(
            paused.changes_from(),
            "2026-12-20T09:30:01Z".parse::<DateTime<Utc>>().unwrap()
        );
    }

    #[test]
    fn a_note_this_version_cannot_read_is_never_replaced() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path();
        let path = save(state, &note("paper", "kept")).unwrap();
        for unreadable in [r#"{"v":2,"project":"paper"}"#, "{not json"] {
            fs::write(&path, unreadable).unwrap();
            let err = save(state, &note("paper", "new")).unwrap_err();
            assert!(
                matches!(err, PauseError::Newer(_) | PauseError::Damaged(_)),
                "{err}"
            );
            assert!(remove(state, "paper").is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), unreadable);
        }
    }

    #[test]
    fn notes_lose_terminal_sequences_but_keep_their_lines() {
        assert_eq!(
            clean_note("\n  The baseline passed.\u{1b}[2J\t\nNext:\u{7} compare outputs  \n\n")
                .unwrap(),
            "The baseline passed.\nNext: compare outputs"
        );
        assert!(matches!(
            clean_note(" \n\u{1b}[0m "),
            Err(PauseError::Empty)
        ));
        assert!(matches!(
            clean_note(&"x".repeat(MAX_NOTE_CHARS + 1)),
            Err(PauseError::TooLong)
        ));
    }
}
