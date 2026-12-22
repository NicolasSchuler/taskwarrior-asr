//! Spellings the user asked taskvoice to remember, such as `LoRA` for what speech-to-text hears
//! as "Laura".
//!
//! They live in `spellings.json` in the state directory (mode `0600`, written under
//! `spellings.lock`) and are added only by an explicit `taskvoice spellings add`; Review only
//! suggests that command. [`crate::context::resolve_context`] adds the ones that apply to the
//! capture's project to its vocabulary, so they reach the speech-to-text prompt and the LLM like
//! the `vocabulary` setting, unless `behavior.remember_spellings` is off. A spelling remembered
//! for a project applies in that project and its subprojects (`paper` covers `paper.ablation`);
//! one remembered without a project applies everywhere.

use std::fs;
use std::io;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::state::{acquire_blocking_lock, write_private_file_atomic};

const SPELLINGS_FILE: &str = "spellings.json";
const SPELLINGS_LOCK: &str = "spellings.lock";
const FORMAT_VERSION: u32 = 1;

/// Most spellings kept; adding another drops the oldest.
pub const MAX_SPELLINGS: usize = 200;
/// Most remembered spellings added to one capture's vocabulary, newest first.
pub const MAX_APPLIED: usize = 50;
/// Longest spelling or heard text accepted, in characters.
pub const MAX_SPELLING_CHARS: usize = 60;

/// One remembered spelling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spelling {
    /// How the word is written, e.g. `LoRA`.
    pub spelling: String,
    /// What it was heard as, for the list only (never sent anywhere).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heard: Option<String>,
    /// The project it applies to (with its subprojects); `None` applies everywhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub added_at: DateTime<Utc>,
}

impl Spelling {
    /// Whether this spelling applies to a capture in `project`.
    pub fn applies_to(&self, project: Option<&str>) -> bool {
        match (self.project.as_deref(), project) {
            (None, _) => true,
            (Some(own), Some(project)) => {
                project == own
                    || project
                        .strip_prefix(own)
                        .is_some_and(|rest| rest.starts_with('.'))
            }
            (Some(_), None) => false,
        }
    }

    fn same_entry(&self, spelling: &str, project: Option<&str>) -> bool {
        self.project.as_deref() == project
            && self.spelling.to_lowercase() == spelling.to_lowercase()
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct SpellingsFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    entries: Vec<Spelling>,
}

impl Default for SpellingsFile {
    fn default() -> Self {
        Self {
            version: FORMAT_VERSION,
            entries: Vec::new(),
        }
    }
}

/// Why a spelling was not remembered.
#[derive(Debug, thiserror::Error)]
pub enum SpellingError {
    #[error("the spelling is empty")]
    Empty,
    #[error(
        "a spelling or the word it was heard as is longer than {MAX_SPELLING_CHARS} characters"
    )]
    TooLong,
    #[error("a spelling or the word it was heard as cannot contain control characters")]
    ControlCharacters,
    #[error("could not update {SPELLINGS_FILE} in the state directory: {0}")]
    Io(#[from] io::Error),
}

/// `raw` trimmed, with runs of spaces collapsed, if it is acceptable as a spelling.
fn clean(raw: &str) -> Result<String, SpellingError> {
    let cleaned = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        return Err(SpellingError::Empty);
    }
    if cleaned.chars().any(char::is_control) {
        return Err(SpellingError::ControlCharacters);
    }
    if cleaned.chars().count() > MAX_SPELLING_CHARS {
        return Err(SpellingError::TooLong);
    }
    Ok(cleaned)
}

fn load(state_dir: &Path) -> SpellingsFile {
    // A missing or damaged file remembers nothing; the next `add` rewrites it.
    fs::read(state_dir.join(SPELLINGS_FILE))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default()
}

/// Change `spellings.json` under its lock.
fn update<T>(state_dir: &Path, change: impl FnOnce(&mut Vec<Spelling>) -> T) -> io::Result<T> {
    let _lock = acquire_blocking_lock(&state_dir.join(SPELLINGS_LOCK))?;
    let mut file = load(state_dir);
    let result = change(&mut file.entries);
    file.version = FORMAT_VERSION;
    let body = serde_json::to_vec_pretty(&file).map_err(io::Error::other)?;
    write_private_file_atomic(&state_dir.join(SPELLINGS_FILE), &body, true)?;
    Ok(result)
}

/// Every remembered spelling, oldest first.
pub fn list(state_dir: &Path) -> Vec<Spelling> {
    load(state_dir).entries
}

/// Remember `spelling` (heard as `heard`) for `project`, or everywhere when it is `None`. An
/// entry with the same spelling (ignoring case) and project is replaced; past
/// [`MAX_SPELLINGS`] the oldest entry is dropped. Returns what was stored.
pub fn remember(
    state_dir: &Path,
    spelling: &str,
    heard: Option<&str>,
    project: Option<&str>,
) -> Result<Spelling, SpellingError> {
    let spelling = clean(spelling)?;
    let heard = heard
        .filter(|raw| !raw.trim().is_empty())
        .map(clean)
        .transpose()?;
    let entry = Spelling {
        spelling,
        heard,
        project: project.map(ToString::to_string),
        added_at: Utc::now(),
    };
    let stored = entry.clone();
    update(state_dir, move |entries| {
        entries.retain(|old| !old.same_entry(&entry.spelling, entry.project.as_deref()));
        entries.push(entry);
        let excess = entries.len().saturating_sub(MAX_SPELLINGS);
        entries.drain(..excess);
    })?;
    Ok(stored)
}

/// Forget `spelling` (ignoring case) for `project`, or the one remembered everywhere when it is
/// `None`. Returns how many entries were removed (0 or 1).
pub fn forget(state_dir: &Path, spelling: &str, project: Option<&str>) -> io::Result<usize> {
    if !state_dir.join(SPELLINGS_FILE).exists() {
        return Ok(0);
    }
    let spelling = spelling.split_whitespace().collect::<Vec<_>>().join(" ");
    update(state_dir, |entries| {
        let before = entries.len();
        entries.retain(|old| !old.same_entry(&spelling, project));
        before - entries.len()
    })
}

/// The remembered spellings that apply to a capture in `project`, newest first, at most
/// [`MAX_APPLIED`].
pub fn active_terms(state_dir: &Path, project: Option<&str>) -> Vec<String> {
    load(state_dir)
        .entries
        .into_iter()
        .rev()
        .filter(|entry| entry.applies_to(project))
        .take(MAX_APPLIED)
        .map(|entry| entry.spelling)
        .collect()
}

/// The command that remembers `spelling` for the current project, quoted for a shell, for a
/// suggestion such as Review's after an edit.
pub fn add_command(spelling: &str, heard: &str) -> String {
    format!(
        "taskvoice spellings add {} --heard {}",
        shell_word(spelling),
        shell_word(heard)
    )
}

fn shell_word(text: &str) -> String {
    let plain = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_alphanumeric() || "._-+@%,:=/".contains(c));
    if plain {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spellings_apply_to_their_project_and_its_subprojects_newest_first() {
        let state = tempfile::tempdir().unwrap();
        remember(state.path(), "PyTorch", None, None).unwrap();
        remember(state.path(), "LoRA", Some("Laura"), Some("paper")).unwrap();
        remember(state.path(), "Kubernetes", None, Some("infra")).unwrap();

        assert_eq!(
            active_terms(state.path(), Some("paper")),
            ["LoRA", "PyTorch"]
        );
        assert_eq!(
            active_terms(state.path(), Some("paper.ablation")),
            ["LoRA", "PyTorch"]
        );
        assert_eq!(active_terms(state.path(), Some("paperwork")), ["PyTorch"]);
        assert_eq!(active_terms(state.path(), None), ["PyTorch"]);

        // The same spelling for the same project replaces the old entry and moves it to the end.
        remember(state.path(), "pytorch", None, None).unwrap();
        let all = list(state.path());
        assert_eq!(all.len(), 3);
        assert_eq!(all.last().unwrap().spelling, "pytorch");
        assert_eq!(all[0].heard.as_deref(), Some("Laura"));
    }

    #[test]
    fn forgetting_needs_the_same_project_and_ignores_case() {
        let state = tempfile::tempdir().unwrap();
        assert_eq!(forget(state.path(), "LoRA", None).unwrap(), 0);
        assert!(!state.path().join(SPELLINGS_FILE).exists());

        remember(state.path(), "LoRA", None, Some("paper")).unwrap();
        assert_eq!(forget(state.path(), "lora", None).unwrap(), 0);
        assert_eq!(forget(state.path(), "lora", Some("paper")).unwrap(), 1);
        assert!(list(state.path()).is_empty());
    }

    #[test]
    fn the_store_is_private_bounded_and_rejects_unusable_text() {
        let state = tempfile::tempdir().unwrap();
        for n in 0..MAX_SPELLINGS + 5 {
            remember(state.path(), &format!("Term{n}"), None, None).unwrap();
        }
        let all = list(state.path());
        assert_eq!(all.len(), MAX_SPELLINGS);
        assert_eq!(all[0].spelling, "Term5");
        assert_eq!(active_terms(state.path(), None).len(), MAX_APPLIED);
        assert_eq!(
            active_terms(state.path(), None)[0],
            format!("Term{}", MAX_SPELLINGS + 4)
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(state.path().join(SPELLINGS_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        assert!(matches!(
            remember(state.path(), "  ", None, None),
            Err(SpellingError::Empty)
        ));
        assert!(matches!(
            remember(state.path(), "Lo\x1b[31mRA", None, None),
            Err(SpellingError::ControlCharacters)
        ));
        assert!(matches!(
            remember(state.path(), "LoRA", Some(&"x".repeat(61)), None),
            Err(SpellingError::TooLong)
        ));
        let spaced = remember(state.path(), "  Hugging   Face ", Some(" "), None).unwrap();
        assert_eq!(spaced.spelling, "Hugging Face");
        assert_eq!(spaced.heard, None);

        // A damaged file remembers nothing and is rewritten by the next change.
        fs::write(state.path().join(SPELLINGS_FILE), b"{not json").unwrap();
        assert!(active_terms(state.path(), None).is_empty());
        remember(state.path(), "LoRA", None, None).unwrap();
        assert_eq!(active_terms(state.path(), None), ["LoRA"]);
    }

    #[test]
    fn the_suggested_command_survives_a_shell() {
        assert_eq!(
            add_command("LoRA", "Laura"),
            "taskvoice spellings add LoRA --heard Laura"
        );
        assert_eq!(
            add_command("Hugging Face", "hugging's face"),
            r"taskvoice spellings add 'Hugging Face' --heard 'hugging'\''s face'"
        );
        assert_eq!(
            add_command("$(rm)", "x"),
            "taskvoice spellings add '$(rm)' --heard x"
        );
    }
}
