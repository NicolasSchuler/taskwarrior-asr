//! The commands that work on existing tasks or add them without the ASR/LLM capture pipeline:
//! `add`, `note`, `done`, `today`, `triage`, `findings`, `status`, `digest`, `standup`, `perf`,
//! `undo`, `context`, `spellings`, which manages the remembered spellings, `pause` and
//! `resume`, which keep a note on where you left off in a project (`paused/` in the state
//! directory), and the [`tour`] of `try` on practice tasks. [`harvest`] is the exception that
//! uses the model: it proposes findings from a coding agent's session in the inbox.
//!
//! Capture, meeting, hotkey and MCP flows live elsewhere ([`crate`], [`crate::meeting`],
//! [`crate::toggle`], [`crate::mcp`]). Every Taskwarrior read and write goes through
//! [`TaskwarriorClient`], and every change goes through the recorded mutation service.
//! Lists, receipts and `--json` documents go to stdout. Warnings and the interactive
//! `today`/`triage` views go to stderr. `status --cooldown` keeps one
//! timestamp file per scope in `status_cooldown/` in the state directory.

mod direct;
pub(crate) mod harvest;
mod pause;
mod queries;
mod spellings;
mod standup;
pub(crate) mod tour;
mod undo;
mod views;

use chrono::{DateTime, Utc};

use crate::application::OutputMode;
use crate::application::workspace::sync_markdown_warn;
use crate::context::{ResolvedContext, mirror_withheld};
use crate::domain::TwTask;
use crate::taskwarrior::TaskwarriorClient;
use crate::ui::UiContext;

pub use direct::{run_done_flow, run_quick_add_flow, run_quick_note_flow};
pub use pause::{run_pause_flow, run_resume_flow};
pub use queries::{
    run_context_flow, run_digest_flow, run_findings_flow, run_perf_flow, run_status_flow,
    run_today_flow, run_triage_flow,
};
pub use spellings::run_spellings_flow;
pub use standup::run_standup_flow;
pub use undo::run_undo_flow;

use crate::recovery::failed_captures_hint;

/// Refresh the repository's Markdown brief after a change ([`sync_markdown_warn`]). When the
/// repository's settings are not approved, the brief is left alone and the notice about them is
/// printed now, on stderr and also with `--json`: these commands send no repository text, so
/// the end of the run does not report it as it does for captures.
fn sync_markdown_and_report(
    ctx: &ResolvedContext,
    tw: &TaskwarriorClient,
    mode: OutputMode,
    ui: UiContext,
) {
    sync_markdown_warn(ctx, tw, mode, ui);
    if mirror_withheld(ctx) {
        crate::settings::print_withheld_repository_settings(ui);
    }
}

/// The scope's open tasks that are ready now, and how many are waiting (a future `wait:` date),
/// each task counted once although Taskwarrior can report it under both statuses.
fn export_open_tasks_split(
    tw: &TaskwarriorClient,
    scope_project: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<(Vec<TwTask>, usize)> {
    Ok(split_waiting(tw.export_open_tasks(scope_project)?, now))
}

/// `open` tasks split into those ready at `now` and the number waiting.
fn split_waiting(mut open: Vec<TwTask>, now: DateTime<Utc>) -> (Vec<TwTask>, usize) {
    let total = open.len();
    open.retain(|t| t.status != "waiting" && !t.is_waiting_at(now));
    let waiting = total - open.len();
    (open, waiting)
}

fn load_today_tasks(
    tw: &TaskwarriorClient,
    scope_project: Option<&str>,
) -> anyhow::Result<(Vec<TwTask>, usize)> {
    Ok(today_order(
        tw.export_open_tasks(scope_project)?,
        Utc::now(),
    ))
}

/// Today's list from the scope's `open` tasks: the ready ones, active first, then overdue, then
/// by urgency; and how many are waiting.
fn today_order(open: Vec<TwTask>, now: DateTime<Utc>) -> (Vec<TwTask>, usize) {
    let (ready, waiting) = split_waiting(open, now);
    let mut ranked: Vec<_> = ready
        .into_iter()
        .map(|t| ((t.is_active(), t.is_overdue_at(now)), t))
        .collect();
    ranked.sort_by(|(a_key, a), (b_key, b)| {
        b_key.cmp(a_key).then_with(|| {
            b.urgency
                .unwrap_or_default()
                .total_cmp(&a.urgency.unwrap_or_default())
        })
    });
    (ranked.into_iter().map(|(_, task)| task).collect(), waiting)
}
