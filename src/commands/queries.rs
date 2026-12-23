//! Read commands and noninteractive output. Terminal actions are handled in `views`.

use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::bail;
use chrono::{Local, Utc};
use serde_json::json;

use super::{export_open_tasks_split, load_today_tasks, views};
use crate::application::workspace::emit_context_warning;
use crate::application::{CaptureOutput, CaptureRequest};
use crate::cli::{
    ContextArgs, ContextFormat, DigestArgs, FindingsArgs, PerfArgs, StatusArgs, TodayArgs,
    TriageArgs, lookback_cutoff,
};
use crate::config::Config;
use crate::context::{
    ResolvedContext, build_project_brief, render_brief_markdown, resolve_context,
};
use crate::domain::{CommitOptions, sanitize_tag};
use crate::perf::presentation::render_perf_report;
use crate::perf::{PerfLog, load_perf_log, select_perf_records, summarize_selected};
use crate::recovery::inbox::count_entries;
use crate::recovery::inbox_hint;
use crate::recovery::store::count_failed_captures;
use crate::state::ensure_private_dir;
use crate::taskwarrior::{TaskwarriorClient, retry_alone, short_id};
use crate::text::search::{FindingFilter, SearchQuery, branch_of_git_ref};
use crate::toggle::{RecordingNow, current_recording};
use crate::ui::views::{
    DigestReport, RenderEnv, printed_document, render_digest_markdown, render_findings_table,
    render_today_list,
};
use crate::ui::{UiContext, count_noun, sanitize_display_text, style, warning_row};
use views::View;

pub fn run_today_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &TodayArgs,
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
    emit_context_warning(&ctx, mode, ui);
    let scope_label = scope_project.unwrap_or("all projects");
    let tw = TaskwarriorClient::default();

    let (tasks, waiting_count) = load_today_tasks(&tw, scope_project)?;
    if mode.json {
        let active_count = tasks.iter().filter(|t| t.is_active()).count();
        writeln!(
            io::stdout().lock(),
            "{}",
            crate::text::to_json_pretty(&json!({
                "scope": scope_label,
                "active_count": active_count,
                "waiting_count": waiting_count,
                "ready": tasks,
                "failed_captures": count_failed_captures(state_dir),
            }))?
        )?;
        return Ok(());
    }

    // The list is this command's output: with stdout redirected it is printed, not shown in
    // the interactive view.
    if !ui.interactive_lists || tasks.is_empty() {
        let lines = render_today_list(
            &tasks,
            waiting_count,
            scope_label,
            scope_project.is_none(),
            RenderEnv::stdout(ui),
        );
        writeln!(io::stdout().lock(), "{}", lines.join("\n"))?;
        print_inbox_hint(state_dir, "", ui)?;
        return Ok(());
    }

    let view_opts = CommitOptions::for_existing(cfg, &ctx, scope_project);
    let view = View::Today {
        all: scope_project.is_none(),
        waiting: waiting_count,
        inbox: count_failed_captures(state_dir) + count_entries(state_dir),
    };
    let writes = views::ViewWrites {
        scope: scope_project,
        tw: &tw,
        state_dir,
        opts: &view_opts,
        single_active: cfg.behavior.single_active,
    };
    let session = views::interact(tasks, view, writes, ui)?;
    let modified = session.modified;
    let finished = session.finish(view, ui);
    // After the summary, so the Markdown mirror never delays it.
    if modified {
        super::sync_markdown_and_report(&ctx, &tw, mode, ui);
    }
    finished?;
    print_inbox_hint(state_dir, "", ui)?;
    Ok(())
}

/// Say on stdout that captures wait in the inbox, if any do; amber when one of them failed.
fn print_inbox_hint(state_dir: &Path, indent: &str, ui: UiContext) -> io::Result<()> {
    let failed = count_failed_captures(state_dir);
    let Some(hint) = inbox_hint(failed + count_entries(state_dir)) else {
        return Ok(());
    };
    let env = RenderEnv::stdout(ui);
    let mark = if failed > 0 {
        style::amber(env.color, "⚠")
    } else {
        style::cyan(env.color, "◆")
    };
    let row = env.hanging(&format!("{indent}{mark} "), &hint);
    writeln!(io::stdout().lock(), "{row}")
}

pub fn run_triage_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &TriageArgs,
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
    emit_context_warning(&ctx, mode, ui);
    let scope_label = scope_project.unwrap_or("all projects");
    let tw = TaskwarriorClient::default();

    let now = Utc::now();
    let stale_threshold = i64::try_from(args.stale_days)?;
    let pending = tw.export_tasks(scope_project, Some("pending"), None)?;
    let mut stale: Vec<_> = pending
        .into_iter()
        .filter(|t| !t.is_waiting_at(now) && !t.is_active())
        .filter_map(|t| {
            let days = t.untouched_days(now)?;
            (days >= stale_threshold).then_some((days, t))
        })
        .collect();
    stale.sort_by_key(|(days, _)| std::cmp::Reverse(*days));

    if mode.json {
        writeln!(
            io::stdout().lock(),
            "{}",
            crate::text::to_json_pretty(&json!({
                "scope": scope_label,
                "stale_days": args.stale_days,
                "count": stale.len(),
                "tasks": stale.iter().map(|(_, t)| t).collect::<Vec<_>>(),
            }))?
        )?;
        return Ok(());
    }

    if stale.is_empty() {
        let nothing = format!(
            "No open task in {} has been untouched for {} or more.",
            sanitize_display_text(scope_project.unwrap_or("any project")),
            count_noun(usize::try_from(args.stale_days)?, "day", "days"),
        );
        let all = if scope_project.is_none() {
            " --all"
        } else {
            ""
        };
        let next = format!("See every open task with `taskvoice today{all}`.");
        let env = RenderEnv::stdout(ui);
        let (nothing, next) = (env.hanging("", &nothing), env.hanging("", &next));
        writeln!(io::stdout().lock(), "{nothing}\n{next}")?;
        return Ok(());
    }

    // The list is this command's output: with stdout redirected it is printed, not shown in
    // the interactive view.
    if !ui.interactive_lists {
        writeln!(
            io::stdout().lock(),
            "{} untouched for {} or more in {scope_label}:",
            count_noun(stale.len(), "open task", "open tasks"),
            count_noun(usize::try_from(args.stale_days)?, "day", "days"),
        )?;
        for (days, t) in &stale {
            let id_str =
                t.id.map(|n| format!("#{n}"))
                    .unwrap_or_else(|| format!("[{}]", short_id(&t.uuid)));
            writeln!(
                io::stdout().lock(),
                "  {id_str:<5} ({days}d) {}",
                sanitize_display_text(&t.description)
            )?;
        }
        return Ok(());
    }

    let view_opts = CommitOptions::for_existing(cfg, &ctx, scope_project);
    let view = View::Triage;
    let stale = stale.into_iter().map(|(_, t)| t).collect();
    let writes = views::ViewWrites {
        scope: scope_project,
        tw: &tw,
        state_dir,
        opts: &view_opts,
        single_active: cfg.behavior.single_active,
    };
    let session = views::interact(stale, view, writes, ui)?;
    let modified = session.modified;
    let finished = session.finish(view, ui);
    // After the summary, so the Markdown mirror never delays it.
    if modified {
        super::sync_markdown_and_report(&ctx, &tw, mode, ui);
    }
    finished?;
    Ok(())
}

pub fn run_findings_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &FindingsArgs,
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
    emit_context_warning(&ctx, mode, ui);
    let scope_label = scope_project.unwrap_or("all projects");

    // The same search and filters as the MCP `search_findings` tool. A query without words is
    // an error, never "everything".
    let query = if args.query.is_empty() {
        None
    } else {
        Some(SearchQuery::parse(&args.query.join(" "))?)
    };
    let filter = findings_filter(args, &ctx)?;

    let tw = TaskwarriorClient::default();
    let mut findings = tw.export_tasks(scope_project, Some("completed"), Some(&ctx.finding_tag))?;
    findings.retain(|f| filter.matches(f) && query.as_ref().is_none_or(|q| q.matches_task(f)));

    findings.sort_by(|a, b| {
        let ta = a.end.as_deref().or(a.entry.as_deref()).unwrap_or("");
        let tb = b.end.as_deref().or(b.entry.as_deref()).unwrap_or("");
        tb.cmp(ta)
    });
    findings.truncate(args.limit);

    if mode.json {
        writeln!(
            io::stdout().lock(),
            "{}",
            crate::text::to_json_pretty(&findings)?
        )?;
    } else if findings.is_empty() && (query.is_some() || filter != FindingFilter::default()) {
        let nothing = format!(
            "No finding in {} matches{}. `taskvoice findings{}` lists all of them.",
            sanitize_display_text(scope_label),
            if query.is_some() {
                format!(" “{}”", sanitize_display_text(&args.query.join(" ")))
            } else {
                " these filters".to_string()
            },
            if scope_project.is_none() {
                " --all"
            } else {
                ""
            }
        );
        let nothing = RenderEnv::stdout(ui).hanging("", &nothing);
        writeln!(io::stdout().lock(), "{nothing}")?;
    } else {
        writeln!(
            io::stdout().lock(),
            "{}",
            render_findings_table(
                &findings,
                scope_label,
                &ctx.finding_tag,
                scope_project.is_none(),
                args.verbose,
                query.as_ref(),
                RenderEnv::stdout(ui)
            )
        )?;
    }
    Ok(())
}

/// The `--tag`, `--since`, `--until` and `--branch` filters of `findings`. A bare `--branch`
/// means the branch the repository is on now.
fn findings_filter(args: &FindingsArgs, ctx: &ResolvedContext) -> anyhow::Result<FindingFilter> {
    let tags = args
        .tag
        .iter()
        .map(|raw| sanitize_tag(raw).ok_or_else(|| anyhow::anyhow!("invalid tag `{raw}`")))
        .collect::<anyhow::Result<Vec<_>>>()?;
    if let (Some(since), Some(until)) = (args.since, args.until)
        && since > until
    {
        bail!("--since {since} is after --until {until}, so no finding could match");
    }
    let branch = match args.branch.as_deref().map(str::trim) {
        None => None,
        Some("") => {
            // A detached `HEAD` matches findings annotated with its bare commit, as written.
            let reference = ctx
                .git_ref
                .branch()
                .map(str::to_owned)
                .or_else(|| ctx.git_ref.resolve());
            let current = reference.as_deref().and_then(branch_of_git_ref);
            let Some(current) = current else {
                bail!("`--branch` without a name needs a Git branch here; pass `--branch=NAME`");
            };
            Some(current.to_string())
        }
        Some(name) => Some(name.to_string()),
    };
    Ok(FindingFilter {
        tags,
        since: args.since,
        until: args.until,
        branch,
    })
}

pub fn run_status_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &StatusArgs,
) -> anyhow::Result<()> {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        ..
    } = request;
    let CaptureOutput { mode, ui, .. } = output;
    let cooldown = args
        .cooldown
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs);

    // Fast path for shell chpwd hooks: within the cooldown, this folder (with the same `-p` and
    // `--no-project`) stays quiet without running `git` or `task` at all.
    let stamps_dir = state_dir.join("status_cooldown");
    let folder_stamp = cooldown.map(|_| {
        let key = (cwd, explicit_project, cfg.behavior.auto_detect_repo);
        stamps_dir.join(format!("dir-{:016x}.stamp", stamp_key(key)))
    });
    if let (Some(window), Some(path)) = (cooldown, &folder_stamp)
        && stamp_is_fresh(path, window)
    {
        return Ok(());
    }

    let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, false);
    let scope_project = ctx.query_scope(false)?.project();
    if !args.oneline {
        emit_context_warning(&ctx, mode, ui);
    }
    let json_scope = scope_project.unwrap_or("global");
    let shown_scope = scope_project.unwrap_or("all projects");

    // Another folder of the same scope showed the status within the cooldown: skip `task`.
    // The key includes the complete optional scope even on case-insensitive filesystems.
    let scope_stamp =
        cooldown.map(|_| stamps_dir.join(format!("scope-{:016x}.stamp", stamp_key(scope_project))));
    if let (Some(window), Some(path)) = (cooldown, &scope_stamp)
        && stamp_is_fresh(path, window)
    {
        if let Some(folder) = &folder_stamp {
            write_stamp(folder, &stamps_dir);
        }
        return Ok(());
    }

    let tw = TaskwarriorClient::default();
    let now = Utc::now();
    let (ready_tasks, waiting) = export_open_tasks_split(&tw, scope_project, now)?;
    let failed_captures = count_failed_captures(state_dir);
    let inbox = count_entries(state_dir);
    // One number for the person: `taskvoice inbox` lists both kinds.
    let captures = failed_captures + inbox;
    let recording = current_recording(state_dir);

    let mut active = 0usize;
    let mut overdue = 0usize;
    let ready = ready_tasks.len();
    let mut stale = 0usize;

    for t in &ready_tasks {
        if t.is_active() {
            active += 1;
        }
        if t.is_overdue_at(now) {
            overdue += 1;
        }
        if !t.is_active() && t.untouched_days(now).is_some_and(|d| d >= 14) {
            stale += 1;
        }
    }

    for path in [&scope_stamp, &folder_stamp].into_iter().flatten() {
        write_stamp(path, &stamps_dir);
    }

    if mode.json {
        writeln!(
            io::stdout().lock(),
            "{}",
            crate::text::to_json_pretty(&json!({
                "scope": json_scope,
                "active": active,
                "overdue": overdue,
                "ready": ready,
                "stale": stale,
                "waiting": waiting,
                "failed_captures": failed_captures,
                "inbox": inbox,
                "recording": RecordingNow::json(recording.as_ref()),
            }))?
        )?;
        return Ok(());
    }

    if args.oneline {
        if cooldown.is_some()
            && active == 0
            && overdue == 0
            && ready == 0
            && captures == 0
            && recording.is_none()
        {
            return Ok(());
        }
        let mut parts = Vec::new();
        if recording.is_some() {
            parts.push(style::red(ui.stdout_color, "● recording"));
        }
        if active > 0 {
            parts.push(style::green(ui.stdout_color, &format!("▶ {active} active")));
        }
        if overdue > 0 {
            parts.push(style::red(ui.stdout_color, &format!("{overdue} overdue")));
        }
        parts.push(style::cyan(ui.stdout_color, &format!("{ready} open")));
        if stale > 0 {
            parts.push(style::amber(ui.stdout_color, &format!("{stale} untouched")));
        }
        if waiting > 0 {
            parts.push(style::muted(ui.stdout_color, &format!("{waiting} waiting")));
        }
        if captures > 0 {
            let shown = format!("{captures} in inbox (taskvoice inbox)");
            parts.push(if failed_captures > 0 {
                style::amber(ui.stdout_color, &format!("⚠ {shown}"))
            } else {
                style::cyan(ui.stdout_color, &shown)
            });
        }
        writeln!(
            io::stdout().lock(),
            "{} {}",
            style::purple(ui.stdout_color, &format!("[{shown_scope}]")),
            parts.join(" · ")
        )?;
        return Ok(());
    }

    writeln!(
        io::stdout().lock(),
        "{} {}",
        style::cyan(ui.stdout_color, "◆ taskvoice status"),
        style::purple(ui.stdout_color, &format!("[{shown_scope}]"))
    )?;
    writeln!(io::stdout().lock(), "  active:  {active}")?;
    writeln!(io::stdout().lock(), "  overdue: {overdue}")?;
    writeln!(io::stdout().lock(), "  open:    {ready}")?;
    writeln!(io::stdout().lock(), "  waiting: {waiting}")?;
    writeln!(
        io::stdout().lock(),
        "  untouched for 14 days or more: {stale}"
    )?;
    if let Some(rec) = &recording {
        let since = rec.since.with_timezone(&Local).format("%H:%M");
        let project = rec
            .project
            .as_deref()
            .map(|p| format!(" for {}", sanitize_display_text(p)))
            .unwrap_or_default();
        writeln!(
            io::stdout().lock(),
            "  {} recording{project} since {since} (taskvoice toggle stops it)",
            style::red(ui.stdout_color, "●")
        )?;
    }
    print_inbox_hint(state_dir, "  ", ui)?;
    Ok(())
}

/// The file name key of a `status --cooldown` stamp. A compiler change can invalidate these
/// short-lived stamps harmlessly.
fn stamp_key(key: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish()
}

fn stamp_is_fresh(path: &Path, window: Duration) -> bool {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
        .is_some_and(|elapsed| elapsed < window)
}

/// Folder stamps not touched for this long are removed when a stamp is written, so visiting
/// many folders does not leave a file for each of them forever. A longer cooldown then only
/// loses the fast path: the scope stamp still applies.
const FOLDER_STAMP_KEEP: Duration = Duration::from_secs(24 * 60 * 60);

fn write_stamp(path: &Path, dir: &Path) {
    let _ = ensure_private_dir(dir);
    let _ = fs::write(path, Utc::now().to_rfc3339());
    if path
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with("dir-"))
        && let Ok(entries) = fs::read_dir(dir)
    {
        for entry in entries.flatten() {
            let stale = entry.file_name().to_string_lossy().starts_with("dir-")
                && !stamp_is_fresh(&entry.path(), FOLDER_STAMP_KEEP);
            if stale {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

pub async fn run_digest_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &DigestArgs,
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
    emit_context_warning(&ctx, mode, ui);
    let scope_label = scope_project.unwrap_or("all projects");
    let tw = TaskwarriorClient::default();

    let cutoff = lookback_cutoff(args.since)?;

    // Completed since the cutoff (newest first) and pending tasks, read at the same time.
    let (since_cutoff, pending) = std::thread::scope(|threads| {
        let pending = threads.spawn(|| tw.export_tasks(scope_project, Some("pending"), None));
        let since_cutoff = tw.export_completed_since(scope_project, None, cutoff);
        let pending = pending
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        (since_cutoff, pending)
    });
    let since_cutoff = retry_alone(since_cutoff, || {
        tw.export_completed_since(scope_project, None, cutoff)
    });
    let pending = retry_alone(pending, || {
        tw.export_tasks(scope_project, Some("pending"), None)
    });
    let (findings, completed): (Vec<_>, Vec<_>) = since_cutoff?
        .into_iter()
        .partition(|task| task.tags.iter().any(|t| t == &ctx.finding_tag));

    let now = Utc::now();
    let pending = pending?;
    let active_count = pending.iter().filter(|t| t.is_active()).count();
    let ready_count = pending.iter().filter(|t| !t.is_waiting_at(now)).count();
    let stale_count = pending
        .iter()
        .filter(|t| {
            !t.is_waiting_at(now)
                && !t.is_active()
                && t.untouched_days(now).is_some_and(|d| d >= 14)
        })
        .count();

    // The digest is useful without its summary: an unavailable LLM costs only the summary.
    let (summary, summary_warning) =
        if args.summarize && (!completed.is_empty() || !findings.is_empty()) {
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
                        "no summary: {}. The digest is shown without it",
                        sanitize_display_text(&format!("{err:#}"))
                    )),
                ),
            }
        } else {
            (None, None)
        };

    if mode.json {
        writeln!(
            io::stdout().lock(),
            "{}",
            crate::text::to_json_pretty(&json!({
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
        )?;
    } else {
        let digest = render_digest_markdown(&DigestReport {
            completed: &completed,
            findings: &findings,
            active_count,
            ready_count,
            stale_count,
            scope: scope_label,
            since_days: args.since,
            finding_tag: &ctx.finding_tag,
            summary: summary.as_deref(),
        });
        write!(io::stdout().lock(), "{}", printed_document(&digest, ui))?;
        if let Some(warning) = &summary_warning {
            let _ = writeln!(io::stderr().lock(), "{}", warning_row(warning, ui.color));
        }
    }
    Ok(())
}

async fn summarize_digest(
    cfg: &Config,
    payload: &str,
    scope_label: &str,
) -> anyhow::Result<String> {
    let llm = crate::providers::Providers::new(cfg)?.llm;
    let (text, _) = llm
        .answer_question(crate::llm::AnswerPrompt {
            question: "Synthesize a crisp 3-5 bullet weekly lab-meeting summary highlighting shipped work, key experimental findings/dead ends, and any stalled open items.",
            context_json: payload,
            scope_label,
            now: Local::now(),
        })
        .await?;
    Ok(text)
}

pub fn run_perf_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &PerfArgs,
) -> anyhow::Result<()> {
    let CaptureRequest { state_dir, .. } = request;
    let CaptureOutput { mode, ui, .. } = output;
    let cutoff = args.since.map(lookback_cutoff).transpose()?;
    let PerfLog { records, newer } = load_perf_log(state_dir);
    let selected = select_perf_records(&records, cutoff, (args.last > 0).then_some(args.last));
    let summary = summarize_selected(&selected);
    if newer > 0 && !mode.json {
        let missing = format!(
            "{} by a newer taskvoice not included",
            count_noun(newer, "record written", "records written")
        );
        eprintln!("{}", warning_row(&missing, ui.color));
    }
    let text = if mode.json {
        let mut doc = json!({
            "summary": summary,
            "records": selected,
        });
        if newer > 0 {
            doc["newer_records_not_included"] = json!(newer);
        }
        crate::text::to_json_pretty(&doc)?
    } else {
        let recent_totals: Vec<_> = selected
            .iter()
            .take(24)
            .rev()
            .map(|r| r.total_machine_ms)
            .collect();
        render_perf_report(&summary, &recent_totals, RenderEnv::stdout(ui))
    };
    writeln!(io::stdout().lock(), "{text}")?;
    Ok(())
}

pub fn run_context_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &ContextArgs,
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
    if args.repo_only && ctx.repo_root.is_none() {
        return Ok(());
    }
    let scope_project = ctx.query_scope(args.all)?.project();
    emit_context_warning(&ctx, mode, ui);
    let tw = TaskwarriorClient::default();
    let brief = build_project_brief(
        &tw,
        scope_project,
        &ctx.finding_tag,
        !args.no_findings,
        args.findings_limit,
        args.limit,
    )?;

    if mode.json || args.format == ContextFormat::Json {
        writeln!(
            io::stdout().lock(),
            "{}",
            crate::text::to_json_pretty(&brief)?
        )?;
    } else {
        let document = printed_document(&render_brief_markdown(&brief), ui);
        write!(io::stdout().lock(), "{document}")?;
    }
    Ok(())
}
