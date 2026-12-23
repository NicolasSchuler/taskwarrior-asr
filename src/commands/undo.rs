//! Preview and report the same per-item reversal outcomes the history service checks.

use std::io::{self, Write};

use chrono::{DateTime, Local, Utc};
use serde_json::json;

use crate::application::{CaptureOutput, CaptureRequest, OutputMode};
use crate::cli::UndoArgs;
use crate::context::resolve_context;
use crate::domain::CommittedKind;
use crate::history::{CommittedItem, UndoBatchReport, UndoOutcome, UndoRequest};
use crate::shutdown::termination_requested;
use crate::taskwarrior::{TaskwarriorClient, TaskwarriorError, project_matches_scope};
use crate::ui::views::{RenderEnv, wrap_prose};
use crate::ui::{UiContext, sanitize_display_text, style, warning_row};

pub fn run_undo_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &UndoArgs,
) -> anyhow::Result<()> {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        ..
    } = request;
    let CaptureOutput { mode, ui, .. } = output;
    let tw = TaskwarriorClient::default();
    if !args.dry_run && termination_requested() {
        return Ok(());
    }
    let request = UndoRequest {
        preview: args.dry_run,
        skip_conflicts: args.skip_conflicts,
    };
    // A partial undo still reports what it reverted before its error ends the command.
    let (report, incomplete) = match tw.undo_newest_batch(state_dir, request) {
        Ok(Some(report)) => (report, None),
        Ok(None) => {
            let message = match (mode.json, args.dry_run) {
                (false, _) => "Nothing to undo (history is empty).",
                (true, true) => r#"{"dry_run": true, "batch": null}"#,
                (true, false) => r#"{"undone": null}"#,
            };
            writeln!(io::stdout().lock(), "{message}")?;
            return Ok(());
        }
        Err(err @ TaskwarriorError::UndoIncomplete { .. }) => {
            let TaskwarriorError::UndoIncomplete { report, .. } = &err else {
                unreachable!()
            };
            (report.as_ref().clone(), Some(err))
        }
        Err(err) => return Err(err.into()),
    };
    emit_warnings(&report, mode, ui);
    let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, false);
    let view = ReportView {
        preview: args.dry_run,
        incomplete: incomplete.is_some(),
        verbose: args.verbose,
        here: ctx.project.as_deref(),
        now: Utc::now(),
    };
    let delivery = write_undo_report(&report, view, mode, ui);
    // After the report, so the Markdown mirror never delays it.
    if !args.dry_run {
        super::sync_markdown_and_report(&ctx, &tw, mode, ui);
    }
    delivery?;
    if let Some(err) = incomplete {
        return Err(err.into());
    }
    if !args.dry_run {
        crate::shutdown::mark_work_completed();
    }
    Ok(())
}

/// Print the undo report (or preview) on stdout.
fn write_undo_report(
    report: &UndoBatchReport,
    view: ReportView<'_>,
    mode: OutputMode,
    ui: UiContext,
) -> anyhow::Result<()> {
    let map_write_err = |error: io::Error| {
        if view.preview {
            anyhow::Error::from(error)
        } else {
            anyhow::anyhow!(
                "Taskwarrior undo applied. Receipt could not be written ({error}). Do not repeat `taskvoice undo`."
            )
        }
    };
    let mut out = io::stdout().lock();
    if mode.json {
        let value = if view.preview {
            let mut preview = report.batch.receipt_json()?;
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
            let mut value = report.receipt_json()?;
            value["complete"] = json!(!view.incomplete);
            value
        };
        writeln!(out, "{}", crate::text::to_json_pretty(&value)?).map_err(map_write_err)?;
    } else {
        let text = render_report(report, view, RenderEnv::stdout(ui));
        out.write_all(text.as_bytes()).map_err(map_write_err)?;
    }
    Ok(())
}

/// How [`render_report`] presents a report.
#[derive(Clone, Copy)]
struct ReportView<'a> {
    /// A preview (`--dry-run`) rather than a real undo.
    preview: bool,
    /// The real undo stopped before reverting everything.
    incomplete: bool,
    /// Also show the batch ID (`--verbose`).
    verbose: bool,
    /// The project the command runs in: undo acts on the newest change of any project, so the
    /// header names the others.
    here: Option<&'a str>,
    now: DateTime<Utc>,
}

/// The human report: a header naming where the batch came from, which other project it was in and
/// when, then one line per change with a verb saying what undo does (or did) to it, and a note when it was not reverted.
fn render_report(report: &UndoBatchReport, view: ReportView<'_>, env: RenderEnv) -> String {
    let ReportView {
        preview,
        incomplete,
        verbose,
        here,
        now,
    } = view;
    let batch = &report.batch;
    let total = batch.items.len();
    let count = |wanted: fn(&UndoOutcome) -> bool| {
        report
            .reversals
            .iter()
            .filter(|outcome| wanted(outcome))
            .count()
    };
    let reverted = if preview {
        count(UndoOutcome::can_revert)
    } else {
        count(|outcome| matches!(outcome, UndoOutcome::Reverted))
    };
    let dropped = count(|outcome| matches!(outcome, UndoOutcome::Dropped { .. }));
    let changes = |n: usize| format!("{n} {}", if n == 1 { "change" } else { "changes" });
    let amount = if reverted == total {
        changes(total)
    } else if reverted == 0 && dropped > 0 {
        "nothing".to_owned()
    } else {
        format!("{reverted} of {}", changes(total))
    };
    let origin = format!(
        "{}{}",
        describe_source(batch.source.as_deref()),
        other_projects(&batch.items, here)
    );
    let when = time_ago(batch.timestamp, now);
    let mut text = match (preview, incomplete) {
        (true, _) => format!("Preview: undo would revert {amount}{origin} ({when})"),
        // No tick: the lines below say why nothing was done.
        (false, false) if reverted == 0 && dropped == 0 => {
            format!("Nothing to revert{origin} ({when})")
        }
        (false, false) => format!(
            "{} Reverted {amount}{origin} ({when})",
            style::green(env.color, "✓")
        ),
        (false, true) => format!("Reverted {amount}{origin} ({when})"),
    };
    if dropped > 0 {
        let verb = if preview { "drop" } else { "dropped" };
        text.push_str(&format!(
            " and {verb} {} from undo history",
            changes(dropped)
        ));
    }
    text = wrap_prose(&format!("{text}:"), env.width, 0);
    text.push('\n');
    let mut row = |lead: &str, words: &str| {
        text.push_str(&env.hanging(lead, &sanitize_display_text(words)));
        text.push('\n');
    };
    for (item, outcome) in batch.items.iter().zip(&report.reversals) {
        let done = matches!(outcome, UndoOutcome::Reverted);
        row(
            "  - ",
            &format!("{}: {}", action(item, done), item.description),
        );
        let note = match outcome {
            UndoOutcome::Ready | UndoOutcome::Reverted => None,
            UndoOutcome::AlreadyReverted if item.changed_nothing() => {
                Some("nothing to revert".to_owned())
            }
            UndoOutcome::AlreadyReverted => Some("already reverted in Taskwarrior".to_owned()),
            UndoOutcome::Skipped { reason } => Some(format!("skipped: {reason}")),
            UndoOutcome::Conflict { reason } if preview => Some(format!("cannot revert: {reason}")),
            UndoOutcome::Conflict { reason } => Some(format!("not reverted: {reason}")),
            UndoOutcome::Dropped { reason } if preview => {
                Some(format!("would be dropped from undo history: {reason}"))
            }
            UndoOutcome::Dropped { reason } => Some(format!("dropped from undo history: {reason}")),
        };
        if let Some(note) = note {
            row("    ", &note);
        }
    }
    if verbose {
        row("  ", &format!("batch {}", batch.batch_id));
    }
    text
}

/// " in paper" for changes to tasks of other projects than `here`, or nothing.
fn other_projects(items: &[CommittedItem], here: Option<&str>) -> String {
    let mut others: Vec<&str> = Vec::new();
    for item in items {
        // Before the change for an existing task: that is where undo puts it back.
        let project = match &item.prior_state {
            Some(prior) => prior.project.as_deref(),
            None => item.project.as_deref(),
        };
        if let Some(project) = project
            && !here.is_some_and(|here| project_matches_scope(Some(project), here))
            && !others.contains(&project)
        {
            others.push(project);
        }
    }
    if others.is_empty() {
        return String::new();
    }
    format!(" in {}", sanitize_display_text(&others.join(", ")))
}

/// What undo does to one change ("delete task", "stop #5"), or did when `done`. The number is the
/// one the task has now; a task that is closed has none, so a preview names only its title.
fn action(item: &CommittedItem, done: bool) -> String {
    let task = item
        .id
        .map_or_else(|| "task".to_owned(), |id| format!("#{id}"));
    let (verb, past, object) = match item.kind {
        CommittedKind::Todo => ("delete", "deleted", "task".to_owned()),
        CommittedKind::Finding => ("remove", "removed", "finding".to_owned()),
        CommittedKind::Complete => ("reopen", "reopened", task),
        CommittedKind::Delete => ("restore", "restored", task),
        CommittedKind::Start => ("stop", "stopped", task),
        CommittedKind::Stop => ("resume", "resumed", task),
        CommittedKind::Annotate => ("remove", "removed", format!("note from {task}")),
        CommittedKind::Snooze => ("bring back", "brought back", task),
        CommittedKind::Update => ("revert", "reverted", format!("edit to {task}")),
    };
    format!("{} {object}", if done { past } else { verb })
}

/// " from your typed capture" for a batch's recorded source, or nothing when unlabelled.
fn describe_source(source: Option<&str>) -> String {
    let Some(source) = source.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    let phrase = match source {
        "text" => "your typed capture".to_owned(),
        "voice" => "your voice capture".to_owned(),
        "toggle" => "your hotkey capture".to_owned(),
        "retry" => "a retried capture".to_owned(),
        "inbox" => "an inbox capture".to_owned(),
        "meeting" => "a meeting".to_owned(),
        "add" | "note" | "done" => format!("`taskvoice {source}`"),
        "mcp" => "a coding agent".to_owned(),
        _ => match source.split_once(' ') {
            Some(("mcp", tool)) => format!("a coding agent ({})", sanitize_display_text(tool)),
            Some(("today", action)) => format!("Today ({})", view_action_word(action)),
            Some(("triage", action)) => format!("Triage ({})", view_action_word(action)),
            _ => format!("`{}`", sanitize_display_text(source)),
        },
    };
    format!(" from {phrase}")
}

/// How a view action's recorded label reads for people (`snooze` → `wait`).
fn view_action_word(action: &str) -> String {
    match action {
        "snooze" => "wait".to_owned(),
        other => sanitize_display_text(other),
    }
}

/// "just now", "5 min ago", "3 h ago", "yesterday", "4 days ago" or "on 2026-12-01".
pub(super) fn time_ago(then: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let seconds = (now - then).num_seconds().max(0);
    match seconds {
        0..60 => "just now".to_owned(),
        60..3_600 => format!("{} min ago", seconds / 60),
        3_600..86_400 => format!("{} h ago", seconds / 3_600),
        86_400..172_800 => "yesterday".to_owned(),
        172_800..604_800 => format!("{} days ago", seconds / 86_400),
        _ => format!("on {}", then.with_timezone(&Local).format("%Y-%m-%d")),
    }
}

/// Print undo-history damage and reversals Taskwarrior reported an error for on stderr in human
/// mode. In `--json` mode stderr stays quiet and the `history_warnings` and `warnings` fields
/// carry the same text.
fn emit_warnings(report: &UndoBatchReport, mode: OutputMode, ui: UiContext) {
    if mode.json {
        return;
    }
    let mut err = io::stderr().lock();
    for warn in &report.history_warnings {
        let warning = format!("undo history: {warn}");
        let _ = writeln!(err, "{}", warning_row(&warning, ui.color));
    }
    for warn in &report.warnings {
        let _ = writeln!(err, "{}", warning_row(warn, ui.color));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn times_and_sources_read_as_words() {
        let now = Utc.with_ymd_and_hms(2026, 12, 22, 12, 0, 0).unwrap();
        let ago = |seconds| time_ago(now - chrono::Duration::seconds(seconds), now);
        assert_eq!(ago(-5), "just now");
        assert_eq!(ago(59), "just now");
        assert_eq!(ago(120), "2 min ago");
        assert_eq!(ago(3 * 3_600), "3 h ago");
        assert_eq!(ago(30 * 3_600), "yesterday");
        assert_eq!(ago(4 * 86_400), "4 days ago");
        assert!(ago(30 * 86_400).starts_with("on 2026-11-"));
        assert_eq!(describe_source(Some("text")), " from your typed capture");
        assert_eq!(describe_source(Some("inbox")), " from an inbox capture");
        assert_eq!(describe_source(Some("add")), " from `taskvoice add`");
        assert_eq!(describe_source(Some("today snooze")), " from Today (wait)");
        assert_eq!(
            describe_source(Some("mcp update_todo")),
            " from a coding agent (update_todo)"
        );
        assert_eq!(describe_source(Some("odd\u{1b}[31m")), " from `odd`");
        assert_eq!(describe_source(None), "");
    }
}
