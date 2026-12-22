//! `--dry-run` (`text`, `record --file`, `retry`): instead of Review, the proposed items are
//! checked as a commit checks them, the tasks they change are looked up, and the result is
//! printed on stdout, as text or with `--json` as one document. Nothing is written.

use super::cards::ReviewCard;
use super::fallback::fallback_fix;
use super::plain::card_lines;
use super::summary::{ClipboardFate, Saving, TranscriptFate};
use super::{ReviewRequest, effective_review_commit_opts};
use crate::application::workspace::pin_review_targets;
use crate::domain::{StructuredItem, TwTask};
use crate::planning::{BatchPlan, plan_batch};
use crate::taskwarrior::preview_operation;
use crate::ui::renderer::InlineRenderer;
use crate::ui::{TerminalGuard, count_noun, sanitize_display_text, style};
use chrono::Local;
use serde_json::{Value, json};
use std::io::{self, Write};

/// Print what committing `items` would do. Fails like a `--yes` commit would when a target is not
/// an open task or a value does not fit.
pub(super) fn print_preview(
    renderer: &mut InlineRenderer,
    guard: &mut TerminalGuard,
    mut items: Vec<StructuredItem>,
    request: &ReviewRequest<'_>,
) -> anyhow::Result<()> {
    let ReviewRequest {
        cfg,
        commit_opts,
        open_tasks,
        recent_findings,
        transcript_preview,
        combined_warning,
        mode,
        ui,
        extras,
        ..
    } = *request;
    pin_review_targets(&mut items, open_tasks)?;
    let cards = ReviewCard::deal(items, &[], open_tasks, recent_findings);
    let opts = effective_review_commit_opts(
        commit_opts,
        cards.iter().map(|card| &card.item),
        false,
        open_tasks,
        false,
    );
    let all: Vec<StructuredItem> = cards.iter().map(|card| card.item.clone()).collect();
    let plan = plan_batch(&all, &opts)?;
    let saving = Saving {
        total: cards.len(),
        kept: cards.len(),
        transcript: TranscriptFate::of(&plan, commit_opts, transcript_preview, false),
        clipboard: ClipboardFate::of(&plan, extras.clipboard),
    };
    let warnings: Vec<String> = combined_warning
        .map(ToString::to_string)
        .into_iter()
        .chain(
            extras
                .fallback
                .and_then(|error| fallback_fix(error, &cfg.llm)),
        )
        .collect();

    renderer.clear()?;
    guard.without_raw_mode(|| -> anyhow::Result<()> {
        let mut out = io::stdout().lock();
        if mode.json {
            let doc = preview_json(&plan, open_tasks, saving.transcript, &warnings);
            writeln!(out, "{}", serde_json::to_string_pretty(&doc)?)?;
            return Ok(());
        }
        for warning in &warnings {
            eprintln!(
                "{} {}",
                style::amber(ui.color, "⚠"),
                sanitize_display_text(warning)
            );
        }
        let now = Local::now();
        writeln!(
            out,
            "Dry run, nothing was written. Proposed {}:",
            count_noun(cards.len(), "item", "items")
        )?;
        for (at, (card, operation)) in cards.iter().zip(plan.operations()).enumerate() {
            for line in card_lines(at, card, plan.options(), now) {
                writeln!(out, "{line}")?;
            }
            for command in preview_operation(operation) {
                writeln!(out, "     $ {}", sanitize_display_text(&command))?;
            }
        }
        writeln!(out, "{}", saving.would_line())?;
        Ok(())
    })
}

/// `{"dry_run": true, "project", "items", "transcript_attached", "warnings"}`: each item as it
/// would be saved for `retry`, with the open `task` it changes and the `commands` it runs.
fn preview_json(
    plan: &BatchPlan,
    open_tasks: &[TwTask],
    transcript: TranscriptFate,
    warnings: &[String],
) -> Value {
    let items: Vec<Value> = plan
        .items()
        .iter()
        .zip(plan.operations())
        .map(|(item, operation)| {
            let mut value = serde_json::to_value(item).unwrap_or_else(|_| json!({}));
            let task = item
                .target
                .as_deref()
                .filter(|_| !item.kind.creates_task())
                .and_then(|uuid| open_tasks.iter().find(|task| task.uuid == uuid))
                .map_or(Value::Null, |task| {
                    json!({"id": task.id, "uuid": task.uuid, "description": task.description})
                });
            value["task"] = task;
            value["commands"] = json!(preview_operation(operation));
            value
        })
        .collect();
    let mut doc = json!({
        "dry_run": true,
        "project": plan.options().default_project,
        "items": items,
        "transcript_attached": transcript == TranscriptFate::Attached,
    });
    if !warnings.is_empty() {
        doc["warnings"] = json!(warnings);
    }
    doc
}
