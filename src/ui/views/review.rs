//! The Review frame: one card per proposed item with its badge, target, metadata pills and
//! related-task hint, the optional preview of the `task` commands, and the key hints.

use chrono::{DateTime, Local};

use super::RenderEnv;
use super::capture::{PipelineStage, render_header};
use super::help::{HelpGroup, render_help};
use super::hints::{ESSENTIAL, KeyHint, REVIEW_DISCARD_NOTICE, fit_notice, render_key_hints};
use super::stepper::Paint;
use super::text::{Run, flow, quote_rows, viewport_window};
use crate::domain::{CommitOptions, ItemKind, Priority, StructuredItem};
use crate::planning::plan_batch;
use crate::taskwarrior::{format_dated_due_pill, preview_operation};
use crate::ui::renderer::SelectionFrame;
use crate::ui::{sanitize_display_text, style};

/// Where a card's text starts, after the pointer and the kind badge; its rows wrap back to here.
const CARD_INDENT: usize = 13;
/// The most rows the transcript above the cards takes.
const TRANSCRIPT_ROWS: usize = 2;

/// Resolved display metadata for an existing task targeted by a Review card (`Complete`,
/// `Update`, `Annotate`, `Start`, `Stop`). Keeps Review human-readable without mutating the
/// item's pinned UUID (`target`) or its note/rename text (`description`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewTargetInfo {
    pub id: Option<u64>,
    pub description: String,
}

/// One Review card as the view draws it: the proposed item, whether it is skipped, the existing
/// task it acts on, whether its target is unusable (not open in the workspace: it must be
/// skipped or edited), and the "similar to …" hint. Built for each frame from the card that the
/// application keeps (`application::review::ReviewCard`).
#[derive(Debug, Clone, Copy)]
pub struct CardView<'a> {
    pub item: &'a StructuredItem,
    pub skipped: bool,
    pub target: Option<&'a ReviewTargetInfo>,
    pub unresolved: bool,
    pub hint: Option<&'a str>,
}

impl<'a> CardView<'a> {
    /// A card for `item` with nothing looked up and nothing skipped.
    #[cfg(test)]
    pub fn new(item: &'a StructuredItem) -> Self {
        Self {
            item,
            skipped: false,
            target: None,
            unresolved: false,
            hint: None,
        }
    }
}

/// How Review is shown, apart from the cards: the selection, the command preview, the keys on
/// offer and the size of the window of cards.
#[derive(Debug, Clone)]
pub struct ReviewViewState {
    pub selected: usize,
    pub show_raw_commands: bool,
    pub allow_rerecord: bool,
    /// Optional viewport cap on visible cards (auto-windows around `selected` for big batches).
    pub max_visible_cards: Option<usize>,
    /// Whether this capture was recorded and transcribed, so the header shows those stages
    /// (`false` for typed text and saved transcripts or items).
    pub audio_stages: bool,
    /// The first cancel key was pressed: the key-hint bar asks "Discard this capture? \[y\] yes".
    pub confirm_discard: bool,
    /// `?` was pressed: the help overlay shows until the next key.
    pub help_open: bool,
}

impl ReviewViewState {
    pub fn new(show_raw_commands: bool, allow_rerecord: bool) -> Self {
        Self {
            selected: 0,
            show_raw_commands,
            allow_rerecord,
            max_visible_cards: None,
            audio_stages: true,
            confirm_discard: false,
            help_open: false,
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

/// The Review frame: one card per proposed item (kind badge, metadata pills, related-task hint,
/// skipped state), the optional `[d]` preview of the `task` commands a commit would run, a window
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
    let RenderEnv {
        now, width, color, ..
    } = env;
    let mut lines = Vec::new();
    lines.push(render_header(
        PipelineStage::Review,
        repo_badge,
        false,
        state.audio_stages,
        env,
    ));

    if let Some(raw) = transcript.filter(|s| !s.trim().is_empty()) {
        let safe_raw = sanitize_display_text(raw.trim());
        lines.extend(quote_rows(&safe_raw, TRANSCRIPT_ROWS, width, color));
    }

    let active: Vec<_> = cards
        .iter()
        .filter(|card| !card.skipped)
        .map(|card| card.item.clone())
        .collect();
    let has_unresolved_active_target = cards.iter().any(|card| !card.skipped && card.unresolved);
    let plan = (!has_unresolved_active_target)
        .then(|| plan_batch(&active, commit_opts).ok())
        .flatten();
    let warning = if plan.is_some() {
        warning
    } else {
        Some("Cannot commit these items. Edit or skip invalid entries.")
    };
    let status = warning.map(|_| lines.len());
    if let Some(warn) = warning {
        let safe_warn = sanitize_display_text(warn);
        lines.push(format!(
            "  {} {}",
            style::amber(color, "⚠"),
            style::muted(color, &safe_warn)
        ));
    }

    lines.push(String::new());

    let multi = cards.len() > 1;
    let (win_start, win_end) =
        viewport_window(cards.len(), state.selected, state.max_visible_cards);
    if win_start > 0 {
        lines.push(format!(
            "  {}",
            style::dim(color, &format!("↑ {win_start} more above"))
        ));
    }

    let mut card_rows = Vec::new();
    let mut planned_index = win_start
        - cards
            .iter()
            .take(win_start)
            .filter(|card| card.skipped)
            .count();
    let commit_opts = plan.as_ref().map_or(commit_opts, |p| p.options());
    for (idx, card) in cards.iter().enumerate().take(win_end).skip(win_start) {
        let start = lines.len();
        let is_selected = idx == state.selected;
        let is_skipped = card.skipped;
        let planned = if is_skipped {
            None
        } else {
            let index = planned_index;
            planned_index += 1;
            plan.as_ref()
                .map(|p| (&p.items()[index], &p.operations()[index]))
        };
        let item = planned.map_or(card.item, |(item, _)| item);
        let pointer = if is_selected {
            style::cyan(color, "▸")
        } else {
            " ".to_string()
        };

        let badge = if is_skipped {
            style::dim(color, "⊘ SKIP   ")
        } else {
            match item.kind {
                ItemKind::Todo => style::green(color, "+ TODO   "),
                ItemKind::Finding => style::amber(color, "◆ FINDING"),
                ItemKind::Complete => style::cyan(color, "✓ DONE   "),
                ItemKind::Update => style::cyan(color, "✎ EDIT   "),
                ItemKind::Annotate => style::cyan(color, "✎ NOTE   "),
                ItemKind::Start => style::green(color, "▶ START  "),
                ItemKind::Stop => style::amber(color, "■ STOP   "),
            }
        };

        let target_info = card.target;
        let target_label = if let Some(info) = target_info {
            if let Some(id) = info.id {
                format!("#{id}")
            } else if let Some(t) = item
                .target
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let short: String = sanitize_display_text(t).chars().take(8).collect();
                format!("[{short}]")
            } else {
                String::new()
            }
        } else {
            item.target
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .map(|t| {
                    let safe_t = sanitize_display_text(t.trim());
                    if safe_t.chars().all(|c| c.is_ascii_digit()) {
                        format!("#{safe_t}")
                    } else {
                        let short: String = safe_t.chars().take(8).collect();
                        format!("[{short}]")
                    }
                })
                .unwrap_or_default()
        };

        let safe_desc = sanitize_display_text(item.description.trim());
        let (desc_text, action_detail) = if let Some(info) = target_info {
            let existing = sanitize_display_text(info.description.trim());
            let title = if existing.is_empty() {
                safe_desc.clone()
            } else {
                existing
            };
            let detail = match item.kind {
                ItemKind::Complete | ItemKind::Annotate => {
                    (!safe_desc.is_empty()).then(|| format!("note: {safe_desc}"))
                }
                ItemKind::Update => (!safe_desc.is_empty() && safe_desc != title)
                    .then(|| format!("rename: {safe_desc}")),
                ItemKind::Todo | ItemKind::Finding | ItemKind::Start | ItemKind::Stop => None,
            };
            (title, detail)
        } else {
            let title = if safe_desc.is_empty() {
                match item.kind {
                    ItemKind::Complete => "(mark task complete)".to_string(),
                    ItemKind::Start => "(start active timer)".to_string(),
                    ItemKind::Stop => "(stop active timer)".to_string(),
                    ItemKind::Update => "(update task metadata)".to_string(),
                    ItemKind::Todo | ItemKind::Finding | ItemKind::Annotate => safe_desc,
                }
            } else {
                safe_desc
            };
            (title, None)
        };

        let (label_paint, title_paint): (Paint, Paint) = if is_skipped {
            (style::dim, style::dim)
        } else {
            (style::cyan, style::white_bold)
        };
        let lead = format!("{pointer} {badge}  ");
        let title = [
            Run::pill(&target_label, label_paint).gap(0),
            Run::words(&desc_text, title_paint),
        ];
        lines.extend(flow(&lead, &title, CARD_INDENT, width, color));

        if !is_skipped {
            let pad = " ".repeat(CARD_INDENT);
            // The mark in `mark_paint`, the text after it in `paint`.
            let marked = |mark: &str, mark_paint: Paint, text: &str, paint: Paint| {
                let lead = format!("{pad}{}", mark_paint(color, mark));
                flow(
                    &lead,
                    &[Run::words(text, paint).gap(0)],
                    CARD_INDENT + 2,
                    width,
                    color,
                )
            };
            if let Some(detail) = action_detail {
                lines.extend(marked("↳ ", style::dim, &detail, style::dim));
            }
            let pills = build_metadata_pills(item, commit_opts, now);
            if !pills.is_empty() {
                let runs: Vec<Run<'_>> = pills
                    .iter()
                    .map(|(text, paint)| Run::pill(text, *paint))
                    .collect();
                lines.extend(flow(&pad, &runs, CARD_INDENT, width, color));
            }

            if let Some(hint) = card.hint {
                lines.extend(marked(
                    "↳ ",
                    style::amber,
                    &sanitize_display_text(hint),
                    style::muted,
                ));
            }

            if state.show_raw_commands
                && let Some((_, operation)) = planned
            {
                for cmd in preview_operation(operation) {
                    lines.extend(marked(
                        "$ ",
                        style::dim,
                        &sanitize_display_text(&cmd),
                        style::dim,
                    ));
                }
            }
        }

        card_rows.push(start..lines.len());
        if idx + 1 < win_end {
            lines.push(String::new());
        }
    }

    if win_end < cards.len() {
        lines.push(format!(
            "  {}",
            style::dim(color, &format!("↓ {} more below", cards.len() - win_end))
        ));
    }

    lines.push(String::new());
    let finish = |lines| SelectionFrame {
        lines,
        cards: card_rows,
        first: win_start,
        selected: state.selected,
        total: cards.len(),
        status,
        enabled: plan.is_some(),
    };
    if state.confirm_discard {
        lines.push(fit_notice(&REVIEW_DISCARD_NOTICE, width, color));
        return finish(lines);
    }
    let active = cards.iter().filter(|card| !card.skipped).count();
    let mut controls = if plan.is_none() {
        Vec::new()
    } else {
        let commit_hint = if multi && active < cards.len() {
            format!("[Enter] commit ({active}/{})", cards.len())
        } else {
            "[Enter] commit".to_string()
        };
        vec![KeyHint::new(commit_hint, ESSENTIAL).or_short("Enter commit")]
    };
    if multi {
        controls.push(KeyHint::new("[↑/↓] select", 1));
        controls.push(KeyHint::new("[x] skip", 2));
    }
    controls.push(KeyHint::new("[t] type", 4));
    controls.push(KeyHint::new("[g] global", 6));
    controls.push(KeyHint::new("[p] prio", 5));
    controls.push(if state.show_raw_commands {
        KeyHint::new("[d] hide cmds", 7).or_short("[d] cmds")
    } else {
        KeyHint::new("[d] cmds", 7)
    });
    controls.push(if plan.is_none() {
        KeyHint::new("[e] edit", ESSENTIAL).or_short("e edit")
    } else {
        KeyHint::new("[e] edit", 2)
    });
    if state.allow_rerecord {
        controls.push(KeyHint::new("[r] re-record", 3));
    }
    controls.push(KeyHint::new("[?] help", 1));
    controls.push(KeyHint::new("[Esc/q] cancel", ESSENTIAL).or_short("Esc cancel"));

    lines.push(render_key_hints(&controls, width, color));
    finish(lines)
}

/// The `?` overlay for Review with `card_count` cards: every key Review takes right now.
pub fn render_review_help(
    state: &ReviewViewState,
    card_count: usize,
    width: usize,
    color: bool,
) -> Vec<String> {
    let multi = card_count > 1;
    let mut save = vec![("Enter", "Commit the items that are not skipped")];
    if state.allow_rerecord {
        save.push(("r", "Throw the recording away and record again"));
    }
    save.push(("Esc or q", "Ask whether to discard, then y discards"));
    save.push(("Ctrl+C", "Discard at once"));
    let mut items = Vec::new();
    if multi {
        items.push(("↑/↓ or k/j", "Select an item"));
        items.push(("Space or x", "Skip the selected item, or bring it back"));
    }
    items.extend([
        ("t", "Switch a new item between task and finding"),
        (
            "g",
            "Switch a new item between no project and the current one",
        ),
        ("p", "Cycle the priority: high, medium, low, none"),
        ("e", "Edit every item and the transcript in your editor"),
    ]);
    let groups = [
        HelpGroup::new("Save or leave", save),
        HelpGroup::new(if multi { "Items" } else { "The item" }, items),
        HelpGroup::new(
            "Show",
            vec![("d", "Show or hide the task commands that will run")],
        ),
    ];
    render_help("Review", &groups, width, color)
}

fn build_metadata_pills(
    item: &StructuredItem,
    opts: &CommitOptions,
    now: DateTime<Local>,
) -> Vec<(String, Paint)> {
    let mut pills = Vec::new();
    if item.kind.accepts_project() {
        // A new task without a project goes to the default one; an update leaves it alone.
        let project = item.project.as_deref().or(item
            .kind
            .creates_task()
            .then_some(opts.default_project.as_deref())
            .flatten());
        match project {
            Some("") if item.kind.creates_task() => {
                pills.push(("proj:global".to_string(), style::cyan as Paint));
            }
            Some("") => pills.push(("proj:(clear)".to_string(), style::cyan)),
            Some(p) => pills.push((format!("proj:{}", sanitize_display_text(p)), style::purple)),
            None => {}
        }
    }

    if item.kind.accepts_schedule()
        && let Some(due) = item.due.as_deref()
    {
        let pill = format_dated_due_pill(due, now);
        pills.push((format!("due:{}", sanitize_display_text(&pill)), style::cyan));
    }
    if item.kind.accepts_schedule()
        && let Some(wait) = item.wait.as_deref()
    {
        let pill = format_dated_due_pill(wait, now);
        pills.push((
            format!("wait:{}", sanitize_display_text(&pill)),
            style::amber,
        ));
    }
    if item.kind.accepts_schedule()
        && let Some(prio) = item.priority
    {
        let paint: Paint = match prio {
            Priority::H => style::red,
            Priority::M => style::amber,
            Priority::L => style::dim,
        };
        pills.push((format!("P:{}", prio.as_str()), paint));
    }

    // A finding always gets the finding tag, and its FINDING badge already says so.
    let mut all_tags = Vec::new();
    if item.kind == ItemKind::Finding {
        all_tags.push(opts.finding_tag.clone());
    }
    if item.kind.creates_task() {
        if let Some(extra) = opts.extra_tag.as_deref()
            && !all_tags.iter().any(|t| t == extra)
        {
            all_tags.push(extra.to_string());
        }
        for t in &opts.default_tags {
            if !all_tags.contains(t) {
                all_tags.push(t.clone());
            }
        }
    }
    for t in &item.tags {
        if !all_tags.contains(t) {
            all_tags.push(t.clone());
        }
    }
    let shown_by_badge = (item.kind == ItemKind::Finding).then_some(opts.finding_tag.as_str());
    for tag in all_tags
        .iter()
        .filter(|tag| Some(tag.as_str()) != shown_by_badge)
    {
        pills.push((format!("#{}", sanitize_display_text(tag)), style::muted));
    }
    pills
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::views::display_width;

    #[test]
    fn help_lists_only_the_keys_review_takes_and_fits_every_width() {
        let mut state = ReviewViewState::new(false, false);
        for width in [30, 50, 80, 120] {
            let single = render_review_help(&state, 1, width, false).join("\n");
            let multi = render_review_help(&state, 3, width, false);
            for line in &multi {
                assert!(display_width(line) <= width, "{width}: {line:?}");
            }
            let multi = multi.join("\n");
            assert!(multi.contains("Skip the"), "{multi}");
            assert!(
                !single.contains("Skip") && !single.contains("Select"),
                "{single}"
            );
            assert!(!multi.contains("record again"), "{multi}");
        }
        state.allow_rerecord = true;
        let rerecord = render_review_help(&state, 1, 80, false).join("\n");
        assert!(rerecord.contains("record again"), "{rerecord}");
    }
}
