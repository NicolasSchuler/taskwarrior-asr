//! Present, edit and confirm operations against a stable workspace snapshot.

use super::editor::edit_items_in_editor;
use super::workspace::{pin_resolvable_targets, pin_review_targets, resolve_review_targets};
use crate::application::ConfirmationRequired;
use crate::application::OutputMode;
use crate::capture_commit::CaptureReview;
use crate::config::Config;
use crate::context::ResolvedContext;
use crate::domain::{CommitOptions, ItemKind, Priority, StructuredItem, TwTask};
use crate::shutdown::termination_requested;
use crate::spellings;
use crate::taskwarrior::short_id;
use crate::text::spelling::corrections;
use crate::text::tokenize_lower;
use crate::tty;
use crate::ui::input::read_prompt_line;
use crate::ui::input::{
    DiscardKey, LastCancelKey, discard_key, drain_pending_key_events, is_discard_key,
};
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{
    CardView, RenderEnv, ReviewTargetInfo, ReviewViewState, render_review_help,
    render_review_selection, review_visible_cards,
};
use crate::ui::{TerminalGuard, UiContext, count_noun, sanitize_display_text, style, usable_size};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::collections::HashSet;
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};

pub(crate) enum ReviewDecision {
    Commit {
        items: Vec<StructuredItem>,
        transcript: Option<String>,
        review: CaptureReview,
    },
    ReRecord,
    Cancel,
}

/// How many logged findings Review compares new items against: the most recently completed.
pub(super) const RELATED_HINT_FINDINGS: usize = 50;

/// What Review compares new items against: every open task, and the
/// [`RELATED_HINT_FINDINGS`] most recently completed of `findings` (in any order).
pub(super) fn related_hint_candidates<'a>(
    open_tasks: &'a [TwTask],
    findings: &'a [TwTask],
) -> Vec<&'a TwTask> {
    let mut newest: Vec<&TwTask> = findings.iter().collect();
    newest.sort_by(|a, b| b.completed_at().cmp(a.completed_at()));
    newest.truncate(RELATED_HINT_FINDINGS);
    open_tasks.iter().chain(newest).collect()
}

/// One "similar to …" hint per item for the Review cards (todos and findings only), computed
/// locally from word overlap with open tasks and recent findings; no Taskwarrior or LLM call.
pub fn compute_related_hints(
    items: &[StructuredItem],
    open_tasks: &[TwTask],
    recent_findings: &[TwTask],
) -> Vec<Option<String>> {
    let mut best: Vec<Option<(f64, &TwTask)>> = vec![None; items.len()];
    let queries: Vec<_> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.kind.creates_task())
        .filter_map(|(index, item)| {
            let tokens: HashSet<_> = tokenize_lower(&item.description).into_iter().collect();
            (tokens.len() >= 2).then_some((index, tokens))
        })
        .collect();

    if !queries.is_empty() {
        for task in related_hint_candidates(open_tasks, recent_findings) {
            // tokenize_lower already returns distinct words. Reuse this list
            // across the entire capture, then release it before the next task.
            let words = tokenize_lower(&task.description);
            for (index, tokens) in &queries {
                let overlap = words.iter().filter(|word| tokens.contains(*word)).count();
                if overlap < 2 {
                    continue;
                }
                let union = tokens.len() + words.len() - overlap;
                let jaccard = overlap as f64 / union as f64;
                let containment = overlap as f64 / tokens.len().min(words.len()) as f64;
                let score = jaccard.max(containment * 0.75);
                if score >= 0.45 && best[*index].is_none_or(|(previous, _)| score > previous) {
                    best[*index] = Some((score, task));
                }
            }
        }
    }
    best.into_iter()
        .map(|winner| winner.map(|(_, task)| format_related_hint(task)))
        .collect()
}

fn format_related_hint(task: &TwTask) -> String {
    let prefix = if task.status == "completed" {
        "logged finding".to_string()
    } else if let Some(id) = task.id {
        format!("open #{id}")
    } else {
        "open task".to_string()
    };
    let snippet = sanitize_display_text(&task.description);
    let short = if snippet.chars().count() > 54 {
        format!("{}…", snippet.chars().take(54).collect::<String>())
    } else {
        snippet
    };
    format!("similar to {prefix}: \"{short}\"")
}

/// One proposed change in Review and what Review knows about it. Keeping these together, one card
/// per item, means a skip, a target or a hint can never end up next to another item when cards
/// are edited, reordered or dropped.
#[derive(Debug, Clone)]
pub(crate) struct ReviewCard {
    /// The change as it stands, with the edits made in Review.
    pub(crate) item: StructuredItem,
    /// The change as it was proposed (by the model, a saved capture or the editor), before any
    /// edit in Review.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "editing in place (package 3a) shows old -> new values against it"
        )
    )]
    pub(crate) original: StructuredItem,
    /// Left out of the commit.
    pub(crate) skipped: bool,
    /// The existing task the item acts on, when a commit would accept its target.
    pub(crate) target: Option<ReviewTargetInfo>,
    /// The target is not an open task in the reviewed workspace: the card must be skipped or
    /// edited before the batch can commit.
    pub(crate) unresolved: bool,
    /// "similar to …" for a new task that looks like an open task or a recent finding.
    pub(crate) hint: Option<String>,
}

impl ReviewCard {
    /// One card per item, in order, none skipped. `unresolved` lists the items whose target is
    /// not open in `open_tasks` (see `pin_resolvable_targets`); targets and hints are looked up
    /// locally, without Taskwarrior or a model.
    pub(crate) fn deal(
        items: Vec<StructuredItem>,
        unresolved: &[usize],
        open_tasks: &[TwTask],
        recent_findings: &[TwTask],
    ) -> Vec<Self> {
        let hints = compute_related_hints(&items, open_tasks, recent_findings);
        let targets = resolve_review_targets(&items, open_tasks);
        items
            .into_iter()
            .zip(hints)
            .zip(targets)
            .enumerate()
            .map(|(index, ((item, hint), target))| Self {
                original: item.clone(),
                item,
                skipped: false,
                target,
                unresolved: unresolved.contains(&index),
                hint,
            })
            .collect()
    }

    /// The card as the view draws it.
    pub(crate) fn view(&self) -> CardView<'_> {
        CardView {
            item: &self.item,
            skipped: self.skipped,
            target: self.target.as_ref(),
            unresolved: self.unresolved,
            hint: self.hint.as_deref(),
        }
    }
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
}

pub(crate) fn review_items_interactive(
    renderer: &mut InlineRenderer,
    guard: &mut TerminalGuard,
    mut items: Vec<StructuredItem>,
    request: ReviewRequest<'_>,
) -> anyhow::Result<ReviewDecision> {
    let ReviewRequest {
        cfg,
        state_dir,
        ctx,
        commit_opts,
        open_tasks,
        recent_findings,
        transcript_preview,
        combined_warning,
        mode,
        ui,
        allow_rerecord,
        audio_stages,
    } = request;
    let repo_badge = ctx.badge_label();
    let mut current_transcript = transcript_preview.map(ToString::to_string);
    let mut active_commit_opts = commit_opts.clone();
    let mut transcript_edited = false;

    if mode.yes || !ui.is_tty {
        pin_review_targets(&mut items, open_tasks)?;
        active_commit_opts =
            effective_review_commit_opts(&active_commit_opts, &items, false, open_tasks, false);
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
        return Ok(ReviewDecision::Commit {
            items,
            transcript: active_commit_opts.raw_transcript,
            review: CaptureReview::Unreviewed,
        });
    }

    // How confirmation is asked for:
    // - Full TUI (`ui.is_tty`) → interactive review cards.
    // - `--plain` on an interactive terminal (`ui.can_prompt && !mode.json`) → `[Y/n]` prompt.
    // - No terminal, or `--json`, without `--yes` → refuse to commit, with an actionable error.
    if !ui.is_tty {
        if ui.can_prompt && !mode.json {
            return confirm_plain_commit(
                &items,
                open_tasks,
                active_commit_opts.raw_transcript.clone(),
                &active_commit_opts,
                combined_warning,
            );
        }
        return Err(ConfirmationRequired(format!(
            "refusing to commit {} without confirmation in non-interactive mode (pass --yes to commit automatically)",
            count_noun(items.len(), "item", "items")
        ))
        .into());
    }

    // Pin resolvable targets up front without aborting Review, so a saved batch containing one
    // closed or moved target can still be opened, skipped `[x]`, or edited `[e]`.
    let unresolved = pin_resolvable_targets(&mut items, open_tasks);

    // Prevent queued keystrokes pressed during ASR/LLM from accidentally committing Review.
    drain_pending_key_events(ui);

    let mut cards = ReviewCard::deal(items, &unresolved, open_tasks, recent_findings);
    let mut view_state = ReviewViewState::new(cfg.ui.show_raw_commands, allow_rerecord);
    view_state.audio_stages = audio_stages;
    let (mut cols, rows) = ui.current_size();
    view_state.max_visible_cards = Some(review_visible_cards(rows));
    let mut inline_notice: Option<String> = (!unresolved.is_empty()).then(|| {
        "Some targets are no longer open in this workspace — skip [x] or edit [e] before committing."
            .to_string()
    });
    let mut last_cancel_key = LastCancelKey::default();

    loop {
        if termination_requested() {
            return Ok(ReviewDecision::Cancel);
        }
        let effective_opts = effective_review_commit_opts(
            &active_commit_opts,
            cards.iter().map(|card| &card.item),
            cards.iter().any(|card| card.skipped),
            open_tasks,
            transcript_edited,
        );
        if view_state.help_open {
            renderer.render(&render_review_help(
                &view_state,
                cards.len(),
                cols,
                ui.color,
            ))?;
        } else {
            let banner = inline_notice.as_deref().or(combined_warning);
            let card_views: Vec<_> = cards.iter().map(ReviewCard::view).collect();
            let frame = render_review_selection(
                current_transcript.as_deref(),
                &card_views,
                &effective_opts,
                repo_badge.as_deref(),
                &view_state,
                banner,
                RenderEnv::new(ui, cols),
            );
            renderer.render_selection(&frame)?;
        }

        while !tty::poll_event(Duration::from_millis(50))? {
            if termination_requested() {
                return Ok(ReviewDecision::Cancel);
            }
        }
        let key = match tty::read_event()? {
            Event::Key(key) => key,
            Event::Resize(new_cols, new_rows) => {
                let (new_cols, new_rows) = usable_size(new_cols, new_rows);
                cols = new_cols;
                view_state.max_visible_cards = Some(review_visible_cards(new_rows));
                continue;
            }
            _ => continue,
        };
        if view_state.help_open {
            // The overlay closes on the next key press, which does nothing else; Ctrl-C still
            // discards at once.
            if is_ctrl_c(&key) {
                return Ok(ReviewDecision::Cancel);
            }
            if key.kind == KeyEventKind::Press {
                view_state.help_open = false;
            }
            continue;
        }
        let since_previous = last_cancel_key.since_previous(is_discard_key(&key), Instant::now());
        let visible = renderer.selection_visible();
        match review_key(
            &key,
            cards.len(),
            allow_rerecord,
            view_state.confirm_discard,
            since_previous,
        ) {
            ReviewKey::Commit if !visible || !renderer.can_act() || termination_requested() => {
                continue;
            }
            ReviewKey::SelectPrevious
            | ReviewKey::SelectNext
            | ReviewKey::ToggleSkip
            | ReviewKey::ToggleType
            | ReviewKey::ToggleGlobal
            | ReviewKey::CyclePriority
            | ReviewKey::ToggleCommands
            | ReviewKey::ReRecord
                if !visible =>
            {
                continue;
            }
            ReviewKey::Commit => {
                let mut selected_items: Vec<StructuredItem> = cards
                    .iter()
                    .filter(|card| !card.skipped)
                    .map(|card| card.item.clone())
                    .collect();
                if selected_items.is_empty() {
                    inline_notice = Some(
                        "All items skipped — unskip one with [x] or press [Esc] to cancel."
                            .to_string(),
                    );
                    continue;
                }
                if let Err(error) = pin_review_targets(&mut selected_items, open_tasks) {
                    inline_notice = Some(format!("Edit or skip the invalid item. {error}"));
                    continue;
                }
                let plan = match crate::planning::plan_batch(&selected_items, &effective_opts) {
                    Ok(plan) => plan,
                    Err(error) => {
                        inline_notice = Some(format!("Edit or skip the invalid item. {error}"));
                        continue;
                    }
                };
                return Ok(ReviewDecision::Commit {
                    items: plan.items,
                    transcript: plan.options.raw_transcript,
                    review: CaptureReview::Confirmed,
                });
            }
            ReviewKey::SelectPrevious => {
                view_state.select_prev(cards.len());
                inline_notice = None;
            }
            ReviewKey::SelectNext => {
                view_state.select_next(cards.len());
                inline_notice = None;
            }
            ReviewKey::ToggleSkip => {
                if let Some(card) = cards.get_mut(view_state.selected) {
                    card.skipped = !card.skipped;
                }
                inline_notice = None;
            }
            ReviewKey::ToggleType => {
                if let Some(item) = cards
                    .get_mut(view_state.selected)
                    .map(|card| &mut card.item)
                {
                    match item.kind {
                        ItemKind::Todo => {
                            item.kind = ItemKind::Finding;
                            inline_notice = None;
                        }
                        ItemKind::Finding => {
                            item.kind = ItemKind::Todo;
                            inline_notice = None;
                        }
                        ItemKind::Complete
                        | ItemKind::Update
                        | ItemKind::Annotate
                        | ItemKind::Start
                        | ItemKind::Stop => {
                            inline_notice =
                                Some("Use [e] edit to change action-type items.".to_string());
                        }
                    }
                }
            }
            ReviewKey::ToggleGlobal => {
                if let Some(item) = cards
                    .get_mut(view_state.selected)
                    .map(|card| &mut card.item)
                    && item.kind.creates_task()
                {
                    if item.project.as_deref() == Some("") {
                        item.project = None;
                    } else {
                        item.project = Some(String::new());
                    }
                    inline_notice = None;
                }
            }
            ReviewKey::CyclePriority => {
                if let Some(item) = cards
                    .get_mut(view_state.selected)
                    .map(|card| &mut card.item)
                    && item.kind.accepts_schedule()
                {
                    item.priority = match item.priority {
                        None => Some(Priority::H),
                        Some(Priority::H) => Some(Priority::M),
                        Some(Priority::M) => Some(Priority::L),
                        Some(Priority::L) => None,
                    };
                    inline_notice = None;
                }
            }
            ReviewKey::ToggleCommands => {
                view_state.show_raw_commands = !view_state.show_raw_commands;
            }
            ReviewKey::Edit => {
                renderer.clear()?;
                guard.restore();
                let items: Vec<StructuredItem> =
                    cards.iter().map(|card| card.item.clone()).collect();
                match edit_items_in_editor(
                    state_dir,
                    &items,
                    current_transcript.as_deref(),
                    cfg.behavior.annotate_transcript,
                    &cfg.behavior.default_due_time,
                    open_tasks,
                ) {
                    Ok(edited) => {
                        let spelling_hint = spelling_notice(
                            (&items, current_transcript.as_deref()),
                            (&edited.items, edited.transcript.as_deref()),
                        );
                        if edited.transcript != current_transcript {
                            transcript_edited = true;
                        }
                        current_transcript = edited.transcript;
                        active_commit_opts.raw_transcript = cfg
                            .behavior
                            .annotate_transcript
                            .then(|| current_transcript.clone())
                            .flatten();
                        // The editor pinned every target, so none is unresolved; the edited
                        // items are the new proposal, and skips start over.
                        cards = ReviewCard::deal(edited.items, &[], open_tasks, recent_findings);
                        view_state.clamp_selection(cards.len());
                        inline_notice = spelling_hint;
                    }
                    Err(e) => {
                        inline_notice = Some(format!("Edit error: {e}"));
                    }
                }
                *guard = TerminalGuard::enter(ui)?;
                drain_pending_key_events(ui);
                // The terminal may have been resized while the editor had it.
                let (new_cols, new_rows) = ui.current_size();
                cols = new_cols;
                view_state.max_visible_cards = Some(review_visible_cards(new_rows));
            }
            ReviewKey::ReRecord => return Ok(ReviewDecision::ReRecord),
            ReviewKey::Help => view_state.help_open = true,
            ReviewKey::AskDiscard => view_state.confirm_discard = true,
            ReviewKey::KeepReviewing => view_state.confirm_discard = false,
            ReviewKey::Discard => return Ok(ReviewDecision::Cancel),
            ReviewKey::Nothing => {}
        }
    }
}

/// What a key does in Review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewKey {
    Commit,
    SelectPrevious,
    SelectNext,
    ToggleSkip,
    ToggleType,
    ToggleGlobal,
    CyclePriority,
    ToggleCommands,
    Edit,
    ReRecord,
    /// `?`: show every key in an overlay until the next key press.
    Help,
    /// Esc / q: open the "Discard this capture? \[y\] yes · \[Esc\] keep reviewing" question.
    AskDiscard,
    /// `n`, or a separate Esc / q press, while the question is open: close it and do nothing
    /// else.
    KeepReviewing,
    /// Discard the capture: Ctrl-C, or `y` while the question is open.
    Discard,
    Nothing,
}

/// After an edit that corrected a misheard name or term (P11), the command that remembers its
/// spelling for later captures. Only suggested: nothing is stored unless the user runs it.
/// Descriptions are compared item by item when the edit kept the number of items, and the
/// transcript when there was one before and after.
fn spelling_notice(
    before: (&[StructuredItem], Option<&str>),
    after: (&[StructuredItem], Option<&str>),
) -> Option<String> {
    let descriptions = (before.0.len() == after.0.len())
        .then(|| before.0.iter().zip(after.0))
        .into_iter()
        .flatten()
        .map(|(old, new)| (old.description.as_str(), new.description.as_str()));
    let found = descriptions
        .chain(before.1.zip(after.1))
        .flat_map(|(old, new)| corrections(old, new))
        .next()?;
    Some(format!(
        "Keep this spelling: {}",
        spellings::add_command(&found.spelling, &found.heard)
    ))
}

fn is_ctrl_c(key: &KeyEvent) -> bool {
    key.kind != KeyEventKind::Release
        && key.code == KeyCode::Char('c')
        && key.modifiers.contains(KeyModifiers::CONTROL)
}

/// Decide what `key` does in Review with `item_count` items. Navigation also follows
/// auto-repeat; every other key acts on a press only. Discarding always asks first; while the
/// question is open only its answers act (see [`discard_key`]).
pub(crate) fn review_key(
    key: &KeyEvent,
    item_count: usize,
    allow_rerecord: bool,
    discard_question_open: bool,
    since_previous_cancel_key: Option<Duration>,
) -> ReviewKey {
    match discard_key(key, discard_question_open, true, since_previous_cancel_key) {
        DiscardKey::Discard => return ReviewKey::Discard,
        DiscardKey::Ask => return ReviewKey::AskDiscard,
        DiscardKey::Keep => return ReviewKey::KeepReviewing,
        DiscardKey::Ignore => return ReviewKey::Nothing,
        DiscardKey::Other => {}
    }
    if key.modifiers.intersects(
        KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META,
    ) {
        return ReviewKey::Nothing;
    }
    let press = key.kind == KeyEventKind::Press;
    let nav = matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat);
    let multi = item_count > 1;
    match key.code {
        KeyCode::Enter if press => ReviewKey::Commit,
        KeyCode::Up | KeyCode::Char('k') if nav && multi => ReviewKey::SelectPrevious,
        KeyCode::Down | KeyCode::Char('j') if nav && multi => ReviewKey::SelectNext,
        KeyCode::Char('x' | 'X' | ' ') if press && multi => ReviewKey::ToggleSkip,
        KeyCode::Char('t' | 'T') if press => ReviewKey::ToggleType,
        KeyCode::Char('g' | 'G') if press => ReviewKey::ToggleGlobal,
        KeyCode::Char('p' | 'P') if press => ReviewKey::CyclePriority,
        KeyCode::Char('d' | 'D') if press => ReviewKey::ToggleCommands,
        KeyCode::Char('e' | 'E') if press => ReviewKey::Edit,
        KeyCode::Char('r' | 'R') if press && allow_rerecord => ReviewKey::ReRecord,
        KeyCode::Char('?') if press => ReviewKey::Help,
        _ => ReviewKey::Nothing,
    }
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

fn confirm_plain_commit(
    items: &[StructuredItem],
    open_tasks: &[TwTask],
    transcript: Option<String>,
    commit_opts: &CommitOptions,
    warning: Option<&str>,
) -> anyhow::Result<ReviewDecision> {
    if let Some(w) = warning {
        eprintln!("warning: {}", sanitize_display_text(w));
    }
    let plan = crate::planning::plan_batch(items, commit_opts)?;
    let items = plan.items();
    let commit_opts = plan.options();
    let resolved_targets = resolve_review_targets(items, open_tasks);
    eprintln!("Proposed {}:", count_noun(items.len(), "item", "items"));
    for (idx, item) in items.iter().enumerate() {
        let proj = match item.project.as_deref() {
            Some("") => "global",
            Some(p) => p,
            None => commit_opts.default_project.as_deref().unwrap_or("global"),
        };
        let mut details = vec![format!("proj:{}", sanitize_display_text(proj))];
        let target_info = resolved_targets.get(idx).and_then(|t| t.as_ref());
        if target_info.is_none()
            && let Some(ref target) = item.target
        {
            details.push(format!("target:{}", sanitize_display_text(target)));
        }
        if let Some(ref due) = item.due {
            details.push(format!("due:{}", sanitize_display_text(due)));
        }
        if let Some(ref wait) = item.wait {
            details.push(format!("wait:{}", sanitize_display_text(wait)));
        }
        if let Some(prio) = item.priority {
            details.push(format!("P:{}", prio.as_str()));
        }
        if !item.tags.is_empty() {
            let safe_tags: Vec<String> = item
                .tags
                .iter()
                .map(|t| format!("+{}", sanitize_display_text(t)))
                .collect();
            details.push(safe_tags.join(" "));
        }
        let summary = if let Some(info) = target_info {
            let id_label = info
                .id
                .map(|n| format!("#{n} "))
                .or_else(|| {
                    item.target
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|t| format!("[{}] ", short_id(t)))
                })
                .unwrap_or_default();
            let existing = sanitize_display_text(info.description.trim());
            let proposed = sanitize_display_text(item.description.trim());
            let change = match item.kind {
                ItemKind::Complete | ItemKind::Annotate => {
                    (!proposed.is_empty()).then(|| format!(" (note: {proposed})"))
                }
                ItemKind::Update => (!proposed.is_empty() && proposed != existing)
                    .then(|| format!(" -> {proposed}")),
                ItemKind::Todo | ItemKind::Finding | ItemKind::Start | ItemKind::Stop => None,
            };
            format!("{id_label}{existing}{}", change.unwrap_or_default())
        } else {
            sanitize_display_text(&item.description)
        };
        eprintln!(
            "  {}. [{:?}] {} ({})",
            idx + 1,
            item.kind,
            summary,
            details.join(" · ")
        );
    }
    eprint!("Commit? [Y/n]: ");
    let _ = io::stderr().flush();
    let answer = read_prompt_line()?;
    if answer.is_empty() {
        return Ok(ReviewDecision::Cancel);
    }
    let trimmed = answer.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "y" || trimmed == "yes" {
        Ok(ReviewDecision::Commit {
            items: items.to_vec(),
            transcript,
            review: CaptureReview::Confirmed,
        })
    } else {
        Ok(ReviewDecision::Cancel)
    }
}
