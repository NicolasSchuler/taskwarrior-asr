//! Approval of the text a repository's `.taskvoice.toml` sends to models.
//!
//! `instructions` and `vocabulary` from `.taskvoice.toml` go into speech-to-text and LLM
//! requests, so a cloned repository could steer how captures become tasks. They are used only
//! after the user approved exactly that text: decisions live in `repo_trust.json` in the state
//! directory (mode `0600`, written under `repo_trust.lock`), one per canonical file path, bound
//! to a SHA-256 digest of the text. When the text changes, the old decision no longer applies.
//! The rest of the file (`project`, `tags`, `finding_tag`, the confined `sync_markdown` and
//! `meetings_dir` paths) applies without approval.
//!
//! [`super::resolve_context`] withholds unapproved text and records it in a per-process list, so
//! the command can say once what it left out ([`take_withheld`]).

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{REPO_SETTINGS_FILE, RepoConfig};
use crate::state::{acquire_blocking_lock, write_private_file_atomic};

const TRUST_FILE: &str = "repo_trust.json";
const TRUST_LOCK: &str = "repo_trust.lock";

/// The text from `.taskvoice.toml` that reaches a model, as it is shown for approval and sent:
/// without control characters (see [`RepoModelText::of`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepoModelText {
    pub instructions: Option<String>,
    pub vocabulary: Vec<String>,
}

impl RepoModelText {
    /// The model text of `cfg`, or `None` when it has none. Control characters are removed
    /// (a NUL, an escape sequence's ESC, a C1 control), except line breaks and tabs in
    /// `instructions`; in a vocabulary term those become spaces. A term or instructions left
    /// empty count as absent.
    pub fn of(cfg: &RepoConfig) -> Option<Self> {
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
        (instructions.is_some() || !vocabulary.is_empty()).then_some(Self {
            instructions,
            vocabulary,
        })
    }

    /// Lowercase hex SHA-256 over the text, the value a decision is bound to: a format tag and
    /// the JSON of every field, so text cannot move from one setting to another (or between
    /// terms) without changing the digest.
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

    /// Which settings hold text: `instructions`, `vocabulary`, or both.
    pub fn parts(&self) -> &'static str {
        match (self.instructions.is_some(), self.vocabulary.is_empty()) {
            (true, false) => "instructions and vocabulary",
            (true, true) => "instructions",
            _ => "vocabulary",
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

/// A recorded decision about one file's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustDecision {
    /// The text is sent to models.
    Approved,
    /// The text is left out without asking again.
    Declined,
}

/// One entry of `repo_trust.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustEntry {
    /// Canonical path of the `.taskvoice.toml` the decision is about.
    pub path: PathBuf,
    /// [`RepoModelText::digest`] of the text decided on.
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

/// A repository's model text and where it stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoTrust {
    /// Canonical path of the `.taskvoice.toml`.
    pub file: PathBuf,
    /// The repository root it was found in.
    pub repo_root: PathBuf,
    pub text: RepoModelText,
    pub status: TrustStatus,
}

/// The canonical path of `repo_root`'s `.taskvoice.toml` (as given when it cannot be resolved).
fn settings_file(repo_root: &Path) -> PathBuf {
    let path = repo_root.join(REPO_SETTINGS_FILE);
    fs::canonicalize(&path).unwrap_or(path)
}

fn load(state_dir: &Path) -> TrustFile {
    // A missing or damaged file approves nothing; the next decision rewrites it.
    fs::read(state_dir.join(TRUST_FILE))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default()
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

/// Where `cfg` (loaded from `repo_root`) stands, or `None` when it sends no text to models.
pub(super) fn trust_of(repo_root: &Path, cfg: &RepoConfig, state_dir: &Path) -> Option<RepoTrust> {
    let text = RepoModelText::of(cfg)?;
    let file = settings_file(repo_root);
    let status = status_in(&load(state_dir), &file, &text.digest());
    Some(RepoTrust {
        file,
        repo_root: repo_root.to_path_buf(),
        text,
        status,
    })
}

/// Where the `.taskvoice.toml` of `repo_root` stands: `Ok(None)` when there is no such file or
/// it sends no text to models, `Err` with the problem when it does not load.
pub fn repo_trust(repo_root: &Path, state_dir: &Path) -> Result<Option<RepoTrust>, String> {
    match RepoConfig::load_from_repo(repo_root) {
        (Some(cfg), _) => Ok(trust_of(repo_root, &cfg, state_dir)),
        (None, Some(problem)) => Err(problem),
        (None, None) => Ok(None),
    }
}

/// Change `repo_trust.json` under its lock.
fn update(state_dir: &Path, change: impl FnOnce(&mut Vec<TrustEntry>)) -> io::Result<()> {
    let _lock = acquire_blocking_lock(&state_dir.join(TRUST_LOCK))?;
    let mut file = load(state_dir);
    change(&mut file.entries);
    let body = serde_json::to_vec_pretty(&file).map_err(io::Error::other)?;
    write_private_file_atomic(&state_dir.join(TRUST_FILE), &body, true)
}

/// Record `decision` for the text in `trust`, replacing any earlier decision for the file.
pub fn decide(state_dir: &Path, trust: &RepoTrust, decision: TrustDecision) -> io::Result<()> {
    let entry = TrustEntry {
        path: trust.file.clone(),
        sha256: trust.text.digest(),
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
pub fn revoke(state_dir: &Path, file: &Path) -> io::Result<bool> {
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

/// Unapproved text left out by [`super::resolve_context`] in this process, oldest first.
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

/// The files whose undecided or changed text was left out in this process and not yet brought
/// up; each is returned once. Declined text is left out silently.
pub fn take_withheld() -> Vec<RepoTrust> {
    let withheld = std::mem::take(&mut *WITHHELD.lock().unwrap_or_else(|e| e.into_inner()));
    let mut acknowledged = ACKNOWLEDGED.lock().unwrap_or_else(|e| e.into_inner());
    withheld
        .into_iter()
        .filter(|trust| matches!(trust.status, TrustStatus::Undecided | TrustStatus::Changed))
        .filter(|trust| acknowledged.insert(trust.file.clone()))
        .collect()
}
