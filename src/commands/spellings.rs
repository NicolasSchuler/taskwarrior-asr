//! `taskvoice spellings`: list, add and remove the spellings kept in [`crate::spellings`].

use std::io::{self, Write};

use serde_json::json;

use crate::application::workspace::emit_context_warning;
use crate::application::{CaptureOutput, CaptureRequest};
use crate::cli::{SpellingsArgs, SpellingsCommand};
use crate::context::resolve_context;
use crate::spellings::{self, Spelling};
use crate::ui::views::display_width;
use crate::ui::{sanitize_display_text, style};

pub fn run_spellings_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &SpellingsArgs,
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
    let enabled = cfg.behavior.remember_spellings;
    let here = ctx.project.as_deref();
    let color = ui.stdout_color;
    let mut out = io::stdout().lock();

    match &args.action {
        None | Some(SpellingsCommand::List) => {
            let all = spellings::list(state_dir)?;
            if mode.json {
                let entries: Vec<_> = all
                    .iter()
                    .map(|entry| {
                        let mut value = serde_json::to_value(entry)?;
                        value["applies_here"] = json!(entry.applies_to(here));
                        Ok(value)
                    })
                    .collect::<Result<_, serde_json::Error>>()?;
                writeln!(
                    out,
                    "{}",
                    crate::text::to_json(
                        &json!({"enabled": enabled, "project": here, "spellings": entries})
                    )?
                )?;
            } else {
                for line in render_list(&all, here, enabled, color) {
                    writeln!(out, "{line}")?;
                }
            }
        }
        Some(SpellingsCommand::Add {
            spelling,
            heard,
            global,
        }) => {
            let project = if *global { None } else { here };
            let stored = spellings::remember(state_dir, spelling, heard.as_deref(), project)?;
            if mode.json {
                writeln!(
                    out,
                    "{}",
                    crate::text::to_json(&json!({"remembered": stored, "enabled": enabled}))?
                )?;
            } else {
                writeln!(
                    out,
                    "{} Remembered {} for {}",
                    style::green(color, "✓"),
                    style::bold(color, &sanitize_display_text(&stored.spelling)),
                    scope(stored.project.as_deref())
                )?;
                if !enabled {
                    writeln!(
                        out,
                        "behavior.remember_spellings is off, so captures do not use it until you turn it on"
                    )?;
                }
            }
        }
        Some(SpellingsCommand::Remove { spelling, global }) => {
            let project = if *global { None } else { here };
            let removed = spellings::forget(state_dir, spelling, project)?;
            if mode.json {
                writeln!(
                    out,
                    "{}",
                    crate::text::to_json(
                        &json!({"spelling": spelling, "project": project, "removed": removed})
                    )?
                )?;
            } else if removed > 0 {
                writeln!(
                    out,
                    "{} Forgot {} for {}",
                    style::green(color, "✓"),
                    style::bold(color, &sanitize_display_text(spelling)),
                    scope(project)
                )?;
            } else {
                let elsewhere: Vec<String> = spellings::list(state_dir)?
                    .iter()
                    .filter(|entry| entry.spelling.to_lowercase() == spelling.to_lowercase())
                    .map(|entry| scope(entry.project.as_deref()))
                    .collect();
                writeln!(
                    out,
                    "No spelling {} is remembered for {}; nothing changed",
                    sanitize_display_text(spelling),
                    scope(project)
                )?;
                if !elsewhere.is_empty() {
                    writeln!(
                        out,
                        "It is remembered for {}: pass `-p PROJECT` or `--global` to remove that one",
                        elsewhere.join(", ")
                    )?;
                }
            }
        }
    }
    Ok(())
}

/// `project PROJECT` or `every project`, for messages.
fn scope(project: Option<&str>) -> String {
    project.map_or_else(
        || "every project".to_string(),
        |project| format!("project {}", sanitize_display_text(project)),
    )
}

/// The list as text: one line per spelling with where it applies, what it was heard as and when
/// it was added, newest last.
fn render_list(all: &[Spelling], here: Option<&str>, enabled: bool, color: bool) -> Vec<String> {
    if all.is_empty() {
        return vec![
            "No spellings remembered. `taskvoice spellings add WORD` remembers one for this project."
                .to_string(),
        ];
    }
    let rows: Vec<[String; 4]> = all
        .iter()
        .map(|entry| {
            [
                sanitize_display_text(&entry.spelling),
                entry
                    .project
                    .as_deref()
                    .map_or_else(|| "every project".to_string(), sanitize_display_text),
                entry
                    .heard
                    .as_deref()
                    .map(|heard| format!("heard as “{}”", sanitize_display_text(heard)))
                    .unwrap_or_default(),
                entry.added_at.format("%Y-%m-%d").to_string(),
            ]
        })
        .collect();
    let width = |column: usize| {
        rows.iter()
            .map(|row| display_width(&row[column]))
            .max()
            .unwrap_or(0)
    };
    let (spelling_width, scope_width, heard_width) = (width(0), width(1), width(2));
    let pad = |text: &str, width: usize| {
        format!(
            "{text}{}",
            " ".repeat(width.saturating_sub(display_width(text)))
        )
    };
    let mut lines = vec![style::bold(color, "Remembered spellings")];
    for (entry, row) in all.iter().zip(&rows) {
        let marker = if enabled && entry.applies_to(here) {
            style::green(color, "✓")
        } else {
            " ".to_string()
        };
        let line = format!(
            "{marker} {}  {}  {}  {}",
            pad(&row[0], spelling_width),
            pad(&row[1], scope_width),
            pad(&row[2], heard_width),
            style::dim(color, &row[3])
        );
        lines.push(line.trim_end().to_string());
    }
    lines.push(String::new());
    lines.push(if enabled {
        "✓ marks the spellings captures here send with the vocabulary.".to_string()
    } else {
        "behavior.remember_spellings is off: captures send none of these.".to_string()
    });
    lines
}
