//! Direct CLI mutations, including interactive disambiguation for `done`.

use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;

use anyhow::bail;
use chrono::Local;
use serde_json::json;

use crate::application::workspace::emit_context_warning;
use crate::application::{CaptureOutput, CaptureRequest, OutputMode};
use crate::cli::{DoneArgs, QuickAddArgs, QuickNoteArgs, resolve_cli_date};
use crate::config::Config;
use crate::context::code_ref::code_ref_annotations;
use crate::context::{ResolvedContext, resolve_context};
use crate::domain::{
    CommitOptions, DEFAULT_WAIT_TIME, ItemKind, Priority, StructuredItem, TwTask, sanitize_tag,
    validate_task_identifier,
};
use crate::history::UndoBatch;
use crate::notify::{send_notification, summarize_committed_items};
use crate::shutdown::termination_requested;
use crate::taskwarrior::{TaskwarriorClient, format_due_pill};
use crate::text::search::{MatchStrength, SearchQuery, TaskMatch, rank_task_matches};
use crate::ui::views::{RenderEnv, highlight_matches, render_permanent_receipt};
use crate::ui::{UiContext, sanitize_display_text, style};

fn read_text_or_stdin(args_text: &[String], usage_hint: &str) -> anyhow::Result<String> {
    if !args_text.is_empty() {
        return Ok(args_text.join(" "));
    }
    if !io::stdin().is_terminal() {
        let mut buf = String::new();
        io::stdin().read_to_string(&mut buf)?;
        let trimmed = buf.trim().to_string();
        if !trimmed.is_empty() {
            return Ok(trimmed);
        }
    }
    bail!("{usage_hint}");
}

fn finish_change(
    batch: &UndoBatch,
    ctx: &ResolvedContext,
    tw: &TaskwarriorClient,
    mode: OutputMode,
    ui: UiContext,
    notify_enabled: bool,
    sync_mirror: bool,
) -> anyhow::Result<()> {
    let receipt = if mode.json {
        crate::text::to_json_pretty(&batch.receipt_json()?)?
    } else {
        render_permanent_receipt(&batch.items, &ctx.finding_tag, false, RenderEnv::stdout(ui))
    };
    let delivery = writeln!(io::stdout().lock(), "{receipt}");
    // The Markdown mirror is refreshed after the receipt, so it never delays it, and also when
    // the caller has closed the output pipe: the change is saved either way.
    if sync_mirror {
        super::sync_markdown_and_report(ctx, tw, mode, ui);
    }
    // Task numbers and counts only (`behavior.notify_task_text` covers captures).
    let (title, body) = summarize_committed_items(&batch.items, batch.project.as_deref(), false);
    send_notification(notify_enabled, &title, &body);
    delivery.map_err(|error| anyhow::anyhow!("Taskwarrior change applied. Receipt could not be written ({error}). Do not repeat the change."))?;
    crate::shutdown::mark_work_completed();
    Ok(())
}

fn validated_tags(tags: &[String]) -> anyhow::Result<Vec<String>> {
    tags.iter()
        .map(|raw| {
            sanitize_tag(raw)
                .ok_or_else(|| anyhow::anyhow!("invalid or reserved Taskwarrior tag `{raw}`"))
        })
        .collect()
}

/// Create `item`, a finding with the checked `code_refs` annotations.
fn create_item(
    item: StructuredItem,
    code_refs: Vec<String>,
    cfg: &Config,
    state_dir: &Path,
    ctx: &ResolvedContext,
    output: CaptureOutput,
) -> anyhow::Result<()> {
    let CaptureOutput {
        mode,
        ui,
        notify_enabled,
    } = output;
    let finding = item.kind == ItemKind::Finding;
    let explicit_global = item.project.as_deref() == Some("");
    let source = if finding { "note" } else { "add" };
    let opts =
        CommitOptions::for_direct(cfg, ctx, item.kind, explicit_global).with_code_refs(code_refs);
    let tw = TaskwarriorClient::default();
    if termination_requested() {
        return Ok(());
    }
    let batch = tw.commit_batch_with_source(&[item], &opts, state_dir, Some(source))?;
    finish_change(&batch, ctx, &tw, mode, ui, notify_enabled, !explicit_global)
}

pub fn run_quick_add_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &QuickAddArgs,
) -> anyhow::Result<()> {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        ..
    } = request;
    let CaptureOutput { mode, ui, .. } = output;
    let text = read_text_or_stdin(
        &args.text,
        "provide task text (e.g. `taskvoice add \"Run ablation\" --due tomorrow --priority H`)",
    )?;
    let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, true);
    emit_context_warning(&ctx, mode, ui);

    let due = match args.due.as_deref() {
        Some(raw) => Some(resolve_cli_date(raw, &cfg.behavior.default_due_time)?),
        None => None,
    };
    let wait = match args.wait.as_deref() {
        Some(raw) => Some(resolve_cli_date(raw, DEFAULT_WAIT_TIME)?),
        None => None,
    };
    let priority = match args.priority.as_deref() {
        Some(raw) => match Priority::parse_loose(raw) {
            Some(p) => Some(p),
            None => bail!("invalid priority `{raw}` (expected H, M, or L)"),
        },
        None => None,
    };
    let item = StructuredItem {
        kind: ItemKind::Todo,
        description: text,
        target: None,
        project: args.global.then(String::new),
        due,
        wait,
        priority,
        tags: validated_tags(&args.tags)?,
    };

    create_item(item, Vec::new(), cfg, state_dir, &ctx, output)
}

pub fn run_quick_note_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &QuickNoteArgs,
) -> anyhow::Result<()> {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        ..
    } = request;
    let CaptureOutput { mode, ui, .. } = output;
    let text = read_text_or_stdin(
        &args.text,
        "provide finding/note text (e.g. `taskvoice note \"AdamW lr=1e-2 diverged on fp16\" -t opt`)",
    )?;
    let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, true);
    emit_context_warning(&ctx, mode, ui);
    let code_refs = code_ref_annotations(&args.refs, cwd, &ctx, cfg.behavior.attach_git_context)?;

    let item = StructuredItem {
        kind: ItemKind::Finding,
        description: text,
        target: None,
        project: args.global.then(String::new),
        due: None,
        wait: None,
        priority: None,
        tags: validated_tags(&args.tags)?,
    };

    create_item(item, code_refs, cfg, state_dir, &ctx, output)
}

pub fn run_done_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &DoneArgs,
) -> anyhow::Result<()> {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        ..
    } = request;
    let CaptureOutput {
        mode,
        ui,
        notify_enabled,
    } = output;
    let raw_query = args.query.join(" ").trim().to_string();
    if raw_query.is_empty() {
        bail!(
            "provide a task ID, UUID, or keywords (e.g. `taskvoice done 12` or `taskvoice done ablation`)"
        );
    }

    let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, false);
    let scope_project = ctx.query_scope(args.all)?.project();
    emit_context_warning(&ctx, mode, ui);
    let tw = TaskwarriorClient::default();

    // A numeric-only query is an ID. Zero or an overflowing ID must never
    // silently switch to a description search and complete a different task.
    let stripped_id = raw_query.strip_prefix('#').unwrap_or(&raw_query).trim();
    let direct = match validate_task_identifier(stripped_id) {
        Ok(id) => Some(id),
        Err(error)
            if stripped_id
                .trim_start_matches('#')
                .bytes()
                .all(|b| b.is_ascii_digit()) =>
        {
            return Err(error.into());
        }
        Err(_) => None,
    };
    // A direct ID deliberately addresses that task. Keyword results must still
    // belong to the project selected when the candidates were displayed.
    let expected_project = if direct.is_some() {
        None
    } else {
        scope_project
    };
    let target_ident = if let Some(id) = direct {
        id
    } else {
        let query = SearchQuery::parse(&raw_query)?;
        let pending = tw.export_open_tasks(scope_project)?;
        let matches = rank_task_matches(&pending, &query);
        if matches.is_empty() {
            bail!(
                "no open task matching `{raw_query}` in {}",
                scope_project.unwrap_or("all projects")
            );
        }
        match choose_keyword_target(&matches, &query, &raw_query, args, mode, ui)? {
            Some(uuid) => uuid,
            None => return Ok(()),
        }
    };

    let item = StructuredItem::complete(target_ident, None);
    let commit_opts = CommitOptions::for_existing(cfg, &ctx, ctx.project.as_deref());
    if termination_requested() {
        return Ok(());
    }
    let batch = tw.commit_batch_scoped(
        &[item],
        &commit_opts,
        state_dir,
        Some("done"),
        expected_project,
    )?;

    finish_change(&batch, &ctx, &tw, mode, ui, notify_enabled, true)
}

/// Most candidates listed or offered for selection.
const SHOWN_CANDIDATES: usize = 8;

/// Pick the task a keyword query completes, or `None` when the person cancelled. One strong
/// match is completed; several are offered (or `--first` takes the top one). Weak matches, where
/// some distinctive words are missing, are only ever completed after the person confirms; with
/// `--yes`, `--json`, `--first` or no terminal they are reported and nothing is completed.
fn choose_keyword_target(
    matches: &[TaskMatch<'_>],
    query: &SearchQuery,
    raw_query: &str,
    args: &DoneArgs,
    mode: OutputMode,
    ui: UiContext,
) -> anyhow::Result<Option<String>> {
    let can_ask = ui.can_prompt && !mode.json && !mode.yes;
    let strong = matches
        .iter()
        .take_while(|m| m.strength == MatchStrength::Strong)
        .count();
    if strong == 1 || (strong > 1 && args.first) {
        return Ok(Some(matches[0].task.uuid.clone()));
    }
    if strong > 1 {
        let strong = &matches[..strong];
        if can_ask {
            let several = format!(
                "Several open tasks match `{}`:",
                sanitize_display_text(raw_query)
            );
            ask_about(&several, ui)?;
            return select_candidate(strong, query, ui);
        }
        // `--yes` means "do not ask", not "guess": an ambiguous query never completes a task
        // unless `--first` explicitly asks for the top match.
        list_candidates(strong, query, ui)?;
        bail!(
            "ambiguous query `{raw_query}` matched {} tasks; pass a task ID, or --first to complete the top match",
            strong.len()
        );
    }

    if can_ask && !args.first {
        let closest = format!(
            "No open task contains every word of `{}`. Closest {}:",
            sanitize_display_text(raw_query),
            if matches.len() == 1 {
                "match"
            } else {
                "matches"
            }
        );
        ask_about(&closest, ui)?;
        return select_candidate(matches, query, ui);
    }

    if mode.json {
        let candidates: Vec<_> = matches
            .iter()
            .take(SHOWN_CANDIDATES)
            .map(|m| {
                json!({
                    "id": m.task.id.filter(|&n| n > 0),
                    "uuid": m.task.uuid,
                    "description": m.task.description,
                    "project": m.task.project,
                    "due": m.task.due_iso(),
                    "matched": m.matched,
                    "missing": m.missing,
                })
            })
            .collect();
        let report = json!({
            "completed": false,
            "reason": "weak_match",
            "query": raw_query,
            "candidates": candidates,
        });
        writeln!(
            io::stdout().lock(),
            "{}",
            crate::text::to_json_pretty(&report)?
        )?;
    } else {
        list_candidates(matches, query, ui)?;
    }
    let closest = &matches[0];
    let target = closest
        .task
        .id
        .filter(|&n| n > 0)
        .map_or_else(|| closest.task.uuid.clone(), |n| n.to_string());
    bail!(
        "no open task contains every word of `{raw_query}`, so nothing was completed; the closest is {} \"{}\" (missing: {}). To complete it, run `taskvoice done {target}`",
        task_label(closest.task),
        closest.task.description,
        closest.missing.join(", ")
    )
}

/// What the list of candidates below is about, on stderr.
fn ask_about(what: &str, ui: UiContext) -> io::Result<()> {
    let mark = format!("{} ", style::cyan(ui.color, "?"));
    let row = RenderEnv::stderr(ui).hanging(&mark, what);
    writeln!(io::stderr().lock(), "{row}")
}

/// `#ID`, or the full UUID of a task without a working-set ID.
fn task_label(task: &TwTask) -> String {
    task.id
        .filter(|&n| n > 0)
        .map_or_else(|| task.uuid.clone(), |n| format!("#{n}"))
}

/// List up to [`SHOWN_CANDIDATES`] candidates on stderr, and how many more there are.
fn list_candidates(
    matches: &[TaskMatch<'_>],
    query: &SearchQuery,
    ui: UiContext,
) -> io::Result<()> {
    let mut err = io::stderr().lock();
    for m in matches.iter().take(SHOWN_CANDIDATES) {
        for line in render_done_candidate(m, query, RenderEnv::stderr(ui)) {
            writeln!(err, "{line}")?;
        }
    }
    if matches.len() > SHOWN_CANDIDATES {
        writeln!(
            err,
            "  … and {} more: add words to narrow it down",
            matches.len() - SHOWN_CANDIDATES
        )?;
    }
    Ok(())
}

/// Offer `matches` on stderr and read the choice: `y` for a single candidate, the task's own
/// number for several, so the same number never means one task in the list and another to
/// Taskwarrior. A match beyond the ones shown can be named too. Enter on its own, or an Esc
/// typed before it, cancels.
fn select_candidate(
    matches: &[TaskMatch<'_>],
    query: &SearchQuery,
    ui: UiContext,
) -> anyhow::Result<Option<String>> {
    let single = matches.len() == 1;
    list_candidates(matches, query, ui)?;
    {
        let mut err = io::stderr().lock();
        if single {
            write!(err, "Complete it? [y/N] ")?;
        } else {
            write!(
                err,
                "Which one is done? Type its number, such as {} (Enter for none): ",
                task_label(matches[0].task)
            )?;
        }
        err.flush()?;
    }
    let choice = crate::ui::input::read_prompt_line()?;
    let typed = choice.trim();
    let picked = if typed.contains('\u{1b}') {
        None
    } else if single {
        matches!(typed.to_ascii_lowercase().as_str(), "y" | "yes").then_some(&matches[0])
    } else if typed.is_empty() {
        None
    } else {
        let named = matches.iter().find(|m| is_named(m.task, typed));
        if named.is_none() {
            bail!("`{typed}` is not the number of a matching task, so nothing was completed");
        }
        named
    };
    match picked {
        Some(m) => Ok(Some(m.task.uuid.clone())),
        None => {
            writeln!(
                io::stderr().lock(),
                "{}",
                style::muted(ui.color, "Nothing was completed.")
            )?;
            Ok(None)
        }
    }
}

/// Whether `typed` names `task`: its number, with or without `#`, or its UUID for a task
/// without one (see [`task_label`]).
fn is_named(task: &TwTask, typed: &str) -> bool {
    match task.id.filter(|&n| n > 0) {
        Some(id) => typed.strip_prefix('#').unwrap_or(typed).trim().parse() == Ok(id),
        None => task.uuid.eq_ignore_ascii_case(typed),
    }
}

/// The lines describing one `done` candidate: ID, description with the query's words
/// highlighted, project and due date. A weak match gets a second line naming the words found and
/// missing.
fn render_done_candidate(
    candidate: &TaskMatch<'_>,
    query: &SearchQuery,
    env: RenderEnv,
) -> Vec<String> {
    let color = env.color;
    let task = candidate.task;
    let label = format!("  {}  ", style::cyan(color, &task_label(task)));
    let mut head = String::new();
    head.push_str(&highlight_matches(
        color,
        &sanitize_display_text(&task.description),
        Some(query),
        |_, text| text.to_string(),
    ));
    let mut meta = Vec::new();
    if let Some(project) = &task.project {
        meta.push(sanitize_display_text(project));
    }
    if let Some(due) = task.due_iso() {
        meta.push(format!("due:{}", format_due_pill(&due, Local::now())));
    }
    if !meta.is_empty() {
        head.push_str(&format!("  · {}", meta.join(" · ")));
    }
    let mut lines = vec![env.hanging(&label, &head)];
    if candidate.strength == MatchStrength::Weak {
        let words = format!(
            "matched: {} · missing: {}",
            sanitize_display_text(&candidate.matched.join(", ")),
            sanitize_display_text(&candidate.missing.join(", "))
        );
        lines.push(env.hanging("    ", &words));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::search::rank_task_matches;

    fn task(id: u64, description: &str, project: Option<&str>, due: Option<&str>) -> TwTask {
        serde_json::from_value(json!({
            "id": id,
            "uuid": format!("00000000-0000-4000-8000-{id:012}"),
            "description": description,
            "status": "pending",
            "project": project,
            "due": due,
        }))
        .unwrap()
    }

    #[test]
    fn done_candidates_show_id_project_due_and_the_words_found_and_missing() {
        let tasks = vec![task(
            3,
            "Send manuscript",
            Some("paper"),
            Some("20991224T120000Z"),
        )];
        let query = SearchQuery::parse("send invoice").unwrap();
        let matches = rank_task_matches(&tasks, &query);
        assert_eq!(matches[0].strength, MatchStrength::Weak);

        let due = format_due_pill(&tasks[0].due_iso().unwrap(), Local::now());
        let listed = render_done_candidate(&matches[0], &query, RenderEnv::plain(usize::MAX));
        assert_eq!(
            listed[0],
            format!("  #3  Send manuscript  · paper · due:{due}")
        );
        assert_eq!(listed[1], "    matched: send · missing: invoice");

        let styled = render_done_candidate(
            &matches[0],
            &query,
            RenderEnv {
                color: true,
                ..RenderEnv::plain(usize::MAX)
            },
        );
        let highlighted = format!("{} manuscript", style::paint(true, "1;4", "Send"));
        assert!(styled[0].contains(&highlighted), "{styled:?}");
        assert_eq!(crate::text::strip_ansi(&styled[0]), listed[0]);

        // A narrow window continues the title under its start.
        let narrow = render_done_candidate(&matches[0], &query, RenderEnv::plain(20));
        assert!(
            narrow[0].starts_with("  #3  Send\n      manuscript"),
            "{narrow:?}"
        );

        // A strong match needs no explanation line; a task without project or due shows neither.
        let strong = vec![task(4, "Send the invoice", None, None)];
        let matches = rank_task_matches(&strong, &query);
        assert_eq!(matches[0].strength, MatchStrength::Strong);
        assert_eq!(
            render_done_candidate(&matches[0], &query, RenderEnv::plain(usize::MAX)),
            ["  #4  Send the invoice"]
        );
    }
}
