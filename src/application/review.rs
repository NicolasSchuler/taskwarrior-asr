//! Present, edit and confirm operations against a stable workspace snapshot.
//!
//! [`review_items_interactive`] decides how a batch is confirmed: committed at once with `--yes`,
//! printed and not committed with `--dry-run` ([`dry_run`]), asked about as text with `--plain`
//! ([`plain`]), or reviewed card by card on a terminal ([`session`]), where each card can be
//! changed in place ([`fields`]) and undone.

mod cards;
mod dry_run;
mod fields;
mod keys;
mod owners;
mod plain;
mod session;
mod summary;

#[cfg(test)]
pub(super) use cards::{
    CardExtras, RELATED_HINT_FINDINGS, ReviewCard, compute_related_hints, related_hint_candidates,
};
#[cfg(test)]
pub(crate) use keys::{ReviewKey, review_key};

use super::advice::{Setup, llm_advice};
use super::workspace::pin_review_targets;
use crate::application::ConfirmationRequired;
use crate::application::OutputMode;
use crate::capture_commit::CaptureReview;
use crate::config::Config;
use crate::context::ResolvedContext;
use crate::domain::{CommitOptions, ItemKind, LeftOut, StructuredItem, TwTask};
use crate::llm::LlmError;
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{LeavingReview, RenderEnv};
use crate::ui::{
    TerminalGuard, UiContext, count_noun, sanitize_display_text, style, wrap_for_stderr,
};
use std::path::Path;

pub(crate) enum ReviewDecision {
    Commit {
        items: Vec<StructuredItem>,
        transcript: Option<String>,
        review: CaptureReview,
    },
    ReRecord,
    Cancel,
}

/// Workspace and policy for a single Review, shared by meetings, retry, and capture.
pub(crate) struct ReviewRequest<'a> {
    pub(crate) cfg: &'a Config,
    pub(crate) state_dir: &'a Path,
    pub(crate) ctx: &'a ResolvedContext,
    pub(crate) commit_opts: &'a CommitOptions,
    pub(crate) open_tasks: &'a [TwTask],
    pub(crate) recent_findings: &'a [TwTask],
    pub(crate) transcript_preview: Option<&'a str>,
    pub(crate) combined_warning: Option<&'a str>,
    pub(crate) mode: OutputMode,
    pub(crate) ui: UiContext,
    pub(crate) allow_rerecord: bool,
    pub(crate) audio_stages: bool,
    /// What the workflow adds to Review besides the items; `ReviewExtras::default()` for none.
    pub(crate) extras: ReviewExtras<'a>,
}

impl ReviewRequest<'_> {
    /// What usually fixes the failure that left only the words as one task, if one did.
    fn fallback_advice(&self) -> Option<String> {
        // Words without a task are no failure to fix.
        let fallback = self
            .extras
            .fallback
            .filter(|fallback| !matches!(fallback.error, LlmError::NothingToSave))?;
        let setup = Setup {
            not_set_up: fallback.not_set_up,
            llm: Some(&self.cfg.llm),
        };
        Some(llm_advice(fallback.error, setup))
    }
}

/// Why the items are only the words as one task, and the setup that failed.
#[derive(Clone, Copy)]
pub(crate) struct Fallback<'a> {
    pub(crate) error: &'a LlmError,
    /// Nobody set up a language model.
    pub(crate) not_set_up: bool,
}

/// What a workflow adds to Review besides the items.
#[derive(Default, Clone, Copy)]
pub(crate) struct ReviewExtras<'a> {
    /// The model could not structure the capture: the items are its words as one task, and
    /// Review names what usually fixes that under the warning.
    pub(crate) fallback: Option<Fallback<'a>>,
    /// The audio came from a file (`record --file`), so the header starts with `File`, not `Rec`.
    pub(crate) from_file: bool,
    /// The workflow's own header row, drawn at the frame's width, instead of the capture stepper
    /// (a meeting keeps its stepper through Review).
    pub(crate) header: Option<&'a dyn Fn(RenderEnv) -> String>,
    /// `--clipboard`: the clipboard text the new tasks get as a note (already in the commit
    /// options' `source_annotation`), shown above the cards.
    pub(crate) clipboard: Option<&'a str>,
    /// What the items were proposed from when that is not the user's words, such as `Codex
    /// session, 2026-12-22 21:19`; shown where the transcript would be.
    pub(crate) proposed_from: Option<&'a str>,
    /// What becomes of the capture when Review ends without a commit: a saved one stays saved.
    pub(crate) leaving: LeavingReview,
    /// What else was proposed and cannot be saved, listed with the reason.
    pub(crate) left_out: &'a [LeftOut],
    /// The user's name (`meeting.my_name`): tasks named for someone else begin skipped, and
    /// `--yes` leaves them out.
    pub(crate) my_name: Option<&'a str>,
}

pub(crate) fn review_items_interactive(
    renderer: &mut InlineRenderer,
    guard: &mut TerminalGuard,
    mut items: Vec<StructuredItem>,
    request: ReviewRequest<'_>,
) -> anyhow::Result<ReviewDecision> {
    let ReviewRequest {
        commit_opts,
        open_tasks,
        combined_warning,
        mode,
        ui,
        extras,
        ..
    } = request;

    // A dry run shows what would be committed and ends like a discarded Review.
    if mode.dry_run {
        dry_run::print_preview(renderer, guard, items, &request)?;
        return Ok(ReviewDecision::Cancel);
    }

    if mode.yes || !ui.is_tty {
        pin_review_targets(&mut items, open_tasks)?;
    }

    if mode.yes {
        if let Some(w) = combined_warning
            && !mode.json
        {
            // A permanent line, so the progress frame goes first and the line ends as usual.
            renderer.clear()?;
            let warning = format!(
                "{} {}",
                style::amber(ui.color, "⚠"),
                sanitize_display_text(w)
            );
            guard.without_raw_mode(|| eprintln!("{warning}"));
        }
        let (mine, others) = owners::split_others(items, extras.my_name);
        items = mine;
        let left_out = left_out_lines(extras.left_out)
            .into_iter()
            .filter(|_| !mode.json)
            .chain(
                others
                    .iter()
                    .map(|item| format!("Left out, for someone else: {}", item.description)),
            );
        print_left_out(renderer, guard, left_out, ui)?;
        if items.is_empty() {
            return Ok(ReviewDecision::Cancel);
        }
        let opts = effective_review_commit_opts(commit_opts, &items, false, open_tasks, false);
        return Ok(ReviewDecision::Commit {
            items,
            transcript: opts.raw_transcript,
            review: CaptureReview::Unreviewed,
        });
    }

    // How confirmation is asked for:
    // - Full TUI (`ui.is_tty`) → interactive review cards.
    // - `--plain` on an interactive terminal (`ui.can_prompt && !mode.json`) → the items as text
    //   and a `Commit? [Y/n/e]` prompt.
    // - No terminal, or `--json`, without `--yes` → refuse to commit, with an actionable error.
    if !ui.is_tty {
        if ui.can_prompt && !mode.json {
            return plain::confirm_plain_commit(items, &request);
        }
        return Err(ConfirmationRequired(format!(
            "refusing to commit {} without confirmation in non-interactive mode (pass --yes to commit automatically)",
            count_noun(items.len(), "item", "items")
        ))
        .into());
    }

    session::run(renderer, guard, items, request)
}

/// Print what is not saved above a direct (`--yes`) result: permanent lines on stderr, so the
/// progress frame goes first.
pub(crate) fn print_left_out(
    renderer: &mut InlineRenderer,
    guard: &mut TerminalGuard,
    lines: impl IntoIterator<Item = String>,
    ui: UiContext,
) -> std::io::Result<()> {
    for line in lines {
        renderer.clear()?;
        let line = wrap_for_stderr(&sanitize_display_text(&line), 2);
        let line = format!("{} {line}", style::amber(ui.color, "⚠"));
        guard.without_raw_mode(|| eprintln!("{line}"));
    }
    Ok(())
}

/// One line for each proposal that cannot be saved: `Left out: “Close the ticket”: no open task
/// matches.`
pub(crate) fn left_out_lines(left_out: &[LeftOut]) -> Vec<String> {
    left_out
        .iter()
        .map(|left| format!("Left out: {}", left.line()))
        .collect()
}

/// Apply cross-project and skip-aware transcript suppression across the whole proposed batch so
/// skipping an item in a mixed-project capture never re-enables the full raw transcript on the
/// remaining tasks.
fn effective_review_commit_opts<'a>(
    base: &CommitOptions,
    all_items: impl IntoIterator<Item = &'a StructuredItem>,
    any_skipped: bool,
    open_tasks: &[TwTask],
    transcript_edited: bool,
) -> CommitOptions {
    let mut opts = base.clone();
    if opts.raw_transcript.is_none() || transcript_edited {
        return opts;
    }
    if any_skipped {
        opts.raw_transcript = None;
        return opts;
    }
    let mut first_scope: Option<Option<String>> = None;
    for item in all_items {
        let mut scopes = Vec::new();
        match item.kind {
            ItemKind::Todo | ItemKind::Finding => {
                scopes.push(crate::planning::resolve_item_project(item, &opts));
            }
            ItemKind::Complete
            | ItemKind::Update
            | ItemKind::Annotate
            | ItemKind::Start
            | ItemKind::Stop => {
                if let Some(target) = item.target.as_deref()
                    && let Some(task) = open_tasks.iter().find(|t| {
                        t.uuid.eq_ignore_ascii_case(target)
                            || target
                                .parse::<u64>()
                                .ok()
                                .is_some_and(|id| t.id == Some(id))
                    })
                {
                    scopes.push(task.project.clone());
                } else {
                    scopes.push(opts.default_project.clone());
                }
                if item.kind == ItemKind::Update && item.project.is_some() {
                    scopes.push(crate::planning::resolve_item_project(item, &opts));
                }
            }
        }
        for scope in scopes {
            if first_scope.get_or_insert_with(|| scope.clone()) != &scope {
                opts.raw_transcript = None;
                return opts;
            }
        }
    }
    opts
}
