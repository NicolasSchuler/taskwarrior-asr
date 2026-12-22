//! Meeting note rendering, path selection, and ownership checks.

use super::store::{
    MeetingRecord, SessionLock, check_directory, format_human_duration, format_offset_ts,
};
use crate::config::{Config, home_dir};
use crate::context::{ResolvedContext, resolve_safe_repo_path};
use crate::domain::ItemKind;
use crate::state::{ensure_private_dir, write_file_atomic_preserving_mode};
use crate::ui::sanitize_display_text;
use anyhow::{Context, bail};
use chrono::Local;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

/// Resolve the user-facing directory where Markdown meeting notes should be written.
/// Priority:
/// 1. Repository `.taskvoice.toml` `meetings_dir` (validated repo-local)
/// 2. Global `config.toml` `[meeting].dir` (tilde-expanded)
/// 3. Default `<state_dir>/meetings`
pub fn resolve_meetings_output_dir(
    cfg: &Config,
    ctx: &ResolvedContext,
    state_dir: &Path,
) -> PathBuf {
    if let Some(ref repo_dir) = ctx.meetings_dir {
        return repo_dir.clone();
    }
    if let Some(ref raw_dir) = cfg.meeting.dir
        && !raw_dir.trim().is_empty()
    {
        return expand_tilde(raw_dir.trim());
    }
    state_dir.join("meetings")
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~"
        && let Ok(home) = home_dir()
    {
        return home;
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

pub(super) fn absolutize_path(path: &Path, cwd: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    cwd.join(path)
}

/// Slugify a meeting title into a safe ASCII filename stem.
pub fn slugify_title(title: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in title.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "meeting".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Render a clean, ANSI-free GFM Markdown document for a meeting record.
pub fn render_meeting_markdown(record: &MeetingRecord, include_transcript: bool) -> String {
    let mut out = String::new();
    let title = sanitize_display_text(&record.title);
    out.push_str(&format!("# {title}\n\n"));

    let local_dt = record.created_at.with_timezone(&Local);
    let mut meta = vec![format!("Date: {}", local_dt.format("%Y-%m-%d %H:%M %Z"))];
    if let Some(dur) = record.duration_secs {
        meta.push(format!("Duration: {}", format_human_duration(dur)));
    }
    if let Some(ref proj) = record.project {
        meta.push(format!("Project: {}", sanitize_display_text(proj)));
    }
    if !record.attendees.is_empty() {
        let names: Vec<String> = record
            .attendees
            .iter()
            .map(|a| sanitize_display_text(a))
            .collect();
        meta.push(format!("Attendees: {}", names.join(", ")));
    }
    meta.push(format!("ID: {}", record.id));
    out.push_str(&format!("_{}_\n\n", meta.join(" · ")));

    if let Some(ref warn) = record.warning {
        out.push_str(&format!("> **Note:** {}\n\n", sanitize_display_text(warn)));
    }

    if let Some(ref analysis) = record.analysis {
        out.push_str("## Executive Summary\n\n");
        out.push_str(&format!("{}\n\n", sanitize_display_text(&analysis.summary)));

        if !analysis.key_decisions.is_empty() {
            out.push_str("## Key Decisions\n\n");
            for d in &analysis.key_decisions {
                out.push_str(&format!("- {}\n", sanitize_display_text(d)));
            }
            out.push('\n');
        }

        if !analysis.discussion_topics.is_empty() {
            out.push_str("## Discussion Topics\n\n");
            for topic in &analysis.discussion_topics {
                out.push_str(&format!("### {}\n\n", sanitize_display_text(&topic.topic)));
                for bullet in &topic.bullets {
                    out.push_str(&format!("- {}\n", sanitize_display_text(bullet)));
                }
                out.push('\n');
            }
        }

        if !analysis.items.is_empty() {
            out.push_str("## Action Items & Findings\n\n");
            for item in &analysis.items {
                let mut pills = Vec::new();
                if let Some(ref due) = item.due {
                    let short = due.get(..10).unwrap_or(due);
                    pills.push(format!("due:{short}"));
                }
                if let Some(ref wait) = item.wait {
                    let short = wait.get(..10).unwrap_or(wait);
                    pills.push(format!("wait:{short}"));
                }
                if let Some(prio) = item.priority {
                    pills.push(format!("P:{}", prio.as_str()));
                }
                if let Some(ref proj) = item.project
                    && !proj.is_empty()
                {
                    pills.push(format!("proj:{}", sanitize_display_text(proj)));
                }
                for tag in &item.tags {
                    pills.push(format!("#{}", sanitize_display_text(tag)));
                }
                let suffix = if pills.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", pills.join(" · "))
                };
                let desc = sanitize_display_text(&item.description);
                let line = match item.kind {
                    ItemKind::Todo => format!("- [ ] {desc}{suffix}\n"),
                    ItemKind::Finding => format!("- **[Finding]** {desc}{suffix}\n"),
                    ItemKind::Complete => {
                        let target = item.target.as_deref().unwrap_or("?");
                        format!("- [x] Done #{target}: {desc}\n")
                    }
                    ItemKind::Update => {
                        let target = item.target.as_deref().unwrap_or("?");
                        format!("- **[Update #{target}]** {desc}{suffix}\n")
                    }
                    ItemKind::Annotate => {
                        let target = item.target.as_deref().unwrap_or("?");
                        format!("- **[Note #{target}]** {desc}\n")
                    }
                    ItemKind::Start => {
                        let target = item.target.as_deref().unwrap_or("?");
                        format!("- **[Start #{target}]** {desc}\n")
                    }
                    ItemKind::Stop => {
                        let target = item.target.as_deref().unwrap_or("?");
                        format!("- **[Stop #{target}]** {desc}\n")
                    }
                };
                out.push_str(&line);
            }
            out.push('\n');
        }

        if !analysis.open_questions.is_empty() {
            out.push_str("## Open Questions\n\n");
            for q in &analysis.open_questions {
                out.push_str(&format!("- {}\n", sanitize_display_text(q)));
            }
            out.push('\n');
        }
    }

    if !record.bookmarks.is_empty() {
        out.push_str("## Bookmarks\n\n");
        for b in &record.bookmarks {
            let ts = format_offset_ts(b.offset_secs);
            let note = b
                .note
                .as_deref()
                .map(sanitize_display_text)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Marked key moment".to_string());
            out.push_str(&format!("- `[{ts}]` {note}\n"));
        }
        out.push('\n');
    }

    if include_transcript && !record.transcript.trim().is_empty() {
        out.push_str("## Transcript\n\n");
        for line in record.transcript.trim().lines() {
            out.push_str(&sanitize_display_text(line));
            out.push('\n');
        }
    }

    out
}

/// Reserve a unique filename inside `target_dir` atomically via `create_new(true)` so concurrent
/// same-title meetings can never race and overwrite each other's export.
fn reserve_unique_markdown_path(
    target_dir: &Path,
    date_str: &str,
    slug: &str,
    restrict_0600: bool,
) -> std::io::Result<PathBuf> {
    fs::create_dir_all(target_dir)?;
    for suffix in 1usize..10_000 {
        let name = if suffix == 1 {
            format!("{date_str}_{slug}.md")
        } else {
            format!("{date_str}_{slug}-{suffix}.md")
        };
        let candidate = target_dir.join(name);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if restrict_0600 {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(_) => return Ok(candidate),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate unique meeting markdown filename",
    ))
}

/// A stored path is a hint, not proof that the file still belongs to this meeting.
/// Current exports store canonical paths. Check every existing component again
/// before reusing one, including when a previously removed note is recreated.
fn owned_note_exists(record: &MeetingRecord, path: &Path) -> anyhow::Result<bool> {
    if !path.is_absolute() {
        bail!(
            "refusing to delete legacy relative markdown path `{}`. Omit `--delete-markdown`",
            path.display()
        );
    }
    if let Some(root) = record.progress.note_repository.as_deref() {
        check_repo_note_path(root, path)?;
    }
    for component in path.ancestors() {
        match fs::symlink_metadata(component) {
            Ok(meta) if meta.is_symlink() => bail!(
                "refusing symlinked meeting note path {}",
                component.display()
            ),
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    if !path.try_exists()? {
        return Ok(false);
    }
    if !fs::symlink_metadata(path)?.is_file() {
        bail!(
            "refusing to modify a non-file meeting note {}",
            path.display()
        );
    }

    // Only inspect the generated header. An ID in a transcript is not evidence of ownership.
    let header = BufReader::new(fs::File::open(path)?.take(64 * 1024));
    let identity = format!(" · ID: {}_", record.id);
    let meta = header.lines().nth(2).transpose()?;
    if !meta.is_some_and(|line| line.starts_with("_Date: ") && line.ends_with(&identity)) {
        bail!(
            "meeting note {} no longer identifies meeting `{}`. Choose another `--output` or omit `--delete-markdown`",
            path.display(),
            record.id
        );
    }
    Ok(true)
}

fn check_repo_note_path(root: &Path, path: &Path) -> anyhow::Result<()> {
    let canon_root = root.canonicalize().with_context(|| {
        format!(
            "could not canonicalize meeting repository {}",
            root.display()
        )
    })?;
    let relative = path
        .strip_prefix(&canon_root)
        .or_else(|_| path.strip_prefix(root))
        .ok()
        .and_then(Path::to_str)
        .context("meeting note path is outside the saved repository")?;
    let safe = resolve_safe_repo_path(&canon_root, relative, "meetings_dir")
        .map_err(anyhow::Error::msg)?;
    let expected = canon_root.join(relative);
    if safe != expected {
        bail!("meeting repository or note path has changed. Choose an explicit `--output`");
    }
    Ok(())
}

/// Delete the meeting `session` holds: check that `record` is still what it holds and may go,
/// delete its exported note when `delete_markdown` and the note is the meeting's own, then the
/// session directory. Returns whether the note was deleted.
pub(super) fn delete_session(
    session: &SessionLock,
    record: &MeetingRecord,
    delete_markdown: bool,
) -> anyhow::Result<bool> {
    session.check_deletable(record)?;
    let removed = if delete_markdown {
        let _notes = session.lock_notes()?;
        delete_owned_note(record)?
    } else {
        false
    };
    session.remove_directory()?;
    Ok(removed)
}

/// Delete a saved meeting session directory (and optionally its exported Markdown file if absolute).
/// Returns `(deleted_record, markdown_removed)`.
#[cfg(test)]
pub(super) fn delete_meeting_session_scoped(
    state_dir: &Path,
    id_or_prefix: &str,
    project_scope: Option<&str>,
    delete_markdown: bool,
) -> anyhow::Result<(MeetingRecord, bool)> {
    let (lock, record) = super::lock_selected(state_dir, id_or_prefix, project_scope)?;
    let removed = delete_session(&lock, &record, delete_markdown)?;
    Ok((record, removed))
}

#[cfg(test)]
pub(super) fn delete_meeting_session(
    state_dir: &Path,
    id_or_prefix: &str,
    delete_markdown: bool,
) -> anyhow::Result<MeetingRecord> {
    let (rec, _) = delete_meeting_session_scoped(state_dir, id_or_prefix, None, delete_markdown)?;
    Ok(rec)
}

fn delete_owned_note(record: &MeetingRecord) -> anyhow::Result<bool> {
    let Some(path) = record.markdown_path.as_deref() else {
        return Ok(false);
    };
    if !owned_note_exists(record, path)? {
        return Ok(false);
    }
    fs::remove_file(path)
        .with_context(|| format!("failed removing meeting markdown {}", path.display()))?;
    Ok(true)
}

/// Atomically write the rendered meeting Markdown note to `explicit_output`, existing absolute
/// `record.markdown_path`, or a newly reserved file inside `target_dir`; relative paths are taken
/// relative to `cwd`. Always returns an absolute canonical path and enforces `0600` when
/// `private_default` is true.
pub fn write_meeting_markdown(
    record: &MeetingRecord,
    cwd: &Path,
    target_dir: &Path,
    explicit_output: Option<&Path>,
    repo_root_guard: Option<&Path>,
    private_default: bool,
) -> anyhow::Result<PathBuf> {
    let md = render_meeting_markdown(record, true);
    let repo_root_guard = repo_root_guard.or(record.progress.note_repository.as_deref());

    let (target, force_0600) = if let Some(explicit) = explicit_output {
        (absolutize_path(explicit, cwd), false)
    } else if let Some(ref existing) = record.markdown_path
        && existing.is_absolute()
    {
        owned_note_exists(record, existing)?;
        (existing.clone(), private_default)
    } else {
        let abs_dir = absolutize_path(target_dir, cwd);
        if let Some(root) = repo_root_guard {
            check_repo_note_path(root, &abs_dir)?;
        }
        if private_default {
            if let Some(parent) = abs_dir.parent() {
                check_directory(parent)?;
            }
            check_directory(&abs_dir)?;
            ensure_private_dir(&abs_dir)?;
        } else {
            fs::create_dir_all(&abs_dir)
                .with_context(|| format!("failed creating meetings dir {}", abs_dir.display()))?;
        }
        let date_str = record
            .created_at
            .with_timezone(&Local)
            .format("%Y-%m-%d")
            .to_string();
        let slug = slugify_title(&record.title);
        let reserved = reserve_unique_markdown_path(&abs_dir, &date_str, &slug, private_default)?;
        (reserved, private_default)
    };

    if let Some(root) = repo_root_guard
        && explicit_output.is_none()
    {
        check_repo_note_path(root, &target)?;
    }

    write_file_atomic_preserving_mode(&target, md.as_bytes(), force_0600)?;
    Ok(target.canonicalize().unwrap_or(target))
}

/// Serialize the short ownership check and update across sessions that reuse an
/// explicit path. This lock is only taken while holding the relevant session lock.
pub(super) fn export_session_note(
    session: &SessionLock,
    record: &mut MeetingRecord,
    cwd: &Path,
    cfg: &Config,
    ctx: &ResolvedContext,
    explicit_output: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    let _notes = session.lock_notes()?;
    let state_dir = &session.state_dir;
    // Write the note to the directory fixed when the meeting was created (or its saved
    // markdown_path), so `reprocess` from another repository does not write into that one.
    let default_state_meetings = absolutize_path(&state_dir.join("meetings"), cwd);
    let target_dir = record
        .source_meetings_dir
        .clone()
        .unwrap_or_else(|| resolve_meetings_output_dir(cfg, ctx, state_dir));
    let target_dir = absolutize_path(&target_dir, record.source_cwd.as_deref().unwrap_or(cwd));
    let private_default = explicit_output.is_none()
        && !record.progress.explicit_note
        && target_dir == default_state_meetings;
    if !record.progress.explicit_note
        && !private_default
        && record.progress.note_repository.is_none()
        && let Some(existing_note) = record.markdown_path.as_deref()
        && let Some(root) = record.source_cwd.as_deref()
        && root.join(".git").exists()
        && target_dir.starts_with(root)
        && target_dir != root
        && existing_note.starts_with(&target_dir)
    {
        // Legacy sessions created inside a Git repo carry the origin directory and an existing
        // markdown_path, but no dedicated `note_repository` field.
        record.progress.note_repository =
            Some(root.canonicalize().unwrap_or_else(|_| root.to_path_buf()));
    }
    let repo_root_guard = record.progress.note_repository.as_deref();

    let md_path = write_meeting_markdown(
        record,
        cwd,
        &target_dir,
        explicit_output,
        repo_root_guard,
        private_default,
    )?;
    if explicit_output.is_some() {
        record.progress.note_repository = None;
        record.progress.explicit_note = true;
    }
    record.markdown_path = Some(md_path.clone());
    Ok(md_path)
}
