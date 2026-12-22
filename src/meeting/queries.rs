//! Terminal and JSON interfaces for listing, showing and deleting meetings.
use serde_json::json;
use std::io::{self, Write};

use super::notes::delete_session;
use super::presentation::render_meetings_table;
use super::store::{MeetingScan, lock_selected, scan_meetings};
use super::{load_meeting_session_scoped, render_meeting_markdown};
use crate::application::workspace::emit_context_warning;
use crate::application::{CaptureOutput, CaptureRequest};
use crate::cli::{MeetingDeleteArgs, MeetingListArgs, MeetingShowArgs};
use crate::context::resolve_context;
use crate::ui::views::render_markdown_answer;
use crate::ui::{count_noun, sanitize_display_text, style};

pub(super) fn run_meeting_list(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &MeetingListArgs,
) -> anyhow::Result<()> {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        ..
    } = request;
    let CaptureOutput { mode, ui, .. } = output;
    let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, false);
    emit_context_warning(&ctx, mode, ui);

    let scope_project = ctx.query_scope(args.all)?.project();
    let MeetingScan {
        entries,
        newer,
        unreadable,
    } = scan_meetings(state_dir, scope_project, args.limit);
    // Not listed, but not hidden either: only the newer taskvoice can read them, and a damaged
    // session needs looking at.
    let newer: Vec<String> = newer.into_iter().map(|(id, _)| id).collect();
    for (ids, why) in [
        (&newer, "saved by a newer taskvoice"),
        (
            &unreadable,
            "could not be read (missing or damaged session.json) and",
        ),
    ] {
        if !ids.is_empty() {
            eprintln!(
                "{} {} {why} {} not listed: {}",
                style::amber(ui.color, "⚠"),
                count_noun(ids.len(), "meeting", "meetings"),
                if ids.len() == 1 { "is" } else { "are" },
                sanitize_display_text(&ids.join(", "))
            );
        }
    }

    if mode.json {
        writeln!(
            io::stdout().lock(),
            "{}",
            serde_json::to_string_pretty(&entries)?
        )?;
        return Ok(());
    }

    let scope_label = scope_project.unwrap_or("all projects");
    writeln!(
        io::stdout().lock(),
        "{}",
        render_meetings_table(
            &entries,
            scope_label,
            scope_project.is_none(),
            ui.stdout_color
        )
    )?;
    Ok(())
}

pub(super) fn run_meeting_show(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &MeetingShowArgs,
) -> anyhow::Result<()> {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        ..
    } = request;
    let CaptureOutput { mode, ui, .. } = output;
    let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, false);
    let scope_project = ctx.query_scope(args.all)?.project();
    let record = load_meeting_session_scoped(state_dir, &args.id, scope_project)?;
    if mode.json {
        writeln!(
            io::stdout().lock(),
            "{}",
            serde_json::to_string_pretty(&record)?
        )?;
        return Ok(());
    }
    let md = render_meeting_markdown(&record, args.transcript);
    if args.raw || !ui.stdout_color {
        write!(io::stdout().lock(), "{md}")?;
    } else {
        let scope = record.project.as_deref().unwrap_or("global");
        writeln!(
            io::stdout().lock(),
            "{}",
            render_markdown_answer(&md, scope, true)
        )?;
    }
    Ok(())
}

pub(super) fn run_meeting_delete(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &MeetingDeleteArgs,
) -> anyhow::Result<()> {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        ..
    } = request;
    let CaptureOutput { mode, ui, .. } = output;
    let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, false);
    let scope_project = ctx.query_scope(args.all)?.project();
    let (session, target) = lock_selected(state_dir, &args.id, scope_project)?;

    if !mode.yes {
        if !ui.can_prompt || mode.json {
            return Err(crate::application::ConfirmationRequired(format!(
                "refusing to delete meeting `{}` ({}) without confirmation in non-interactive mode (pass --yes)",
                target.id,
                sanitize_display_text(&target.title)
            ))
            .into());
        }
        write!(
            io::stderr().lock(),
            "Delete meeting `{}` ({})? [y/N]: ",
            target.id,
            sanitize_display_text(&target.title)
        )?;
        io::stderr().flush()?;
        let answer = crate::ui::input::read_prompt_line()?;
        let trimmed = answer.trim().to_ascii_lowercase();
        if trimmed != "y" && trimmed != "yes" {
            eprintln!("{}", style::dim(ui.color, "Cancelled."));
            return Ok(());
        }
    }

    if crate::shutdown::termination_requested() {
        return Ok(());
    }
    let md_deleted = delete_session(&session, &target, args.delete_markdown)?;
    if mode.json {
        writeln!(
            io::stdout().lock(),
            "{}",
            serde_json::to_string_pretty(&json!({
                "deleted_id": target.id,
                "title": target.title,
                "markdown_deleted": md_deleted,
            }))?
        )?;
    } else {
        writeln!(
            io::stdout().lock(),
            "{} Deleted meeting {} ({})",
            style::green(ui.stdout_color, "✓"),
            target.id,
            sanitize_display_text(&target.title)
        )?;
    }
    Ok(())
}
