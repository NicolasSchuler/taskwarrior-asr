//! Terminal and JSON interfaces for listing, showing, sharing and deleting meetings.
use anyhow::{Context, bail};
use serde_json::json;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use super::MeetingRecord;
use super::notes::{NoteView, absolutize_path, delete_session, is_own_note, render_share_copy};
use super::presentation::render_meetings_table;
use super::store::{MeetingScan, lock_selected, scan_meetings};
use super::{load_meeting_session_scoped, render_meeting_markdown};
use crate::application::workspace::emit_context_warning;
use crate::application::{CaptureOutput, CaptureRequest};
use crate::cli::{MeetingDeleteArgs, MeetingListArgs, MeetingShareArgs, MeetingShowArgs};
use crate::config::{display_path, home_dir};
use crate::context::resolve_context;
use crate::state::{Links, open_regular, write_file_atomic_preserving_mode};
use crate::ui::views::{RenderEnv, printed_document};
use crate::ui::{count_noun, sanitize_display_text, style, warning_row};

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
            let warning = format!(
                "{} {why} {} not listed: {}",
                count_noun(ids.len(), "meeting", "meetings"),
                if ids.len() == 1 { "is" } else { "are" },
                ids.join(", ")
            );
            eprintln!("{}", warning_row(&warning, ui.color));
        }
    }

    if mode.json {
        writeln!(
            io::stdout().lock(),
            "{}",
            crate::text::to_json_pretty(&entries)?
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
            RenderEnv::stdout(ui)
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
            crate::text::to_json_pretty(&record)?
        )?;
        return Ok(());
    }
    let md = render_meeting_markdown(&record, args.transcript);
    let document = if args.raw {
        md
    } else {
        printed_document(&md, ui)
    };
    write!(io::stdout().lock(), "{document}")?;
    Ok(())
}

pub(super) fn run_meeting_share(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &MeetingShareArgs,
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
    let view = NoteView {
        transcript: args.transcript,
        bookmarks: args.bookmarks,
        own: false,
    };
    // The longer, resolved form first, so a path given that way is not cut short.
    let homes: Vec<PathBuf> = home_dir()
        .ok()
        .map(|home| {
            let resolved = home.canonicalize().ok().filter(|r| *r != home);
            resolved.into_iter().chain([home]).collect()
        })
        .unwrap_or_default();
    let copy = render_share_copy(&record, view, &homes);
    let id = &record.id;

    let Some(output_path) = args.output.as_deref() else {
        if mode.json {
            let doc = json!({ "id": id, "markdown": copy, "path": null });
            writeln!(
                io::stdout().lock(),
                "{}",
                crate::text::to_json_pretty(&doc)?
            )?;
        } else {
            write!(io::stdout().lock(), "{copy}")?;
        }
        return Ok(());
    };
    let target = absolutize_path(output_path, cwd);
    check_share_target(&record, &target)?;
    if !mode.yes {
        if !ui.can_prompt || mode.json {
            return Err(crate::application::ConfirmationRequired(format!(
                "refusing to write the shareable copy of meeting `{id}` without confirmation in non-interactive mode (pass --yes, or leave out -o to print it)"
            ))
            .into());
        }
        let rule = style::dim(ui.color, &"─".repeat(40));
        let mut err = io::stderr().lock();
        writeln!(
            err,
            "Shareable copy of meeting `{id}`, exactly as it will be written:\n{rule}"
        )?;
        write!(err, "{copy}")?;
        if !copy.ends_with('\n') {
            writeln!(err)?;
        }
        write!(
            err,
            "{rule}\nWrite it to {}? [y/N]: ",
            display_path(&target)
        )?;
        err.flush()?;
        drop(err);
        let answer = crate::ui::input::read_prompt_line()?;
        let answer = answer.trim().to_ascii_lowercase();
        if answer != "y" && answer != "yes" {
            eprintln!("{}", style::muted(ui.color, "Nothing was written."));
            return Ok(());
        }
    }
    if crate::shutdown::termination_requested() {
        return Ok(());
    }
    write_file_atomic_preserving_mode(&target, copy.as_bytes(), false)
        .with_context(|| format!("could not write the shareable copy of meeting `{id}`"))?;
    if mode.json {
        let doc = json!({ "id": id, "markdown": copy, "path": target });
        writeln!(
            io::stdout().lock(),
            "{}",
            crate::text::to_json_pretty(&doc)?
        )?;
    } else {
        let env = RenderEnv::stdout(ui);
        let mark = format!("{} ", style::green(env.color, "✓"));
        let wrote = format!(
            "Wrote the shareable copy of meeting {id} to {}",
            display_path(&target)
        );
        writeln!(io::stdout().lock(), "{}", env.hanging(&mark, &wrote))?;
    }
    Ok(())
}

/// Refuse a target that is not a plain file to replace: a directory, a symbolic link, the
/// meeting's own note, or any file that starts like a meeting's own note.
fn check_share_target(record: &MeetingRecord, target: &Path) -> anyhow::Result<()> {
    let meta = match fs::symlink_metadata(target) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).context("could not check the file for the shareable copy"),
    };
    if meta.is_symlink() {
        bail!("refusing to write the shareable copy through a symbolic link; choose another file");
    }
    if !meta.is_file() {
        bail!("the path for the shareable copy is not a file; choose a file name");
    }
    let canonical = target.canonicalize()?;
    let own_note = record
        .markdown_path
        .as_deref()
        .and_then(|p| p.canonicalize().ok())
        .is_some_and(|p| p == canonical);
    let mut head = String::new();
    if let Ok((file, _)) = open_regular(target, Links::Refuse) {
        let _ = file.take(64 * 1024).read_to_string(&mut head);
    }
    if own_note || is_own_note(&head) {
        bail!(
            "refusing to replace a meeting's own note with a shareable copy; choose another file"
        );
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
            // Errors name the meeting by its ID only; the title stays on the terminal.
            return Err(crate::application::ConfirmationRequired(format!(
                "refusing to delete meeting `{}` without confirmation in non-interactive mode (pass --yes)",
                target.id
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
            eprintln!("{}", style::muted(ui.color, "Nothing was deleted."));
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
            crate::text::to_json_pretty(&json!({
                "deleted_id": target.id,
                "title": target.title,
                "markdown_deleted": md_deleted,
            }))?
        )?;
    } else {
        let env = RenderEnv::stdout(ui);
        let mark = format!("{} ", style::green(env.color, "✓"));
        let deleted = format!(
            "Deleted meeting {} ({})",
            target.id,
            sanitize_display_text(&target.title)
        );
        writeln!(io::stdout().lock(), "{}", env.hanging(&mark, &deleted))?;
    }
    Ok(())
}
