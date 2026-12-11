//! The commands that work on existing tasks or add them without the ASR/LLM capture pipeline:
//! `add`, `note`, `done`, `today`, `triage`, `findings`, `status`, `digest`, `perf`, `undo` and
//! `context`.
//!
//! Capture, meeting, hotkey and MCP flows live elsewhere ([`crate`], [`crate::meeting`],
//! [`crate::toggle`], [`crate::mcp`]). Every Taskwarrior read and write goes through
//! [`TaskwarriorClient`], and every change goes through the recorded mutation service.
//! Lists, receipts and `--json` documents go to stdout. Warnings and the interactive
//! `today`/`triage` views go to stderr. `status --cooldown` keeps one
//! timestamp file per scope in `status_cooldown/` in the state directory.

mod direct;
mod queries;
mod undo;
mod views;

use chrono::{DateTime, Utc};

use crate::taskwarrior::{TaskwarriorClient, TwTask};

pub use direct::{rank_local_task_matches, run_done_flow, run_quick_add_flow, run_quick_note_flow};
pub use queries::{
    run_context_flow, run_digest_flow, run_findings_flow, run_perf_flow, run_status_flow,
    run_today_flow, run_triage_flow,
};
pub use undo::run_undo_flow;

// Keep the original public parser paths available to library callers.
pub use crate::cli::{
    CLI_DATE_FORMS, parse_cooldown_flag, parse_cooldown_secs, parse_date_flag, resolve_cli_date,
};

pub use crate::application::workspace::{emit_context_warning, sync_markdown_warn};
use crate::recovery::failed_captures_hint;

/// The scope's open tasks that are ready now, and how many are waiting (a future `wait:` date),
/// each task counted once although Taskwarrior can report it under both statuses.
fn export_open_tasks_split(
    tw: &TaskwarriorClient,
    scope_project: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<(Vec<TwTask>, usize)> {
    let mut ready = tw.export_open_tasks(scope_project)?;
    let total = ready.len();
    ready.retain(|t| t.status != "waiting" && !t.is_waiting_at(now));
    let waiting = total - ready.len();
    Ok((ready, waiting))
}

fn load_today_tasks(
    tw: &TaskwarriorClient,
    scope_project: Option<&str>,
) -> anyhow::Result<(Vec<TwTask>, usize)> {
    let now = Utc::now();
    let (ready, waiting) = export_open_tasks_split(tw, scope_project, now)?;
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
    Ok((ranked.into_iter().map(|(_, task)| task).collect(), waiting))
}
