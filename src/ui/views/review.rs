//! The Review frame: one card per proposed item with its badge, target, metadata pills and
//! related-task hint, the open form of the selected card, the optional preview of the `task`
//! commands, what a commit would save, and the key hints.

mod card;
mod form;
mod keys;
mod plain;
#[cfg(test)]
mod tests;

pub use card::{CardView, ReviewTargetInfo, kind_label};
pub use form::{CardField, FormView};
pub use keys::render_review_help;
pub use plain::plain_item_line;

use super::RenderEnv;
use super::capture::{CaptureInput, PipelineStage, render_header};
use super::hints::{LeavingReview, fit_notice};
use super::text::{Run, flow, quote_rows, viewport_window, wrap_words};
use crate::domain::CommitOptions;
use crate::planning::{BatchPlan, plan_batch};
use crate::ui::renderer::SelectionFrame;
use crate::ui::{sanitize_display_text, style};
use card::{CARD_INDENT, CardBody, badge, body_rows, target_label, title_and_detail};
use std::ops::Range;

/// The most rows the transcript above the cards takes.
const TRANSCRIPT_ROWS: usize = 2;

/// The most proposals that cannot be saved Review names; the others are counted.
pub const LEFT_OUT_ROWS: usize = 3;

/// How Review is shown, apart from the cards: the selection, the open form or overlay, the
/// command preview, the keys on offer, the size of the window of cards, and the lines the
/// workflow adds (header, summary, how to fix a warning, clipboard text).
#[derive(Debug, Clone)]
pub struct ReviewViewState {
    pub selected: usize,
    pub show_raw_commands: bool,
    pub allow_rerecord: bool,
    /// Optional viewport cap on visible cards (auto-windows around `selected` for big batches).
    pub max_visible_cards: Option<usize>,
    /// Where the capture's words came from, for the header's first steps (`Rec` or `File`, then
    /// `Transcribe`; none for typed text and saved transcripts or items).
    pub input: CaptureInput,
    /// The first cancel key was pressed: the key-hint bar asks "Discard this capture? \[y\] yes",
    /// or what [`Self::leaving`] says.
    pub confirm_discard: bool,
    /// What becomes of the capture when Review ends without a commit.
    pub leaving: LeavingReview,
    /// `v` was pressed: the whole transcript shows until the next key.
    pub transcript_open: bool,
    /// The header row drawn by the workflow, when it is not the capture stepper (a meeting keeps
    /// its own).
    pub header: Option<String>,
    /// What a commit would save, shown above the keys.
    pub summary: Option<String>,
    /// What else was proposed and cannot be saved, one line each, shown under the cards.
    pub left_out: Vec<String>,
    /// What to change so that the warning does not happen again, shown beneath it.
    pub warning_hint: Option<String>,
    /// Clipboard text that will be attached to the new tasks (`--clipboard`).
    pub clipboard: Option<String>,
    /// What the items were proposed from, when that is not the user's words.
    pub proposed_from: Option<String>,
    /// The selected card's fields are open for editing.
    pub form: Option<FormView>,
    /// A change made in Review can be undone with `u`.
    pub can_undo: bool,
    /// A corrected spelling can be remembered with `m`.
    pub spelling_offered: bool,
    /// The transcript is longer than the rows above the cards (`v` shows all of it).
    pub transcript_cut: bool,
    /// The status line is information (what a key did, or why it did nothing), not a warning.
    pub informational: bool,
}

impl ReviewViewState {
    pub fn new(show_raw_commands: bool, allow_rerecord: bool) -> Self {
        Self {
            selected: 0,
            show_raw_commands,
            allow_rerecord,
            max_visible_cards: None,
            input: CaptureInput::Microphone,
            confirm_discard: false,
            leaving: LeavingReview::default(),
            transcript_open: false,
            header: None,
            summary: None,
            left_out: Vec::new(),
            warning_hint: None,
            clipboard: None,
            proposed_from: None,
            form: None,
            can_undo: false,
            spelling_offered: false,
            transcript_cut: false,
            informational: false,
        }
    }

    /// Keep the selection on a card after the cards were replaced by `card_count` others.
    pub fn clamp_selection(&mut self, card_count: usize) {
        self.selected = self.selected.min(card_count.saturating_sub(1));
    }

    pub fn select_prev(&mut self, card_count: usize) {
        if card_count == 0 {
            return;
        }
        self.selected = if self.selected == 0 {
            card_count - 1
        } else {
            self.selected - 1
        };
    }

    pub fn select_first(&mut self) {
        self.selected = 0;
    }

    pub fn select_last(&mut self, card_count: usize) {
        self.selected = card_count.saturating_sub(1);
    }

    pub fn select_next(&mut self, card_count: usize) {
        if card_count == 0 {
            return;
        }
        self.selected = (self.selected + 1) % card_count;
    }
}

/// How many Review cards fit a terminal of `rows` rows: a card takes about three rows and the
/// header, transcript, warning, blank lines and key hints about nine. At least two.
pub fn review_visible_cards(rows: usize) -> usize {
    (rows.saturating_sub(9) / 3).max(2)
}

/// Whether `transcript` takes more than the rows Review shows above the cards at `width`.
pub fn review_transcript_is_cut(transcript: Option<&str>, width: usize) -> bool {
    transcript
        .map(|raw| sanitize_display_text(raw.trim()))
        .filter(|text| !text.is_empty())
        .is_some_and(|text| {
            wrap_words(&format!("“{text}”"), width.saturating_sub(3).max(1)).len() > TRANSCRIPT_ROWS
        })
}

/// The whole transcript, wrapped, for `v`; the next key closes it.
pub fn render_transcript_overlay(transcript: &str, width: usize, color: bool) -> Vec<String> {
    let mut lines = vec![format!("  {}", style::white_bold(color, "Transcript"))];
    lines.push(String::new());
    let text = sanitize_display_text(transcript.trim());
    let runs = [Run::words(&text, style::muted).gap(0)];
    lines.extend(flow("  ", &runs, 2, width, color));
    lines.push(String::new());
    lines.push(format!("  {}", style::muted(color, "Any key closes")));
    lines
}

/// The Review frame: one card per proposed item (kind badge, metadata pills, related-task hint,
/// skipped state), the optional `[c]` preview of the `task` commands a commit would run, a window
/// of at most `state.max_visible_cards` cards around the selection, and a key-hint bar that fits
/// `env.width` columns.
#[cfg(test)]
pub fn render_review_frame(
    transcript: Option<&str>,
    cards: &[CardView<'_>],
    commit_opts: &CommitOptions,
    repo_badge: Option<&str>,
    state: &ReviewViewState,
    warning: Option<&str>,
    env: RenderEnv,
) -> Vec<String> {
    render_review_selection(
        transcript,
        cards,
        commit_opts,
        repo_badge,
        state,
        warning,
        env,
    )
    .lines
}

/// The rows above the cards: the header, the transcript or other source, clipboard text, and the status line (a
/// warning, or information when the flag says so; its rows are returned) with how to fix a
/// warning.
fn top_rows(
    transcript: Option<&str>,
    repo_badge: Option<&str>,
    state: &ReviewViewState,
    (warning, informational): (Option<&str>, bool),
    env: RenderEnv,
) -> (Vec<String>, Range<usize>) {
    let RenderEnv { width, color, .. } = env;
    let mut lines = vec![
        state
            .header
            .clone()
            .unwrap_or_else(|| render_header(PipelineStage::Review, repo_badge, state.input, env)),
    ];
    if let Some(raw) = transcript.filter(|s| !s.trim().is_empty()) {
        let safe_raw = sanitize_display_text(raw.trim());
        lines.extend(quote_rows(&safe_raw, TRANSCRIPT_ROWS, width, color));
    }
    if let Some(source) = state.proposed_from.as_deref() {
        let text = format!("Proposed from: {}", sanitize_display_text(source));
        let runs = [Run::words(&text, style::muted).gap(0)];
        lines.extend(flow("  ", &runs, 2, width, color));
    }
    if let Some(clipboard) = state.clipboard.as_deref() {
        let lead = format!("  {} ", style::cyan(color, "⧉ clipboard:"));
        let text = sanitize_display_text(clipboard);
        let runs = [Run::words(&text, style::muted).gap(0)];
        let mut rows = flow(&lead, &runs, 4, width, color);
        rows.truncate(TRANSCRIPT_ROWS);
        lines.extend(rows);
    }
    let mut status = lines.len()..lines.len();
    if let Some(warn) = warning {
        let safe_warn = sanitize_display_text(warn);
        let glyph = if informational {
            style::cyan(color, "›")
        } else {
            style::amber(color, "⚠")
        };
        let runs = [Run::words(&safe_warn, style::muted).gap(0)];
        lines.extend(flow(&format!("  {glyph} "), &runs, 4, width, color));
        status.end = lines.len();
        if let Some(fix) = state.warning_hint.as_deref() {
            let fix = sanitize_display_text(fix);
            let runs = [Run::words(&fix, style::muted).gap(0)];
            lines.extend(flow(
                &format!("    {} ", style::dim(color, "↳")),
                &runs,
                6,
                width,
                color,
            ));
        }
    }
    (lines, status)
}

/// What else was proposed and cannot be saved: at most [`LEFT_OUT_ROWS`] lines, each marked like
/// a skipped card.
fn left_out_rows(left_out: &[String], width: usize, color: bool) -> Vec<String> {
    let mut rows: Vec<String> = left_out
        .iter()
        .take(LEFT_OUT_ROWS)
        .flat_map(|line| {
            let text = sanitize_display_text(line);
            let runs = [Run::words(&text, style::muted).gap(0)];
            let lead = format!("  {} ", style::amber(color, "⊘"));
            flow(&lead, &runs, 4, width, color)
        })
        .collect();
    if left_out.len() > LEFT_OUT_ROWS {
        let more = format!("and {} more", left_out.len() - LEFT_OUT_ROWS);
        rows.push(format!("    {}", style::muted(color, &more)));
    }
    rows
}

/// The Review frame with explicit card boundaries for the interactive renderer.
pub fn render_review_selection(
    transcript: Option<&str>,
    cards: &[CardView<'_>],
    commit_opts: &CommitOptions,
    repo_badge: Option<&str>,
    state: &ReviewViewState,
    warning: Option<&str>,
    env: RenderEnv,
) -> SelectionFrame {
    let RenderEnv { width, color, .. } = env;
    let active: Vec<_> = cards
        .iter()
        .filter(|card| !card.skipped)
        .map(|card| card.item.clone())
        .collect();
    let has_unresolved_active_target = cards.iter().any(|card| !card.skipped && card.unresolved);
    let plan = (!has_unresolved_active_target)
        .then(|| plan_batch(&active, commit_opts).ok())
        .flatten();
    let commit_state = match &plan {
        None => keys::CommitState::Invalid,
        Some(_) if active.is_empty() => keys::CommitState::AllSkipped,
        Some(_) => keys::CommitState::Ready,
    };
    let (warning, informational) = if plan.is_some() {
        (warning, state.informational)
    } else {
        (
            Some("These items cannot be saved yet: edit or skip the invalid ones."),
            false,
        )
    };
    let (mut lines, status) =
        top_rows(transcript, repo_badge, state, (warning, informational), env);
    lines.push(String::new());

    // Enter also saves the cards out of sight, so the row that says there are more says it too.
    let saves = if commit_state != keys::CommitState::Ready {
        String::new()
    } else if active.len() == cards.len() {
        format!("Enter saves all {}", cards.len())
    } else {
        format!("Enter saves {} of {}", active.len(), cards.len())
    };
    let more = |arrow: &str, hidden: usize, place: &str, saves: &str| {
        let mut text = format!("{arrow} {hidden} more {place}");
        if !saves.is_empty() {
            text.push_str(&format!(" · {saves}"));
        }
        let runs = [Run::words(&text, style::muted).gap(0)];
        flow("  ", &runs, 4, width, color)
    };
    let (win_start, win_end) =
        viewport_window(cards.len(), state.selected, state.max_visible_cards);
    if win_start > 0 {
        let saves = if win_end < cards.len() { "" } else { &saves };
        lines.extend(more("↑", win_start, "above", saves));
    }
    let mut card_rows = Vec::new();
    let mut form_fields = Vec::new();
    let mut planned_index = win_start
        - cards
            .iter()
            .take(win_start)
            .filter(|card| card.skipped)
            .count();
    for (idx, card) in cards.iter().enumerate().take(win_end).skip(win_start) {
        let start = lines.len();
        let planned = (!card.skipped).then(|| {
            planned_index += 1;
            planned_index - 1
        });
        let (rows, fields) = card_lines(
            card,
            idx == state.selected,
            plan.as_ref().zip(planned),
            commit_opts,
            state,
            env,
        );
        lines.extend(rows);
        form_fields.extend(fields.iter().map(|f| start + f.start..start + f.end));
        card_rows.push(start..lines.len());
        if idx + 1 < win_end {
            lines.push(String::new());
        }
    }
    if win_end < cards.len() {
        lines.extend(more("↓", cards.len() - win_end, "below", &saves));
    }

    lines.push(String::new());
    lines.extend(left_out_rows(&state.left_out, width, color));
    if let Some(summary) = state
        .summary
        .as_deref()
        .filter(|_| commit_state == keys::CommitState::Ready)
    {
        let summary = sanitize_display_text(summary);
        let runs = [Run::words(&summary, style::muted).gap(0)];
        lines.extend(flow("  ", &runs, 2, width, color));
    }
    lines.push(if state.confirm_discard {
        fit_notice(state.leaving.question(), width, color)
    } else if state.form.is_some() {
        form::form_key_bar(width, color)
    } else {
        keys::review_key_bar(cards, state, commit_state, width, color)
    });
    SelectionFrame {
        lines,
        cards: card_rows,
        fields: form_fields,
        first: win_start,
        selected: state.selected,
        total: cards.len(),
        unseen_note: saves,
        status,
        enabled: plan.is_some(),
    }
}

/// The rows of one card: its title row and, unless it is skipped, its open form or its body.
/// `planned` is the batch plan with this card's index in it. Also the rows of
/// each field of the form, up to the focused one (none without a form).
fn card_lines(
    card: &CardView<'_>,
    selected: bool,
    planned: Option<(&BatchPlan, usize)>,
    commit_opts: &CommitOptions,
    state: &ReviewViewState,
    env: RenderEnv,
) -> (Vec<String>, Vec<Range<usize>>) {
    let RenderEnv {
        now, width, color, ..
    } = env;
    let item = planned.map_or(card.item, |(plan, at)| &plan.items()[at]);
    let operation = planned.map(|(plan, at)| &plan.operations()[at]);
    let opts = planned.map_or(commit_opts, |(plan, _)| plan.options());
    let pointer = if selected {
        style::cyan(color, "▸")
    } else {
        " ".to_string()
    };
    let (badge, label_paint, title_paint): (String, super::Paint, super::Paint) = if card.skipped {
        (style::muted(color, "⊘ SKIP   "), style::muted, style::muted)
    } else {
        (badge(item.kind, color), style::muted, style::white_bold)
    };
    let label = target_label(item, card.target);
    let (title, detail) = title_and_detail(item, card.target);
    let lead = format!("{pointer} {badge}  ");
    let runs = [
        Run::pill(&label, label_paint).gap(0),
        Run::words(&title, title_paint),
    ];
    let mut rows = flow(&lead, &runs, CARD_INDENT, width, color);
    if card.skipped {
        return (rows, Vec::new());
    }
    let mut fields = Vec::new();
    match state.form.as_ref().filter(|_| selected) {
        Some(form_view) => {
            let (form, form_fields) =
                form::form_rows(form_view, item, card.original, opts, now, width, color);
            let title = rows.len();
            fields.extend(form_fields.iter().map(|f| title + f.start..title + f.end));
            rows.extend(form);
        }
        None => rows.extend(body_rows(
            &CardBody {
                card,
                item,
                operation,
                opts,
                show_commands: state.show_raw_commands,
            },
            detail,
            now,
            width,
            color,
        )),
    }
    (rows, fields)
}
