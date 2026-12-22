//! Where a command runs: the Git repository, its Taskwarrior project, its `.taskvoice.toml`,
//! and the project brief built from it.
//!
//! [`resolve_context`] turns the working directory, an explicit `-p` and the configuration into a
//! [`ResolvedContext`]; every flow that reads or writes tasks resolves one first. This module also
//! owns `last_repo` in the state directory (the repository the global hotkey falls back to) and
//! writes the optional `sync_markdown` mirror of the brief.
//!
//! It does not run Taskwarrior commands itself; task data comes through [`crate::taskwarrior::TaskwarriorClient`].
//! Invariants: paths taken from `.taskvoice.toml` are confined to the repository root (no absolute
//! paths, `..`, `.git/` or symlinked components, see [`resolve_safe_repo_path`]); its
//! `instructions` and `vocabulary` reach a model, and its `sync_markdown` and `meetings_dir` are
//! written, only once the user approved exactly these settings (for the brief also the project
//! it is for and the file's `finding_tag`, see `trust`), while the user's
//! remembered spellings (`crate::spellings`) join the vocabulary without approval; `git` calls run under `GIT_METADATA_TIMEOUT`; a `-p` override for another
//! project never writes that project's tasks into this repository's `sync_markdown` file.

mod brief;
pub(crate) mod code_ref;
mod git_cache;
mod trust;
pub use brief::*;
pub(crate) use git_cache::GitCache;
pub(crate) use trust::{
    RepoTrust, TrustDecision, TrustStatus, acknowledge, approved_meetings_dir, decide, decisions,
    repo_trust, revoke, take_withheld,
};

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{
    Config, TomlSchema, describe_toml_error, unknown_keys, unknown_settings_warning,
};
use crate::domain::{sanitize_project, sanitize_tag};
use crate::spellings;
use crate::state::{
    Durability, FileAccess, Links, RegularFileError, ensure_private_dir, read_regular,
    write_file_atomic_with,
};
use crate::taskwarrior::output_with_deadline;

/// The per-repository settings file at the root of a Git repository.
pub(crate) const REPO_SETTINGS_FILE: &str = ".taskvoice.toml";

/// The most of `.taskvoice.toml` that is read; a larger file is ignored with a warning. A file
/// of settings written by hand stays far below it.
pub(crate) const MAX_REPO_SETTINGS_BYTES: u64 = 64 * 1024;

/// Where `.taskvoice.toml` is documented, for its error messages.
const REPO_SETTINGS_DOCS: &str = concat!(
    "see ",
    env!("CARGO_PKG_REPOSITORY"),
    "/blob/master/docs/projects.md#per-repository-settings"
);

/// Deadline for each `git rev-parse` metadata call. A repository on a hung network filesystem
/// then degrades to "no git metadata" instead of freezing the CLI or MCP server.
const GIT_METADATA_TIMEOUT: Duration = Duration::from_secs(5);

/// Per-repository settings: `.taskvoice.toml` at the root of a Git repository, written by hand.
///
/// Every field is optional (`#[serde(default)]` on the struct). Unknown keys do not fail the
/// load; [`RepoConfig::load_from_repo`] reports them as a warning. A file that does not parse is
/// ignored as a whole, with a warning.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RepoConfig {
    /// Taskwarrior project for this repository, instead of one derived from the repository name.
    pub project: Option<String>,
    /// Tags added to every task captured in this repository; invalid tags are dropped.
    pub tags: Vec<String>,
    /// Terms passed to ASR and the LLM in addition to the global `vocabulary`, once approved.
    pub vocabulary: Vec<String>,
    /// Tag marking findings in this repository; overrides `behavior.finding_tag`.
    pub finding_tag: Option<String>,
    /// Repository-relative `.md` / `.markdown` file to keep a copy of the project brief in, once
    /// approved.
    pub sync_markdown: Option<String>,
    /// Repository-relative directory for meeting notes; overrides `meeting.dir` once approved.
    pub meetings_dir: Option<String>,
    /// LLM instructions for this repository, added after the global `llm.instructions`, once
    /// approved.
    pub instructions: Option<String>,
    /// Language tag (`en`, `de`, `pt-BR`) that task descriptions and meeting notes captured in
    /// this repository are written in, whatever language was spoken or typed. Unset keeps them
    /// in the language of the input. Applies without approval, like `project` and `tags`: it must
    /// be a language tag ([`language_tag`]), so it cannot carry instructions; anything else is
    /// ignored with a warning.
    pub language: Option<String>,
}

impl RepoConfig {
    /// A `RepoConfig` with every field populated, used so [`unknown_keys`] suggests unset
    /// optional keys too. Exhaustive on purpose so new fields cannot be left out.
    pub(crate) fn all_fields_exemplar() -> Self {
        Self {
            project: Some("paper".into()),
            tags: vec!["research".into()],
            vocabulary: vec!["RoPE".into()],
            finding_tag: Some("note".into()),
            sync_markdown: Some("TASKS.md".into()),
            meetings_dir: Some("meetings".into()),
            instructions: Some("only deadlines".into()),
            language: Some("en".into()),
        }
    }

    /// The keys `.taskvoice.toml` may hold, for warnings and parse errors.
    fn schema() -> TomlSchema {
        TomlSchema::new(&Self::all_fields_exemplar(), &[], REPO_SETTINGS_DOCS)
    }

    /// Load `<repo_root>/.taskvoice.toml`. Returns the settings (`None` when the file is absent,
    /// unreadable or malformed) and a warning to show the user, if any.
    ///
    /// A cloned repository decides what this path is, so it is read only as a regular file of at
    /// most [`MAX_REPO_SETTINGS_BYTES`], through one handle that follows no symbolic link and
    /// never waits on a pipe or device ([`read_regular`]). Anything else is ignored with a
    /// warning, as a file that does not parse is.
    pub fn load_from_repo(repo_root: &Path) -> (Option<Self>, Option<String>) {
        let path = repo_root.join(REPO_SETTINGS_FILE);
        let raw = match read_regular(&path, Links::Refuse, MAX_REPO_SETTINGS_BYTES) {
            Ok(bytes) => bytes,
            Err(RegularFileError::NotFound) => return (None, None),
            Err(why) => {
                let hint = match why {
                    RegularFileError::SymbolicLink | RegularFileError::NotRegular => {
                        "; taskvoice reads only a regular file there"
                    }
                    _ => "",
                };
                return (
                    None,
                    Some(format!("ignoring {}: it {why}{hint}", path.display())),
                );
            }
        };
        let Ok(raw) = String::from_utf8(raw) else {
            return (
                None,
                Some(format!("ignoring {}: it is not UTF-8 text", path.display())),
            );
        };
        let schema = Self::schema();
        let parsed = toml::from_str::<toml::Table>(&raw)
            .and_then(|table| Ok((toml::from_str::<Self>(&raw)?, table)));
        match parsed {
            Ok((cfg, table)) => {
                let unknown = unknown_keys(&table, &schema.table);
                let warning =
                    (!unknown.is_empty()).then(|| unknown_settings_warning(&unknown, &path));
                (Some(cfg), warning)
            }
            Err(e) => (
                None,
                Some(format!(
                    "ignoring malformed {}: {}",
                    path.display(),
                    describe_toml_error(&raw, &e, &schema)
                )),
            ),
        }
    }
}

/// Where [`ResolvedContext::project`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextSource {
    /// `-p` / `--project`, or the MCP `project` argument.
    Explicit,
    /// The Git repository containing the working directory.
    GitRepo,
    /// The repository recorded in `last_repo`, used when the working directory is not in one.
    LastRepo,
    /// No project.
    Global,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitMetadata {
    pub toplevel: PathBuf,
    /// Main repository name derived from `--git-common-dir` so worktrees share one project.
    pub common_repo_name: Option<String>,
    /// The branch, and the commit once asked for (see [`GitRef`]).
    #[serde(skip)]
    pub git_ref: GitRef,
}

/// The Git reference a finding is annotated with: `branch@short-sha`, or either part alone (a
/// detached `HEAD` has no branch, an unborn branch no commit). The branch comes with the
/// repository lookup; the short SHA takes one more `git rev-parse`, so it runs only when
/// [`Self::resolve`] is first called (when a finding is written), and then once for all clones.
#[derive(Debug, Clone, Default)]
pub struct GitRef {
    branch: Option<String>,
    /// The repository whose `HEAD` to abbreviate; `None` without a commit to name.
    root: Option<PathBuf>,
    sha: std::sync::Arc<std::sync::OnceLock<Option<String>>>,
}

impl GitRef {
    /// The checked-out branch; `None` for a detached `HEAD` or outside a repository.
    pub fn branch(&self) -> Option<&str> {
        self.branch.as_deref()
    }

    /// `branch@short-sha` (or either part alone), running `git rev-parse --short HEAD` the first
    /// time it is needed.
    pub fn resolve(&self) -> Option<String> {
        match (self.branch.as_deref(), self.commit()) {
            (Some(branch), Some(sha)) => Some(format!("{branch}@{sha}")),
            (None, Some(sha)) => Some(sha.to_owned()),
            (Some(branch), None) => Some(branch.to_owned()),
            (None, None) => None,
        }
    }

    /// The abbreviated commit `HEAD` names, running `git rev-parse --short HEAD` the first time
    /// it is needed; `None` outside a repository or before its first commit.
    pub fn commit(&self) -> Option<&str> {
        self.sha
            .get_or_init(|| self.root.as_deref().and_then(short_head_sha))
            .as_deref()
    }

    /// A reference already resolved to `branch@sha` (or either part alone), for tests.
    #[cfg(test)]
    pub(crate) fn known(reference: &str) -> Self {
        let (branch, sha) = match reference.rsplit_once('@') {
            Some((branch, sha)) => (Some(branch.to_owned()), Some(sha.to_owned())),
            None => (None, Some(reference.to_owned())),
        };
        Self {
            branch,
            root: None,
            sha: std::sync::Arc::new(std::sync::OnceLock::from(sha)),
        }
    }
}

/// The abbreviated commit `HEAD` names in the repository at `root`, if it has one.
fn short_head_sha(root: &Path) -> Option<String> {
    output_with_deadline(
        Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["rev-parse", "--short", "HEAD"])
            .env("LC_ALL", "C"),
        GIT_METADATA_TIMEOUT,
    )
    .ok()
    .filter(|o| o.status.success())
    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    .filter(|s| !s.is_empty())
}

/// How many commits `HEAD` has that `commit` (an abbreviated or full hexadecimal name) does not,
/// in the repository at `root`; `None` when Git cannot tell (an unknown commit, say).
pub(crate) fn commits_since(root: &Path, commit: &str) -> Option<u64> {
    // A saved name that is not hexadecimal must not reach Git as an option or a revision range.
    if !(4..=40).contains(&commit.len()) || !commit.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    output_with_deadline(
        Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["rev-list", "--count", &format!("{commit}..HEAD")])
            .env("LC_ALL", "C"),
        GIT_METADATA_TIMEOUT,
    )
    .ok()
    .filter(|o| o.status.success())
    .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
}

/// The context one command runs in; produced by [`resolve_context`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedContext {
    /// Repository root: the one containing the working directory, or the `last_repo` fallback.
    pub repo_root: Option<PathBuf>,
    /// Repository name shared by all its worktrees (or the root's directory name).
    pub repo_name: Option<String>,
    /// Taskwarrior project tasks are scoped to; `None` is global.
    pub project: Option<String>,
    /// The repository's own default project (ignoring explicit `-p` CLI overrides), used to
    /// prevent cross-project `-p other` operations from polluting this repo's `sync_markdown`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_default_project: Option<String>,
    /// True when inside a Git repository whose directory name sanitized to empty (no letters or digits)
    /// and no `.taskvoice.toml` `project` alias was configured.
    #[serde(default)]
    pub repo_project_unresolved: bool,
    /// Valid tags from `.taskvoice.toml` `tags`.
    pub default_tags: Vec<String>,
    /// Global vocabulary, the spellings remembered for this project (see [`crate::spellings`])
    /// and the (approved) repository vocabulary, deduplicated case-insensitively.
    pub vocabulary: Vec<String>,
    /// Global and (approved) repository LLM instructions joined by newlines; per-invocation
    /// instructions are merged in by the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// The repository's `language`, when it is a valid language tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub finding_tag: String,
    /// Absolute `sync_markdown` path, already confined to the repository; `None` until the
    /// user approved the repository's settings (see `trust`).
    pub sync_markdown: Option<PathBuf>,
    /// The repository sets `sync_markdown`, but its settings are not approved, so the brief is
    /// not written (the caller says so once, see `take_withheld`).
    #[serde(skip)]
    pub sync_markdown_unapproved: bool,
    /// Absolute `meetings_dir` path, already confined to the repository; `None` until approved.
    pub meetings_dir: Option<PathBuf>,
    /// The repository's branch and (on demand) commit, for finding annotations.
    #[serde(skip)]
    pub git_ref: GitRef,
    /// First problem found while resolving (bad `.taskvoice.toml`, rejected path, unusable
    /// repository name), for the caller to show.
    pub config_warning: Option<String>,
    pub source: ContextSource,
}

/// Scope authorized for a read. Only an intentional global read maps to a
/// missing Taskwarrior project filter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum QueryScope<'a> {
    Project(&'a str),
    AllProjects,
}

impl<'a> QueryScope<'a> {
    pub(crate) fn project(self) -> Option<&'a str> {
        match self {
            Self::Project(project) => Some(project),
            Self::AllProjects => None,
        }
    }
}

impl ResolvedContext {
    pub(crate) fn query_scope(&self, all: bool) -> anyhow::Result<QueryScope<'_>> {
        if all {
            return Ok(QueryScope::AllProjects);
        }
        if self.repo_project_unresolved {
            anyhow::bail!(
                "cannot auto-derive a Taskwarrior project name from this repository path. Configure a project in .taskvoice.toml, pass -p PROJECT, or explicitly request all projects"
            );
        }
        Ok(self
            .project
            .as_deref()
            .map_or(QueryScope::AllProjects, QueryScope::Project))
    }

    pub(crate) fn ensure_query_scope(&self, all: bool) -> anyhow::Result<()> {
        self.query_scope(all).map(|_| ())
    }

    pub fn badge_label(&self) -> Option<String> {
        self.project.clone().or_else(|| self.repo_name.clone())
    }
}

/// Contents of `last_repo` in the state directory: the last repository a capture ran in, so the
/// global hotkey (started outside any repository) captures into the same project. Pretty JSON,
/// rewritten atomically with mode `0600`. [`read_last_repo`] also accepts a bare directory path
/// on one line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastRepoRecord {
    pub repo_root: PathBuf,
    pub project: Option<String>,
    /// When this repository and project were recorded; not renewed while they stay the same.
    pub updated_at: DateTime<Utc>,
}

/// Detect the Git root, the common repository name shared by all worktrees, and the branch.
/// Runs `git rev-parse` once (twice in a repository without a commit); the short SHA is read
/// only when a finding needs it ([`GitRef::resolve`]).
pub fn detect_git_metadata(cwd: &Path) -> Option<GitMetadata> {
    let output = output_with_deadline(
        Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args([
                "rev-parse",
                "--show-toplevel",
                "--git-common-dir",
                "--abbrev-ref",
                "HEAD",
            ])
            .env("LC_ALL", "C"),
        GIT_METADATA_TIMEOUT,
    )
    .ok()?;
    if !output.status.success() {
        // Fallback for unborn repos where HEAD does not exist yet.
        let root_only = output_with_deadline(
            Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(["rev-parse", "--show-toplevel", "--git-common-dir"])
                .env("LC_ALL", "C"),
            GIT_METADATA_TIMEOUT,
        )
        .ok()?;
        if !root_only.status.success() {
            return None;
        }
        let lines: Vec<&str> = std::str::from_utf8(&root_only.stdout)
            .ok()?
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        let toplevel = PathBuf::from(*lines.first()?);
        let common_repo_name = lines
            .get(1)
            .and_then(|c| resolve_common_repo_name(cwd, &toplevel, c))
            .or_else(|| path_basename(&toplevel));
        return Some(GitMetadata {
            toplevel,
            common_repo_name,
            git_ref: GitRef::default(),
        });
    }

    let lines: Vec<&str> = std::str::from_utf8(&output.stdout)
        .ok()?
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let toplevel = PathBuf::from(*lines.first()?);
    let common_repo_name = lines
        .get(1)
        .and_then(|c| resolve_common_repo_name(cwd, &toplevel, c))
        .or_else(|| path_basename(&toplevel));
    // `HEAD` itself for a detached `HEAD`.
    let branch = lines
        .get(2)
        .copied()
        .filter(|b| !b.is_empty() && *b != "HEAD");
    // `--abbrev-ref HEAD` succeeded, so `HEAD` names a commit.
    let git_ref = GitRef {
        branch: branch.map(str::to_owned),
        root: Some(toplevel.clone()),
        sha: Default::default(),
    };

    Some(GitMetadata {
        toplevel,
        common_repo_name,
        git_ref,
    })
}

/// Detect the Git repository top-level root for `cwd` using `git rev-parse --show-toplevel`.
pub fn detect_git_root(cwd: &Path) -> Option<PathBuf> {
    detect_git_metadata(cwd).map(|m| m.toplevel)
}

fn resolve_common_repo_name(cwd: &Path, toplevel: &Path, git_common_dir: &str) -> Option<String> {
    let common_path = {
        let p = PathBuf::from(git_common_dir);
        if p.is_absolute() { p } else { cwd.join(p) }
    };
    let canonical = common_path.canonicalize().unwrap_or(common_path);
    if canonical.file_name().and_then(|s| s.to_str()) == Some(".git") {
        canonical.parent().and_then(path_basename)
    } else {
        path_basename(toplevel)
    }
}

fn path_basename(p: &Path) -> Option<String> {
    p.file_name()
        .and_then(|n| n.to_str())
        .map(ToString::to_string)
}

/// Persist the last active repository so global hotkeys (`taskvoice toggle`) inherit scope.
/// Nothing is written when `last_repo` already names this repository and project. A power cut
/// may bring back the previous record ([`Durability::Crash`]): the next capture writes it again.
pub fn write_last_repo(state_dir: &Path, repo_root: &Path, project: Option<&str>) {
    let target = state_dir.join("last_repo");
    if let Ok(raw) = fs::read_to_string(&target)
        && let Ok(current) = serde_json::from_str::<LastRepoRecord>(raw.trim())
        && current.repo_root == repo_root
        && current.project.as_deref() == project
    {
        return;
    }
    let record = LastRepoRecord {
        repo_root: repo_root.to_path_buf(),
        project: project.map(ToString::to_string),
        updated_at: Utc::now(),
    };
    let Ok(serialized) = serde_json::to_string_pretty(&record) else {
        return;
    };
    let _ = ensure_private_dir(state_dir);
    let _ = write_file_atomic_with(
        &target,
        serialized.as_bytes(),
        FileAccess::Private,
        Durability::Crash,
    );
}

/// Read the last active repository from `last_repo` in the state directory: either a JSON
/// [`LastRepoRecord`] or a plain single-line directory path. Returns `None` when the recorded
/// directory no longer exists.
pub fn read_last_repo(state_dir: &Path) -> Option<LastRepoRecord> {
    let path = state_dir.join("last_repo");
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(rec) = serde_json::from_str::<LastRepoRecord>(trimmed) {
        if rec.repo_root.exists() {
            return Some(rec);
        }
        return None;
    }
    let candidate = PathBuf::from(trimmed);
    if candidate.exists() {
        let meta = detect_git_metadata(&candidate);
        let (repo_root, common_name) = match meta {
            Some(m) => (m.toplevel, m.common_repo_name),
            None => (candidate.clone(), path_basename(&candidate)),
        };
        let (repo_cfg, _) = RepoConfig::load_from_repo(&repo_root);
        let project = repo_cfg
            .and_then(|c| c.project)
            .as_deref()
            .and_then(sanitize_project)
            .or_else(|| common_name.as_deref().and_then(sanitize_project));
        return Some(LastRepoRecord {
            repo_root,
            project,
            updated_at: Utc::now(),
        });
    }
    None
}

/// `raw` as a language tag in the shape of BCP 47: a primary language of two or three letters,
/// then an optional script of four letters (`Hant`) and an optional region of two letters or
/// three digits (`BR`, `419`), separated by `-` or `_`. Everything else is `None`, also longer
/// tags: this shape leaves no room for words, which is what lets `.taskvoice.toml`'s `language`
/// reach the model without approval. The primary language is lowercased; nothing else changes.
pub(crate) fn language_tag(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let letters = |part: &str| part.bytes().all(|b| b.is_ascii_alphabetic());
    let mut parts = raw.split(['-', '_']);
    let primary = parts
        .next()
        .filter(|part| (2..=3).contains(&part.len()) && letters(part))?;
    let mut next = parts.next();
    if next.is_some_and(|part| part.len() == 4 && letters(part)) {
        next = parts.next();
    }
    let region_ok = next.is_none_or(|part| {
        (part.len() == 2 && letters(part))
            || (part.len() == 3 && part.bytes().all(|b| b.is_ascii_digit()))
    });
    (region_ok && parts.next().is_none())
        .then(|| format!("{}{}", primary.to_ascii_lowercase(), &raw[primary.len()..]))
}

/// Merge and deduplicate global + per-repo technical vocabulary terms (case-insensitive dedupe,
/// preserving the original casing of the first occurrence).
pub fn merge_vocabulary(global: &[String], repo: &[String]) -> Vec<String> {
    let mut merged = Vec::new();
    for term in global.iter().chain(repo.iter()) {
        let cleaned = term.trim();
        if cleaned.is_empty() {
            continue;
        }
        if !merged
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(cleaned))
        {
            merged.push(cleaned.to_string());
        }
    }
    merged
}

/// Merge multiple optional custom instruction layers (global config, repo `.taskvoice.toml`,
/// per-invocation `--instructions` / `--focus`) into a single trimmed string, skipping empty
/// segments and deduplicating identical entries.
pub fn merge_instructions(parts: &[Option<&str>]) -> Option<String> {
    let mut merged: Vec<&str> = Vec::new();
    for part in parts.iter().flatten() {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !merged.contains(&trimmed) {
            merged.push(trimmed);
        }
    }
    if merged.is_empty() {
        None
    } else {
        Some(merged.join("\n"))
    }
}

/// Confine a repository-configured path (`sync_markdown`, `meetings_dir`) strictly inside
/// `repo_root`. Rejects absolute paths, `..` traversal components, symlinked targets, and any
/// parent directory symlink escaping `repo_root`.
pub fn resolve_safe_repo_path(
    repo_root: &Path,
    raw: &str,
    field_name: &str,
) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{field_name} path is empty"));
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute() {
        return Err(format!(
            "ignoring repo {field_name} `{trimmed}`: absolute paths are disallowed in .taskvoice.toml"
        ));
    }

    let mut clean_rel = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                if part
                    .to_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case(".git"))
                {
                    return Err(format!(
                        "ignoring repo {field_name} `{trimmed}`: paths inside `.git/` are disallowed"
                    ));
                }
                clean_rel.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "ignoring repo {field_name} `{trimmed}`: path traversal outside repository is disallowed"
                ));
            }
        }
    }
    if clean_rel.as_os_str().is_empty() {
        return Err(format!("{field_name} path resolves to repository root"));
    }
    if field_name == "sync_markdown" {
        let is_md = clean_rel
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"));
        if !is_md {
            return Err(format!(
                "ignoring repo sync_markdown `{trimmed}`: target must have a `.md` or `.markdown` extension"
            ));
        }
    }

    let canonical_root = repo_root
        .canonicalize()
        .map_err(|e| format!("could not canonicalize repo root: {e}"))?;
    let candidate = canonical_root.join(&clean_rel);

    // Refuse symlinks on any existing prefix component inside the repo (including the target itself).
    let mut probe = canonical_root.clone();
    for part in clean_rel.components() {
        if let Component::Normal(seg) = part {
            probe.push(seg);
            match fs::symlink_metadata(&probe) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(format!(
                            "ignoring repo {field_name} `{trimmed}`: symlinked path component `{}` is disallowed",
                            probe.display()
                        ));
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                Err(err) => {
                    return Err(format!(
                        "ignoring repo {field_name} `{trimmed}`: could not inspect `{}`: {err}",
                        probe.display()
                    ));
                }
            }
        }
    }

    // Verify existing ancestor stays strictly inside canonical_root.
    if let Some(parent) = candidate.parent() {
        let mut ancestor = parent;
        let ancestor_exists = loop {
            match fs::symlink_metadata(ancestor) {
                Ok(_) => break true,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => match ancestor.parent() {
                    Some(p) => ancestor = p,
                    None => break false,
                },
                Err(err) => {
                    return Err(format!(
                        "ignoring repo {field_name} `{trimmed}`: could not inspect `{}`: {err}",
                        ancestor.display()
                    ));
                }
            }
        };
        if ancestor_exists {
            let canon_anc = ancestor
                .canonicalize()
                .map_err(|e| format!("could not canonicalize {field_name} parent: {e}"))?;
            if !canon_anc.starts_with(&canonical_root) {
                return Err(format!(
                    "ignoring repo {field_name} `{trimmed}`: resolved parent escapes repository root"
                ));
            }
        }
    }

    Ok(candidate)
}

/// Confine a repository-configured `sync_markdown` path strictly inside `repo_root`.
pub fn resolve_safe_sync_markdown(repo_root: &Path, raw: &str) -> Result<PathBuf, String> {
    resolve_safe_repo_path(repo_root, raw, "sync_markdown")
}

/// The project of the repository at `root` with settings `cfg`, as [`resolve_context`] chooses
/// it inside that repository: `project` from the file, else the repository's name (shared by its
/// worktrees). Runs `git` only when the file names no project.
pub(crate) fn repository_project(root: &Path, cfg: &RepoConfig) -> Option<String> {
    cfg.project
        .as_deref()
        .and_then(sanitize_project)
        .or_else(|| {
            detect_git_metadata(root)
                .and_then(|meta| meta.common_repo_name)
                .or_else(|| path_basename(root))
                .as_deref()
                .and_then(sanitize_project)
        })
}

/// Resolve workspace/project context for a command invocation.
///
/// Priority:
/// 1. Explicit `--project` override (still loads repo `.taskvoice.toml` if inside a repo for glossary/sync)
/// 2. Current Git repo (if `behavior.auto_detect_repo` is true)
/// 3. Fallback to `last_repo` (when `auto_detect_repo && use_last_repo_fallback` is true)
/// 4. Global (no project)
pub fn resolve_context(
    cfg: &Config,
    cwd: &Path,
    state_dir: &Path,
    explicit_project: Option<&str>,
    use_last_repo_fallback: bool,
    persist_last_repo: bool,
) -> ResolvedContext {
    resolve_context_using(
        detect_git_metadata,
        cfg,
        cwd,
        state_dir,
        explicit_project,
        use_last_repo_fallback,
        persist_last_repo,
    )
}

/// [`resolve_context`] with the Git metadata from `git` instead of [`detect_git_metadata`]
/// (the MCP server passes a [`GitCache`] lookup).
pub(crate) fn resolve_context_using(
    git: impl Fn(&Path) -> Option<GitMetadata>,
    cfg: &Config,
    cwd: &Path,
    state_dir: &Path,
    explicit_project: Option<&str>,
    use_last_repo_fallback: bool,
    persist_last_repo: bool,
) -> ResolvedContext {
    let git_meta = if cfg.behavior.auto_detect_repo {
        git(cwd)
    } else {
        None
    };

    let (effective_root, used_last_repo, last_record_project, git_ref, common_name) = match git_meta
    {
        Some(meta) => (
            Some(meta.toplevel),
            false,
            None,
            meta.git_ref,
            meta.common_repo_name,
        ),
        None if cfg.behavior.auto_detect_repo && use_last_repo_fallback => {
            match read_last_repo(state_dir) {
                Some(last) => {
                    let meta = git(&last.repo_root);
                    let common = meta.as_ref().and_then(|m| m.common_repo_name.clone());
                    // While Git can read the repository, its project is chosen as inside it: a
                    // name recorded before its settings changed must not pick whose tasks its
                    // brief gets. The recorded name stands in only when Git cannot tell it.
                    let recorded = if meta.is_some() { None } else { last.project };
                    let gref = meta.map(|m| m.git_ref).unwrap_or_default();
                    (Some(last.repo_root), true, recorded, gref, common)
                }
                None => (None, false, None, GitRef::default(), None),
            }
        }
        None => (None, false, None, GitRef::default(), None),
    };

    let (repo_cfg_opt, mut warning) = match effective_root.as_deref() {
        Some(root) => RepoConfig::load_from_repo(root),
        None => (None, None),
    };
    let mut repo_cfg = repo_cfg_opt.unwrap_or_default();
    let repo_name = common_name.or_else(|| effective_root.as_deref().and_then(path_basename));
    let repo_default_project = repo_cfg
        .project
        .as_deref()
        .and_then(sanitize_project)
        .or_else(|| {
            if used_last_repo {
                last_record_project.as_deref().and_then(sanitize_project)
            } else {
                None
            }
        })
        .or_else(|| repo_name.as_deref().and_then(sanitize_project));

    // Text for the models and files written into the repository are used only once the user
    // approved them, and only as they were shown for approval (`RepoApproval::of`), never as
    // the file holds them.
    let trust = effective_root.as_deref().and_then(|root| {
        trust::trust_of(root, &repo_cfg, state_dir, repo_default_project.as_deref())
    });
    repo_cfg.instructions = None;
    repo_cfg.vocabulary.clear();
    repo_cfg.sync_markdown = None;
    repo_cfg.meetings_dir = None;
    let mut sync_markdown_unapproved = false;
    if let Some(trust) = trust {
        if trust.status == TrustStatus::Approved {
            let approved = trust.settings;
            repo_cfg.instructions = approved.instructions;
            repo_cfg.vocabulary = approved.vocabulary;
            repo_cfg.sync_markdown = approved.sync_markdown;
            repo_cfg.meetings_dir = approved.meetings_dir;
        } else {
            sync_markdown_unapproved = trust.settings.sync_markdown.is_some();
            trust::record_withheld(trust);
        }
    }

    let default_tags: Vec<String> = repo_cfg
        .tags
        .iter()
        .filter_map(|t| sanitize_tag(t))
        .collect();

    let instructions = merge_instructions(&[
        cfg.llm.instructions.as_deref(),
        repo_cfg.instructions.as_deref(),
    ]);

    let language = repo_cfg
        .language
        .as_deref()
        .filter(|raw| !raw.trim().is_empty())
        .and_then(|raw| {
            let tag = language_tag(raw);
            if tag.is_none() && warning.is_none() {
                warning = Some(format!(
                    "ignoring `language` in {REPO_SETTINGS_FILE}: expected a language tag such as `en`, `de` or `pt-BR`"
                ));
            }
            tag
        });

    let finding_tag = repo_cfg
        .finding_tag
        .as_deref()
        .and_then(sanitize_tag)
        .or_else(|| sanitize_tag(&cfg.behavior.finding_tag))
        .unwrap_or_else(|| "finding".to_string());

    let sync_markdown = match (effective_root.as_deref(), repo_cfg.sync_markdown.as_deref()) {
        (Some(root), Some(raw)) if !raw.trim().is_empty() => {
            match resolve_safe_sync_markdown(root, raw) {
                Ok(safe_path) => Some(safe_path),
                Err(msg) => {
                    if warning.is_none() {
                        warning = Some(msg);
                    }
                    None
                }
            }
        }
        _ => None,
    };

    let meetings_dir = match (effective_root.as_deref(), repo_cfg.meetings_dir.as_deref()) {
        (Some(root), Some(raw)) if !raw.trim().is_empty() => {
            match resolve_safe_repo_path(root, raw, "meetings_dir") {
                Ok(safe_path) => Some(safe_path),
                Err(msg) => {
                    if warning.is_none() {
                        warning = Some(msg);
                    }
                    None
                }
            }
        }
        _ => None,
    };

    let (project, source) = if let Some(explicit) = explicit_project.and_then(sanitize_project) {
        (Some(explicit), ContextSource::Explicit)
    } else if let Some(repo_proj) = repo_default_project.clone() {
        let src = if used_last_repo {
            ContextSource::LastRepo
        } else {
            ContextSource::GitRepo
        };
        (Some(repo_proj), src)
    } else {
        (None, ContextSource::Global)
    };

    // The user's own remembered spellings for this project join the vocabulary (no approval:
    // they come from `taskvoice spellings add`, not from the repository).
    let remembered = if cfg.behavior.remember_spellings {
        spellings::active_terms(state_dir, project.as_deref()).unwrap_or_else(|err| {
            warning.get_or_insert_with(|| format!("remembered spellings are not used: {err}"));
            Vec::new()
        })
    } else {
        Vec::new()
    };
    let vocabulary = merge_vocabulary(&cfg.vocabulary, &[remembered, repo_cfg.vocabulary].concat());

    let repo_project_unresolved = effective_root.is_some() && project.is_none();
    if repo_project_unresolved && warning.is_none() {
        warning = Some(
            "repository name contains no letters or digits usable as a Taskwarrior project — set `project = \"...\"` in `.taskvoice.toml` or pass `-p <project>`"
                .to_string(),
        );
    }

    if persist_last_repo
        && !used_last_repo
        && let Some(root) = effective_root.as_deref()
    {
        write_last_repo(state_dir, root, repo_default_project.as_deref());
    }

    ResolvedContext {
        repo_root: effective_root,
        repo_name,
        project,
        repo_default_project,
        repo_project_unresolved,
        default_tags,
        vocabulary,
        instructions,
        language,
        finding_tag,
        sync_markdown,
        sync_markdown_unapproved,
        meetings_dir,
        git_ref,
        config_warning: warning,
        source,
    }
}

#[cfg(test)]
mod tests;
