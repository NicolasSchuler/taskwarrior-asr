//! Review without the full-screen cards (`--plain` on a terminal): the items as lines of text,
//! then a `[Y/n]` question on stderr.

use super::super::workspace::resolve_review_targets;
use super::ReviewDecision;
use crate::capture_commit::CaptureReview;
use crate::domain::{CommitOptions, ItemKind, StructuredItem, TwTask};
use crate::taskwarrior::short_id;
use crate::ui::input::read_prompt_line;
use crate::ui::{count_noun, sanitize_display_text};
use std::io::{self, Write};

pub(super) fn confirm_plain_commit(
    items: &[StructuredItem],
    open_tasks: &[TwTask],
    transcript: Option<String>,
    commit_opts: &CommitOptions,
    warning: Option<&str>,
) -> anyhow::Result<ReviewDecision> {
    if let Some(w) = warning {
        eprintln!("warning: {}", sanitize_display_text(w));
    }
    let plan = crate::planning::plan_batch(items, commit_opts)?;
    let items = plan.items();
    let commit_opts = plan.options();
    let resolved_targets = resolve_review_targets(items, open_tasks);
    eprintln!("Proposed {}:", count_noun(items.len(), "item", "items"));
    for (idx, item) in items.iter().enumerate() {
        let proj = match item.project.as_deref() {
            Some("") => "global",
            Some(p) => p,
            None => commit_opts.default_project.as_deref().unwrap_or("global"),
        };
        let mut details = vec![format!("proj:{}", sanitize_display_text(proj))];
        let target_info = resolved_targets.get(idx).and_then(|t| t.as_ref());
        if target_info.is_none()
            && let Some(ref target) = item.target
        {
            details.push(format!("target:{}", sanitize_display_text(target)));
        }
        if let Some(ref due) = item.due {
            details.push(format!("due:{}", sanitize_display_text(due)));
        }
        if let Some(ref wait) = item.wait {
            details.push(format!("wait:{}", sanitize_display_text(wait)));
        }
        if let Some(prio) = item.priority {
            details.push(format!("P:{}", prio.as_str()));
        }
        if !item.tags.is_empty() {
            let safe_tags: Vec<String> = item
                .tags
                .iter()
                .map(|t| format!("+{}", sanitize_display_text(t)))
                .collect();
            details.push(safe_tags.join(" "));
        }
        let summary = if let Some(info) = target_info {
            let id_label = info
                .id
                .map(|n| format!("#{n} "))
                .or_else(|| {
                    item.target
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|t| format!("[{}] ", short_id(t)))
                })
                .unwrap_or_default();
            let existing = sanitize_display_text(info.description.trim());
            let proposed = sanitize_display_text(item.description.trim());
            let change = match item.kind {
                ItemKind::Complete | ItemKind::Annotate => {
                    (!proposed.is_empty()).then(|| format!(" (note: {proposed})"))
                }
                ItemKind::Update => (!proposed.is_empty() && proposed != existing)
                    .then(|| format!(" -> {proposed}")),
                ItemKind::Todo | ItemKind::Finding | ItemKind::Start | ItemKind::Stop => None,
            };
            format!("{id_label}{existing}{}", change.unwrap_or_default())
        } else {
            sanitize_display_text(&item.description)
        };
        eprintln!(
            "  {}. [{:?}] {} ({})",
            idx + 1,
            item.kind,
            summary,
            details.join(" · ")
        );
    }
    eprint!("Commit? [Y/n]: ");
    let _ = io::stderr().flush();
    let answer = read_prompt_line()?;
    if answer.is_empty() {
        return Ok(ReviewDecision::Cancel);
    }
    let trimmed = answer.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "y" || trimmed == "yes" {
        Ok(ReviewDecision::Commit {
            items: items.to_vec(),
            transcript,
            review: CaptureReview::Confirmed,
        })
    } else {
        Ok(ReviewDecision::Cancel)
    }
}
