//! Gather the scoped context for a model request and local Review.

use crate::application::OutputMode;
use crate::context::{ResolvedContext, recent_findings_cutoff, sync_markdown_if_configured};
use crate::domain::{StructuredItem, TwTask, validate_task_identifier};
use crate::llm::WorkspaceSnapshot;
use crate::taskwarrior;
use crate::taskwarrior::{TaskwarriorClient, retry_alone};
use crate::ui::views::ReviewTargetInfo;
use crate::ui::{UiContext, sanitize_display_text, style, wrap_for_stderr};
use chrono::{DateTime, Local};
use std::io::{self, Write};
use std::time::Instant;

pub fn emit_context_warning(ctx: &ResolvedContext, mode: OutputMode, ui: UiContext) {
    if !mode.json
        && let Some(ref warn) = ctx.config_warning
    {
        let mut text = wrap_for_stderr(&sanitize_display_text(warn), 2);
        text.push('\n');
        if crossterm::terminal::is_raw_mode_enabled().unwrap_or(false) {
            text = text.replace('\n', "\r\n");
        }
        let mark = style::amber(ui.color, "⚠");
        let _ = write!(io::stderr().lock(), "{mark} {text}");
    }
}

/// Refresh the repository's Markdown brief after a change, warning on stderr when it fails.
pub fn sync_markdown_warn(
    ctx: &ResolvedContext,
    tw: &TaskwarriorClient,
    mode: OutputMode,
    ui: UiContext,
) {
    if let Err(err) = sync_markdown_if_configured(ctx, tw)
        && !mode.json
    {
        let _ = writeln!(
            io::stderr().lock(),
            "{} markdown brief sync failed: {}",
            style::amber(ui.color, "⚠"),
            sanitize_display_text(&err.to_string())
        );
    }
}

pub(crate) struct PrefetchedWorkspace {
    pub(crate) snapshot: WorkspaceSnapshot,
    pub(crate) recent_findings: Vec<TwTask>,
    pub(crate) elapsed_ms: u64,
    pub(crate) task_calls: usize,
    /// Set when Taskwarrior could not be read: what failed is missing from the snapshot, so the
    /// LLM cannot match a request to an existing task. Shown wherever the user sees the result.
    pub(crate) warning: Option<String>,
    /// `warning` without Taskwarrior's own message, for `worker.log`.
    pub(crate) log_warning: Option<String>,
}

/// The warning for the Taskwarrior reads (`what`, error) that failed while gathering the
/// workspace, or `None` when all succeeded.
pub(crate) fn workspace_warning(
    failures: &[(&str, taskwarrior::TaskwarriorError)],
) -> Option<String> {
    describe_read_failures(failures, ToString::to_string)
}

/// [`workspace_warning`] with only the facts of the first error
/// ([`taskwarrior::TaskwarriorError::log_summary`]).
fn workspace_log_warning(failures: &[(&str, taskwarrior::TaskwarriorError)]) -> Option<String> {
    describe_read_failures(failures, taskwarrior::TaskwarriorError::log_summary)
}

fn describe_read_failures(
    failures: &[(&str, taskwarrior::TaskwarriorError)],
    describe: impl Fn(&taskwarrior::TaskwarriorError) -> String,
) -> Option<String> {
    let (_, first) = failures.first()?;
    let what: Vec<&str> = failures.iter().map(|(what, _)| *what).collect();
    Some(format!(
        "could not read your Taskwarrior {} ({}); this capture was handled without your existing tasks, so a request about one of them may not match it",
        what.join(", "),
        describe(first)
    ))
}

/// Open tasks and recently logged findings (newest first, within
/// [`crate::context::RECENT_FINDINGS_WINDOW_DAYS`]) in `ctx`'s project, for Review hints, read
/// side by side. Failures are recorded in `failures` and yield empty lists.
pub(super) fn export_open_tasks_and_findings(
    tw: &TaskwarriorClient,
    ctx: &ResolvedContext,
    include_findings: bool,
    failures: &mut Vec<(&'static str, taskwarrior::TaskwarriorError)>,
) -> (Vec<TwTask>, Vec<TwTask>) {
    let reads = read_workspace(tw, ctx, include_findings, false);
    failures.extend(reads.failures);
    (reads.open_tasks, reads.recent_findings)
}

/// What [`read_workspace`] got; failed reads are empty and listed in `failures`.
struct WorkspaceReads {
    open_tasks: Vec<TwTask>,
    recent_findings: Vec<TwTask>,
    projects: Vec<String>,
    tags: Vec<String>,
    failures: Vec<(&'static str, taskwarrior::TaskwarriorError)>,
}

/// Run the workspace's Taskwarrior reads at the same time, each in its own `task` process:
/// open tasks in scope, recent findings (`include_findings`, for Review hints) and all projects
/// and tags (`include_vocabulary`, for the model). Each is a separate read-only snapshot, as
/// before when they ran one after another. A failed read runs once more on its own
/// ([`retry_alone`]); failures are listed in a fixed order.
fn read_workspace(
    tw: &TaskwarriorClient,
    ctx: &ResolvedContext,
    include_findings: bool,
    include_vocabulary: bool,
) -> WorkspaceReads {
    let mut reads = WorkspaceReads {
        open_tasks: Vec::new(),
        recent_findings: Vec::new(),
        projects: Vec::new(),
        tags: Vec::new(),
        failures: Vec::new(),
    };
    let Ok(scope) = ctx.query_scope(false) else {
        return reads;
    };
    let project = scope.project();
    let (open, findings, projects, tags) = std::thread::scope(|threads| {
        let open = threads.spawn(|| tw.export_open_tasks(project));
        // Targets always need an identity check. Only the interactive cards display related
        // findings, which are never sent to the model.
        let findings = include_findings.then(|| {
            threads.spawn(|| {
                tw.export_completed_since(
                    project,
                    Some(&ctx.finding_tag),
                    recent_findings_cutoff(chrono::Utc::now()),
                )
            })
        });
        let projects = include_vocabulary.then(|| threads.spawn(|| tw.list_projects()));
        let tags = include_vocabulary.then(|| threads.spawn(|| tw.list_tags()));
        (
            join(open),
            findings.map(join),
            projects.map(join),
            tags.map(join),
        )
    });
    let open = retry_alone(open, || tw.export_open_tasks(project));
    let findings = findings.map(|first| {
        retry_alone(first, || {
            tw.export_completed_since(
                project,
                Some(&ctx.finding_tag),
                recent_findings_cutoff(chrono::Utc::now()),
            )
        })
    });
    let projects = projects.map(|first| retry_alone(first, || tw.list_projects()));
    let tags = tags.map(|first| retry_alone(first, || tw.list_tags()));
    let failures = &mut reads.failures;
    reads.open_tasks = keep(failures, "open tasks", Some(open));
    reads.recent_findings = keep(failures, "findings", findings);
    reads.projects = keep(failures, "projects", projects);
    reads.tags = keep(failures, "tags", tags);
    reads
}

/// The result of a finished read thread; a panic in it continues here.
fn join<T>(handle: std::thread::ScopedJoinHandle<'_, T>) -> T {
    handle
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// What a read returned, or nothing (listing the failure as `what`) when it failed or did not run.
fn keep<T>(
    failures: &mut Vec<(&'static str, taskwarrior::TaskwarriorError)>,
    what: &'static str,
    result: Option<Result<Vec<T>, taskwarrior::TaskwarriorError>>,
) -> Vec<T> {
    match result {
        Some(Ok(rows)) => rows,
        Some(Err(err)) => {
            failures.push((what, err));
            Vec::new()
        }
        None => Vec::new(),
    }
}

/// Fetch the Taskwarrior workspace (open tasks, recent findings, projects, tags) on the blocking
/// pool, so it runs while the user records or ASR transcribes. Read failures become the
/// snapshot's `warning`, never an error. `now` is the clock the model resolves "tomorrow"
/// against: when the words were spoken ([`crate::application::capture_clock`]), or the meeting's start, so a
/// retry or `meeting reprocess` keeps the original dates.
pub(crate) fn spawn_workspace_prefetch_at(
    tw: TaskwarriorClient,
    ctx: ResolvedContext,
    default_due_time: String,
    now: DateTime<Local>,
    include_findings: bool,
) -> tokio::task::JoinHandle<PrefetchedWorkspace> {
    tokio::task::spawn_blocking(move || {
        tw.reset_call_count();
        let t0 = Instant::now();
        let include_vocabulary = ctx.ensure_query_scope(false).is_ok();
        let reads = read_workspace(&tw, &ctx, include_findings, include_vocabulary);
        let snapshot = WorkspaceSnapshot {
            now,
            active_project: ctx.project.clone(),
            default_tags: ctx.default_tags.clone(),
            finding_tag: ctx.finding_tag.clone(),
            default_due_time,
            vocabulary: ctx.vocabulary.clone(),
            existing_projects: reads.projects,
            existing_tags: reads.tags,
            open_tasks: reads.open_tasks,
            custom_instructions: ctx.instructions.clone(),
            language: ctx.language.clone(),
        };
        PrefetchedWorkspace {
            snapshot,
            recent_findings: reads.recent_findings,
            elapsed_ms: t0.elapsed().as_millis() as u64,
            task_calls: tw.call_count(),
            warning: workspace_warning(&reads.failures),
            log_warning: workspace_log_warning(&reads.failures),
        }
    })
}

/// Working IDs are display conveniences. Once a user sees a target, a later
/// Taskwarrior renumbering must not change which task will be modified.
pub(super) fn pin_review_targets(
    items: &mut [StructuredItem],
    open_tasks: &[TwTask],
) -> anyhow::Result<()> {
    for item in items {
        if item.kind.creates_task() {
            continue;
        }
        let target = validate_task_identifier(item.target.as_deref().unwrap_or_default())?;
        let task = find_open_task(&target, open_tasks).ok_or_else(|| {
            anyhow::anyhow!("target {target} is not an open task in the reviewed workspace")
        })?;
        item.target = Some(task.uuid.clone());
    }
    Ok(())
}

/// The open task a validated identifier (see [`validate_task_identifier`]) names: by working
/// ID, or by UUID.
fn find_open_task<'a>(target: &str, open_tasks: &'a [TwTask]) -> Option<&'a TwTask> {
    let id = target.parse::<u64>().ok();
    open_tasks
        .iter()
        .find(|task| (id.is_some() && task.id == id) || task.uuid.eq_ignore_ascii_case(target))
}

/// The open task an item acts on, when its target is one a commit accepts.
fn review_target<'a>(item: &StructuredItem, open_tasks: &'a [TwTask]) -> Option<&'a TwTask> {
    if item.kind.creates_task() {
        return None;
    }
    let target = validate_task_identifier(item.target.as_deref().unwrap_or_default()).ok()?;
    find_open_task(&target, open_tasks)
}

/// The number and title Review shows for the existing task each item acts on: `None` for new
/// tasks and for targets a commit would refuse (not a working ID or full UUID, or not open in
/// `open_tasks`), matched exactly like [`pin_review_targets`].
pub(super) fn resolve_review_targets(
    items: &[StructuredItem],
    open_tasks: &[TwTask],
) -> Vec<Option<ReviewTargetInfo>> {
    items
        .iter()
        .map(|item| {
            review_target(item, open_tasks).map(|task| ReviewTargetInfo {
                id: task.id.filter(|&id| id > 0),
                description: task.description.clone(),
            })
        })
        .collect()
}

/// Pin every resolvable working ID to its UUID without failing the whole batch, returning
/// the indices of action items whose targets are not open in `open_tasks`. Used to let
/// interactive Review open so the user can skip or edit a stale item in a saved batch.
pub(super) fn pin_resolvable_targets(
    items: &mut [StructuredItem],
    open_tasks: &[TwTask],
) -> Vec<usize> {
    let mut unresolved = Vec::new();
    for (idx, item) in items.iter_mut().enumerate() {
        if item.kind.creates_task() {
            continue;
        }
        if let Some(task) = review_target(item, open_tasks) {
            item.target = Some(task.uuid.clone());
        } else {
            unresolved.push(idx);
        }
    }
    unresolved
}
