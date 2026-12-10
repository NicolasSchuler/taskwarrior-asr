use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{Config, write_file_atomic_preserving_mode, write_private_file_atomic};
use crate::taskwarrior::{TaskwarriorClient, TwTask, sanitize_project, sanitize_tag};

/// Per-repository `.taskvoice.toml` configuration placed at a Git repo root.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RepoConfig {
    pub project: Option<String>,
    pub tags: Vec<String>,
    pub vocabulary: Vec<String>,
    pub finding_tag: Option<String>,
    pub sync_markdown: Option<String>,
    pub meetings_dir: Option<String>,
    pub instructions: Option<String>,
}

impl RepoConfig {
    pub fn load_from_repo(repo_root: &Path) -> (Option<Self>, Option<String>) {
        let path = repo_root.join(".taskvoice.toml");
        if !path.exists() {
            return (None, None);
        }
        let raw = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) => {
                return (
                    None,
                    Some(format!("could not read {}: {e}", path.display())),
                );
            }
        };
        match toml::from_str(&raw) {
            Ok(cfg) => (Some(cfg), None),
            Err(e) => (
                None,
                Some(format!("ignoring malformed {}: {e}", path.display())),
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextSource {
    Explicit,
    GitRepo,
    LastRepo,
    Global,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitMetadata {
    pub toplevel: PathBuf,
    /// Main repository name derived from `--git-common-dir` so worktrees share one project.
    pub common_repo_name: Option<String>,
    /// Short provenance string like `main@a1b2c3d` (None in an unborn repo with no commits).
    pub branch_sha: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedContext {
    pub repo_root: Option<PathBuf>,
    pub repo_name: Option<String>,
    pub project: Option<String>,
    /// The repository's own default project (ignoring explicit `-p` CLI overrides), used to
    /// prevent cross-project `-p other` operations from polluting this repo's `sync_markdown`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_default_project: Option<String>,
    /// True when inside a Git repository whose directory name sanitized to empty (e.g. non-ASCII)
    /// and no `.taskvoice.toml` `project` alias was configured.
    #[serde(default)]
    pub repo_project_unresolved: bool,
    pub default_tags: Vec<String>,
    pub vocabulary: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    pub finding_tag: String,
    pub sync_markdown: Option<PathBuf>,
    pub meetings_dir: Option<PathBuf>,
    pub git_ref: Option<String>,
    pub config_warning: Option<String>,
    pub source: ContextSource,
}

impl ResolvedContext {
    pub fn badge_label(&self) -> Option<String> {
        self.project.clone().or_else(|| self.repo_name.clone())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastRepoRecord {
    pub repo_root: PathBuf,
    pub project: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// Detect Git root, worktree-unified common repo name, and `branch@short-sha` in ONE subprocess call.
pub fn detect_git_metadata(cwd: &Path) -> Option<GitMetadata> {
    let output = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args([
            "rev-parse",
            "--show-toplevel",
            "--git-common-dir",
            "--abbrev-ref",
            "HEAD",
        ])
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    if !output.status.success() {
        // Fallback for unborn repos where HEAD does not exist yet.
        let root_only = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(["rev-parse", "--show-toplevel", "--git-common-dir"])
            .env("LC_ALL", "C")
            .output()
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
            .and_then(|c| resolve_common_repo_name(&toplevel, c))
            .or_else(|| path_basename(&toplevel));
        return Some(GitMetadata {
            toplevel,
            common_repo_name,
            branch_sha: None,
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
        .and_then(|c| resolve_common_repo_name(&toplevel, c))
        .or_else(|| path_basename(&toplevel));
    let branch = lines.get(2).copied().filter(|b| !b.is_empty());

    // Fetch short SHA if HEAD resolves to a commit (fast, optional; ignore unborn repo error).
    let sha = Command::new("git")
        .arg("-C")
        .arg(&toplevel)
        .args(["rev-parse", "--short", "HEAD"])
        .env("LC_ALL", "C")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());

    let branch_sha = match (branch, sha) {
        (Some(b), Some(s)) if b != "HEAD" => Some(format!("{b}@{s}")),
        (_, Some(s)) => Some(s),
        (Some(b), None) if b != "HEAD" => Some(b.to_string()),
        _ => None,
    };

    Some(GitMetadata {
        toplevel,
        common_repo_name,
        branch_sha,
    })
}

/// Detect the Git repository top-level root for `cwd` using `git rev-parse --show-toplevel`.
pub fn detect_git_root(cwd: &Path) -> Option<PathBuf> {
    detect_git_metadata(cwd).map(|m| m.toplevel)
}

fn resolve_common_repo_name(toplevel: &Path, git_common_dir: &str) -> Option<String> {
    let common_path = {
        let p = PathBuf::from(git_common_dir);
        if p.is_absolute() { p } else { toplevel.join(p) }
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
pub fn write_last_repo(state_dir: &Path, repo_root: &Path, project: Option<&str>) {
    let record = LastRepoRecord {
        repo_root: repo_root.to_path_buf(),
        project: project.map(ToString::to_string),
        updated_at: Utc::now(),
    };
    let Ok(serialized) = serde_json::to_string_pretty(&record) else {
        return;
    };
    let target = state_dir.join("last_repo");
    let _ = write_private_file_atomic(&target, serialized.as_bytes(), true);
}

/// Read the last active repository from `~/.local/state/taskvoice/last_repo`.
/// Supports both JSON `LastRepoRecord` and a plain single-line directory path (e.g. from shell hooks).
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
        if !merged.iter().any(|existing| *existing == trimmed) {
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
            if let Ok(meta) = fs::symlink_metadata(&probe) {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "ignoring repo {field_name} `{trimmed}`: symlinked path component `{}` is disallowed",
                        probe.display()
                    ));
                }
            } else {
                break;
            }
        }
    }

    // Verify existing ancestor stays strictly inside canonical_root.
    if let Some(parent) = candidate.parent() {
        let mut ancestor = parent;
        while !ancestor.exists() {
            match ancestor.parent() {
                Some(p) => ancestor = p,
                None => break,
            }
        }
        if ancestor.exists() {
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
    let git_meta = if cfg.behavior.auto_detect_repo {
        detect_git_metadata(cwd)
    } else {
        None
    };

    let (effective_root, used_last_repo, last_record_project, git_ref, common_name) = match git_meta
    {
        Some(meta) => (
            Some(meta.toplevel),
            false,
            None,
            meta.branch_sha,
            meta.common_repo_name,
        ),
        None if cfg.behavior.auto_detect_repo && use_last_repo_fallback => {
            match read_last_repo(state_dir) {
                Some(last) => {
                    let meta = detect_git_metadata(&last.repo_root);
                    let common = meta.as_ref().and_then(|m| m.common_repo_name.clone());
                    let gref = meta.and_then(|m| m.branch_sha);
                    (Some(last.repo_root), true, last.project, gref, common)
                }
                None => (None, false, None, None, None),
            }
        }
        None => (None, false, None, None, None),
    };

    let (repo_cfg_opt, mut warning) = match effective_root.as_deref() {
        Some(root) => RepoConfig::load_from_repo(root),
        None => (None, None),
    };
    let repo_cfg = repo_cfg_opt.unwrap_or_default();

    let repo_name = common_name.or_else(|| effective_root.as_deref().and_then(path_basename));

    let default_tags: Vec<String> = repo_cfg
        .tags
        .iter()
        .filter_map(|t| sanitize_tag(t))
        .collect();

    let vocabulary = merge_vocabulary(&cfg.vocabulary, &repo_cfg.vocabulary);
    let instructions = merge_instructions(&[
        cfg.llm.instructions.as_deref(),
        repo_cfg.instructions.as_deref(),
    ]);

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

    let repo_project_unresolved = effective_root.is_some()
        && !used_last_repo
        && project.is_none()
        && explicit_project.is_none();
    if repo_project_unresolved && warning.is_none() {
        warning = Some(
            "repository name contains no ASCII Taskwarrior project characters — set `project = \"...\"` in `.taskvoice.toml` or pass `-p <project>`"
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
        finding_tag,
        sync_markdown,
        meetings_dir,
        git_ref,
        config_warning: warning,
        source,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectBrief {
    pub generated_at: DateTime<Local>,
    pub project: Option<String>,
    pub finding_tag: String,
    pub todos: Vec<BriefTask>,
    pub findings: Vec<BriefFinding>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BriefTask {
    pub id: Option<u64>,
    pub uuid: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    pub project: Option<String>,
    pub due: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    pub priority: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub urgency: Option<f64>,
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub annotations: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BriefFinding {
    pub uuid: String,
    pub description: String,
    pub project: Option<String>,
    pub logged_at: Option<String>,
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub annotations: Vec<String>,
}

impl From<&TwTask> for BriefTask {
    fn from(t: &TwTask) -> Self {
        Self {
            id: t.id.filter(|id| *id > 0),
            uuid: t.uuid.clone(),
            description: t.description.clone(),
            status: Some(t.status.clone()),
            project: t.project.clone(),
            due: t.due_iso(),
            wait: t.wait_iso(),
            start: t.start_iso(),
            entry: t.entry_iso(),
            priority: t.priority.clone(),
            urgency: t.urgency,
            tags: t.tags.clone(),
            annotations: t
                .annotations
                .iter()
                .map(|a| a.description.clone())
                .collect(),
        }
    }
}

impl From<&TwTask> for BriefFinding {
    fn from(t: &TwTask) -> Self {
        Self {
            uuid: t.uuid.clone(),
            description: t.description.clone(),
            project: t.project.clone(),
            logged_at: t.end_iso().or_else(|| t.entry_iso()),
            tags: t.tags.clone(),
            annotations: t
                .annotations
                .iter()
                .map(|a| a.description.clone())
                .collect(),
        }
    }
}

pub fn build_project_brief(
    tw: &TaskwarriorClient,
    project: Option<&str>,
    finding_tag: &str,
    include_findings: bool,
    findings_limit: usize,
) -> anyhow::Result<ProjectBrief> {
    let mut todos = tw.export_tasks(project, Some("pending"), None)?;
    // Exclude waiting tasks from the active open TODO list.
    todos.retain(|t| t.status != "waiting" && !t.is_waiting_now());
    todos.sort_by(|a, b| {
        b.urgency
            .unwrap_or(0.0)
            .total_cmp(&a.urgency.unwrap_or(0.0))
            .then_with(|| a.id.cmp(&b.id))
    });

    let findings = if include_findings {
        let mut logged = tw.export_tasks(project, Some("completed"), Some(finding_tag))?;
        logged.sort_by(|a, b| {
            let ta = a.end.as_deref().or(a.entry.as_deref()).unwrap_or("");
            let tb = b.end.as_deref().or(b.entry.as_deref()).unwrap_or("");
            tb.cmp(ta)
        });
        logged.truncate(findings_limit);
        logged.iter().map(BriefFinding::from).collect()
    } else {
        Vec::new()
    };

    Ok(ProjectBrief {
        generated_at: Local::now(),
        project: project.map(ToString::to_string),
        finding_tag: finding_tag.to_string(),
        todos: todos.iter().map(BriefTask::from).collect(),
        findings,
    })
}

/// Strip ANSI escape sequences and C0/C1 control characters from untrusted text
/// so Markdown briefs remain strictly ANSI-free and clean.
pub fn sanitize_plain_text(raw: &str) -> String {
    let stripped = crate::ui::renderer::strip_ansi(raw);
    stripped
        .chars()
        .map(|c| match c {
            '\n' | '\r' | '\t' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Render an ANSI-free Markdown brief suitable for coding agents, `taskvoice context`,
/// MCP `taskvoice://context/current`, and `sync_markdown`.
/// Uses explicit ISO dates and a `Generated:` header so cached mirrors never go misleadingly stale.
pub fn render_brief_markdown(brief: &ProjectBrief) -> String {
    let mut out = String::new();
    let scope = brief.project.as_deref().unwrap_or("all projects");
    out.push_str(&format!("# Taskvoice Context ({scope})\n"));
    out.push_str(&format!(
        "_Generated: {}_\n\n",
        brief.generated_at.format("%Y-%m-%d %H:%M %Z")
    ));

    out.push_str(&format!("## Open TODOs ({})\n", brief.todos.len()));
    if brief.todos.is_empty() {
        out.push_str("_No open TODOs._\n");
    } else {
        for task in &brief.todos {
            let id_prefix = task.id.map(|id| format!("#{id} ")).unwrap_or_default();
            let active_mark = if task.start.is_some() { "▶ " } else { "" };
            let mut meta = Vec::new();
            let short_uuid = &task.uuid[..8.min(task.uuid.len())];
            meta.push(format!("uuid:{short_uuid}"));
            if brief.project.is_none()
                && let Some(p) = &task.project
            {
                meta.push(format!("proj:{p}"));
            }
            if let Some(due) = &task.due {
                let due_display = due.get(..10).unwrap_or(due);
                meta.push(format!("due:{due_display}"));
            }
            if let Some(prio) = &task.priority {
                meta.push(format!("P:{prio}"));
            }
            for tag in &task.tags {
                meta.push(format!("#{tag}"));
            }
            let desc = sanitize_plain_text(&task.description);
            out.push_str(&format!(
                "- [ ] {active_mark}{id_prefix}{desc} ({})\n",
                meta.join(" · ")
            ));
            for note in &task.annotations {
                out.push_str(&format!("  - {}\n", sanitize_plain_text(note)));
            }
        }
    }

    if !brief.findings.is_empty() {
        out.push_str(&format!(
            "\n## Recent Findings (+{}, {})\n",
            brief.finding_tag,
            brief.findings.len()
        ));
        for finding in &brief.findings {
            let date = finding
                .logged_at
                .as_deref()
                .map(|s| s.get(..10).unwrap_or(s))
                .unwrap_or("unknown");
            let extra_tags: Vec<String> = finding
                .tags
                .iter()
                .filter(|t| t.as_str() != brief.finding_tag)
                .map(|t| format!("#{t}"))
                .collect();
            let mut prefix = format!("- [{date}]");
            if brief.project.is_none()
                && let Some(p) = &finding.project
            {
                prefix.push_str(&format!(" [{p}]"));
            }
            let desc = sanitize_plain_text(&finding.description);
            if extra_tags.is_empty() {
                out.push_str(&format!("{prefix} {desc}\n"));
            } else {
                out.push_str(&format!("{prefix} {desc} ({})\n", extra_tags.join(" ")));
            }
            for note in &finding.annotations {
                out.push_str(&format!("  - {}\n", sanitize_plain_text(note)));
            }
        }
    }

    out
}

/// Atomically write the Markdown brief to `ctx.sync_markdown` if configured in `.taskvoice.toml`.
/// - Skips cross-project sync when an explicit `-p` override targets a different project than the repo.
/// - Refuses to overwrite a pre-existing file that was not generated by taskvoice.
/// - Re-verifies containment & symlink safety immediately before writing.
pub fn sync_markdown_if_configured(
    ctx: &ResolvedContext,
    tw: &TaskwarriorClient,
) -> anyhow::Result<Option<PathBuf>> {
    let Some(target) = &ctx.sync_markdown else {
        return Ok(None);
    };
    // Never leak another project's tasks into this repository's Markdown mirror when `-p` overrides scope.
    if ctx.source == ContextSource::Explicit && ctx.project != ctx.repo_default_project {
        return Ok(None);
    }

    let brief = build_project_brief(tw, ctx.project.as_deref(), &ctx.finding_tag, true, 25)?;
    let markdown = render_brief_markdown(&brief);

    // Re-verify containment, symlink safety, and ownership right before atomic replacement.
    if let Some(root) = &ctx.repo_root {
        let canon_root = root.canonicalize()?;
        if let Ok(meta) = fs::symlink_metadata(target) {
            if meta.file_type().is_symlink() {
                anyhow::bail!(
                    "refusing to write sync_markdown through symlink {}",
                    target.display()
                );
            }
            if meta.is_file() {
                let existing = fs::read_to_string(target).unwrap_or_default();
                let trimmed = existing.trim_start();
                if !trimmed.is_empty() && !trimmed.starts_with("# Taskvoice Context (") {
                    anyhow::bail!(
                        "refusing to overwrite non-taskvoice file {} (delete or point sync_markdown at a dedicated .md file)",
                        target.display()
                    );
                }
            }
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
            let canon_parent = parent.canonicalize()?;
            if !canon_parent.starts_with(&canon_root) {
                anyhow::bail!(
                    "refusing to write sync_markdown outside repository root: {}",
                    target.display()
                );
            }
        }
    }

    write_file_atomic_preserving_mode(target, markdown.as_bytes(), false)?;
    Ok(Some(target.clone()))
}

pub fn write_file_atomic(target: &Path, content: &[u8]) -> std::io::Result<()> {
    write_file_atomic_preserving_mode(target, content, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn init_git_repo(dir: &Path) {
        let status = Command::new("git")
            .arg("init")
            .arg("-q")
            .current_dir(dir)
            .status()
            .expect("git init");
        assert!(status.success());
    }

    #[test]
    fn git_repo_detection_and_repo_toml_overrides() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("my-cool-paper");
        let nested = repo.join("src").join("experiments");
        let state = tmp.path().join("state");
        fs::create_dir_all(&nested).unwrap();
        init_git_repo(&repo);

        fs::write(
            repo.join(".taskvoice.toml"),
            r#"
project = "paper.icml26"
tags = ["research", "GPU"]
vocabulary = ["FlashAttention", "RoPE"]
finding_tag = "note"
sync_markdown = ".taskvoice/TASKS.md"
meetings_dir = ".taskvoice/meetings"
"#,
        )
        .unwrap();

        let cfg = Config {
            vocabulary: vec!["Taskwarrior".into(), "flashattention".into()],
            ..Default::default()
        };

        let ctx = resolve_context(&cfg, &nested, &state, None, false, true);
        assert_eq!(ctx.source, ContextSource::GitRepo);
        assert_eq!(ctx.project.as_deref(), Some("paper.icml26"));
        assert_eq!(ctx.default_tags, vec!["research", "gpu"]);
        assert_eq!(ctx.finding_tag, "note");
        assert_eq!(
            ctx.vocabulary,
            vec!["Taskwarrior", "flashattention", "RoPE"]
        );
        let expected_mirror = repo.canonicalize().unwrap().join(".taskvoice/TASKS.md");
        assert_eq!(
            ctx.sync_markdown.as_deref(),
            Some(expected_mirror.as_path())
        );
        let expected_meetings = repo.canonicalize().unwrap().join(".taskvoice/meetings");
        assert_eq!(
            ctx.meetings_dir.as_deref(),
            Some(expected_meetings.as_path())
        );
        assert!(resolve_safe_repo_path(&repo, "../escape", "meetings_dir").is_err());

        // Verify last_repo was persisted and works from a non-git directory.
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let fallback_ctx = resolve_context(&cfg, &outside, &state, None, true, false);
        assert_eq!(fallback_ctx.source, ContextSource::LastRepo);
        assert_eq!(fallback_ctx.project.as_deref(), Some("paper.icml26"));

        // Verify auto_detect_repo = false disables last_repo fallback as well.
        let mut no_auto = cfg.clone();
        no_auto.behavior.auto_detect_repo = false;
        let global_ctx = resolve_context(&no_auto, &outside, &state, None, true, false);
        assert_eq!(global_ctx.source, ContextSource::Global);
        assert_eq!(global_ctx.project, None);
    }

    #[test]
    fn sync_markdown_rejects_absolute_traversal_and_symlinks() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&outside).unwrap();
        init_git_repo(&repo);

        assert!(resolve_safe_sync_markdown(&repo, "/tmp/pwned.md").is_err());
        assert!(resolve_safe_sync_markdown(&repo, "../../.zshrc").is_err());
        assert!(resolve_safe_sync_markdown(&repo, ".taskvoice/../../escape.md").is_err());
        assert!(resolve_safe_sync_markdown(&repo, ".taskvoice/TASKS.md").is_ok());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, repo.join("linked")).unwrap();
            assert!(resolve_safe_sync_markdown(&repo, "linked/TASKS.md").is_err());
        }
    }

    #[test]
    fn last_repo_supports_plain_path_written_by_shell_hook() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("demo-repo");
        let state = tmp.path().join("state");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&state).unwrap();
        init_git_repo(&repo);

        fs::write(state.join("last_repo"), format!("{}\n", repo.display())).unwrap();
        let loaded = read_last_repo(&state).expect("should read plain path");
        assert_eq!(
            loaded.repo_root.canonicalize().unwrap(),
            repo.canonicalize().unwrap()
        );
        assert_eq!(loaded.project.as_deref(), Some("demo-repo"));
    }

    #[test]
    fn markdown_brief_is_clean_and_ansi_free() {
        let brief = ProjectBrief {
            generated_at: Local::now(),
            project: Some("my-paper".into()),
            finding_tag: "finding".into(),
            todos: vec![BriefTask {
                id: Some(12),
                uuid: "11111111-1111-4111-8111-111111111111".into(),
                description: "Benchmark \x1b[31mcosine\x1b[0m warmup schedule".into(),
                status: Some("pending".into()),
                project: Some("my-paper".into()),
                due: Some("2026-12-11T23:59:59".into()),
                wait: None,
                start: None,
                entry: None,
                priority: Some("H".into()),
                urgency: Some(5.0),
                tags: vec!["ablation".into()],
                annotations: vec!["transcript: benchmark cosine warmup schedule on 8xH100".into()],
            }],
            findings: vec![BriefFinding {
                uuid: "22222222-2222-4222-8222-222222222222".into(),
                description: "AdamW lr=3e-4 diverged after 1.2k steps".into(),
                project: Some("my-paper".into()),
                logged_at: Some("2026-12-06T09:00:00".into()),
                tags: vec!["finding".into(), "opt".into()],
                annotations: vec![],
            }],
        };

        let md = render_brief_markdown(&brief);
        assert!(!md.contains('\x1b'));
        assert!(md.contains("# Taskvoice Context (my-paper)"));
        assert!(md.contains("_Generated:"));
        assert!(md.contains("- [ ] #12 Benchmark cosine warmup schedule"));
        assert!(md.contains("due:2026-12-11"));
        assert!(md.contains("P:H"));
        assert!(md.contains("#ablation"));
        assert!(md.contains("## Recent Findings (+finding, 1)"));
        assert!(md.contains("- [2026-12-06] AdamW lr=3e-4 diverged after 1.2k steps (#opt)"));
    }

    #[test]
    fn sync_markdown_guards_git_dir_non_md_handwritten_files_and_cross_project() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("guard-repo");
        let state = tmp.path().join("state");
        let data = tmp.path().join("tw-data");
        let taskrc = tmp.path().join("taskrc");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(&taskrc, format!("data.location={}\n", data.display())).unwrap();
        init_git_repo(&repo);

        // `.git/config` and non-`.md` targets are rejected by `resolve_safe_repo_path`.
        assert!(resolve_safe_repo_path(&repo, ".git/config", "sync_markdown").is_err());
        assert!(resolve_safe_repo_path(&repo, "Cargo.toml", "sync_markdown").is_err());
        assert!(resolve_safe_repo_path(&repo, ".taskvoice/TASKS.md", "sync_markdown").is_ok());

        // Handwritten README.md must NOT be overwritten!
        fs::write(repo.join("README.md"), "# My Handwritten Readme\n").unwrap();
        fs::write(
            repo.join(".taskvoice.toml"),
            "project = \"guard.proj\"\nsync_markdown = \"README.md\"\n",
        )
        .unwrap();
        let cfg = Config::default();
        let tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);

        let ctx = resolve_context(&cfg, &repo, &state, None, false, false);
        let err = sync_markdown_if_configured(&ctx, &tw).unwrap_err();
        assert!(
            err.to_string().contains("refusing to overwrite"),
            "unexpected err: {err}"
        );
        assert_eq!(
            fs::read_to_string(repo.join("README.md")).unwrap(),
            "# My Handwritten Readme\n"
        );

        // Cross-project `-p other` must NOT overwrite repo's `sync_markdown` file!
        fs::write(
            repo.join(".taskvoice.toml"),
            "project = \"guard.proj\"\nsync_markdown = \".taskvoice/TASKS.md\"\n",
        )
        .unwrap();
        let cross_ctx = resolve_context(&cfg, &repo, &state, Some("other.proj"), false, false);
        assert_eq!(
            cross_ctx.repo_default_project.as_deref(),
            Some("guard.proj")
        );
        let res = sync_markdown_if_configured(&cross_ctx, &tw).unwrap();
        assert!(res.is_none(), "cross-project sync should be skipped");
        assert!(!repo.join(".taskvoice/TASKS.md").exists());
    }

    #[test]
    fn non_ascii_repo_marks_unresolved_and_last_repo_uses_worktree_common_name() {
        let tmp = TempDir::new().unwrap();
        let non_ascii_repo = tmp.path().join("研究");
        let state = tmp.path().join("state");
        fs::create_dir_all(&non_ascii_repo).unwrap();
        fs::create_dir_all(&state).unwrap();
        init_git_repo(&non_ascii_repo);

        let cfg = Config::default();
        let ctx = resolve_context(&cfg, &non_ascii_repo, &state, None, false, false);
        assert!(ctx.project.is_none());
        assert!(ctx.repo_project_unresolved);

        // Worktree plain-path `last_repo` resolves the main repository name (not the worktree folder).
        let main_repo = tmp.path().join("shared-paper");
        fs::create_dir_all(&main_repo).unwrap();
        init_git_repo(&main_repo);
        fs::write(main_repo.join("README.md"), "# init\n").unwrap();
        assert!(
            Command::new("git")
                .args([
                    "-c",
                    "user.name=T",
                    "-c",
                    "user.email=t@e",
                    "add",
                    "README.md"
                ])
                .current_dir(&main_repo)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args([
                    "-c",
                    "user.name=T",
                    "-c",
                    "user.email=t@e",
                    "commit",
                    "-q",
                    "-m",
                    "init"
                ])
                .current_dir(&main_repo)
                .status()
                .unwrap()
                .success()
        );
        let wt_dir = tmp.path().join("wt-feature-branch");
        assert!(
            Command::new("git")
                .args([
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "feat",
                    wt_dir.to_str().unwrap()
                ])
                .current_dir(&main_repo)
                .status()
                .unwrap()
                .success()
        );
        fs::write(state.join("last_repo"), format!("{}\n", wt_dir.display())).unwrap();
        let loaded = read_last_repo(&state).expect("read worktree last_repo");
        assert_eq!(loaded.project.as_deref(), Some("shared-paper"));
    }

    #[test]
    fn merge_instructions_combines_layers_and_deduplicates() {
        assert_eq!(merge_instructions(&[None, Some("   ")]), None);
        assert_eq!(
            merge_instructions(&[
                Some("  Global rule  "),
                Some("Repo rule"),
                Some("Global rule"),
                Some("Focus on latency"),
            ]),
            Some("Global rule\nRepo rule\nFocus on latency".to_string())
        );
    }
}
