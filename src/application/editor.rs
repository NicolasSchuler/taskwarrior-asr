//! Edit existing proposal formats and keep unsuccessful drafts private.

use super::workspace::pin_review_targets;
use crate::domain::{CommitOptions, ItemKind, Priority, StructuredItem, TwTask};
use crate::planning::plan_batch;
use crate::state::{Durability, FileAccess, ensure_private_dir, write_file_atomic_with};
use crate::ui::sanitize_display_text;
use crate::ui::views::{ReviewTargetInfo, kind_label};
use anyhow::{Context, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::time::Duration;
use uuid::Uuid;

/// The Review `[e]` draft read back after `$EDITOR` exits from `tmp/edit-<uuid>.toml`
/// ([`format_editable_draft`] writes it). Read as JSON when the saved text starts with `{`, else
/// as TOML.
#[derive(Debug, Deserialize)]
struct EditableDocument {
    /// The raw transcript; when `behavior.annotate_transcript` is on, the edited text is what
    /// gets annotated, and clearing it skips the annotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transcript: Option<String>,
    items: Vec<StructuredItem>,
}

/// The `skip` marks of a draft's items, read beside [`EditableDocument`] so the item format
/// itself stays the one every other source uses.
#[derive(Debug, Default, Deserialize)]
struct SkipMarks {
    #[serde(default)]
    items: Vec<SkipMark>,
}

#[derive(Debug, Default, Deserialize)]
struct SkipMark {
    #[serde(default)]
    skip: bool,
}

/// One item of the draft as written: `kind = "done"` as the CLI says it, the target by its
/// working ID when it has one, and `skip = true` for an item Review skips.
#[derive(Debug, Serialize)]
struct DraftItem<'a> {
    kind: &'static str,
    description: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    due: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wait: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    priority: Option<Priority>,
    tags: &'a [String],
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    skip: bool,
}

/// One Review card for the draft: its item, whether it is skipped, and the open task it acts on.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DraftEntry<'a> {
    pub(crate) item: &'a StructuredItem,
    pub(crate) skipped: bool,
    pub(crate) target: Option<&'a ReviewTargetInfo>,
}

impl<'a> DraftEntry<'a> {
    /// An item that is not skipped and acts on no looked-up task.
    #[cfg(test)]
    pub(crate) fn of(item: &'a StructuredItem) -> Self {
        Self {
            item,
            skipped: false,
            target: None,
        }
    }
}

/// A parsed and validated editor draft (see [`parse_edited_document`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditedReviewDraft {
    pub transcript: Option<String>,
    pub items: Vec<StructuredItem>,
    /// Whether each item is marked `skip = true`.
    pub skipped: Vec<bool>,
}

/// The name the draft uses for `kind`: as serialized, except `done` for `complete`, as the CLI
/// and Review say it (both are read back).
fn draft_kind(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Complete => "done",
        ItemKind::Todo
        | ItemKind::Finding
        | ItemKind::Update
        | ItemKind::Annotate
        | ItemKind::Start
        | ItemKind::Stop => kind.as_str(),
    }
}

/// Text for a `#` comment: one line, without control characters.
fn comment_text(raw: &str) -> String {
    sanitize_display_text(raw).trim().to_string()
}

/// One `[[items]]` table of the draft, under a comment that numbers and names it like its card.
fn draft_item_table(at: usize, entry: &DraftEntry<'_>) -> anyhow::Result<String> {
    let DraftEntry {
        item,
        skipped,
        target,
    } = *entry;
    let title = target.map(|task| comment_text(&task.description));
    let id = target.and_then(|task| task.id);
    let table = DraftItem {
        kind: draft_kind(item.kind),
        description: &item.description,
        target: match id {
            Some(id) if item.kind.targets_existing() => Some(format!("#{id}")),
            _ => item.target.clone().filter(|_| item.kind.targets_existing()),
        },
        project: item.project.as_deref(),
        due: item.due.as_deref(),
        wait: item.wait.as_deref(),
        priority: item.priority,
        tags: &item.tags,
        skip: skipped,
    };
    let mut heading = format!("# {}. {}", at + 1, kind_label(item.kind));
    if let Some(id) = id.filter(|_| item.kind.targets_existing()) {
        heading.push_str(&format!(" #{id}"));
    }
    let shown = title.unwrap_or_else(|| comment_text(&item.description));
    if !shown.is_empty() {
        heading.push(' ');
        heading.push_str(&shown);
    }
    if skipped {
        heading.push_str(" (skipped)");
    }
    let mut out = format!("{heading}\n[[items]]\n");
    for line in toml::to_string(&table)?.lines() {
        out.push_str(line);
        if line.starts_with("target = ")
            && let Some(task) = target
        {
            out.push_str("  # ");
            out.push_str(&comment_text(&task.description));
        }
        out.push('\n');
    }
    Ok(out)
}

/// Split an `$EDITOR` / `$VISUAL` string respecting single/double quotes and backslash escapes.
pub fn split_editor_command(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = raw.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '\\' if !in_single => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            c if c.is_whitespace() && !in_single && !in_double => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

pub(super) fn format_editable_draft(
    entries: &[DraftEntry<'_>],
    transcript: Option<&str>,
    annotate_transcript: bool,
) -> anyhow::Result<String> {
    let transcript = transcript
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let transcript_note = if transcript.is_some() {
        if annotate_transcript {
            "# `transcript` is attached as a Taskwarrior annotation (edit it, or clear/delete it to skip).\n"
        } else {
            "# `transcript` is shown for reference (set `behavior.annotate_transcript = true` to attach it).\n"
        }
    } else {
        ""
    };
    let kinds = ItemKind::ALL
        .map(|kind| format!("\"{}\"", draft_kind(kind)))
        .join(" | ");
    let mut out = format!(
        "# Edit proposed Taskwarrior items below (TOML or JSON accepted).\n\
         # kind = {kinds}\n\
         # priority = \"H\" | \"M\" | \"L\" | due = \"YYYY-MM-DD\" | wait = \"YYYY-MM-DD\" | project = \"\" (global)\n\
         # target = \"#5\" names open task 5 | skip = true leaves an item out of the commit\n\
         {transcript_note}\n"
    );
    if let Some(text) = transcript {
        #[derive(Serialize)]
        struct Transcript {
            transcript: String,
        }
        out.push_str(&toml::to_string(&Transcript { transcript: text })?);
        out.push('\n');
    }
    for (at, entry) in entries.iter().enumerate() {
        if at > 0 {
            out.push('\n');
        }
        out.push_str(&draft_item_table(at, entry)?);
    }
    Ok(out)
}

/// A draft whose saved text Review could not use. The file stays, so no edit is lost, and the
/// next `E` opens it again.
#[derive(Debug, Clone)]
pub(super) struct KeptDraft {
    pub(super) path: PathBuf,
    /// The draft as Review first wrote it, which tells whether the cards changed since.
    written: String,
}

/// What a round trip through the editor brought back.
pub(super) enum EditorOutcome {
    Edited {
        draft: EditedReviewDraft,
        /// A kept draft was opened again, and the cards had changed since it was written: those
        /// changes are not in it.
        replaces_changes: bool,
    },
    /// The file was saved empty: nothing changes, and the next edit starts from the cards.
    Emptied,
    /// The saved text cannot be used, for `reason`.
    Rejected { reason: String, kept: KeptDraft },
}

/// Open proposed items (and optional raw transcript) in `$EDITOR` as cleanly formatted TOML
/// (accepting TOML or JSON on save), or the draft `kept` from an earlier edit as the user left it.
/// Uses a `0600` temp file inside `state_dir/tmp/`, which stays when its text cannot be used so
/// user edits are never lost.
pub(super) fn edit_items_in_editor(
    state_dir: &Path,
    entries: &[DraftEntry<'_>],
    transcript: Option<&str>,
    annotate_transcript: bool,
    default_due_time: &str,
    open_tasks: &[TwTask],
    kept: Option<&KeptDraft>,
) -> anyhow::Result<EditorOutcome> {
    let current = format_editable_draft(entries, transcript, annotate_transcript)?;

    let tmp_dir = state_dir.join("tmp");
    ensure_private_dir(&tmp_dir)?;
    remove_stale_editor_drafts(&tmp_dir, KEPT_EDITOR_DRAFT_MAX_AGE);
    let reopened = kept.filter(|kept| kept.path.is_file());
    let draft = match reopened {
        Some(kept) => kept.clone(),
        None => {
            let path = tmp_dir.join(format!("edit-{}.toml", Uuid::new_v4()));
            // Generated again by the next edit; the editor saves the user's changes itself.
            write_file_atomic_with(
                &path,
                current.as_bytes(),
                FileAccess::Private,
                Durability::Crash,
            )?;
            KeptDraft {
                path,
                written: current.clone(),
            }
        }
    };

    if let Err(error) = run_editor(&draft.path) {
        // Nothing was edited: only a draft with earlier edits is worth keeping.
        if reopened.is_none() {
            let _ = fs::remove_file(&draft.path);
        }
        return Err(error);
    }
    let edited = read_edited_draft(&draft.path)?;
    if edited.trim().is_empty() {
        let _ = fs::remove_file(&draft.path);
        return Ok(EditorOutcome::Emptied);
    }

    match parse_edited_document(&edited, default_due_time).and_then(|mut draft| {
        // A skipped item may keep a target that is no longer open; Review flags it again.
        for (item, skipped) in draft.items.iter_mut().zip(&draft.skipped) {
            if !skipped {
                pin_review_targets(std::slice::from_mut(item), open_tasks)?;
            }
        }
        Ok(draft)
    }) {
        Ok(parsed) => {
            let _ = fs::remove_file(&draft.path);
            Ok(EditorOutcome::Edited {
                draft: parsed,
                replaces_changes: draft.written != current,
            })
        }
        Err(error) => Ok(EditorOutcome::Rejected {
            reason: format!("{error:#}"),
            kept: draft,
        }),
    }
}

/// Run the user's editor on `path` and wait until it exits.
fn run_editor(path: &Path) -> anyhow::Result<()> {
    let editor = ["VISUAL", "EDITOR"]
        .into_iter()
        .find_map(|name| env::var(name).ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| "vi".to_string());
    let parts = split_editor_command(&editor);
    let bin = parts.first().map(String::as_str).unwrap_or("vi");
    let mut cmd = ProcessCommand::new(bin);
    crate::process::without_taskvoice_variables(&mut cmd);
    cmd.args(parts.iter().skip(1)).arg(path);
    let status = cmd
        .status()
        .with_context(|| format!("failed to launch editor `{bin}`"))?;
    if !status.success() {
        bail!("editor exited with non-zero status");
    }
    Ok(())
}

/// How long an editor draft kept after a parse error stays in `state_dir/tmp/`: it contains the
/// transcript, so it must not stay forever, and a week leaves time to recover the edits.
pub(super) const KEPT_EDITOR_DRAFT_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Delete the editor drafts (`edit-*.toml`) in `tmp_dir` last modified more than `max_age` ago.
pub(super) fn remove_stale_editor_drafts(tmp_dir: &Path, max_age: Duration) {
    let Ok(entries) = fs::read_dir(tmp_dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let is_draft = name
            .to_str()
            .is_some_and(|n| n.starts_with("edit-") && n.ends_with(".toml"));
        // `DirEntry::metadata` does not follow symlinks, so only regular files are removed.
        let stale = is_draft
            && entry.metadata().is_ok_and(|meta| {
                meta.is_file()
                    && meta
                        .modified()
                        .ok()
                        .and_then(|modified| now.duration_since(modified).ok())
                        .is_some_and(|age| age > max_age)
            });
        if stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Read the draft back after `$EDITOR` exits. An unreadable draft is an error, never an empty edit.
pub(super) fn read_edited_draft(path: &Path) -> anyhow::Result<String> {
    fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("could not read the edited draft {}: {e}", path.display()))
}

/// [`parse_edited_document`]'s items alone.
#[cfg(test)]
pub(crate) fn parse_edited_items(
    raw: &str,
    default_due_time: &str,
) -> anyhow::Result<Vec<StructuredItem>> {
    Ok(parse_edited_document(raw, default_due_time)?.items)
}

/// Parse an editor draft and apply the checks every other item source gets: descriptions and
/// targets where the kind needs them, targets as IDs or UUIDs, dates normalized, tags sanitized.
pub fn parse_edited_document(
    raw: &str,
    default_due_time: &str,
) -> anyhow::Result<EditedReviewDraft> {
    let parsed: EditableDocument = read_draft_text(raw)?;
    if parsed.items.is_empty() {
        bail!("items list cannot be empty");
    }

    let transcript = parsed
        .transcript
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let marks: SkipMarks = read_draft_text(raw)?;
    let skipped = (0..parsed.items.len())
        .map(|at| marks.items.get(at).is_some_and(|mark| mark.skip))
        .collect();

    let options = CommitOptions::for_draft(default_due_time, transcript.clone());
    let plan = plan_batch(&parsed.items, &options)?;
    Ok(EditedReviewDraft {
        transcript,
        items: plan.items,
        skipped,
    })
}

/// Read a draft as JSON when it starts with `{`, else as TOML. The error says where the text is
/// wrong (`line 11, column 8: ...`) in one line, without quoting the draft around it.
fn read_draft_text<T: serde::de::DeserializeOwned>(raw: &str) -> anyhow::Result<T> {
    if raw.trim_start().starts_with('{') {
        serde_json::from_str(raw).map_err(|error| {
            let message = error.to_string();
            let what = message.split(" at line ").next().unwrap_or(&message);
            anyhow!(
                "line {}, column {}: {what}",
                error.line(),
                error.column().max(1)
            )
        })
    } else {
        toml::from_str(raw).map_err(|error: toml::de::Error| {
            let what = error.message();
            let Some(span) = error.span() else {
                return anyhow!("{what}");
            };
            let before = raw.get(..span.start).unwrap_or_default();
            let line = before.matches('\n').count() + 1;
            let column = before
                .rsplit('\n')
                .next()
                .unwrap_or_default()
                .chars()
                .count()
                + 1;
            anyhow!("line {line}, column {column}: {what}")
        })
    }
}
