//! Preview and report the same per-item reversal outcomes the history service checks.

use std::io::{self, Write};
use std::path::Path;

use serde_json::json;

use super::sync_markdown_warn;
use crate::cli::{Cli, UndoArgs};
use crate::config::Config;
use crate::context::resolve_context;
use crate::taskwarrior::{TaskwarriorClient, UndoBatchReport, UndoOutcome, short_id};
use crate::termination_requested;
use crate::ui::{UiContext, sanitize_display_text, style};

pub fn run_undo_flow(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &UndoArgs,
    cli: &Cli,
    ui: UiContext,
) -> anyhow::Result<()> {
    let tw = TaskwarriorClient::default();
    let report = if args.dry_run {
        tw.preview_undo(state_dir)?
    } else {
        if termination_requested() {
            return Ok(());
        }
        tw.undo_last_batch(state_dir)?
    };
    let Some(report) = report else {
        let message = match (cli.json, args.dry_run) {
            (false, _) => "Nothing to undo (history is empty).",
            (true, true) => r#"{"dry_run": true, "batch": null}"#,
            (true, false) => r#"{"undone": null}"#,
        };
        writeln!(io::stdout().lock(), "{message}")?;
        return Ok(());
    };
    emit_warnings(&report, cli, ui);
    if !args.dry_run {
        let ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, false);
        sync_markdown_warn(&ctx, &tw, cli, ui);
    }

    let batch = &report.batch;
    let map_write_err = |error: io::Error| {
        if args.dry_run {
            anyhow::Error::from(error)
        } else {
            anyhow::anyhow!(
                "Taskwarrior undo applied. Receipt could not be written ({error}). Do not repeat `taskvoice undo`."
            )
        }
    };
    let mut out = io::stdout().lock();
    if cli.json {
        let value = if args.dry_run {
            let mut preview = batch.receipt_json()?;
            preview["undo_available"] = json!(report.reversals.iter().any(UndoOutcome::can_revert));
            let mut value = json!({
                "dry_run": true,
                "batch": preview,
                "reversals": report.reversals
            });
            if !report.history_warnings.is_empty() {
                value["history_warnings"] = json!(report.history_warnings);
            }
            value
        } else {
            report.receipt_json()?
        };
        writeln!(out, "{}", serde_json::to_string_pretty(&value)?).map_err(map_write_err)?;
        if !args.dry_run {
            crate::mark_work_completed();
        }
        return Ok(());
    }

    let src = batch
        .source
        .as_deref()
        .map(|s| format!(" via {}", sanitize_display_text(s)))
        .unwrap_or_default();
    let count = report
        .reversals
        .iter()
        .filter(|outcome| {
            if args.dry_run {
                outcome.can_revert()
            } else {
                matches!(outcome, UndoOutcome::Reverted)
            }
        })
        .count();
    let (marker, verb) = if args.dry_run {
        (style::amber(ui.stdout_color, "⚠ dry-run:"), "Would revert")
    } else if count == batch.items.len() {
        (style::green(ui.stdout_color, "✓"), "Reverted")
    } else {
        (style::amber(ui.stdout_color, "⚠"), "Reverted")
    };
    let count = if count == batch.items.len() {
        count.to_string()
    } else {
        format!("{count} of {}", batch.items.len())
    };
    let write_human = (|| -> io::Result<()> {
        writeln!(
            out,
            "{marker} {verb} {count} item(s) from batch {}{src}:",
            sanitize_display_text(short_id(&batch.batch_id))
        )?;
        for (item, outcome) in batch.items.iter().zip(&report.reversals) {
            writeln!(out, "  - {}", sanitize_display_text(&item.description))?;
            match outcome {
                UndoOutcome::AlreadyReverted => writeln!(out, "    Already reverted.")?,
                UndoOutcome::Skipped { reason } | UndoOutcome::Conflict { reason } => writeln!(
                    out,
                    "    {} {}",
                    style::amber(ui.stdout_color, "⚠"),
                    sanitize_display_text(reason.as_str())
                )?,
                _ => {}
            }
        }
        Ok(())
    })();
    write_human.map_err(map_write_err)?;
    if !args.dry_run {
        crate::mark_work_completed();
    }
    Ok(())
}

/// Print undo-history damage and reversals Taskwarrior reported an error for on stderr in human
/// mode. In `--json` mode stderr stays quiet and the `history_warnings` and `warnings` fields
/// carry the same text.
fn emit_warnings(report: &UndoBatchReport, cli: &Cli, ui: UiContext) {
    if cli.json {
        return;
    }
    let mut err = io::stderr().lock();
    for warn in &report.history_warnings {
        let _ = writeln!(
            err,
            "{} {}",
            style::amber(ui.color, "⚠ undo history:"),
            sanitize_display_text(warn)
        );
    }
    for warn in &report.warnings {
        let _ = writeln!(
            err,
            "{} {}",
            style::amber(ui.color, "⚠"),
            sanitize_display_text(warn)
        );
    }
}
