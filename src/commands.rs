//! The commands that work on existing tasks or add them without the ASR/LLM capture pipeline:
//! `add`, `note`, `done`, `today`, `triage`, `findings`, `status`, `digest`, `perf`, `undo` and
//! `context`, plus the CLI date and cooldown flag parsers.
//!
//! Capture, meeting, hotkey and MCP flows live elsewhere ([`crate`], [`crate::meeting`],
//! [`crate::toggle`], [`crate::mcp`]). Every Taskwarrior read and write goes through
//! [`TaskwarriorClient`], and every change is recorded as an undo batch so `taskvoice undo` can
//! revert it. A command's result (lists, receipts, `--json` documents) goes to stdout; warnings
//! and the interactive `today`/`triage` views go to stderr. `status --cooldown` keeps one
//! timestamp file per scope in `status_cooldown/` in the state directory.

use std::collections::HashSet;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::bail;
use chrono::{Duration as ChronoDuration, Local, NaiveDate, Utc};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use serde_json::json;

use crate::cli::{
    Cli, ContextArgs, ContextFormat, DigestArgs, DoneArgs, FindingsArgs, PerfArgs, QuickAddArgs,
    QuickNoteArgs, StatusArgs, TodayArgs, TriageArgs, UndoArgs,
};
use crate::config::{Config, ensure_private_dir};
use crate::context::{
    ResolvedContext, build_project_brief, render_brief_markdown, resolve_context,
    sync_markdown_if_configured,
};
use crate::llm::{LlmClient, tokenize_lower};
use crate::notify::{send_notification, summarize_committed_items};
use crate::perf::{load_perf_records, render_perf_report, summarize_perf};
use crate::taskwarrior::{
    CommitOptions, DEFAULT_WAIT_TIME, DirectChange, ItemKind, Priority, StructuredItem, TaskUpdate,
    TaskwarriorClient, TaskwarriorError, TwTask, UndoBatch, normalize_due, peek_last_undo_batch,
    sanitize_tag, short_id, validate_task_identifier,
};
use crate::toggle::count_failed_captures;
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{
    StatusMessage, render_digest_markdown, render_findings_table, render_permanent_receipt,
    render_today_frame, render_triage_frame, today_viewport_rows,
};
use crate::ui::{TerminalGuard, UiContext, sanitize_display_text, style, usable_size};
use crate::{drain_pending_key_events, termination_requested};

/// The hint that captures wait in `failed/`, or `None` when there are none.
pub(crate) fn failed_captures_hint(count: usize) -> Option<String> {
    match count {
        0 => None,
        1 => Some("1 failed capture waiting — run `taskvoice retry`".to_string()),
        n => Some(format!(
            "{n} failed captures waiting — run `taskvoice retry`"
        )),
    }
}

pub fn emit_context_warning(ctx: &ResolvedContext, cli: &Cli, ui: UiContext) {
    if !cli.json
        && let Some(ref warn) = ctx.config_warning
    {
        eprintln!("{} {warn}", style::amber(ui.color, "⚠"));
    }
}

pub fn sync_markdown_warn(ctx: &ResolvedContext, tw: &TaskwarriorClient, cli: &Cli, ui: UiContext) {
    if let Err(err) = sync_markdown_if_configured(ctx, tw)
        && !cli.json
    {
        eprintln!(
            "{} markdown brief sync failed: {err}",
            style::amber(ui.color, "⚠")
        );
    }
}

/// The date forms `--due` / `--wait` accept, for error messages.
pub const CLI_DATE_FORMS: &str = "`today`, `tomorrow`, `+Nd` (in N days), `+Nw` (in N weeks), `YYYY-MM-DD` or `YYYY-MM-DDTHH:MM[:SS]`";

/// Clap value parser for `--due` / `--wait`: rejects a value [`resolve_cli_date`] cannot read
/// while parsing arguments, naming the flag and the accepted forms. The value is resolved again
/// when the command runs, with the configured default time of day.
pub fn parse_date_flag(raw: &str) -> Result<String, String> {
    // Midday cannot fall into a daylight-saving gap, so only the form is checked here.
    resolve_cli_date_or_reason(raw, "12:00:00").map(|_| raw.trim().to_string())
}

/// Resolve shorthand dates (`today`, `tomorrow`, `+7d`, `+2w`) or ISO dates for CLI flags.
pub fn resolve_cli_date(raw: &str, default_due_time: &str) -> anyhow::Result<String> {
    resolve_cli_date_or_reason(raw, default_due_time)
        .map_err(|reason| anyhow::anyhow!("invalid date `{}`: {reason}", raw.trim()))
}

/// [`resolve_cli_date`], with the reason a value is rejected.
fn resolve_cli_date_or_reason(raw: &str, default_due_time: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    let today = Local::now().date_naive();

    let candidate = if lower == "today" {
        today.format("%Y-%m-%d").to_string()
    } else if lower == "tomorrow" {
        (today + ChronoDuration::days(1))
            .format("%Y-%m-%d")
            .to_string()
    } else if let Some(rest) = lower.strip_prefix('+') {
        if let Some(days_str) = rest.strip_suffix('d')
            && let Ok(days) = days_str.parse::<i64>()
        {
            (today + ChronoDuration::days(days))
                .format("%Y-%m-%d")
                .to_string()
        } else if let Some(weeks_str) = rest.strip_suffix('w')
            && let Ok(weeks) = weeks_str.parse::<i64>()
        {
            (today + ChronoDuration::days(weeks.saturating_mul(7)))
                .format("%Y-%m-%d")
                .to_string()
        } else {
            trimmed.to_string()
        }
    } else {
        trimmed.to_string()
    };

    normalize_due(&candidate, default_due_time).map_err(|err| match err {
        // `normalize_due` reports a value it cannot read as the value itself, and a date-time
        // that does not exist locally (a daylight-saving gap) with the reason appended.
        TaskwarriorError::InvalidDue { raw: detail } if detail != candidate => detail,
        _ => format!("expected {CLI_DATE_FORMS}"),
    })
}

/// Parse cooldown durations such as `60m`, `2h`, `30s`, or bare minutes (`60`).
pub fn parse_cooldown_secs(raw: &str) -> anyhow::Result<u64> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "0" {
        return Ok(0);
    }
    let (number, unit_secs) = if let Some(s) = trimmed.strip_suffix('s') {
        (s, 1)
    } else if let Some(m) = trimmed.strip_suffix('m') {
        (m, 60)
    } else if let Some(h) = trimmed.strip_suffix('h') {
        (h, 3600)
    } else {
        (trimmed.as_str(), 60)
    };
    match number.trim().parse::<u64>() {
        Ok(n) => Ok(n.saturating_mul(unit_secs)),
        Err(_) => bail!("invalid duration `{}`: {COOLDOWN_FORMS}", raw.trim()),
    }
}

const COOLDOWN_FORMS: &str =
    "expected `30s`, `60m`, `2h`, or a bare number of minutes (`30` = 30 minutes)";

/// Clap value parser for `status --cooldown`, in seconds.
pub fn parse_cooldown_flag(raw: &str) -> Result<u64, String> {
    parse_cooldown_secs(raw).map_err(|_| COOLDOWN_FORMS.to_string())
}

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

pub fn run_quick_add_flow(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &QuickAddArgs,
    cli: &Cli,
    ui: UiContext,
    notify_enabled: bool,
) -> anyhow::Result<()> {
    let text = read_text_or_stdin(
        &args.text,
        "provide task text (e.g. `taskvoice add \"Run ablation\" --due tomorrow --priority H`)",
    )?;
    let ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, true);
    emit_context_warning(&ctx, cli, ui);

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
    let mut tags = Vec::new();
    for raw in &args.tags {
        match sanitize_tag(raw) {
            Some(clean) => tags.push(clean),
            None => bail!("invalid or reserved Taskwarrior tag `{raw}`"),
        }
    }

    let item = StructuredItem {
        kind: ItemKind::Todo,
        description: text,
        target: None,
        project: args.global.then(String::new),
        due,
        wait,
        priority,
        tags,
    };

    let commit_opts = CommitOptions {
        default_project: ctx.project.clone(),
        default_tags: ctx.default_tags.clone(),
        default_due_time: cfg.behavior.default_due_time.clone(),
        finding_tag: ctx.finding_tag.clone(),
        raw_transcript: None,
        source_annotation: None,
        git_ref: None,
        extra_tag: None,
    };

    let tw = TaskwarriorClient::default();
    let batch = tw.commit_batch_with_source(&[item], &commit_opts, state_dir, Some("add"))?;

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&batch)?);
    } else {
        println!(
            "{}",
            render_permanent_receipt(
                &batch.items,
                &ctx.finding_tag,
                None,
                Local::now(),
                ui.stdout_color
            )
        );
    }

    let (title, body) = summarize_committed_items(&batch.items, ctx.project.as_deref());
    send_notification(notify_enabled, &title, &body);
    sync_markdown_warn(&ctx, &tw, cli, ui);
    Ok(())
}

pub fn run_quick_note_flow(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &QuickNoteArgs,
    cli: &Cli,
    ui: UiContext,
    notify_enabled: bool,
) -> anyhow::Result<()> {
    let text = read_text_or_stdin(
        &args.text,
        "provide finding/note text (e.g. `taskvoice note \"AdamW lr=1e-2 diverged on fp16\" -t opt`)",
    )?;
    let ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, true);
    emit_context_warning(&ctx, cli, ui);

    let mut tags = Vec::new();
    for raw in &args.tags {
        match sanitize_tag(raw) {
            Some(clean) => tags.push(clean),
            None => bail!("invalid or reserved Taskwarrior tag `{raw}`"),
        }
    }

    let item = StructuredItem {
        kind: ItemKind::Finding,
        description: text,
        target: None,
        project: args.global.then(String::new),
        due: None,
        wait: None,
        priority: None,
        tags,
    };

    let commit_opts = CommitOptions {
        default_project: ctx.project.clone(),
        default_tags: ctx.default_tags.clone(),
        default_due_time: cfg.behavior.default_due_time.clone(),
        finding_tag: ctx.finding_tag.clone(),
        raw_transcript: None,
        source_annotation: None,
        git_ref: cfg
            .behavior
            .attach_git_context
            .then(|| ctx.git_ref.clone())
            .flatten(),
        extra_tag: None,
    };

    let tw = TaskwarriorClient::default();
    let batch = tw.commit_batch_with_source(&[item], &commit_opts, state_dir, Some("note"))?;

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&batch)?);
    } else {
        println!(
            "{}",
            render_permanent_receipt(
                &batch.items,
                &ctx.finding_tag,
                None,
                Local::now(),
                ui.stdout_color
            )
        );
    }

    let (title, body) = summarize_committed_items(&batch.items, ctx.project.as_deref());
    send_notification(notify_enabled, &title, &body);
    sync_markdown_warn(&ctx, &tw, cli, ui);
    Ok(())
}

pub fn run_done_flow(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &DoneArgs,
    cli: &Cli,
    ui: UiContext,
    notify_enabled: bool,
) -> anyhow::Result<()> {
    let raw_query = args.query.join(" ").trim().to_string();
    if raw_query.is_empty() {
        bail!(
            "provide a task ID, UUID, or keywords (e.g. `taskvoice done 12` or `taskvoice done ablation`)"
        );
    }

    let ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, false);
    emit_context_warning(&ctx, cli, ui);
    let tw = TaskwarriorClient::default();

    // Direct ID / UUID fast path (`#12`, `12`, or canonical UUID).
    let stripped_id = raw_query.strip_prefix('#').unwrap_or(&raw_query).trim();
    let target_ident = if !stripped_id.contains(char::is_whitespace)
        && validate_task_identifier(stripped_id).is_ok()
    {
        stripped_id.to_string()
    } else {
        let scope_project = if args.all {
            None
        } else {
            ctx.project.as_deref()
        };
        let pending = tw.export_tasks(scope_project, Some("pending"), None)?;
        let matches = rank_local_task_matches(&pending, &raw_query);
        if matches.is_empty() {
            bail!(
                "no open task matching `{raw_query}` in {}",
                scope_project.unwrap_or("all projects")
            );
        }
        if matches.len() == 1 || args.first {
            matches[0].uuid.clone()
        } else if ui.can_prompt && !cli.json && !cli.yes {
            eprintln!(
                "{} Multiple tasks match `{}`:",
                style::cyan(ui.color, "?"),
                sanitize_display_text(&raw_query)
            );
            for (idx, t) in matches.iter().take(8).enumerate() {
                let id_str =
                    t.id.map(|n| format!("#{n}"))
                        .unwrap_or_else(|| format!("[{}]", short_id(&t.uuid)));
                eprintln!(
                    "  [{}] {}  {}",
                    idx + 1,
                    style::cyan(ui.color, &id_str),
                    sanitize_display_text(&t.description)
                );
            }
            eprint!(
                "Select task number [1-{}] (or Enter to cancel): ",
                matches.len().min(8)
            );
            let _ = io::stderr().flush();
            let mut choice = String::new();
            io::stdin().read_line(&mut choice)?;
            let trimmed = choice.trim();
            if trimmed.is_empty() {
                eprintln!("{}", style::dim(ui.color, "Cancelled."));
                return Ok(());
            }
            let num: usize = trimmed
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid selection `{trimmed}`"))?;
            if num == 0 || num > matches.len().min(8) {
                bail!("selection {num} out of range");
            }
            matches[num - 1].uuid.clone()
        } else {
            // `--yes` means "do not ask", not "guess": an ambiguous query never completes a task
            // unless `--first` explicitly asks for the top match.
            const SHOWN: usize = 8;
            for t in matches.iter().take(SHOWN) {
                let id_str =
                    t.id.map(|n| format!("#{n}"))
                        .unwrap_or_else(|| t.uuid.clone());
                eprintln!("  {id_str}  {}", sanitize_display_text(&t.description));
            }
            if matches.len() > SHOWN {
                eprintln!("  … and {} more", matches.len() - SHOWN);
            }
            bail!(
                "ambiguous query `{raw_query}` matched {} tasks; pass a task ID, or --first to complete the top match",
                matches.len()
            );
        }
    };

    let item = StructuredItem {
        kind: ItemKind::Complete,
        description: String::new(),
        target: Some(target_ident),
        project: None,
        due: None,
        wait: None,
        priority: None,
        tags: Vec::new(),
    };
    let commit_opts = CommitOptions {
        default_project: ctx.project.clone(),
        finding_tag: ctx.finding_tag.clone(),
        ..Default::default()
    };
    let batch = tw.commit_batch_with_source(&[item], &commit_opts, state_dir, Some("done"))?;

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&batch)?);
    } else {
        println!(
            "{}",
            render_permanent_receipt(
                &batch.items,
                &ctx.finding_tag,
                None,
                Local::now(),
                ui.stdout_color
            )
        );
    }

    let (title, body) = summarize_committed_items(&batch.items, ctx.project.as_deref());
    send_notification(notify_enabled, &title, &body);
    sync_markdown_warn(&ctx, &tw, cli, ui);
    Ok(())
}

/// Tasks matching `query`, best first: 10 points when the description contains the whole query
/// and 3 per query token found in the description or tags, ties broken by higher urgency. Tasks
/// that score nothing are left out.
pub fn rank_local_task_matches<'a>(tasks: &'a [TwTask], query: &str) -> Vec<&'a TwTask> {
    let q_lower = query.trim().to_ascii_lowercase();
    let q_tokens = tokenize_lower(&q_lower);
    let mut scored: Vec<(usize, &'a TwTask)> = tasks
        .iter()
        .filter_map(|t| {
            let desc_lower = t.description.to_ascii_lowercase();
            let mut score = 0usize;
            if desc_lower.contains(&q_lower) {
                score += 10;
            }
            let hay = format!("{} {}", desc_lower, t.tags.join(" ").to_ascii_lowercase());
            for tok in &q_tokens {
                if hay.contains(tok.as_str()) {
                    score += 3;
                }
            }
            (score > 0).then_some((score, t))
        })
        .collect();

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0).then_with(|| {
            b.1.urgency
                .unwrap_or(0.0)
                .total_cmp(&a.1.urgency.unwrap_or(0.0))
        })
    });
    scored.into_iter().map(|(_, t)| t).collect()
}

/// The scope's open tasks that are ready now, and how many are waiting (a future `wait:` date),
/// each task counted once although Taskwarrior can report it under both statuses.
fn export_open_tasks_split(
    tw: &TaskwarriorClient,
    scope_project: Option<&str>,
) -> anyhow::Result<(Vec<TwTask>, usize)> {
    let pending = tw.export_tasks(scope_project, Some("pending"), None)?;
    let native_waiting = tw.export_tasks(scope_project, Some("waiting"), None)?;
    let mut seen = HashSet::with_capacity(pending.len() + native_waiting.len());
    let mut waiting = 0usize;
    let mut ready = Vec::new();
    for t in pending {
        if !seen.insert(t.uuid.clone()) {
            continue;
        }
        if t.is_waiting_now() {
            waiting += 1;
        } else {
            ready.push(t);
        }
    }
    for t in native_waiting {
        if !seen.insert(t.uuid.clone()) {
            continue;
        }
        waiting += 1;
    }
    Ok((ready, waiting))
}

/// A change the `today` or `triage` view applies to the selected task. Every action is recorded
/// in undo history as its own batch, so `taskvoice undo` reverts the most recent one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ViewAction {
    /// Start the task, or stop it when it is already active.
    ToggleActive,
    Annotate(String),
    /// Hide the task until this date (`wait:` at the default wait time).
    Snooze {
        until: NaiveDate,
    },
    /// Raise the task to priority H.
    Promote,
    Delete,
}

/// Apply `action` to `task` from the `view` named (`today` / `triage`) and record it in undo
/// history with the source `"<view> <action>"`.
pub(crate) fn apply_view_action(
    tw: &TaskwarriorClient,
    state_dir: &Path,
    opts: &CommitOptions,
    view: &str,
    task: &TwTask,
    action: &ViewAction,
) -> Result<UndoBatch, TaskwarriorError> {
    let target_item = |kind: ItemKind, description: &str| StructuredItem {
        kind,
        description: description.to_string(),
        target: Some(task.uuid.clone()),
        project: None,
        due: None,
        wait: None,
        priority: None,
        tags: Vec::new(),
    };
    match action {
        ViewAction::ToggleActive => {
            let (kind, label) = if task.is_active() {
                (ItemKind::Stop, "stop")
            } else {
                (ItemKind::Start, "start")
            };
            let source = format!("{view} {label}");
            tw.commit_batch_with_source(&[target_item(kind, "")], opts, state_dir, Some(&source))
        }
        ViewAction::Annotate(note) => {
            let source = format!("{view} annotate");
            tw.commit_batch_with_source(
                &[target_item(ItemKind::Annotate, note)],
                opts,
                state_dir,
                Some(&source),
            )
        }
        ViewAction::Snooze { until } => {
            let change = DirectChange::Snooze {
                wait: until.format("%Y-%m-%d").to_string(),
            };
            let source = format!("{view} snooze");
            tw.apply_recorded_change(&task.uuid, &change, opts, state_dir, &source)
        }
        ViewAction::Promote => {
            let change = DirectChange::Update(TaskUpdate {
                priority: Some(Some(Priority::H)),
                ..Default::default()
            });
            let source = format!("{view} promote");
            tw.apply_recorded_change(&task.uuid, &change, opts, state_dir, &source)
        }
        ViewAction::Delete => {
            let source = format!("{view} delete");
            tw.apply_recorded_change(&task.uuid, &DirectChange::Delete, opts, state_dir, &source)
        }
    }
}

/// The status line after a `today` / `triage` action: `done` as information, or as a warning
/// carrying the warnings Taskwarrior reported for the changed task.
fn action_status(batch: &UndoBatch, done: String) -> StatusMessage {
    let warnings: Vec<&str> = batch
        .items
        .iter()
        .filter_map(|item| item.warning.as_deref())
        .collect();
    if warnings.is_empty() {
        StatusMessage::information(done)
    } else {
        StatusMessage::warning(format!("{done} ({})", warnings.join("; ")))
    }
}

/// Printed after a `today` / `triage` session that changed something, matching the capture
/// receipts' undo hint.
fn print_session_undo_hint(ui: UiContext) {
    println!(
        "{}",
        style::dim(
            ui.stdout_color,
            "  undo: taskvoice undo (reverts the most recent change; repeat for earlier ones)"
        )
    );
}

pub fn run_today_flow(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &TodayArgs,
    cli: &Cli,
    ui: UiContext,
) -> anyhow::Result<()> {
    let ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, false);
    emit_context_warning(&ctx, cli, ui);
    let scope_project = if args.all {
        None
    } else {
        ctx.project.as_deref()
    };
    let scope_label = scope_project.unwrap_or("all projects");
    let tw = TaskwarriorClient::default();

    let load_tasks = || -> anyhow::Result<(Vec<TwTask>, usize)> {
        let (mut ready, waiting) = export_open_tasks_split(&tw, scope_project)?;
        ready.sort_by(|a, b| {
            b.is_active()
                .cmp(&a.is_active())
                .then_with(|| b.is_overdue().cmp(&a.is_overdue()))
                .then_with(|| {
                    b.urgency
                        .unwrap_or(0.0)
                        .total_cmp(&a.urgency.unwrap_or(0.0))
                })
        });
        Ok((ready, waiting))
    };

    let (mut tasks, mut waiting_count) = load_tasks()?;

    if cli.json {
        let active_count = tasks.iter().filter(|t| t.is_active()).count();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "scope": scope_label,
                "active_count": active_count,
                "waiting_count": waiting_count,
                "ready": tasks,
                "failed_captures": count_failed_captures(state_dir),
            }))?
        );
        return Ok(());
    }

    // The list is this command's output: with stdout redirected it is printed, not shown in
    // the interactive view.
    if !ui.interactive_lists || tasks.is_empty() {
        let mut lines = render_today_frame(
            &tasks,
            waiting_count,
            scope_label,
            None,
            args.all,
            None,
            Local::now(),
            tasks.len(),
            ui.width,
            ui.stdout_color,
        );
        // Drop the trailing blank line and key-hint bar: without the interactive view no key
        // does anything.
        if lines.len() >= 2 {
            lines.truncate(lines.len() - 2);
        }
        println!("{}", lines.join("\n"));
        if let Some(hint) = failed_captures_hint(count_failed_captures(state_dir)) {
            println!("{}", style::amber(ui.stdout_color, &format!("⚠ {hint}")));
        }
        return Ok(());
    }

    let view_opts = CommitOptions {
        default_project: ctx.project.clone(),
        default_due_time: cfg.behavior.default_due_time.clone(),
        finding_tag: ctx.finding_tag.clone(),
        ..Default::default()
    };
    let mut renderer = InlineRenderer::new(ui);
    let mut guard = TerminalGuard::enter(ui)?;
    let mut selected = 0usize;
    let mut status_msg: Option<StatusMessage> = None;
    let mut pending_delete: Option<usize> = None;
    let mut modified = false;
    let (mut cols, mut rows) = ui.current_size();

    loop {
        if termination_requested() {
            break;
        }
        if !tasks.is_empty() {
            selected = selected.min(tasks.len() - 1);
            if let Some(del_idx) = pending_delete
                && del_idx >= tasks.len()
            {
                pending_delete = None;
            }
        } else {
            selected = 0;
            pending_delete = None;
        }
        let frame = render_today_frame(
            &tasks,
            waiting_count,
            scope_label,
            Some(selected),
            args.all,
            status_msg.as_ref(),
            Local::now(),
            today_viewport_rows(rows),
            cols,
            ui.color,
        );
        renderer.render(&frame)?;

        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        let event = event::read()?;
        if let Event::Resize(new_cols, new_rows) = event {
            (cols, rows) = usable_size(new_cols, new_rows);
            continue;
        }
        if let Event::Key(key) = event {
            if let Some(del_idx) = pending_delete {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                pending_delete = None;
                match (key.code, key.modifiers) {
                    (KeyCode::Char('y') | KeyCode::Char('Y'), _) if del_idx < tasks.len() => {
                        let task = &tasks[del_idx];
                        match apply_view_action(
                            &tw,
                            state_dir,
                            &view_opts,
                            "today",
                            task,
                            &ViewAction::Delete,
                        ) {
                            Ok(batch) => {
                                status_msg = Some(action_status(
                                    &batch,
                                    format!("✗ deleted {}", task.description),
                                ));
                                modified = true;
                                (tasks, waiting_count) = load_tasks()?;
                            }
                            Err(e) => status_msg = Some(StatusMessage::error(e.to_string())),
                        }
                        drain_pending_key_events(ui);
                    }
                    (KeyCode::Char('c'), KeyModifiers::CONTROL) => break,
                    _ => {
                        status_msg = Some(StatusMessage::information("Delete cancelled."));
                    }
                }
                continue;
            }

            let is_press = key.kind == KeyEventKind::Press;
            let is_nav = matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat);

            match (key.code, key.modifiers) {
                (KeyCode::Up, _) | (KeyCode::Char('k'), _) if is_nav && !tasks.is_empty() => {
                    selected = if selected == 0 {
                        tasks.len() - 1
                    } else {
                        selected - 1
                    };
                    status_msg = None;
                }
                (KeyCode::Down, _) | (KeyCode::Char('j'), _) if is_nav && !tasks.is_empty() => {
                    selected = (selected + 1) % tasks.len();
                    status_msg = None;
                }
                (KeyCode::Char('s') | KeyCode::Char('S'), _) if is_press && !tasks.is_empty() => {
                    let task = &tasks[selected];
                    let msg = if task.is_active() {
                        format!("■ stopped {}", task.description)
                    } else {
                        format!("▶ started {}", task.description)
                    };
                    match apply_view_action(
                        &tw,
                        state_dir,
                        &view_opts,
                        "today",
                        task,
                        &ViewAction::ToggleActive,
                    ) {
                        Ok(batch) => {
                            status_msg = Some(action_status(&batch, msg));
                            modified = true;
                            (tasks, waiting_count) = load_tasks()?;
                        }
                        Err(e) => status_msg = Some(StatusMessage::error(e.to_string())),
                    }
                    drain_pending_key_events(ui);
                }
                (KeyCode::Char('d') | KeyCode::Char('D'), _) if is_press && !tasks.is_empty() => {
                    let task = &tasks[selected];
                    let item = StructuredItem {
                        kind: ItemKind::Complete,
                        description: task.description.clone(),
                        target: Some(task.uuid.clone()),
                        project: None,
                        due: None,
                        wait: None,
                        priority: None,
                        tags: Vec::new(),
                    };
                    let opts = CommitOptions {
                        default_project: ctx.project.clone(),
                        finding_tag: ctx.finding_tag.clone(),
                        ..Default::default()
                    };
                    match tw.commit_batch_with_source(&[item], &opts, state_dir, Some("today")) {
                        Ok(batch) => {
                            status_msg = Some(action_status(
                                &batch,
                                format!("✓ completed {}", task.description),
                            ));
                            modified = true;
                            (tasks, waiting_count) = load_tasks()?;
                        }
                        Err(e) => status_msg = Some(StatusMessage::error(e.to_string())),
                    }
                    drain_pending_key_events(ui);
                }
                (KeyCode::Char('w') | KeyCode::Char('W'), _) if is_press && !tasks.is_empty() => {
                    let task = &tasks[selected];
                    let wait_until = Local::now().date_naive() + ChronoDuration::days(7);
                    let action = ViewAction::Snooze { until: wait_until };
                    match apply_view_action(&tw, state_dir, &view_opts, "today", task, &action) {
                        Ok(batch) => {
                            status_msg = Some(action_status(
                                &batch,
                                format!("deferred until {wait_until}: {}", task.description),
                            ));
                            modified = true;
                            (tasks, waiting_count) = load_tasks()?;
                        }
                        Err(e) => status_msg = Some(StatusMessage::error(e.to_string())),
                    }
                    drain_pending_key_events(ui);
                }
                (KeyCode::Char('a') | KeyCode::Char('A'), _) if is_press && !tasks.is_empty() => {
                    let task = tasks[selected].clone();
                    renderer.clear()?;
                    guard.restore();
                    eprint!("Note for #{}: ", task.id.unwrap_or(0));
                    let _ = io::stderr().flush();
                    let mut note = String::new();
                    let _ = io::stdin().read_line(&mut note);
                    let trimmed = note.trim();
                    if !trimmed.is_empty() {
                        let action = ViewAction::Annotate(trimmed.to_string());
                        match apply_view_action(&tw, state_dir, &view_opts, "today", &task, &action)
                        {
                            Ok(batch) => {
                                status_msg = Some(action_status(
                                    &batch,
                                    format!("✎ annotated {}", task.description),
                                ));
                                modified = true;
                                (tasks, waiting_count) = load_tasks()?;
                            }
                            Err(e) => status_msg = Some(StatusMessage::error(e.to_string())),
                        }
                    }
                    guard = TerminalGuard::enter(ui)?;
                    drain_pending_key_events(ui);
                    // The terminal may have been resized while the note was typed.
                    (cols, rows) = ui.current_size();
                }
                (KeyCode::Char('x') | KeyCode::Char('X'), _) if is_press && !tasks.is_empty() => {
                    let task = &tasks[selected];
                    let id_label = task
                        .id
                        .map(|n| format!("#{n}"))
                        .unwrap_or_else(|| short_id(&task.uuid).to_string());
                    pending_delete = Some(selected);
                    status_msg = Some(StatusMessage::confirmation(format!(
                        "Delete {id_label} ({})? Press [y] to confirm or any other key to cancel",
                        task.description
                    )));
                }
                (KeyCode::Esc, _)
                | (KeyCode::Char('q'), _)
                | (KeyCode::Char('c'), KeyModifiers::CONTROL)
                    if is_press =>
                {
                    break;
                }
                _ => {}
            }
        }
    }

    renderer.clear()?;
    guard.restore();
    if modified {
        sync_markdown_warn(&ctx, &tw, cli, ui);
        print_session_undo_hint(ui);
    }
    Ok(())
}

pub fn run_triage_flow(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &TriageArgs,
    cli: &Cli,
    ui: UiContext,
) -> anyhow::Result<()> {
    let ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, false);
    emit_context_warning(&ctx, cli, ui);
    let scope_project = if args.all {
        None
    } else {
        ctx.project.as_deref()
    };
    let scope_label = scope_project.unwrap_or("all projects");
    let tw = TaskwarriorClient::default();

    let now = Utc::now();
    let stale_threshold = args.stale_days as i64;
    let pending = tw.export_tasks(scope_project, Some("pending"), None)?;
    let mut stale: Vec<TwTask> = pending
        .into_iter()
        .filter(|t| {
            !t.is_waiting_now()
                && !t.is_active()
                && t.untouched_days(now)
                    .is_some_and(|days| days >= stale_threshold)
        })
        .collect();
    stale.sort_by_key(|a| std::cmp::Reverse(a.untouched_days(now)));

    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "scope": scope_label,
                "stale_days": args.stale_days,
                "count": stale.len(),
                "tasks": stale,
            }))?
        );
        return Ok(());
    }

    if stale.is_empty() {
        println!(
            "No stale tasks (untouched ≥{}d) in {scope_label}.",
            args.stale_days
        );
        return Ok(());
    }

    // The list is this command's output: with stdout redirected it is printed, not shown in
    // the interactive view.
    if !ui.interactive_lists {
        println!(
            "Stale tasks (≥{}d untouched) in [{scope_label}] ({} total):",
            args.stale_days,
            stale.len()
        );
        for t in &stale {
            let id_str =
                t.id.map(|n| format!("#{n}"))
                    .unwrap_or_else(|| format!("[{}]", short_id(&t.uuid)));
            let days = t.untouched_days(now).unwrap_or(0);
            println!(
                "  {id_str:<5} ({days}d) {}",
                sanitize_display_text(&t.description)
            );
        }
        return Ok(());
    }

    let view_opts = CommitOptions {
        default_project: ctx.project.clone(),
        default_due_time: cfg.behavior.default_due_time.clone(),
        finding_tag: ctx.finding_tag.clone(),
        ..Default::default()
    };
    let mut renderer = InlineRenderer::new(ui);
    let mut guard = TerminalGuard::enter(ui)?;
    let mut idx = 0usize;
    let total = stale.len();
    let mut status_msg: Option<StatusMessage> = None;
    let mut pending_delete = false;
    let mut cols = ui.current_width();
    let (mut done_n, mut wait_n, mut promo_n, mut drop_n, mut keep_n) = (0, 0, 0, 0, 0);

    while idx < stale.len() {
        if termination_requested() {
            break;
        }
        let task = &stale[idx];
        let frame = render_triage_frame(
            task,
            idx,
            total,
            scope_label,
            status_msg.as_ref(),
            Local::now(),
            cols,
            ui.color,
        );
        renderer.render(&frame)?;

        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        let event = event::read()?;
        if let Event::Resize(new_cols, new_rows) = event {
            cols = usable_size(new_cols, new_rows).0;
            continue;
        }
        if let Event::Key(key) = event {
            if key.kind != KeyEventKind::Press {
                continue;
            }
            if pending_delete {
                pending_delete = false;
                match (key.code, key.modifiers) {
                    (KeyCode::Char('y') | KeyCode::Char('Y'), _) => {
                        match apply_view_action(
                            &tw,
                            state_dir,
                            &view_opts,
                            "triage",
                            task,
                            &ViewAction::Delete,
                        ) {
                            Ok(batch) => {
                                drop_n += 1;
                                status_msg = Some(action_status(&batch, "dropped task".into()));
                                idx += 1;
                            }
                            Err(e) => status_msg = Some(StatusMessage::error(e.to_string())),
                        }
                        drain_pending_key_events(ui);
                    }
                    (KeyCode::Char('c'), KeyModifiers::CONTROL) => break,
                    _ => {
                        status_msg = Some(StatusMessage::information("Drop cancelled."));
                    }
                }
                continue;
            }

            match (key.code, key.modifiers) {
                (KeyCode::Char('d') | KeyCode::Char('D'), _) => {
                    let item = StructuredItem {
                        kind: ItemKind::Complete,
                        description: task.description.clone(),
                        target: Some(task.uuid.clone()),
                        project: None,
                        due: None,
                        wait: None,
                        priority: None,
                        tags: Vec::new(),
                    };
                    let opts = CommitOptions {
                        default_project: ctx.project.clone(),
                        finding_tag: ctx.finding_tag.clone(),
                        ..Default::default()
                    };
                    match tw.commit_batch_with_source(&[item], &opts, state_dir, Some("triage")) {
                        Ok(batch) => {
                            done_n += 1;
                            status_msg = Some(action_status(
                                &batch,
                                format!("✓ completed {}", task.description),
                            ));
                            idx += 1;
                        }
                        Err(e) => status_msg = Some(StatusMessage::error(e.to_string())),
                    }
                    drain_pending_key_events(ui);
                }
                (KeyCode::Char('w'), _) => {
                    let target_date = Local::now().date_naive() + ChronoDuration::days(7);
                    let action = ViewAction::Snooze { until: target_date };
                    match apply_view_action(&tw, state_dir, &view_opts, "triage", task, &action) {
                        Ok(batch) => {
                            wait_n += 1;
                            status_msg = Some(action_status(
                                &batch,
                                format!("deferred +7d ({target_date})"),
                            ));
                            idx += 1;
                        }
                        Err(e) => status_msg = Some(StatusMessage::error(e.to_string())),
                    }
                    drain_pending_key_events(ui);
                }
                (KeyCode::Char('W'), _) => {
                    let target_date = Local::now().date_naive() + ChronoDuration::days(30);
                    let action = ViewAction::Snooze { until: target_date };
                    match apply_view_action(&tw, state_dir, &view_opts, "triage", task, &action) {
                        Ok(batch) => {
                            wait_n += 1;
                            status_msg = Some(action_status(
                                &batch,
                                format!("deferred +30d ({target_date})"),
                            ));
                            idx += 1;
                        }
                        Err(e) => status_msg = Some(StatusMessage::error(e.to_string())),
                    }
                    drain_pending_key_events(ui);
                }
                (KeyCode::Char('p') | KeyCode::Char('P'), _) => {
                    match apply_view_action(
                        &tw,
                        state_dir,
                        &view_opts,
                        "triage",
                        task,
                        &ViewAction::Promote,
                    ) {
                        Ok(batch) => {
                            promo_n += 1;
                            status_msg = Some(action_status(&batch, "promoted to P:H".into()));
                            idx += 1;
                        }
                        Err(e) => status_msg = Some(StatusMessage::error(e.to_string())),
                    }
                    drain_pending_key_events(ui);
                }
                (KeyCode::Char('k') | KeyCode::Char('K') | KeyCode::Enter, _) => {
                    keep_n += 1;
                    status_msg = None;
                    idx += 1;
                }
                (KeyCode::Char('x') | KeyCode::Char('X'), _) => {
                    pending_delete = true;
                    status_msg = Some(StatusMessage::confirmation(
                        "Drop this task permanently? Press [y] to confirm or any other key to cancel",
                    ));
                }
                (KeyCode::Esc, _)
                | (KeyCode::Char('q'), _)
                | (KeyCode::Char('c'), KeyModifiers::CONTROL) => break,
                _ => {}
            }
        }
    }

    renderer.clear()?;
    guard.restore();

    if done_n + wait_n + promo_n + drop_n > 0 {
        sync_markdown_warn(&ctx, &tw, cli, ui);
    }
    println!(
        "{} Triage complete: {done_n} done · {wait_n} deferred · {promo_n} promoted · {drop_n} dropped · {keep_n} kept",
        style::green(ui.stdout_color, "✓")
    );
    if done_n + wait_n + promo_n + drop_n > 0 {
        print_session_undo_hint(ui);
    }
    Ok(())
}

pub fn run_findings_flow(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &FindingsArgs,
    cli: &Cli,
    ui: UiContext,
) -> anyhow::Result<()> {
    let ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, false);
    emit_context_warning(&ctx, cli, ui);
    let scope_project = if args.all {
        None
    } else {
        ctx.project.as_deref()
    };
    let scope_label = scope_project.unwrap_or("all projects");

    let tw = TaskwarriorClient::default();
    let mut findings = tw.export_tasks(scope_project, Some("completed"), Some(&ctx.finding_tag))?;

    if let Some(ref extra_tag) = args.tag {
        let Some(clean_tag) = sanitize_tag(extra_tag) else {
            bail!("invalid tag `{extra_tag}`");
        };
        findings.retain(|f| f.tags.iter().any(|t| t.eq_ignore_ascii_case(&clean_tag)));
    }

    if !args.query.is_empty() {
        let q = args.query.join(" ");
        let tokens = tokenize_lower(&q);
        if !tokens.is_empty() {
            findings.retain(|f| {
                let mut hay = format!("{} {}", f.description, f.tags.join(" "));
                for a in &f.annotations {
                    hay.push(' ');
                    hay.push_str(&a.description);
                }
                let lower = hay.to_ascii_lowercase();
                tokens.iter().all(|tok| lower.contains(tok.as_str()))
            });
        }
    }

    findings.sort_by(|a, b| {
        let ta = a.end.as_deref().or(a.entry.as_deref()).unwrap_or("");
        let tb = b.end.as_deref().or(b.entry.as_deref()).unwrap_or("");
        tb.cmp(ta)
    });
    findings.truncate(args.limit);

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&findings)?);
    } else {
        println!(
            "{}",
            render_findings_table(
                &findings,
                scope_label,
                &ctx.finding_tag,
                args.all,
                args.verbose,
                ui.stdout_color
            )
        );
    }
    Ok(())
}

pub fn run_status_flow(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &StatusArgs,
    cli: &Cli,
    ui: UiContext,
) -> anyhow::Result<()> {
    let cooldown_secs = args.cooldown.unwrap_or(0);

    let ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, false);
    let scope_label = ctx.project.as_deref().unwrap_or("global");

    // Fast path for shell chpwd hooks: skip spawning `task` entirely while within cooldown window.
    let stamp_path = if cooldown_secs > 0 {
        let dir = state_dir.join("status_cooldown");
        let safe_key: String = scope_label
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .take(48)
            .collect();
        let path = dir.join(format!("{safe_key}.stamp"));
        if let Ok(meta) = fs::metadata(&path)
            && let Ok(mtime) = meta.modified()
            && let Ok(elapsed) = SystemTime::now().duration_since(mtime)
            && elapsed < Duration::from_secs(cooldown_secs)
        {
            return Ok(());
        }
        Some(path)
    } else {
        None
    };

    let tw = TaskwarriorClient::default();
    let now = Utc::now();
    let (ready_tasks, waiting) = export_open_tasks_split(&tw, ctx.project.as_deref())?;
    let failed_captures = count_failed_captures(state_dir);

    let mut active = 0usize;
    let mut overdue = 0usize;
    let ready = ready_tasks.len();
    let mut stale = 0usize;

    for t in &ready_tasks {
        if t.is_active() {
            active += 1;
        }
        if t.is_overdue() {
            overdue += 1;
        }
        if !t.is_active() && t.untouched_days(now).is_some_and(|d| d >= 14) {
            stale += 1;
        }
    }

    if let Some(ref path) = stamp_path {
        if let Some(parent) = path.parent() {
            let _ = ensure_private_dir(parent);
        }
        let _ = fs::write(path, Utc::now().to_rfc3339());
    }

    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "scope": scope_label,
                "active": active,
                "overdue": overdue,
                "ready": ready,
                "stale": stale,
                "waiting": waiting,
                "failed_captures": failed_captures,
            }))?
        );
        return Ok(());
    }

    if args.oneline {
        if cooldown_secs > 0 && active == 0 && overdue == 0 && ready == 0 && failed_captures == 0 {
            return Ok(());
        }
        let mut parts = Vec::new();
        if active > 0 {
            parts.push(style::green(ui.stdout_color, &format!("▶ {active} active")));
        }
        if overdue > 0 {
            parts.push(style::red(ui.stdout_color, &format!("{overdue} overdue")));
        }
        parts.push(style::cyan(ui.stdout_color, &format!("{ready} ready")));
        if stale > 0 {
            parts.push(style::amber(ui.stdout_color, &format!("{stale} stale")));
        }
        if waiting > 0 {
            parts.push(style::dim(ui.stdout_color, &format!("{waiting} waiting")));
        }
        if failed_captures > 0 {
            parts.push(style::amber(
                ui.stdout_color,
                &format!("⚠ {failed_captures} failed (taskvoice retry)"),
            ));
        }
        println!(
            "{} {}",
            style::purple(ui.stdout_color, &format!("[{scope_label}]")),
            parts.join(" · ")
        );
        return Ok(());
    }

    println!(
        "{} {}",
        style::cyan_bold(ui.stdout_color, "◆ taskvoice status"),
        style::purple(ui.stdout_color, &format!("[{scope_label}]"))
    );
    println!("  active:  {active}");
    println!("  overdue: {overdue}");
    println!("  ready:   {ready}");
    println!("  stale:   {stale} (≥14d untouched)");
    println!("  waiting: {waiting}");
    if let Some(hint) = failed_captures_hint(failed_captures) {
        println!("  {}", style::amber(ui.stdout_color, &format!("⚠ {hint}")));
    }
    Ok(())
}

pub async fn run_digest_flow(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &DigestArgs,
    cli: &Cli,
    ui: UiContext,
) -> anyhow::Result<()> {
    let ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, false);
    emit_context_warning(&ctx, cli, ui);
    let scope_project = if args.all {
        None
    } else {
        ctx.project.as_deref()
    };
    let scope_label = scope_project.unwrap_or("all projects");
    let tw = TaskwarriorClient::default();

    let cutoff = Utc::now() - ChronoDuration::days(args.since as i64);

    // Completed since the cutoff, newest first.
    let since_cutoff = tw.export_completed_since(scope_project, None, cutoff)?;
    let (findings, completed): (Vec<_>, Vec<_>) = since_cutoff
        .into_iter()
        .partition(|task| task.tags.iter().any(|t| t == &ctx.finding_tag));

    let now = Utc::now();
    let pending = tw.export_tasks(scope_project, Some("pending"), None)?;
    let active_count = pending.iter().filter(|t| t.is_active()).count();
    let ready_count = pending.iter().filter(|t| !t.is_waiting_now()).count();
    let stale_count = pending
        .iter()
        .filter(|t| {
            !t.is_waiting_now() && !t.is_active() && t.untouched_days(now).is_some_and(|d| d >= 14)
        })
        .count();

    // The digest is useful without its summary: an unavailable LLM costs only the summary.
    let (summary, summary_warning) = if args.summarize
        && (!completed.is_empty() || !findings.is_empty())
    {
        let payload = serde_json::to_string(&json!({
            "scope": scope_label,
            "since_days": args.since,
            "completed": completed.iter().take(40).map(|t| &t.description).collect::<Vec<_>>(),
            "findings": findings.iter().take(40).map(|t| &t.description).collect::<Vec<_>>(),
            "open_ready": ready_count,
            "stale": stale_count,
        }))?;
        match summarize_digest(cfg, &payload, scope_label).await {
            Ok(text) => (Some(text), None),
            Err(err) => (
                None,
                Some(format!(
                    "no summary: the LLM could not be reached or failed ({}); showing the digest without it",
                    sanitize_display_text(&format!("{err:#}"))
                )),
            ),
        }
    } else {
        (None, None)
    };

    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "scope": scope_label,
                "since_days": args.since,
                "summary": summary,
                "summary_warning": summary_warning,
                "active_count": active_count,
                "ready_count": ready_count,
                "stale_count": stale_count,
                "completed": completed,
                "findings": findings,
            }))?
        );
    } else {
        println!(
            "{}",
            render_digest_markdown(
                &completed,
                &findings,
                active_count,
                ready_count,
                stale_count,
                scope_label,
                args.since,
                &ctx.finding_tag,
                summary.as_deref()
            )
        );
        if let Some(warning) = &summary_warning {
            eprintln!("{} {warning}", style::amber(ui.color, "⚠"));
        }
    }
    Ok(())
}

async fn summarize_digest(
    cfg: &Config,
    payload: &str,
    scope_label: &str,
) -> anyhow::Result<String> {
    let llm = LlmClient::new(cfg.llm.clone())?;
    let (text, _) = llm
        .answer_question(
            "Synthesize a crisp 3-5 bullet weekly lab-meeting summary highlighting shipped work, key experimental findings/dead ends, and any stalled open items.",
            payload,
            scope_label,
            Local::now(),
        )
        .await?;
    Ok(text)
}

pub fn run_perf_flow(
    state_dir: &Path,
    args: &PerfArgs,
    cli: &Cli,
    ui: UiContext,
) -> anyhow::Result<()> {
    let all_records = load_perf_records(state_dir);
    let since_days = args.since.map(|d| d as i64);
    let last_n = (args.last > 0).then_some(args.last);
    let summary = summarize_perf(&all_records, since_days, last_n);
    let recent_totals: Vec<u64> = all_records
        .iter()
        .rev()
        .take(args.last.clamp(1, 24))
        .map(|r| r.total_machine_ms)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();

    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "summary": summary,
                "records": all_records.iter().rev().take(args.last).cloned().collect::<Vec<_>>(),
            }))?
        );
    } else {
        println!(
            "{}",
            render_perf_report(&summary, &recent_totals, ui.stdout_color)
        );
    }
    Ok(())
}

pub fn run_undo_flow(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &UndoArgs,
    cli: &Cli,
    ui: UiContext,
) -> anyhow::Result<()> {
    if args.dry_run {
        let Some(report) = peek_last_undo_batch(state_dir)? else {
            if cli.json {
                println!("{{\"dry_run\": true, \"batch\": null}}");
            } else {
                println!("Nothing to undo (history is empty).");
            }
            return Ok(());
        };
        emit_history_warnings(&report.history_warnings, cli, ui);
        let batch = &report.batch;
        if cli.json {
            let mut out = json!({
                "dry_run": true,
                "batch": batch
            });
            if !report.history_warnings.is_empty() {
                out["history_warnings"] = json!(report.history_warnings);
            }
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            let src = batch
                .source
                .as_deref()
                .map(|s| format!(" via {s}"))
                .unwrap_or_default();
            println!(
                "{} Would revert {} item(s) from batch {}{src}:",
                style::amber(ui.stdout_color, "⚠ dry-run:"),
                batch.items.len(),
                short_id(&batch.batch_id)
            );
            for item in &batch.items {
                println!("  - {}", sanitize_display_text(&item.description));
            }
        }
        return Ok(());
    }

    let tw = TaskwarriorClient::default();
    let Some(report) = tw.undo_last_batch(state_dir)? else {
        if cli.json {
            println!("{{\"undone\": null}}");
        } else {
            println!("Nothing to undo (history is empty).");
        }
        return Ok(());
    };
    emit_history_warnings(&report.history_warnings, cli, ui);

    let ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, false);
    sync_markdown_warn(&ctx, &tw, cli, ui);

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        let undone = &report.batch;
        let src = undone
            .source
            .as_deref()
            .map(|s| format!(" via {s}"))
            .unwrap_or_default();
        let reverted_count = undone.items.iter().filter(|i| i.warning.is_none()).count();
        let skipped_count = undone.items.len().saturating_sub(reverted_count);
        if skipped_count == 0 {
            println!(
                "{} Reverted {} item(s) from batch {}{src}:",
                style::green(ui.stdout_color, "✓"),
                reverted_count,
                short_id(&undone.batch_id)
            );
        } else {
            println!(
                "{} Reverted {} of {} item(s) from batch {}{src} ({skipped_count} non-reversible):",
                style::amber(ui.stdout_color, "⚠"),
                reverted_count,
                undone.items.len(),
                short_id(&undone.batch_id)
            );
        }
        for item in &undone.items {
            println!("  - {}", sanitize_display_text(&item.description));
            if let Some(ref warn) = item.warning {
                println!(
                    "    {} {}",
                    style::amber(ui.stdout_color, "⚠"),
                    sanitize_display_text(warn)
                );
            }
        }
    }
    Ok(())
}

/// Print undo-history damage on stderr in human mode. In `--json` mode stderr stays quiet and
/// the `history_warnings` field carries the same text.
fn emit_history_warnings(warnings: &[String], cli: &Cli, ui: UiContext) {
    if cli.json {
        return;
    }
    for warn in warnings {
        eprintln!(
            "{} {}",
            style::amber(ui.color, "⚠ undo history:"),
            sanitize_display_text(warn)
        );
    }
}

pub fn run_context_flow(
    cfg: &Config,
    state_dir: &Path,
    cwd: &Path,
    args: &ContextArgs,
    cli: &Cli,
    ui: UiContext,
) -> anyhow::Result<()> {
    let ctx = resolve_context(cfg, cwd, state_dir, cli.project.as_deref(), false, false);
    emit_context_warning(&ctx, cli, ui);
    let scope_project = if args.all {
        None
    } else {
        ctx.project.as_deref()
    };
    let tw = TaskwarriorClient::default();
    let brief = build_project_brief(
        &tw,
        scope_project,
        &ctx.finding_tag,
        !args.no_findings,
        args.findings_limit,
    )?;

    if cli.json || args.format == ContextFormat::Json {
        println!("{}", serde_json::to_string_pretty(&brief)?);
    } else {
        print!("{}", render_brief_markdown(&brief));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_view_action_with_task_warnings_is_reported_as_a_warning() {
        use crate::taskwarrior::{CommittedItem, CommittedKind};
        use crate::ui::views::Severity;
        let item = |warning: Option<&str>| CommittedItem {
            kind: CommittedKind::Snooze,
            id: Some(3),
            uuid: None,
            description: "Write intro".into(),
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
            annotation: None,
            warning: warning.map(str::to_string),
            prior_state: None,
        };
        let batch = |items| UndoBatch {
            batch_id: "b".into(),
            timestamp: Utc::now(),
            source: None,
            project: None,
            finding_tag: "finding".into(),
            items,
        };
        let clean = action_status(&batch(vec![item(None)]), "deferred".into());
        assert_eq!(clean, StatusMessage::information("deferred"));
        let warned = action_status(
            &batch(vec![item(Some("annotation failed"))]),
            "deferred".into(),
        );
        assert_eq!(warned.severity, Severity::Warning);
        assert_eq!(warned.text, "deferred (annotation failed)");
    }

    #[test]
    fn parses_cooldown_durations_and_relative_dates() {
        assert_eq!(parse_cooldown_secs("60m").unwrap(), 3600);
        assert_eq!(parse_cooldown_secs("2h").unwrap(), 7200);
        assert_eq!(parse_cooldown_secs("45s").unwrap(), 45);
        assert_eq!(parse_cooldown_secs("30").unwrap(), 1800);
        assert_eq!(parse_cooldown_secs("0").unwrap(), 0);

        let d = resolve_cli_date("tomorrow", "23:59:59").unwrap();
        assert!(d.ends_with("T23:59:59"));
        let w = resolve_cli_date("+7d", "09:00:00").unwrap();
        assert!(w.ends_with("T09:00:00"));
        let wk = resolve_cli_date("+2w", "09:00:00").unwrap();
        assert!(wk.ends_with("T09:00:00"));
    }

    #[test]
    fn local_task_matcher_ranks_exact_and_token_matches() {
        let tasks = vec![
            TwTask {
                id: Some(1),
                uuid: "11111111-1111-4111-8111-111111111111".into(),
                description: "Refactor parser".into(),
                status: "pending".into(),
                project: None,
                due: None,
                wait: None,
                scheduled: None,
                start: None,
                entry: None,
                end: None,
                modified: None,
                priority: None,
                tags: vec![],
                annotations: vec![],
                depends: vec![],
                urgency: Some(1.0),
            },
            TwTask {
                id: Some(2),
                uuid: "22222222-2222-4222-8222-222222222222".into(),
                description: "Benchmark RoPE kernels".into(),
                status: "pending".into(),
                project: None,
                due: None,
                wait: None,
                scheduled: None,
                start: None,
                entry: None,
                end: None,
                modified: None,
                priority: Some("H".into()),
                tags: vec!["perf".into()],
                annotations: vec![],
                depends: vec![],
                urgency: Some(5.0),
            },
        ];
        let matched = rank_local_task_matches(&tasks, "rope");
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].id, Some(2));
    }

    /// Fresh Taskwarrior store under `tmp`: `(client, state_dir)`.
    fn isolated_store(tmp: &tempfile::TempDir) -> (TaskwarriorClient, std::path::PathBuf) {
        let taskrc = tmp.path().join("taskrc");
        let data = tmp.path().join("data");
        fs::create_dir_all(&data).unwrap();
        fs::write(&taskrc, format!("data.location={}\n", data.display())).unwrap();
        let tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);
        (tw, tmp.path().join("state"))
    }

    fn new_todo(
        description: &str,
        priority: Option<Priority>,
        wait: Option<&str>,
    ) -> StructuredItem {
        StructuredItem {
            kind: ItemKind::Todo,
            description: description.into(),
            target: None,
            project: None,
            due: None,
            wait: wait.map(ToString::to_string),
            priority,
            tags: vec!["keep".into()],
        }
    }

    /// An isolated store whose newest undo batch is `earlier_batch_id`.
    struct ViewHarness<'a> {
        tw: &'a TaskwarriorClient,
        state: &'a Path,
        opts: &'a CommitOptions,
        earlier_batch_id: &'a str,
    }

    /// Apply `action` from `view`, check that it is the batch `undo` would act on, undo it, and
    /// check that the earlier batch is on top again. Returns the task as it was right after the
    /// action and after the undo.
    fn act_then_undo(
        h: &ViewHarness<'_>,
        view: &str,
        uuid: &str,
        action: &ViewAction,
        expected_label: &str,
    ) -> (TwTask, TwTask) {
        let (tw, state, opts, earlier_batch_id) = (h.tw, h.state, h.opts, h.earlier_batch_id);
        let before = tw.fetch_task(uuid).unwrap().unwrap();
        let batch = apply_view_action(tw, state, opts, view, &before, action).unwrap();
        assert_eq!(batch.items.len(), 1);
        assert_eq!(batch.items[0].warning, None, "{action:?}");

        let peeked = peek_last_undo_batch(state).unwrap().unwrap().batch;
        assert_eq!(
            peeked.batch_id, batch.batch_id,
            "{action:?} was not recorded"
        );
        assert_eq!(
            peeked.source.as_deref(),
            Some(format!("{view} {expected_label}").as_str())
        );
        assert_eq!(peeked.items[0].uuid.as_deref(), Some(uuid));
        assert_eq!(peeked.items[0].description, before.description);

        let changed = tw.fetch_task(uuid).unwrap().unwrap();
        let undone = tw.undo_last_batch(state).unwrap().unwrap();
        assert_eq!(undone.batch.batch_id, batch.batch_id);
        let restored = tw.fetch_task(uuid).unwrap().unwrap();
        let top = peek_last_undo_batch(state).unwrap().unwrap().batch;
        assert_eq!(
            top.batch_id, earlier_batch_id,
            "undo touched the earlier batch"
        );
        (changed, restored)
    }

    #[test]
    fn today_and_triage_actions_are_recorded_and_undo_reverts_exactly_them() {
        if !crate::taskwarrior::task_available_for_tests(
            "today_and_triage_actions_are_recorded_and_undo_reverts_exactly_them",
        ) {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let (tw, state) = isolated_store(&tmp);
        let opts = CommitOptions {
            default_project: Some("views".into()),
            ..Default::default()
        };
        // Targets are created without recording, so the only history is the earlier capture.
        let plain = tw
            .commit_item(&new_todo("Plain target", Some(Priority::L), None), &opts)
            .unwrap()
            .uuid
            .unwrap();
        let waited = tw
            .commit_item(&new_todo("Waited target", None, Some("2020-01-02")), &opts)
            .unwrap()
            .uuid
            .unwrap();
        let earlier = tw
            .commit_batch_with_source(
                &[new_todo("Earlier capture", None, None)],
                &opts,
                &state,
                Some("record"),
            )
            .unwrap();
        let earlier_uuid = earlier.items[0].uuid.clone().unwrap();
        let harness = ViewHarness {
            tw: &tw,
            state: &state,
            opts: &opts,
            earlier_batch_id: &earlier.batch_id,
        };
        let run = |view: &str, uuid: &str, action: ViewAction, label: &str| {
            act_then_undo(&harness, view, uuid, &action, label)
        };
        let before_plain = tw.fetch_task(&plain).unwrap().unwrap();
        let before_waited = tw.fetch_task(&waited).unwrap().unwrap();
        assert!(before_waited.wait.is_some());

        // today: start, then stop (on an active task), annotate, snooze, delete.
        let (changed, restored) = run("today", &plain, ViewAction::ToggleActive, "start");
        assert!(changed.is_active());
        assert!(!restored.is_active());

        tw.start_task(&plain).unwrap();
        let (changed, restored) = run("today", &plain, ViewAction::ToggleActive, "stop");
        assert!(!changed.is_active());
        assert!(restored.is_active());
        tw.stop_task(&plain).unwrap();

        let note = "Checked with Ana";
        let (changed, restored) = run(
            "today",
            &plain,
            ViewAction::Annotate(note.into()),
            "annotate",
        );
        assert!(changed.annotations.iter().any(|a| a.description == note));
        assert!(restored.annotations.iter().all(|a| a.description != note));

        let until = Local::now().date_naive() + ChronoDuration::days(7);
        let (changed, restored) = run("today", &plain, ViewAction::Snooze { until }, "snooze");
        assert!(changed.is_waiting_now());
        assert_eq!(restored.wait, None);

        tw.start_task(&plain).unwrap();
        let active_before_delete = tw.fetch_task(&plain).unwrap().unwrap();
        let (changed, restored) = run("today", &plain, ViewAction::Delete, "delete");
        assert_eq!(changed.status, "deleted");
        assert_eq!(restored.status, "pending");
        assert_eq!(restored.start, active_before_delete.start);
        tw.stop_task(&plain).unwrap();

        // triage: promote, snooze over an existing wait, delete.
        let (changed, restored) = run("triage", &plain, ViewAction::Promote, "promote");
        assert_eq!(changed.priority.as_deref(), Some("H"));
        assert_eq!(restored.priority, before_plain.priority);
        assert_eq!(restored.tags, before_plain.tags);
        assert_eq!(restored.description, before_plain.description);

        let until = Local::now().date_naive() + ChronoDuration::days(30);
        let (changed, restored) = run("triage", &waited, ViewAction::Snooze { until }, "snooze");
        assert_ne!(changed.wait, before_waited.wait);
        assert_eq!(restored.wait, before_waited.wait);

        let (changed, restored) = run("triage", &waited, ViewAction::Delete, "delete");
        assert_eq!(changed.status, "deleted");
        assert_eq!(restored.status, "pending");
        assert_eq!(restored.wait, before_waited.wait);

        // The earlier capture was never touched.
        let earlier_task = tw.fetch_task(&earlier_uuid).unwrap().unwrap();
        assert_eq!(earlier_task.status, "pending");
    }
}
