//! Approval of the settings in a repository's `.taskvoice.toml` that a cloned repository could
//! abuse.
//!
//! `instructions` and `vocabulary` go into speech-to-text and LLM requests, so a cloned
//! repository could steer how captures become tasks; `sync_markdown` writes the open tasks and
//! findings of the repository's project into a file there (one the repository may track and
//! publish with the next commit), and `meetings_dir` puts meeting notes with full transcripts
//! there. They are used only after the user approved exactly these settings: decisions live in
//! `repo_trust.json` in the state directory (mode `0600`, written under `repo_trust.lock`), one
//! per canonical file path, bound to a SHA-256 digest of [`RepoApproval`]. With `sync_markdown`
//! set, the digest also covers what decides which tasks are written: the project the brief is
//! for, as the context resolves it (so a different one is a change, wherever it comes from), and
//! the file's own `finding_tag`. When any of them changes, the old decision no longer applies.
//! Otherwise `project`, `tags`, `finding_tag` and `language` apply without approval.
//!
//! [`super::resolve_context`] withholds unapproved settings and records them in a per-process
//! list, so the command can say once what it left out ([`take_withheld`]).

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{REPO_SETTINGS_FILE, RepoConfig};
use crate::domain::sanitize_tag;
use crate::state::format::{self, NewerFormat, ReadError};
use crate::state::{acquire_blocking_lock, write_private_file_atomic};

const TRUST_FILE: &str = "repo_trust.json";
const TRUST_LOCK: &str = "repo_trust.lock";
/// See [`crate::state::format`].
const FORMAT_VERSION: u32 = 1;

/// Why `repo_trust.json` could not be updated.
#[derive(Debug, thiserror::Error)]
pub enum TrustError {
    #[error("could not update {TRUST_FILE} in the state directory: {0}")]
    Io(#[from] io::Error),
    #[error(transparent)]
    Newer(#[from] NewerFormat),
    /// Rewriting the file would wipe approvals for other repositories, so it is left untouched.
    #[error("{} is damaged, so nothing was changed; repair it or move it away", .0.display())]
    Damaged(PathBuf),
}

/// The settings of a `.taskvoice.toml` that apply only once approved, as they are shown for
/// approval and then used. Text for models is kept without control characters (see
/// [`RepoApproval::of`]). A new setting that needs approval is one more field here: the digest,
/// the approval prompt, the notice and `trust --json` take it from this struct.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepoApproval {
    /// For the language model.
    pub instructions: Option<String>,
    /// For speech-to-text and the language model.
    pub vocabulary: Vec<String>,
    /// The Markdown file the project brief is written to, as the file names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_markdown: Option<String>,
    /// With `sync_markdown`, the project whose open tasks and findings (with its subprojects')
    /// the brief holds: the file's `project`, else the one named after the repository. `None`
    /// when no name can be made, and then nothing is written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// With `sync_markdown`, the file's own `finding_tag`, which picks the completed tasks the
    /// brief lists as findings. `None` leaves that to the user's `behavior.finding_tag`, whose
    /// changes are the user's own and so need no new approval.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finding_tag: Option<String>,
    /// The folder for meeting notes, as the file names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meetings_dir: Option<String>,
}

impl RepoApproval {
    /// What of `cfg` needs approval, or `None` when nothing does; `project` is the project the
    /// context gives the repository (see [`Self::project`]). Control characters are removed
    /// from the text for models (a NUL, an escape sequence's ESC, a C1 control), except line
    /// breaks and tabs in `instructions`; in a vocabulary term those become spaces. A term,
    /// instructions or path left empty count as absent.
    pub fn of(cfg: &RepoConfig, project: Option<&str>) -> Option<Self> {
        let instructions = cfg
            .instructions
            .as_deref()
            .map(|raw| without_controls(raw, true))
            .map(|text| text.trim().to_string())
            .filter(|s| !s.is_empty());
        let vocabulary: Vec<String> = cfg
            .vocabulary
            .iter()
            .map(|term| without_controls(term, false))
            .map(|term| term.trim().to_string())
            .filter(|term| !term.is_empty())
            .collect();
        let path = |raw: &Option<String>| {
            raw.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        };
        let sync_markdown = path(&cfg.sync_markdown);
        let meetings_dir = path(&cfg.meetings_dir);
        let brief = sync_markdown.is_some();
        let writes = brief || meetings_dir.is_some();
        let approval = Self {
            instructions,
            vocabulary,
            sync_markdown,
            project: project.filter(|_| writes).map(ToOwned::to_owned),
            finding_tag: cfg
                .finding_tag
                .as_deref()
                .and_then(sanitize_tag)
                .filter(|_| brief),
            meetings_dir,
        };
        (approval.has_model_text() || approval.writes_files()).then_some(approval)
    }

    /// Lowercase hex SHA-256, the value a decision is bound to: a format tag and the JSON of
    /// every field, so text cannot move from one setting to another (or between terms) without
    /// changing the digest.
    pub fn digest(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"taskvoice repository settings v2\0");
        // Serializing strings and lists of strings cannot fail.
        hasher.update(serde_json::to_vec(self).unwrap_or_default());
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// Whether text from the file would reach a model.
    pub fn has_model_text(&self) -> bool {
        self.instructions.is_some() || !self.vocabulary.is_empty()
    }

    /// Whether it writes into the repository: a brief or meeting notes.
    pub fn writes_files(&self) -> bool {
        self.sync_markdown.is_some() || self.meetings_dir.is_some()
    }

    /// The settings it holds, as the file names them: `instructions, vocabulary and
    /// sync_markdown`, say.
    pub fn names(&self) -> String {
        let names: Vec<&str> = [
            ("instructions", self.instructions.is_some()),
            ("vocabulary", !self.vocabulary.is_empty()),
            ("sync_markdown", self.sync_markdown.is_some()),
            ("meetings_dir", self.meetings_dir.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, set)| set.then_some(name))
        .collect();
        match names.as_slice() {
            [] => String::new(),
            [one] => (*one).to_owned(),
            [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
        }
    }
}

/// `raw` without control characters; with `multiline`, line breaks and tabs stay (a carriage
/// return goes), otherwise whitespace controls become spaces.
fn without_controls(raw: &str, multiline: bool) -> String {
    raw.chars()
        .filter_map(|c| match c {
            '\n' | '\t' if multiline => Some(c),
            '\r' if multiline => None,
            c if c.is_control() && c.is_whitespace() => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

/// A recorded decision about one file's settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustDecision {
    /// The settings apply: the text is sent to models, the files are written.
    Approved,
    /// The settings are left out without asking again.
    Declined,
}

/// One entry of `repo_trust.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustEntry {
    /// Canonical path of the `.taskvoice.toml` the decision is about.
    pub path: PathBuf,
    /// [`RepoApproval::digest`] of the settings decided on.
    pub sha256: String,
    pub decision: TrustDecision,
    pub decided_at: DateTime<Utc>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustFile {
    #[serde(default)]
    entries: Vec<TrustEntry>,
}

/// Where a file's current text stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustStatus {
    /// Approved as it is now.
    Approved,
    /// Declined as it is now.
    Declined,
    /// Never decided.
    Undecided,
    /// Decided on, but the text changed since.
    Changed,
}

/// A repository's settings that need approval and where they stand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoTrust {
    /// Canonical path of the `.taskvoice.toml`.
    pub file: PathBuf,
    /// The repository root it was found in.
    pub repo_root: PathBuf,
    pub settings: RepoApproval,
    pub status: TrustStatus,
}

/// The canonical path of `repo_root`'s `.taskvoice.toml` (as given when it cannot be resolved).
fn settings_file(repo_root: &Path) -> PathBuf {
    let path = repo_root.join(REPO_SETTINGS_FILE);
    fs::canonicalize(&path).unwrap_or(path)
}

/// Read `repo_trust.json`, refusing a newer format or damaged JSON instead of silently wiping
/// recorded decisions on write.
fn load_checked(state_dir: &Path) -> Result<TrustFile, TrustError> {
    let path = state_dir.join(TRUST_FILE);
    let raw = match fs::read(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(TrustFile::default()),
        Err(err) => return Err(err.into()),
    };
    format::from_json(&raw, FORMAT_VERSION).map_err(|err| match err {
        ReadError::Newer(found) => {
            NewerFormat::version(path, "repository approvals", found, FORMAT_VERSION).into()
        }
        ReadError::Invalid => TrustError::Damaged(path),
    })
}

fn load(state_dir: &Path) -> TrustFile {
    // A missing, newer, or damaged file approves nothing on read-only lookups.
    load_checked(state_dir).unwrap_or_default()
}

fn status_in(file: &TrustFile, path: &Path, digest: &str) -> TrustStatus {
    match file.entries.iter().find(|entry| entry.path == path) {
        None => TrustStatus::Undecided,
        Some(entry) if entry.sha256 != digest => TrustStatus::Changed,
        Some(entry) => match entry.decision {
            TrustDecision::Approved => TrustStatus::Approved,
            TrustDecision::Declined => TrustStatus::Declined,
        },
    }
}

/// Where `cfg` (loaded from `repo_root`, whose project is `default_project`) stands, or `None`
/// when nothing in it needs approval.
pub(super) fn trust_of(
    repo_root: &Path,
    cfg: &RepoConfig,
    state_dir: &Path,
    default_project: Option<&str>,
) -> Option<RepoTrust> {
    let settings = RepoApproval::of(cfg, default_project)?;
    let file = settings_file(repo_root);
    let status = status_in(&load(state_dir), &file, &settings.digest());
    Some(RepoTrust {
        file,
        repo_root: repo_root.to_path_buf(),
        settings,
        status,
    })
}

/// Where the `.taskvoice.toml` of `repo_root` stands: `Ok(None)` when there is no such file or
/// nothing in it needs approval, `Err` with the problem when it does not load.
pub fn repo_trust(repo_root: &Path, state_dir: &Path) -> Result<Option<RepoTrust>, String> {
    match RepoConfig::load_from_repo(repo_root) {
        (Some(cfg), _) => {
            // The project is looked up (with `git`) whenever a file-writing setting (`sync_markdown`
            // or `meetings_dir`) binds to it, as the context chooses it inside the repository.
            let project = (cfg.sync_markdown.is_some() || cfg.meetings_dir.is_some())
                .then(|| super::repository_project(repo_root, &cfg))
                .flatten();
            Ok(trust_of(repo_root, &cfg, state_dir, project.as_deref()))
        }
        (None, Some(problem)) => Err(problem),
        (None, None) => Ok(None),
    }
}

/// Where the `.taskvoice.toml` of `repo_root` keeps meeting notes, once that is approved.
pub fn approved_meetings_dir(repo_root: &Path, state_dir: &Path) -> Option<PathBuf> {
    let trust = repo_trust(repo_root, state_dir).ok().flatten()?;
    let dir = trust.settings.meetings_dir?;
    if trust.status != TrustStatus::Approved {
        return None;
    }
    super::resolve_safe_repo_path(repo_root, &dir, "meetings_dir").ok()
}

/// Change `repo_trust.json` under its lock.
fn update(state_dir: &Path, change: impl FnOnce(&mut Vec<TrustEntry>)) -> Result<(), TrustError> {
    let _lock = acquire_blocking_lock(&state_dir.join(TRUST_LOCK))?;
    let mut file = load_checked(state_dir)?;
    change(&mut file.entries);
    let body = format::to_json_pretty(&file, FORMAT_VERSION).map_err(io::Error::other)?;
    write_private_file_atomic(&state_dir.join(TRUST_FILE), &body, true)?;
    Ok(())
}

/// Record `decision` for the text in `trust`, replacing any earlier decision for the file.
pub fn decide(
    state_dir: &Path,
    trust: &RepoTrust,
    decision: TrustDecision,
) -> Result<(), TrustError> {
    let entry = TrustEntry {
        path: trust.file.clone(),
        sha256: trust.settings.digest(),
        decision,
        decided_at: Utc::now(),
    };
    update(state_dir, |entries| {
        entries.retain(|old| old.path != entry.path);
        entries.push(entry);
    })
}

/// Forget the decision about `file` (a canonical `.taskvoice.toml` path). Returns whether there
/// was one.
pub fn revoke(state_dir: &Path, file: &Path) -> Result<bool, TrustError> {
    let mut removed = false;
    update(state_dir, |entries| {
        let before = entries.len();
        entries.retain(|entry| entry.path != file);
        removed = entries.len() != before;
    })?;
    Ok(removed)
}

/// Every recorded decision.
pub fn decisions(state_dir: &Path) -> Vec<TrustEntry> {
    load(state_dir).entries
}

/// Unapproved settings left out by [`super::resolve_context`] in this process, oldest first.
static WITHHELD: Mutex<Vec<RepoTrust>> = Mutex::new(Vec::new());
/// Files already brought up in this process (asked about or reported).
static ACKNOWLEDGED: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

pub(super) fn record_withheld(trust: RepoTrust) {
    let mut withheld = WITHHELD.lock().unwrap_or_else(|e| e.into_inner());
    if !withheld.iter().any(|known| known.file == trust.file) {
        withheld.push(trust);
    }
}

/// Mark `file` as brought up, so [`take_withheld`] does not report it again.
pub fn acknowledge(file: &Path) {
    ACKNOWLEDGED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(file.to_path_buf());
}

/// The files whose undecided or changed settings were left out in this process and not yet
/// brought up; each is returned once. Declined settings are left out silently.
pub fn take_withheld() -> Vec<RepoTrust> {
    let withheld = std::mem::take(&mut *WITHHELD.lock().unwrap_or_else(|e| e.into_inner()));
    let mut acknowledged = ACKNOWLEDGED.lock().unwrap_or_else(|e| e.into_inner());
    withheld
        .into_iter()
        .filter(|trust| matches!(trust.status, TrustStatus::Undecided | TrustStatus::Changed))
        .filter(|trust| acknowledged.insert(trust.file.clone()))
        .collect()
}
