//! Edit existing proposal formats and keep unsuccessful drafts private.

use super::workspace::pin_review_targets;
use crate::domain::{CommitOptions, ItemKind, StructuredItem, TwTask};
use crate::planning::plan_batch;
use crate::state::{Durability, FileAccess, ensure_private_dir, write_file_atomic_with};
use anyhow::bail;
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::path::Path;
use std::process::Command as ProcessCommand;
use std::time::Duration;
use uuid::Uuid;

/// The Review `[e]` draft written to `tmp/edit-<uuid>.toml` and read back after `$EDITOR`
/// exits. Written as TOML; read as JSON when the saved text starts with `{`, else as TOML.
#[derive(Debug, Serialize, Deserialize)]
struct EditableDocument {
    /// The raw transcript; when `behavior.annotate_transcript` is on, the edited text is what
    /// gets annotated, and clearing it skips the annotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transcript: Option<String>,
    items: Vec<StructuredItem>,
}

/// A parsed and validated editor draft (see [`parse_edited_document`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditedReviewDraft {
    pub transcript: Option<String>,
    pub items: Vec<StructuredItem>,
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
    items: &[StructuredItem],
    transcript: Option<&str>,
    annotate_transcript: bool,
) -> anyhow::Result<String> {
    let doc = EditableDocument {
        transcript: transcript
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
        items: items.to_vec(),
    };
    let transcript_note = if doc.transcript.is_some() {
        if annotate_transcript {
            "# `transcript` is attached as a Taskwarrior annotation (edit it, or clear/delete it to skip).\n"
        } else {
            "# `transcript` is shown for reference (set `behavior.annotate_transcript = true` to attach it).\n"
        }
    } else {
        ""
    };
    let kinds = ItemKind::ALL
        .map(|kind| format!("\"{}\"", kind.as_str()))
        .join(" | ");
    let header = format!(
        "# Edit proposed Taskwarrior items below (TOML or JSON accepted).\n\
         # kind = {kinds}\n\
         # priority = \"H\" | \"M\" | \"L\" | due = \"YYYY-MM-DD\" | wait = \"YYYY-MM-DD\" | project = \"\" (global)\n\
         {transcript_note}\n"
    );
    Ok(format!("{header}{}", toml::to_string_pretty(&doc)?))
}

/// Open proposed items (and optional raw transcript) in `$EDITOR` as cleanly formatted TOML
/// (accepting TOML or JSON on save). Uses a `0600` temp file inside `state_dir/tmp/` and
/// preserves the file on parse error so user edits are never lost.
pub(super) fn edit_items_in_editor(
    state_dir: &Path,
    items: &[StructuredItem],
    transcript: Option<&str>,
    annotate_transcript: bool,
    default_due_time: &str,
    open_tasks: &[TwTask],
) -> anyhow::Result<EditedReviewDraft> {
    let body = format_editable_draft(items, transcript, annotate_transcript)?;

    let tmp_dir = state_dir.join("tmp");
    ensure_private_dir(&tmp_dir)?;
    remove_stale_editor_drafts(&tmp_dir, KEPT_EDITOR_DRAFT_MAX_AGE);
    let tmp_path = tmp_dir.join(format!("edit-{}.toml", Uuid::new_v4()));
    // Generated again by the next edit; the editor saves the user's changes itself.
    write_file_atomic_with(
        &tmp_path,
        body.as_bytes(),
        FileAccess::Private,
        Durability::Crash,
    )?;

    let editor = ["VISUAL", "EDITOR"]
        .into_iter()
        .find_map(|name| env::var(name).ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| "vi".to_string());
    let parts = split_editor_command(&editor);
    let bin = parts.first().map(String::as_str).unwrap_or("vi");
    let mut cmd = ProcessCommand::new(bin);
    for arg in parts.iter().skip(1) {
        cmd.arg(arg);
    }
    let status = match cmd.arg(&tmp_path).status() {
        Ok(s) => s,
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(anyhow::Error::from(e).context(format!("failed to launch editor `{bin}`")));
        }
    };

    if !status.success() {
        let _ = fs::remove_file(&tmp_path);
        bail!("editor exited with non-zero status");
    }
    let edited = read_edited_draft(&tmp_path)?;

    match parse_edited_document(&edited, default_due_time).and_then(|mut draft| {
        pin_review_targets(&mut draft.items, open_tasks)?;
        Ok(draft)
    }) {
        Ok(parsed) => {
            let _ = fs::remove_file(&tmp_path);
            Ok(parsed)
        }
        Err(err) => {
            // The draft is kept so a syntax error does not lose the user's edits.
            Err(err.context(format!("edited draft kept at {}", tmp_path.display())))
        }
    }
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
    let trimmed = raw.trim();
    let parsed: EditableDocument = if trimmed.starts_with('{') {
        serde_json::from_str(trimmed)?
    } else {
        toml::from_str(trimmed)?
    };
    if parsed.items.is_empty() {
        bail!("items list cannot be empty");
    }

    let transcript = parsed
        .transcript
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let options = CommitOptions::for_draft(default_due_time, transcript.clone());
    let plan = plan_batch(&parsed.items, &options)?;
    Ok(EditedReviewDraft {
        transcript,
        items: plan.items,
    })
}
