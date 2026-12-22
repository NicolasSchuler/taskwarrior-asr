//! Gather the scoped context for a model request and local Review.

use crate::application::OutputMode;
use crate::context::{ResolvedContext, recent_findings_cutoff, sync_markdown_if_configured};
use crate::domain::{StructuredItem, TwTask, validate_task_identifier};
use crate::llm::WorkspaceSnapshot;
use crate::taskwarrior;
use crate::taskwarrior::TaskwarriorClient;
use crate::ui::views::ReviewTargetInfo;
use crate::ui::{UiContext, sanitize_display_text, style};
use chrono::{DateTime, Local};
use std::io::{self, Write};
use std::time::Instant;

pub fn emit_context_warning(ctx: &ResolvedContext, mode: OutputMode, ui: UiContext) {
    if !mode.json
        && let Some(ref warn) = ctx.config_warning
    {
        let eol = if crossterm::terminal::is_raw_mode_enabled().unwrap_or(false) {
            "\r\n"
        } else {
            "\n"
        };
        let _ = write!(
            io::stderr().lock(),
            "{} {}{eol}",
            style::amber(ui.color, "⚠"),
            sanitize_display_text(warn)
        );
    }
}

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
/// [`crate::context::RECENT_FINDINGS_WINDOW_DAYS`]) in `ctx`'s project, for Review hints. Failures are
/// recorded in `failures` and yield empty lists.
pub(super) fn export_open_tasks_and_findings(
    tw: &TaskwarriorClient,
    ctx: &ResolvedContext,
    include_findings: bool,
    failures: &mut Vec<(&'static str, taskwarrior::TaskwarriorError)>,
) -> (Vec<TwTask>, Vec<TwTask>) {
    let Ok(scope) = ctx.query_scope(false) else {
        return (Vec::new(), Vec::new());
    };
    let open_tasks = tw.export_open_tasks(scope.project()).unwrap_or_else(|err| {
        failures.push(("open tasks", err));
        Vec::new()
    });
    // Targets always need an identity check. Only the interactive cards
    // display related findings, which are never sent to the model.
    if !include_findings {
        return (open_tasks, Vec::new());
    }
    let recent_findings = tw
        .export_completed_since(
            scope.project(),
            Some(&ctx.finding_tag),
            recent_findings_cutoff(chrono::Utc::now()),
        )
        .unwrap_or_else(|err| {
            failures.push(("findings", err));
            Vec::new()
        });
    (open_tasks, recent_findings)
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
        let mut failures = Vec::new();
        let (open_tasks, recent_findings) =
            export_open_tasks_and_findings(&tw, &ctx, include_findings, &mut failures);
        let (existing_projects, existing_tags) = if ctx.ensure_query_scope(false).is_ok() {
            let projects = tw.list_projects().unwrap_or_else(|err| {
                failures.push(("projects", err));
                Vec::new()
            });
            let tags = tw.list_tags().unwrap_or_else(|err| {
                failures.push(("tags", err));
                Vec::new()
            });
            (projects, tags)
        } else {
            (Vec::new(), Vec::new())
        };
        let snapshot = WorkspaceSnapshot {
            now,
            active_project: ctx.project.clone(),
            default_tags: ctx.default_tags.clone(),
            finding_tag: ctx.finding_tag.clone(),
            default_due_time,
            vocabulary: ctx.vocabulary.clone(),
            existing_projects,
            existing_tags,
            open_tasks,
            custom_instructions: ctx.instructions.clone(),
            language: ctx.language.clone(),
        };
        PrefetchedWorkspace {
            snapshot,
            recent_findings,
            elapsed_ms: t0.elapsed().as_millis() as u64,
            task_calls: tw.call_count(),
            warning: workspace_warning(&failures),
            log_warning: workspace_log_warning(&failures),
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
