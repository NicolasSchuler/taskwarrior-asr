//! `taskvoice pause` and `taskvoice resume`: a note on where you left off in a project, kept in
//! [`crate::pause`], shown again with the task you were on and what changed since.
//!
//! `pause` reads the project's started tasks (one `task` run) and the commit (one `git` run).
//! `resume` reads those tasks again, letting Taskwarrior renumber first so the numbers it shows
//! are the ones `task list` uses next, then the project's tasks changed since the pause, and
//! counts the commits since then. Neither changes a task, and the note goes nowhere else.

use std::collections::HashSet;
use std::io::{self, IsTerminal, Read, Write};

use anyhow::{Context as _, anyhow, bail};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::json;

use super::undo::time_ago;
use crate::application::workspace::emit_context_warning;
use crate::application::{CaptureOutput, CaptureRequest};
use crate::cli::{PauseArgs, ResumeArgs};
use crate::context::{ResolvedContext, commits_since, resolve_context};
use crate::domain::{TW_UTC_FORMAT, TwTask};
use crate::pause::{self, PauseNote, PausedTask};
use crate::taskwarrior::TaskwarriorClient;
use crate::ui::views::{RenderEnv, wrap_prose};
use crate::ui::{sanitize_display_text, style};

/// Most tasks named per kind of change in `resume`'s text; JSON has them all.
const NAMED_PER_CHANGE: usize = 3;

pub fn run_pause_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &PauseArgs,
) -> anyhow::Result<()> {
    let CaptureRequest {
        cfg,
        state_dir,
        cwd,
        explicit_project,
        ..
    } = request;
    let CaptureOutput { mode, ui, .. } = output;
    let note = pause::clean_note(&read_note(&args.note)?)?;
    let ctx = resolve_context(cfg, cwd, state_dir, explicit_project, false, false);
    emit_context_warning(&ctx, mode, ui);
    let project = paused_project(&ctx)?;

    let tw = TaskwarriorClient::default();
    let active = tw
        .export_active(project)?
        .into_iter()
        .map(|task| PausedTask {
            uuid: task.uuid,
            description: task.description,
        })
        .collect();
    let record = PauseNote {
        project: project.to_owned(),
        note,
        paused_at: Utc::now(),
        repo_root: ctx.repo_root.clone(),
        branch: ctx.git_ref.branch().map(str::to_owned),
        commit: ctx.git_ref.commit().map(str::to_owned),
        active,
    };
    pause::save(state_dir, &record)?;

    let mut out = io::stdout().lock();
    if mode.json {
        writeln!(
            out,
            "{}",
            crate::text::to_json(&json!({ "paused": record }))?
        )?;
        return Ok(());
    }
    let color = ui.stdout_color;
    let env = RenderEnv::stdout(ui);
    let header = format!(
        "{} {}{}",
        style::bold(color, "Paused"),
        style::purple(color, &sanitize_display_text(&record.project)),
        style::muted(color, &git_label(&record))
    );
    writeln!(out, "{}", wrap_prose(&header, env.width, 0))?;
    for line in record.note.lines() {
        writeln!(out, "{}", env.hanging("  ", &sanitize_display_text(line)))?;
    }
    for task in &record.active {
        let task = format!("You were on {}", sanitize_display_text(&task.description));
        writeln!(out, "{}", env.hanging("  ", &task))?;
    }
    let next = "`taskvoice resume` shows this when you come back.";
    writeln!(out, "{}", env.hanging("  ", next))?;
    Ok(())
}

pub fn run_resume_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &ResumeArgs,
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
    let project = paused_project(&ctx)?;
    let mut out = io::stdout().lock();

    let Some(note) = pause::load(state_dir, project)? else {
        if mode.json {
            writeln!(
                out,
                "{}",
                crate::text::to_json(&json!({ "project": project, "pause": null }))?
            )?;
        } else {
            let nothing = format!(
                "Nothing paused in {}. Before you switch, save a note with `taskvoice pause \"what comes next\"`.",
                sanitize_display_text(project)
            );
            writeln!(out, "{}", RenderEnv::stdout(ui).hanging("", &nothing))?;
        }
        return Ok(());
    };

    let report = read_report(&TaskwarriorClient::default(), &ctx, &note)?;
    let cleared = args.clear && pause::remove(state_dir, project)?;
    if mode.json {
        writeln!(
            out,
            "{}",
            crate::text::to_json(&json!({
                "project": project,
                "pause": note,
                "tasks": report.tasks,
                "since": report.since,
                "cleared": cleared,
            }))?
        )?;
        return Ok(());
    }
    for line in render_resume(&note, &report, cleared, RenderEnv::stdout(ui)) {
        writeln!(out, "{line}")?;
    }
    Ok(())
}

/// The note from the arguments, or from standard input when it is piped.
fn read_note(words: &[String]) -> anyhow::Result<String> {
    if !words.is_empty() {
        return Ok(words.join(" "));
    }
    if io::stdin().is_terminal() {
        bail!(
            "provide a note, e.g. `taskvoice pause \"Baseline passed. Next: compare the tokenizer outputs\"`"
        );
    }
    let mut text = String::new();
    io::stdin()
        .read_to_string(&mut text)
        .context("could not read the note from standard input")?;
    Ok(text)
}

/// Notes belong to a project: the repository's, or the one `-p` names.
fn paused_project(ctx: &ResolvedContext) -> anyhow::Result<&str> {
    ctx.query_scope(false)?.project().ok_or_else(|| {
        anyhow!(
            "a pause note belongs to a project: run this inside a repository or pass -p PROJECT"
        )
    })
}

/// ` · main@abc1234`, or less when part of it is unknown.
fn git_label(note: &PauseNote) -> String {
    match (note.branch.as_deref(), note.commit.as_deref()) {
        (Some(branch), Some(commit)) => format!(" · {}@{commit}", sanitize_display_text(branch)),
        (Some(branch), None) => format!(" · {}", sanitize_display_text(branch)),
        (None, Some(commit)) => format!(" · {commit}"),
        (None, None) => String::new(),
    }
}

/// A task you were on, as it is now.
#[derive(Debug, Serialize)]
struct TaskNow {
    uuid: String,
    /// The number `task list` shows next; `None` once it is closed or gone.
    id: Option<u64>,
    description: String,
    /// `pending`, `completed`, `deleted`, `waiting` or `missing`.
    status: String,
    started: bool,
}

/// A task named in "since then".
#[derive(Debug, Serialize)]
struct Changed {
    uuid: String,
    description: String,
}

impl From<&TwTask> for Changed {
    fn from(task: &TwTask) -> Self {
        Self {
            uuid: task.uuid.clone(),
            description: task.description.clone(),
        }
    }
}

/// What changed in the project after the pause, the tasks you were on left out.
#[derive(Debug, Default, Serialize)]
struct Since {
    added: Vec<Changed>,
    completed: Vec<Changed>,
    findings: Vec<Changed>,
    /// Other changes: edits, deletions, tasks started or stopped.
    other_changes: usize,
    /// Commits on `HEAD` that the paused commit lacks; `None` when Git cannot tell.
    commits: Option<u64>,
    /// The branch checked out now.
    branch: Option<String>,
}

struct ResumeReport {
    tasks: Vec<TaskNow>,
    since: Since,
}

fn read_report(
    tw: &TaskwarriorClient,
    ctx: &ResolvedContext,
    note: &PauseNote,
) -> anyhow::Result<ResumeReport> {
    let uuids: Vec<String> = note.active.iter().map(|task| task.uuid.clone()).collect();
    std::thread::scope(|scope| {
        // Counting commits runs beside the two reads, which run in turn: the first lets
        // Taskwarrior renumber, so the second's numbers are settled too.
        let git = scope.spawn(
            || match (ctx.repo_root.as_deref(), note.commit.as_deref()) {
                (Some(root), Some(commit)) if note.repo_root.as_deref() == Some(root) => {
                    commits_since(root, commit)
                }
                _ => None,
            },
        );
        let mut now = if uuids.is_empty() {
            Default::default()
        } else {
            tw.fetch_by_uuids_settled(&uuids)?
        };
        let changed = tw.export_changed_since(&note.project, note.changes_from())?;
        let tasks = note
            .active
            .iter()
            .map(|paused| match now.remove(&paused.uuid) {
                Some(row) => TaskNow {
                    uuid: row.task.uuid,
                    id: row.task.id.filter(|id| *id > 0),
                    started: row.task.start.is_some() && row.task.status == "pending",
                    status: row.task.status,
                    description: row.task.description,
                },
                None => TaskNow {
                    uuid: paused.uuid.clone(),
                    id: None,
                    description: paused.description.clone(),
                    status: "missing".to_owned(),
                    started: false,
                },
            })
            .collect();
        let mut since = classify(&changed, &uuids, &ctx.finding_tag, note.changes_from());
        since.commits = git.join().unwrap_or(None);
        since.branch = ctx.git_ref.branch().map(str::to_owned);
        Ok(ResumeReport { tasks, since })
    })
}

/// Sort the tasks changed at or after `from` into added, completed, findings and the rest.
fn classify(
    changed: &[TwTask],
    paused: &[String],
    finding_tag: &str,
    from: DateTime<Utc>,
) -> Since {
    let cutoff = from.format(TW_UTC_FORMAT).to_string();
    let after = |at: &Option<String>| at.as_deref().is_some_and(|at| at >= cutoff.as_str());
    let paused: HashSet<&str> = paused.iter().map(String::as_str).collect();
    let mut since = Since::default();
    for task in changed.iter().filter(|t| !paused.contains(t.uuid.as_str())) {
        let finding = task.tags.iter().any(|tag| tag == finding_tag);
        match task.status.as_str() {
            "completed" if after(&task.end) && finding => since.findings.push(task.into()),
            "completed" if after(&task.end) => since.completed.push(task.into()),
            "pending" | "waiting" if after(&task.entry) => since.added.push(task.into()),
            _ => since.other_changes += 1,
        }
    }
    since
}

fn render_resume(
    note: &PauseNote,
    report: &ResumeReport,
    cleared: bool,
    env: RenderEnv,
) -> Vec<String> {
    let color = env.color;
    let header = format!(
        "{} {} in {}{}",
        style::bold(color, "Paused"),
        time_ago(note.paused_at, env.now.to_utc()),
        style::purple(color, &sanitize_display_text(&note.project)),
        style::muted(color, &git_label(note))
    );
    let mut lines = vec![wrap_prose(&header, env.width, 0)];
    lines.extend(
        note.note
            .lines()
            .map(|line| env.hanging("  ", &sanitize_display_text(line))),
    );
    if !report.tasks.is_empty() {
        lines.push(String::new());
        lines.push(style::bold(color, "You were on"));
        for task in &report.tasks {
            let number = task.id.map(|id| format!("#{id} ")).unwrap_or_default();
            let state = match task.status.as_str() {
                "pending" if task.started => "still started",
                "pending" => "stopped since",
                "waiting" => "waiting",
                "completed" => "done since",
                "deleted" => "deleted since",
                _ => "no longer in Taskwarrior",
            };
            let task = format!("{} · {state}", sanitize_display_text(&task.description));
            lines.push(env.hanging(&format!("  {}", style::cyan(color, &number)), &task));
        }
    }
    lines.push(String::new());
    lines.extend(render_since(&report.since, note, env));
    if cleared {
        lines.push(style::muted(color, "The pause note is deleted."));
    }
    lines
}

fn render_since(since: &Since, note: &PauseNote, env: RenderEnv) -> Vec<String> {
    let color = env.color;
    let named = |tasks: &[Changed]| {
        let mut text = tasks
            .iter()
            .take(NAMED_PER_CHANGE)
            .map(|task| sanitize_display_text(&task.description))
            .collect::<Vec<_>>()
            .join(" · ");
        if tasks.len() > NAMED_PER_CHANGE {
            text.push_str(&format!(" · {} more", tasks.len() - NAMED_PER_CHANGE));
        }
        text
    };
    let row = |text: &str| env.hanging("  ", text);
    let mut lines = Vec::new();
    let findings = if since.findings.len() == 1 {
        "new finding"
    } else {
        "new findings"
    };
    for (label, tasks) in [
        ("added", &since.added),
        ("completed", &since.completed),
        (findings, &since.findings),
    ] {
        if !tasks.is_empty() {
            let count = style::green(color, &tasks.len().to_string());
            lines.push(row(&format!("{count} {label}: {}", named(tasks))));
        }
    }
    if since.other_changes > 0 {
        lines.push(row(&format!(
            "{} other {}",
            since.other_changes,
            if since.other_changes == 1 {
                "change"
            } else {
                "changes"
            }
        )));
    }
    let branch_now = since.branch.as_deref();
    match since.commits {
        Some(n) if n > 0 => lines.push(row(&format!(
            "{n} {} since {}",
            if n == 1 { "commit" } else { "commits" },
            note.commit.as_deref().unwrap_or_default()
        ))),
        _ => {}
    }
    if note.branch.is_some() && branch_now != note.branch.as_deref() {
        let now_on = branch_now.map_or_else(
            || "a detached HEAD".to_owned(),
            |b| format!("branch {}", sanitize_display_text(b)),
        );
        lines.push(row(&style::amber(color, &format!("Now on {now_on}"))));
    }
    if lines.is_empty() {
        return vec![env.hanging("", "Nothing changed in the project since then.")];
    }
    lines.insert(0, style::bold(color, "Since then"));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(uuid: &str, status: &str, entry: &str, end: Option<&str>, tags: &[&str]) -> TwTask {
        serde_json::from_value(json!({
            "uuid": uuid,
            "description": format!("task {uuid}"),
            "status": status,
            "entry": entry,
            "end": end,
            "modified": end.unwrap_or(entry),
            "tags": tags,
        }))
        .unwrap()
    }

    #[test]
    fn changes_since_the_pause_are_sorted_and_the_paused_task_left_out() {
        let paused_at: DateTime<Utc> = "2026-12-20T09:00:00Z".parse().unwrap();
        let changed = [
            task("a", "pending", "20261221T100000Z", None, &[]),
            task(
                "b",
                "completed",
                "20261101T100000Z",
                Some("20261221T100000Z"),
                &[],
            ),
            task(
                "c",
                "completed",
                "20261221T100000Z",
                Some("20261221T110000Z"),
                &["finding"],
            ),
            task("d", "pending", "20261101T100000Z", None, &[]),
            task(
                "e",
                "deleted",
                "20261101T100000Z",
                Some("20261221T100000Z"),
                &[],
            ),
            task("paused", "pending", "20261101T100000Z", None, &[]),
        ];
        let since = classify(&changed, &["paused".to_owned()], "finding", paused_at);
        let uuids = |list: &[Changed]| list.iter().map(|c| c.uuid.clone()).collect::<Vec<_>>();
        assert_eq!(uuids(&since.added), ["a"]);
        assert_eq!(uuids(&since.completed), ["b"]);
        assert_eq!(uuids(&since.findings), ["c"]);
        assert_eq!(since.other_changes, 2);
    }

    #[test]
    fn the_resume_text_hides_terminal_sequences_in_notes_and_tasks() {
        let note = PauseNote {
            project: "paper".into(),
            note: "Next:\u{1b}]8;;x\u{7} compare".into(),
            paused_at: "2026-12-20T09:00:00Z".parse().unwrap(),
            repo_root: None,
            branch: Some("main".into()),
            commit: Some("abc1234".into()),
            active: Vec::new(),
        };
        let report = ResumeReport {
            tasks: vec![TaskNow {
                uuid: "u".into(),
                id: Some(12),
                description: "Compare\u{1b}[2J outputs".into(),
                status: "pending".into(),
                started: true,
            }],
            since: Since {
                commits: Some(3),
                branch: Some("ablation".into()),
                ..Since::default()
            },
        };
        let now: DateTime<Utc> = "2026-12-23T09:00:00Z".parse().unwrap();
        let env = RenderEnv {
            now: now.into(),
            ..RenderEnv::plain(usize::MAX)
        };
        let text = render_resume(&note, &report, false, env).join("\n");
        assert!(
            !text.contains('\u{1b}') && !text.contains('\u{7}'),
            "{text}"
        );
        for expected in [
            "Paused 3 days ago in paper · main@abc1234",
            "#12 Compare outputs · still started",
            "3 commits since abc1234",
            "Now on branch ablation",
        ] {
            assert!(text.contains(expected), "{expected} in {text}");
        }
    }
}
