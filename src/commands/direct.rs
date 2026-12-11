//! Direct CLI mutations, including interactive disambiguation for `done`.

use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;

use anyhow::bail;
use chrono::Local;

use super::{emit_context_warning, sync_markdown_warn};
use crate::cli::{Cli, DoneArgs, QuickAddArgs, QuickNoteArgs, resolve_cli_date};
use crate::config::Config;
use crate::context::{ResolvedContext, resolve_context};
use crate::notify::{send_notification, summarize_committed_items};
use crate::taskwarrior::{
    CommitOptions, DEFAULT_WAIT_TIME, ItemKind, Priority, StructuredItem, TaskwarriorClient,
    TwTask, UndoBatch, sanitize_tag, short_id, validate_task_identifier,
};
use crate::termination_requested;
use crate::text::tokenize_lower;
use crate::ui::views::render_permanent_receipt;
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
    cli: &Cli,
    ui: UiContext,
    notify_enabled: bool,
    sync_mirror: bool,
) -> anyhow::Result<()> {
    // The change is durable even if the caller has closed the output pipe.
    if sync_mirror {
        sync_markdown_warn(ctx, tw, cli, ui);
    }
    let (title, body) = summarize_committed_items(&batch.items, batch.project.as_deref());
    send_notification(notify_enabled, &title, &body);

    let receipt = if cli.json {
        serde_json::to_string_pretty(&batch.receipt_json()?)?
    } else {
        render_permanent_receipt(
            &batch.items,
            &ctx.finding_tag,
            None,
            Local::now(),
            ui.stdout_color,
        )
    };
    writeln!(io::stdout().lock(), "{receipt}")
        .map_err(|error| anyhow::anyhow!("Taskwarrior change applied. Receipt could not be written ({error}). Do not repeat the change."))?;
    crate::mark_work_completed();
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

fn create_item(
    item: StructuredItem,
    cfg: &Config,
    state_dir: &Path,
    ctx: &ResolvedContext,
    cli: &Cli,
    ui: UiContext,
    notify_enabled: bool,
) -> anyhow::Result<()> {
    let finding = item.kind == ItemKind::Finding;
    let explicit_global = item.project.as_deref() == Some("");
    let source = if finding { "note" } else { "add" };
    let opts = CommitOptions {
        default_project: if explicit_global {
            None
        } else {
            ctx.project.clone()
        },
        default_tags: if explicit_global {
            Vec::new()
        } else {
            ctx.default_tags.clone()
        },
        default_due_time: cfg.behavior.default_due_time.clone(),
        finding_tag: ctx.finding_tag.clone(),
        git_ref: if finding && !explicit_global && cfg.behavior.attach_git_context {
            ctx.git_ref.clone()
        } else {
            None
        },
        ..Default::default()
    };
    let tw = TaskwarriorClient::default();
    if termination_requested() {
        return Ok(());
    }
    let batch = tw.commit_batch_with_source(&[item], &opts, state_dir, Some(source))?;
    finish_change(&batch, ctx, &tw, cli, ui, notify_enabled, !explicit_global)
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

    create_item(item, cfg, state_dir, &ctx, cli, ui, notify_enabled)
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

    create_item(item, cfg, state_dir, &ctx, cli, ui, notify_enabled)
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
    let scope_project = ctx.query_scope(args.all)?.project();
    emit_context_warning(&ctx, cli, ui);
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
        let pending = tw.export_open_tasks(scope_project)?;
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
            writeln!(
                io::stderr().lock(),
                "{} Multiple tasks match `{}`:",
                style::cyan(ui.color, "?"),
                sanitize_display_text(&raw_query)
            )?;
            for (idx, t) in matches.iter().take(8).enumerate() {
                let id_str =
                    t.id.map(|n| format!("#{n}"))
                        .unwrap_or_else(|| format!("[{}]", short_id(&t.uuid)));
                writeln!(
                    io::stderr().lock(),
                    "  [{}] {}  {}",
                    idx + 1,
                    style::cyan(ui.color, &id_str),
                    sanitize_display_text(&t.description)
                )?;
            }
            write!(
                io::stderr().lock(),
                "Select task number [1-{}] (or Enter to cancel): ",
                matches.len().min(8)
            )?;
            io::stderr().flush()?;
            let choice = crate::read_prompt_line()?;
            let trimmed = choice.trim();
            if trimmed.is_empty() {
                writeln!(
                    io::stderr().lock(),
                    "{}",
                    style::dim(ui.color, "Cancelled.")
                )?;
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
                writeln!(
                    io::stderr().lock(),
                    "  {id_str}  {}",
                    sanitize_display_text(&t.description)
                )?;
            }
            if matches.len() > SHOWN {
                writeln!(
                    io::stderr().lock(),
                    "  … and {} more",
                    matches.len() - SHOWN
                )?;
            }
            bail!(
                "ambiguous query `{raw_query}` matched {} tasks; pass a task ID, or --first to complete the top match",
                matches.len()
            );
        }
    };

    let item = StructuredItem::complete(target_ident, None);
    let commit_opts = CommitOptions {
        default_project: ctx.project.clone(),
        finding_tag: ctx.finding_tag.clone(),
        ..Default::default()
    };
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

    finish_change(&batch, &ctx, &tw, cli, ui, notify_enabled, true)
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
