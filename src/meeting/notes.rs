//! Meeting note rendering, path selection, and ownership checks.

use super::sections::{NoteSection, splice_section};
use super::speakers::speaker_lines;
use super::store::{
    MeetingRecord, SavedTask, SessionLock, check_directory, format_human_duration, format_offset_ts,
};
use crate::config::{Config, home_dir};
use crate::context::{ResolvedContext, approved_meetings_dir, resolve_safe_repo_path};
use crate::domain::{CommittedKind, ItemKind, StructuredItem};
use crate::state::{
    Links, RegularFileError, ensure_private_dir, open_regular, read_regular,
    write_file_atomic_preserving_mode,
};
use crate::ui::{count_noun, sanitize_display_text};
use anyhow::{Context, bail};
use chrono::Local;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

/// The largest meeting note that is read back to replace one of its sections: far above the
/// summary and full transcript of a day of meetings, and a bound on what a file that a repository
/// put at a note's path can make taskvoice read.
const MAX_NOTE_BYTES: u64 = 16 * 1024 * 1024;

/// Resolve the user-facing directory where Markdown meeting notes should be written.
/// Priority:
/// 1. Repository `.taskvoice.toml` `meetings_dir` (validated repo-local)
/// 2. Global `config.toml` `[meeting].dir` (tilde-expanded)
/// 3. Default `<state_dir>/meetings`
fn resolve_meetings_output_dir(cfg: &Config, ctx: &ResolvedContext, state_dir: &Path) -> PathBuf {
    ctx.meetings_dir
        .clone()
        .unwrap_or_else(|| own_meetings_dir(cfg, state_dir))
}

/// The meetings directory outside any repository's say: `[meeting].dir`, else the state
/// directory's.
fn own_meetings_dir(cfg: &Config, state_dir: &Path) -> PathBuf {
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

/// Where a note belongs: its directory and, when a repository's `meetings_dir` chose that, the
/// repository it must stay in.
pub(super) struct NotePlace {
    pub(super) dir: PathBuf,
    pub(super) repository: Option<PathBuf>,
}

impl NotePlace {
    /// Where the note of a meeting recorded now in `ctx` goes.
    pub(super) fn of_new_meeting(
        cfg: &Config,
        ctx: &ResolvedContext,
        state_dir: &Path,
        cwd: &Path,
    ) -> Self {
        Self {
            dir: absolutize_path(&resolve_meetings_output_dir(cfg, ctx, state_dir), cwd),
            repository: ctx
                .meetings_dir
                .as_ref()
                .and(ctx.repo_root.as_deref())
                .map(resolved),
        }
    }
}

/// The repository whose `meetings_dir` chose where the note of `record` is: the one the session
/// names or, when it names none, the one the meeting was recorded in if the note is still in the
/// directory fixed then.
fn note_repository(record: &MeetingRecord, state_dir: &Path) -> Option<PathBuf> {
    if record.progress.note_repository.is_some() || record.progress.explicit_note {
        return record.progress.note_repository.clone();
    }
    let root = record.source_cwd.as_deref()?;
    let dir = absolutize_path(record.source_meetings_dir.as_deref()?, root);
    let note = record.markdown_path.as_deref()?;
    (root.join(".git").exists()
        && dir != state_dir.join("meetings")
        && dir != root
        && dir.starts_with(root)
        && note.starts_with(&dir))
    .then(|| resolved(root))
}

fn resolved(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Whether `dir`, where the note of `record` is or is due, was a repository's choice and is not
/// allowed any more: the approval of its `meetings_dir` was withdrawn, or it names another
/// directory now. Notes lie directly in their directory, so one that only contains `dir` allows
/// nothing. A repository that is gone is reported when the note is written.
fn lost_approval(record: &MeetingRecord, dir: &Path, cfg: &Config, state_dir: &Path) -> bool {
    let Some(root) = note_repository(record, state_dir) else {
        return false;
    };
    let is_dir = |allowed: PathBuf| resolved(&allowed) == resolved(dir);
    root.is_dir()
        && !is_dir(absolutize_path(&own_meetings_dir(cfg, state_dir), &root))
        && !approved_meetings_dir(&root, state_dir).is_some_and(is_dir)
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

/// Which copy of a meeting's note is rendered.
#[derive(Debug, Clone, Copy)]
pub(super) struct NoteView {
    /// Append the transcript.
    pub(super) transcript: bool,
    /// List the bookmarks with their notes.
    pub(super) bookmarks: bool,
    /// The meeting's own note: its ID in the header (which makes it the meeting's own file),
    /// the warning block, and the numbers of saved tasks. A shareable copy has none of them.
    pub(super) own: bool,
}

impl NoteView {
    /// The meeting's own note.
    pub(super) fn own(transcript: bool) -> Self {
        Self {
            transcript,
            bookmarks: true,
            own: true,
        }
    }
}

/// Render a clean, ANSI-free GFM Markdown document for a meeting record.
pub fn render_meeting_markdown(record: &MeetingRecord, include_transcript: bool) -> String {
    render_note(record, NoteView::own(include_transcript))
}

/// Render `record` as `view` asks: the header, each section that has content, then bookmarks and
/// transcript.
pub(super) fn render_note(record: &MeetingRecord, view: NoteView) -> String {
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
    if view.own {
        meta.push(format!("ID: {}", record.id));
    }
    out.push_str(&format!("_{}_\n\n", meta.join(" · ")));

    if view.own
        && let Some(ref warn) = record.warning
    {
        out.push_str(&format!("> **Note:** {}\n\n", sanitize_display_text(warn)));
    }

    for section in NoteSection::ORDER {
        out.push_str(&render_section(record, section, view));
    }

    if view.bookmarks && !record.bookmarks.is_empty() {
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

    let named = record
        .analysis
        .as_ref()
        .map(speaker_lines)
        .unwrap_or_default();
    if view.transcript && !named.is_empty() {
        out.push_str("## Speakers\n\n");
        for line in named {
            out.push_str(&format!("- {}\n", sanitize_display_text(&line)));
        }
        out.push_str(
            "\n_Speakers are numbered within each part of the recording, so one person can have another number in the next part. Numbers not listed here are not known._\n\n",
        );
    }

    if view.transcript && !record.transcript.trim().is_empty() {
        out.push_str("## Transcript\n\n");
        for line in record.transcript.trim().lines() {
            out.push_str(&sanitize_display_text(line));
            out.push('\n');
        }
    }

    out
}

/// A copy of the note to share: no meeting ID, warnings or task numbers, the transcript and
/// bookmarks only when `view` asks for them, and each of `homes` (the home folder as given and as
/// resolved) shown as `~`.
pub(super) fn render_share_copy(
    record: &MeetingRecord,
    view: NoteView,
    homes: &[PathBuf],
) -> String {
    let mut note = render_note(record, NoteView { own: false, ..view });
    for home in homes {
        if let Some(home) = home
            .to_str()
            .map(|h| h.trim_end_matches('/'))
            .filter(|h| !h.is_empty())
        {
            note = hide_home(&note, home);
        }
    }
    note
}

/// `text` with every path in `home` written from `~`. A path that only contains `home`
/// (`/data/home/ana`) or a longer name that starts like it (`/home/anabel`) is left alone.
fn hide_home(text: &str, home: &str) -> String {
    let in_name = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '.');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(home) {
        let after = &rest[at + home.len()..];
        let starts_path = out
            .chars()
            .chain(rest[..at].chars())
            .next_back()
            .is_none_or(|c| !in_name(c));
        // `.`, `-` and `_` belong to a longer name only when a letter or digit follows them
        // (`/home/ana.bak`); at the end of a sentence (`/home/ana.`) they do not.
        let ends_name = after
            .trim_start_matches(['.', '-', '_'])
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());
        out.push_str(&rest[..at]);
        out.push_str(if starts_path && ends_name { "~" } else { home });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Whether `text` starts like a meeting's own note: its third line is the generated header with a
/// meeting ID.
pub(super) fn is_own_note(text: &str) -> bool {
    text.lines().nth(2).is_some_and(|line| {
        let line = line.trim_end_matches('\r');
        line.starts_with("_Date: ") && line.ends_with('_') && line.contains(" · ID: ")
    })
}

/// One section as [`render_note`] shows it, heading included; empty when it has no content.
pub(super) fn render_section(
    record: &MeetingRecord,
    section: NoteSection,
    view: NoteView,
) -> String {
    let Some(analysis) = record.analysis.as_ref() else {
        return String::new();
    };
    let mut out = String::new();
    let heading = section.heading();
    match section {
        NoteSection::Summary => {
            out.push_str(&format!(
                "{heading}\n\n{}\n\n",
                sanitize_display_text(&analysis.summary)
            ));
        }
        NoteSection::Decisions if !analysis.key_decisions.is_empty() => {
            out.push_str(&format!("{heading}\n\n"));
            for (i, d) in analysis.key_decisions.iter().enumerate() {
                let time = analysis
                    .decision_time(i)
                    .map(|secs| format!("`[{}]` ", format_offset_ts(f64::from(secs))))
                    .unwrap_or_default();
                out.push_str(&format!("- {time}{}\n", sanitize_display_text(d)));
            }
            out.push('\n');
        }
        NoteSection::Topics if !analysis.discussion_topics.is_empty() => {
            out.push_str(&format!("{heading}\n\n"));
            for topic in &analysis.discussion_topics {
                out.push_str(&format!("### {}\n\n", sanitize_display_text(&topic.topic)));
                for bullet in &topic.bullets {
                    out.push_str(&format!("- {}\n", sanitize_display_text(bullet)));
                }
                out.push('\n');
            }
        }
        NoteSection::Actions if !analysis.items.is_empty() || !record.saved_tasks.is_empty() => {
            out.push_str(&format!("{heading}\n\n"));
            render_actions(&mut out, record, &analysis.items, view);
        }
        NoteSection::Questions if !analysis.open_questions.is_empty() => {
            out.push_str(&format!("{heading}\n\n"));
            for q in &analysis.open_questions {
                out.push_str(&format!("- {}\n", sanitize_display_text(q)));
            }
            out.push('\n');
        }
        _ => {}
    }
    out
}

/// The proposed actions, each marked with the task it was saved as or as not saved, then the
/// saved tasks that match no proposal (changed in Review). Before anything was saved, one line
/// says so instead. A shareable copy lists the actions without a word about the writer's own
/// tasks.
fn render_actions(
    out: &mut String,
    record: &MeetingRecord,
    items: &[StructuredItem],
    view: NoteView,
) {
    let (matched, unmatched) = match_saved_tasks(items, &record.saved_tasks);
    let saved_any = !record.saved_tasks.is_empty();
    if view.own && !saved_any {
        let line = match record.committed_task_count {
            0 => "_Discussed in the meeting; none saved as tasks yet._".to_string(),
            n => format!(
                "_{} saved from this meeting before taskvoice recorded which; check Taskwarrior._",
                count_noun(n, "task was", "tasks were")
            ),
        };
        out.push_str(&format!("{line}\n\n"));
    }
    for (item, saved) in items.iter().zip(&matched) {
        let mark = match saved {
            _ if !view.own => String::new(),
            Some(task) => format!(" · saved as {}", task_label(task)),
            None if saved_any => " · not saved".to_string(),
            None => String::new(),
        };
        out.push_str(&action_line(item, &mark, view));
    }
    if !items.is_empty() {
        out.push('\n');
    }
    if !unmatched.is_empty() {
        out.push_str(if view.own {
            "Saved as changed in Review:\n\n"
        } else {
            "Reworded after the meeting:\n\n"
        });
        for task in unmatched {
            let text = sanitize_display_text(&task.description);
            if view.own {
                out.push_str(&format!("- {}: {text}\n", task_label(task)));
            } else {
                out.push_str(&format!("- {text}\n"));
            }
        }
        out.push('\n');
    }
}

/// "a finding", "task 12", or the start of the task's UUID when Taskwarrior gave no number.
fn task_label(task: &SavedTask) -> String {
    match (task.id, task.uuid.as_deref()) {
        _ if task.kind == CommittedKind::Finding => "a finding".to_string(),
        (Some(id), _) => format!("task {id}"),
        (None, Some(uuid)) => format!("task {}", uuid.get(..8).unwrap_or(uuid)),
        (None, None) => "a task".to_string(),
    }
}

/// For each proposed item, the saved task it became; and the saved tasks no proposal matches.
/// New tasks match by kind and text (case and spacing aside); changes to existing tasks by kind
/// and target. Each saved task matches one item at most.
fn match_saved_tasks<'a>(
    items: &[StructuredItem],
    saved: &'a [SavedTask],
) -> (Vec<Option<&'a SavedTask>>, Vec<&'a SavedTask>) {
    let normalize = |text: &str| {
        text.split_whitespace()
            .map(str::to_lowercase)
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut used = vec![false; saved.len()];
    let matched = items
        .iter()
        .map(|item| {
            let kind = CommittedKind::from(item.kind);
            let wanted = normalize(&item.description);
            let target = item.target.as_deref().map(str::trim);
            let found = saved.iter().enumerate().position(|(i, task)| {
                !used[i]
                    && task.kind == kind
                    && match kind {
                        CommittedKind::Todo | CommittedKind::Finding => {
                            normalize(&task.description) == wanted
                        }
                        _ => target.is_some_and(|t| {
                            task.id.is_some_and(|id| id.to_string() == t)
                                || task
                                    .uuid
                                    .as_deref()
                                    .is_some_and(|u| !t.is_empty() && u.starts_with(t))
                        }),
                    }
            });
            found.map(|i| {
                used[i] = true;
                &saved[i]
            })
        })
        .collect();
    let unmatched = saved
        .iter()
        .zip(&used)
        .filter(|(_, used)| !**used)
        .map(|(task, _)| task)
        .collect();
    (matched, unmatched)
}

/// One proposed item as a Markdown list line, ending with `mark`. The task an item changes is
/// named by its number only in the meeting's own note.
fn action_line(item: &StructuredItem, mark: &str, view: NoteView) -> String {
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
    let target = if view.own {
        format!(" #{}", item.target.as_deref().unwrap_or("?"))
    } else {
        String::new()
    };
    match item.kind {
        ItemKind::Todo => format!("- [ ] {desc}{suffix}{mark}\n"),
        ItemKind::Finding => format!("- **[Finding]** {desc}{suffix}{mark}\n"),
        ItemKind::Complete => format!("- [x] Done{target}: {desc}{mark}\n"),
        ItemKind::Update => format!("- **[Update{target}]** {desc}{suffix}{mark}\n"),
        ItemKind::Annotate => format!("- **[Note{target}]** {desc}{mark}\n"),
        ItemKind::Start => format!("- **[Start{target}]** {desc}{mark}\n"),
        ItemKind::Stop => format!("- **[Stop{target}]** {desc}{mark}\n"),
    }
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
    let file = match open_regular(path, Links::Refuse) {
        Ok((file, _)) => file,
        Err(RegularFileError::NotFound) => return Ok(false),
        Err(RegularFileError::Io(err)) => return Err(err.into()),
        Err(_) => bail!(
            "refusing to modify a non-file meeting note {}",
            path.display()
        ),
    };

    // Only inspect the generated header. An ID in a transcript is not evidence of ownership.
    let header = BufReader::new(file.take(64 * 1024));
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

/// One section of the meeting's own note to write again.
#[derive(Debug, Clone, Copy)]
pub(super) struct SectionEdit {
    pub(super) section: NoteSection,
    /// Whether the section had content when the note was last written (see [`splice_section`]).
    pub(super) had_content: bool,
}

/// Rewrite the actions section of the meeting's own note at `path` after tasks were saved, so it
/// shows which proposals became which tasks.
pub(super) fn update_saved_tasks(
    session: &SessionLock,
    record: &MeetingRecord,
    path: &Path,
    cfg: &Config,
) -> anyhow::Result<()> {
    // Tasks are saved only from proposals, so the note was written with this section.
    let edit = SectionEdit {
        section: NoteSection::Actions,
        had_content: true,
    };
    rewrite_section(session, record, path, edit, cfg)
}

/// Fail as [`rewrite_section`] would, without writing anything. Fails too when the note lies in a
/// repository that may no longer keep it: a note cannot move with only one section written.
pub(super) fn check_section(
    session: &SessionLock,
    record: &MeetingRecord,
    path: &Path,
    edit: SectionEdit,
    cfg: &Config,
) -> anyhow::Result<()> {
    let _notes = session.lock_notes()?;
    check_section_approval(session, record, path, cfg)?;
    splice_note(record, path, edit).map(drop)
}

/// Replace one section of the meeting's own note at `path` with how `record` shows it now. Every
/// other byte of the note stays as it is; a note that no longer clearly has that section (see
/// [`splice_section`]) is left alone and the error says why. Re-checks repository `meetings_dir`
/// approval under the notes lock so a revocation while summarizing or reviewing cannot be bypassed.
pub(super) fn rewrite_section(
    session: &SessionLock,
    record: &MeetingRecord,
    path: &Path,
    edit: SectionEdit,
    cfg: &Config,
) -> anyhow::Result<()> {
    let _notes = session.lock_notes()?;
    check_section_approval(session, record, path, cfg)?;
    let (note, updated) = splice_note(record, path, edit)?;
    if updated != note {
        write_file_atomic_preserving_mode(path, updated.as_bytes(), false)?;
    }
    Ok(())
}

fn check_section_approval(
    session: &SessionLock,
    record: &MeetingRecord,
    path: &Path,
    cfg: &Config,
) -> anyhow::Result<()> {
    let dir = path.parent().unwrap_or(path);
    if lost_approval(record, dir, cfg, &session.state_dir) {
        let id = &record.id;
        bail!(
            "the note of meeting `{id}` is in a repository whose `meetings_dir` is not approved for it any more. Approve it with `taskvoice trust`, or run `taskvoice meeting reprocess {id}` without `--section` to write the whole note to another place"
        );
    }
    Ok(())
}

/// The note at `path` and the same note with `edit` applied. Error messages name the meeting,
/// not the note, whose file name comes from the meeting's title.
fn splice_note(
    record: &MeetingRecord,
    path: &Path,
    edit: SectionEdit,
) -> anyhow::Result<(String, String)> {
    let id = &record.id;
    if !owned_note_exists(record, path)? {
        bail!("the note of meeting `{id}` no longer exists");
    }
    let note = read_regular(path, Links::Refuse, MAX_NOTE_BYTES)
        .map_err(anyhow::Error::from)
        .and_then(|bytes| Ok(String::from_utf8(bytes)?))
        .with_context(|| format!("could not read the note of `{id}`"))?;
    let rendered = render_section(record, edit.section, NoteView::own(true));
    let updated = splice_section(&note, id, edit.section, &rendered, edit.had_content)
        .map_err(|why| anyhow::anyhow!("the note of meeting `{id}` is left as it is: {why}"))?;
    Ok((note, updated))
}

/// Where [`export_session_note`] wrote a note.
pub(super) struct ExportedNote {
    pub(super) path: PathBuf,
    /// The note, or the directory for it, in a repository that may no longer keep it; `path` is
    /// where a new meeting's note goes instead.
    pub(super) moved_from: Option<PathBuf>,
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
) -> anyhow::Result<ExportedNote> {
    let _notes = session.lock_notes()?;
    let state_dir = &session.state_dir;
    // Write the note to the directory fixed when the meeting was created (or its saved
    // markdown_path), so `reprocess` from another repository does not write into that one.
    let default_state_meetings = absolutize_path(&state_dir.join("meetings"), cwd);
    let mut target_dir = record
        .source_meetings_dir
        .clone()
        .unwrap_or_else(|| resolve_meetings_output_dir(cfg, ctx, state_dir));
    target_dir = absolutize_path(&target_dir, record.source_cwd.as_deref().unwrap_or(cwd));
    record.progress.note_repository = note_repository(record, state_dir);
    let note = record.markdown_path.as_deref().filter(|p| p.is_absolute());
    let dir = note.and_then(Path::parent).unwrap_or(&target_dir);
    let moved_from = (explicit_output.is_none() && lost_approval(record, dir, cfg, state_dir))
        .then(|| note.unwrap_or(dir).to_path_buf());
    if moved_from.is_some() {
        let place = NotePlace::of_new_meeting(cfg, ctx, state_dir, cwd);
        target_dir.clone_from(&place.dir);
        record.markdown_path = None;
        record.source_meetings_dir = Some(place.dir);
        record.progress.note_repository = place.repository;
    }
    let private_default = explicit_output.is_none()
        && !record.progress.explicit_note
        && target_dir == default_state_meetings;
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
    Ok(ExportedNote {
        path: md_path,
        moved_from,
    })
}

#[cfg(test)]
mod tests {
    use super::hide_home;

    #[test]
    fn the_home_folder_is_hidden_up_to_where_its_name_ends() {
        let home = "/home/ana";
        for (text, hidden) in [
            ("/home/ana", "~"),
            ("/home/ana/notes.md", "~/notes.md"),
            ("It is in /home/ana.", "It is in ~."),
            ("It is in /home/ana...", "It is in ~..."),
            ("/home/ana- and more", "~- and more"),
            ("/home/ana_ and more", "~_ and more"),
            ("(/home/ana)", "(~)"),
            ("/home/ana\nnext", "~\nnext"),
            ("/home/ana/x and /home/ana/y", "~/x and ~/y"),
            // Other names that start like it, or a path that only contains it.
            ("/home/ana.bak", "/home/ana.bak"),
            ("/home/ana-old", "/home/ana-old"),
            ("/home/ana_old", "/home/ana_old"),
            ("/home/ana..bak", "/home/ana..bak"),
            ("/home/anabel", "/home/anabel"),
            ("/data/home/ana/x", "/data/home/ana/x"),
        ] {
            assert_eq!(hide_home(text, home), hidden, "{text}");
        }
    }
}
