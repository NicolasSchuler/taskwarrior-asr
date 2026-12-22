//! Project-level task queries, Markdown rendering and optional repository mirror.
use super::ResolvedContext;
use crate::domain::{IssueLink, TwTask};
use crate::state::{
    Durability, FileAccess, Links, RegularFileError, open_regular, write_file_atomic_with,
};
use crate::taskwarrior::{TaskwarriorClient, retry_alone, short_id};
use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Read;
use std::path::{Component, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectBrief {
    pub generated_at: DateTime<Local>,
    pub project: Option<String>,
    pub finding_tag: String,
    /// All ready open tasks; `todos` may hold only the most urgent of them.
    #[serde(default)]
    pub todo_count: usize,
    pub todos: Vec<BriefTask>,
    /// All findings within [`RECENT_FINDINGS_WINDOW_DAYS`]; `findings` may hold only the newest.
    #[serde(default)]
    pub finding_count: usize,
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
    /// The issues bugwarrior linked the task to, with safe `http(s)` addresses only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<IssueLink>,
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
            links: t.issue_links(),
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

/// How far back, in days, "recent" findings reach: the project brief and the findings a capture
/// compares new items against leave out findings completed longer ago. A year keeps a paused
/// project's findings in its brief, while `task export` stays small on stores that collect
/// findings over many years.
pub const RECENT_FINDINGS_WINDOW_DAYS: i64 = 365;

/// The earliest completion time of a finding that counts as recent at `now`.
pub fn recent_findings_cutoff(now: DateTime<Utc>) -> DateTime<Utc> {
    now - chrono::Duration::days(RECENT_FINDINGS_WINDOW_DAYS)
}

/// Open (non-waiting) tasks of `project`, most urgent first (at most `todo_limit` when given),
/// and up to `findings_limit` findings completed within [`RECENT_FINDINGS_WINDOW_DAYS`], newest
/// first. The counts cover everything, so callers can say how much was left out.
pub fn build_project_brief(
    tw: &TaskwarriorClient,
    project: Option<&str>,
    finding_tag: &str,
    include_findings: bool,
    findings_limit: usize,
    todo_limit: Option<usize>,
) -> anyhow::Result<ProjectBrief> {
    // Both reads run at the same time (a failed one again alone, see `retry_alone`).
    let (todos, logged) = std::thread::scope(|threads| {
        let logged = include_findings.then(|| {
            threads.spawn(|| {
                tw.export_completed_since(
                    project,
                    Some(finding_tag),
                    recent_findings_cutoff(Utc::now()),
                )
            })
        });
        let todos = tw.export_tasks(project, Some("pending"), None);
        let logged = logged.map(|handle| {
            handle
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        });
        (todos, logged)
    });
    let todos = retry_alone(todos, || tw.export_tasks(project, Some("pending"), None));
    let logged = logged.map(|first| {
        retry_alone(first, || {
            tw.export_completed_since(
                project,
                Some(finding_tag),
                recent_findings_cutoff(Utc::now()),
            )
        })
    });
    let mut todos = todos?;
    // Exclude waiting tasks from the active open TODO list.
    todos.retain(|t| t.status != "waiting" && !t.is_waiting_now());
    todos.sort_by(|a, b| {
        b.urgency
            .unwrap_or(0.0)
            .total_cmp(&a.urgency.unwrap_or(0.0))
            .then_with(|| a.id.cmp(&b.id))
    });

    let todo_count = todos.len();
    if let Some(limit) = todo_limit {
        todos.truncate(limit);
    }

    let (finding_count, findings) = if let Some(logged) = logged {
        // Newest first, within the recent-findings window.
        let mut logged = logged?;
        let count = logged.len();
        logged.truncate(findings_limit);
        (count, logged.iter().map(BriefFinding::from).collect())
    } else {
        (0, Vec::new())
    };

    Ok(ProjectBrief {
        generated_at: Local::now(),
        project: project.map(ToString::to_string),
        finding_tag: finding_tag.to_string(),
        todo_count,
        todos: todos.iter().map(BriefTask::from).collect(),
        finding_count,
        findings,
    })
}

/// Strip ANSI escape sequences, C0/C1 control characters and the controls that reorder text
/// ([`crate::text::is_bidi_control`]) from untrusted text so Markdown briefs remain strictly
/// ANSI-free and read as they are stored; line breaks (also U+2028 and U+2029) become spaces.
/// Joiners and variation selectors stay, since emoji need them.
pub fn sanitize_plain_text(raw: &str) -> String {
    let stripped = crate::text::strip_ansi(raw);
    stripped
        .chars()
        .filter(|&c| !crate::text::is_bidi_control(c))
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
    let scope = sanitize_plain_text(brief.project.as_deref().unwrap_or("all projects"));
    let finding_tag = sanitize_plain_text(&brief.finding_tag);
    out.push_str(&format!("{BRIEF_HEADING_PREFIX}{scope})\n"));
    out.push_str(&format!(
        "_Generated: {}_\n\n",
        brief.generated_at.format("%Y-%m-%d %H:%M %Z")
    ));

    let todo_count = brief.todo_count.max(brief.todos.len());
    out.push_str(&format!("## Open tasks ({todo_count})\n"));
    if brief.todos.is_empty() {
        out.push_str("_No open tasks._\n");
    } else {
        for task in &brief.todos {
            let id_prefix = task.id.map(|id| format!("#{id} ")).unwrap_or_default();
            let active_mark = if task.start.is_some() { "▶ " } else { "" };
            let mut meta = Vec::new();
            let short_uuid = sanitize_plain_text(short_id(&task.uuid));
            meta.push(format!("uuid:{short_uuid}"));
            if brief.project.is_none()
                && let Some(p) = &task.project
            {
                meta.push(format!("proj:{}", sanitize_plain_text(p)));
            }
            if let Some(due) = &task.due {
                let clean_due = sanitize_plain_text(due);
                let due_display = clean_due.get(..10).unwrap_or(&clean_due);
                meta.push(format!("due:{due_display}"));
            }
            if let Some(prio) = &task.priority {
                meta.push(format!("P:{}", sanitize_plain_text(prio)));
            }
            for tag in &task.tags {
                meta.push(format!("#{}", sanitize_plain_text(tag)));
            }
            let desc = sanitize_plain_text(&task.description);
            out.push_str(&format!(
                "- [ ] {active_mark}{id_prefix}{desc} ({})\n",
                meta.join(" · ")
            ));
            for note in &task.annotations {
                out.push_str(&format!("  - {}\n", sanitize_plain_text(note)));
            }
            for link in &task.links {
                out.push_str(&format!("  - ↗ {}\n", link_markdown(link)));
            }
        }
        let hidden = todo_count - brief.todos.len();
        if hidden > 0 {
            out.push_str(&format!(
                "_{hidden} more open {} not shown._\n",
                if hidden == 1 { "task" } else { "tasks" }
            ));
        }
    }

    if !brief.findings.is_empty() {
        out.push_str(&format!(
            "\n## Recent findings (+{}, {})\n",
            finding_tag,
            brief.finding_count.max(brief.findings.len())
        ));
        for finding in &brief.findings {
            let clean_date = finding
                .logged_at
                .as_deref()
                .map(sanitize_plain_text)
                .unwrap_or_else(|| "unknown".into());
            let date = clean_date.get(..10).unwrap_or(&clean_date);
            let extra_tags: Vec<String> = finding
                .tags
                .iter()
                .filter(|t| t.as_str() != brief.finding_tag)
                .map(|t| format!("#{}", sanitize_plain_text(t)))
                .collect();
            let mut prefix = format!("- [{date}]");
            if brief.project.is_none()
                && let Some(p) = &finding.project
            {
                prefix.push_str(&format!(" [{}]", sanitize_plain_text(p)));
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

/// `GitHub acme/repo#4 <https://…>`: the tracker, the issue's name and its address, each
/// cleaned again for Markdown.
pub(crate) fn link_markdown(link: &IssueLink) -> String {
    let mut text = sanitize_plain_text(&link.tracker);
    if let Some(id) = &link.id {
        text.push(' ');
        text.push_str(&sanitize_plain_text(id));
    }
    if let Some(url) = &link.url {
        text.push_str(&format!(" <{}>", sanitize_plain_text(url)));
    }
    text
}

/// The first line of every brief starts with this, which also marks a mirror file as
/// taskvoice's own (see [`sync_markdown_if_configured`]).
const BRIEF_HEADING_PREFIX: &str = "# taskvoice context (";
/// The heading 0.1.1 wrote, still recognized so existing mirrors are updated.
const LEGACY_BRIEF_HEADING_PREFIX: &str = "# Taskvoice Context (";

/// How much of an existing `sync_markdown` file is read to find taskvoice's heading.
const SYNC_MARKDOWN_HEAD_BYTES: u64 = 64 * 1024;

/// Most findings written to the `sync_markdown` mirror.
const SYNC_MARKDOWN_FINDINGS_LIMIT: usize = 25;

/// Whether a change in `ctx` refreshes the repository's mirror (once one is configured and
/// approved): only for the repository's own, concrete project. Two missing names would otherwise
/// match and export the entire workspace, and a `-p` for another project must not write that
/// project's tasks into this repository.
pub(crate) fn mirror_applies(ctx: &ResolvedContext) -> bool {
    ctx.project.is_some() && ctx.project == ctx.repo_default_project
}

/// Whether a change in `ctx` would have refreshed the mirror if the repository's settings were
/// approved: the caller says so once (see [`super::take_withheld`]).
pub(crate) fn mirror_withheld(ctx: &ResolvedContext) -> bool {
    ctx.sync_markdown_unapproved && mirror_applies(ctx)
}

/// Atomically write the Markdown brief to `ctx.sync_markdown` if configured in `.taskvoice.toml`
/// and approved (an unapproved one is `None` in `ctx`).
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
    if !mirror_applies(ctx) {
        return Ok(None);
    }

    let brief = build_project_brief(
        tw,
        ctx.project.as_deref(),
        &ctx.finding_tag,
        true,
        SYNC_MARKDOWN_FINDINGS_LIMIT,
        None,
    )?;
    let markdown = render_brief_markdown(&brief);

    // Re-verify containment, symlink safety, and ownership before reading or creating directories.
    let write_target = if let Some(root) = &ctx.repo_root {
        let canon_root = root.canonicalize()?;
        let rel = target
            .strip_prefix(&canon_root)
            .or_else(|_| target.strip_prefix(root))
            .map_err(|_| {
                anyhow::anyhow!(
                    "refusing to write sync_markdown outside repository root: {}",
                    target.display()
                )
            })?;
        let rel_str = rel.to_str().ok_or_else(|| {
            anyhow::anyhow!(
                "refusing to write sync_markdown with non-UTF-8 path: {}",
                target.display()
            )
        })?;
        let safe_target = super::resolve_safe_sync_markdown(&canon_root, rel_str)
            .map_err(|reason| anyhow::anyhow!("refusing to write sync_markdown: {reason}"))?;

        // Only the start of the file is read: the heading decides, and the repository may hold
        // something large, a pipe or a device at this path.
        match open_regular(&safe_target, Links::Refuse) {
            Ok((file, _)) => {
                let mut head = Vec::new();
                (&file)
                    .take(SYNC_MARKDOWN_HEAD_BYTES)
                    .read_to_end(&mut head)
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "refusing to overwrite {}: could not verify taskvoice header ({e})",
                            safe_target.display()
                        )
                    })?;
                // The limit may cut a character in two; anything else that is not UTF-8 is not ours.
                let head = match std::str::from_utf8(&head) {
                    Ok(text) => text,
                    Err(e) if e.error_len().is_none() => {
                        std::str::from_utf8(&head[..e.valid_up_to()]).unwrap_or_default()
                    }
                    Err(_) => anyhow::bail!(
                        "refusing to overwrite {}: could not verify taskvoice header (it is not UTF-8 text)",
                        safe_target.display()
                    ),
                };
                let trimmed = head.trim_start();
                let ours = trimmed.starts_with(BRIEF_HEADING_PREFIX)
                    || trimmed.starts_with(LEGACY_BRIEF_HEADING_PREFIX);
                let empty = trimmed.is_empty() && file.metadata()?.len() < SYNC_MARKDOWN_HEAD_BYTES;
                if !empty && !ours {
                    anyhow::bail!(
                        "refusing to overwrite non-taskvoice file {} (delete or point sync_markdown at a dedicated .md file)",
                        safe_target.display()
                    );
                }
            }
            Err(RegularFileError::NotFound) => {}
            Err(RegularFileError::SymbolicLink) => anyhow::bail!(
                "refusing to write sync_markdown through symlink {}",
                safe_target.display()
            ),
            Err(why) => anyhow::bail!("refusing to overwrite {}: it {why}", safe_target.display()),
        }

        if let Some(rel_parent) = rel.parent() {
            let mut dir = canon_root.clone();
            for comp in rel_parent.components() {
                if let Component::Normal(seg) = comp {
                    dir.push(seg);
                    match fs::symlink_metadata(&dir) {
                        Ok(meta) if meta.file_type().is_symlink() => {
                            anyhow::bail!(
                                "refusing to write sync_markdown through symlinked directory {}",
                                dir.display()
                            );
                        }
                        Ok(meta) if !meta.is_dir() => {
                            anyhow::bail!(
                                "sync_markdown parent {} is not a directory",
                                dir.display()
                            );
                        }
                        Ok(_) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            fs::create_dir(&dir)?;
                        }
                        Err(err) => return Err(err.into()),
                    }
                }
            }
            let canon_parent = dir.canonicalize()?;
            if !canon_parent.starts_with(&canon_root) {
                anyhow::bail!(
                    "refusing to write sync_markdown outside repository root: {}",
                    safe_target.display()
                );
            }
        }
        safe_target
    } else {
        target.clone()
    };

    // Rebuilt from Taskwarrior by the next change, so a power cut may bring back the last one.
    write_file_atomic_with(
        &write_target,
        markdown.as_bytes(),
        FileAccess::PreserveExisting,
        Durability::Crash,
    )?;
    Ok(Some(write_target))
}
