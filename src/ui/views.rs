//! Pure rendering of every terminal view: the capture pipeline frames (recording,
//! transcription, structuring, Review), receipts, `ask` answers, the `today`/`triage`/`findings`
//! views, the `digest` report, the `doctor` checklist and the meeting frames.
//!
//! Functions here only build lines of text from their arguments; they do not read input, run
//! Taskwarrior or write to a stream, which is what keeps them unit-testable. Every piece of text
//! that came from speech, the LLM or Taskwarrior is passed through [`sanitize_display_text`]
//! before it is placed in a line, and interactive frames are laid out to fit the `width` they
//! are given so the [`InlineRenderer`](crate::ui::renderer::InlineRenderer) row accounting stays
//! correct.

use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Local};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::domain::{CommitOptions, CommittedKind, ItemKind, Priority, StructuredItem};
use crate::history::CommittedItem;
use crate::meeting::store::{MeetingListEntry, MeetingRecord, format_human_duration};
use crate::planning::plan_batch;
use crate::taskwarrior::{
    TwTask, format_dated_due_pill, format_due_pill, preview_operation, short_id,
};
use crate::text::search::SearchQuery;
use crate::text::strip_ansi;
use crate::ui::renderer::SelectionFrame;
use crate::ui::waveform::WaveformMeter;
use crate::ui::{count_noun, sanitize_display_text, style};

pub const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineStage {
    Recording,
    Transcribing,
    Structuring,
    Review,
    #[expect(
        dead_code,
        reason = "no capture flow reports a committing stage yet; package 2f decides"
    )]
    Committing,
}

/// Resolved display metadata for an existing task targeted by a Review card (`Complete`,
/// `Update`, `Annotate`, `Start`, `Stop`). Keeps Review human-readable without mutating the
/// item's pinned UUID (`target`) or its note/rename text (`description`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewTargetInfo {
    pub id: Option<u64>,
    pub description: String,
}

/// Look up the existing task each mutation item targets against `open_tasks` (matching by numeric
/// working ID, exact UUID, or unique ≥4-char UUID prefix).
pub fn resolve_review_targets(
    items: &[StructuredItem],
    open_tasks: &[TwTask],
) -> Vec<Option<ReviewTargetInfo>> {
    items
        .iter()
        .map(|item| {
            if !matches!(
                item.kind,
                ItemKind::Complete
                    | ItemKind::Update
                    | ItemKind::Annotate
                    | ItemKind::Start
                    | ItemKind::Stop
            ) {
                return None;
            }
            let target = item.target.as_deref()?.trim();
            if target.is_empty() {
                return None;
            }
            let matched = if let Some(num_str) = target.strip_prefix('#').or(Some(target))
                && !num_str.is_empty()
                && num_str.chars().all(|c| c.is_ascii_digit())
            {
                let id = num_str.parse::<u64>().ok().filter(|&v| v > 0)?;
                open_tasks.iter().find(|t| t.id == Some(id))
            } else if let Some(exact) = open_tasks
                .iter()
                .find(|t| t.uuid.eq_ignore_ascii_case(target))
            {
                Some(exact)
            } else if target.len() >= 4 && target.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
            {
                let lower = target.to_ascii_lowercase();
                let mut matches = open_tasks
                    .iter()
                    .filter(|t| t.uuid.to_ascii_lowercase().starts_with(&lower));
                let first = matches.next();
                if matches.next().is_none() {
                    first
                } else {
                    None
                }
            } else {
                None
            }?;
            Some(ReviewTargetInfo {
                id: matched.id.filter(|&v| v > 0),
                description: matched.description.clone(),
            })
        })
        .collect()
}

/// Interactive per-card selection/skip state during the Review stage.
#[derive(Debug, Clone)]
pub struct ReviewViewState {
    pub selected: usize,
    pub skipped: Vec<bool>,
    pub show_raw_commands: bool,
    pub allow_rerecord: bool,
    /// Optional capture-time duplicate / related task hint aligned with each item index.
    pub related_hints: Vec<Option<String>>,
    /// Resolved existing-task identity and description for mutation items, aligned with each index.
    pub target_tasks: Vec<Option<ReviewTargetInfo>>,
    /// Flags items whose target is no longer an open task in the workspace (must be skipped/edited).
    pub unresolved_targets: Vec<bool>,
    /// Optional viewport cap on visible cards (auto-windows around `selected` for big batches).
    pub max_visible_cards: Option<usize>,
    /// Whether this capture was recorded and transcribed, so the header shows those stages
    /// (`false` for typed text and saved transcripts or items).
    pub audio_stages: bool,
    /// The first cancel key was pressed: the key-hint bar asks "Discard this capture? \[y\] yes".
    pub confirm_discard: bool,
}

impl ReviewViewState {
    pub fn new(item_count: usize, show_raw_commands: bool, allow_rerecord: bool) -> Self {
        Self {
            selected: 0,
            skipped: vec![false; item_count],
            show_raw_commands,
            allow_rerecord,
            related_hints: vec![None; item_count],
            target_tasks: vec![None; item_count],
            unresolved_targets: vec![false; item_count],
            max_visible_cards: None,
            audio_stages: true,
            confirm_discard: false,
        }
    }

    pub fn sync_after_edit(&mut self, item_count: usize) {
        self.selected = self.selected.min(item_count.saturating_sub(1));
        self.skipped = vec![false; item_count];
        self.related_hints = vec![None; item_count];
        self.target_tasks = vec![None; item_count];
        self.unresolved_targets = vec![false; item_count];
    }

    pub fn select_prev(&mut self, item_count: usize) {
        if item_count == 0 {
            return;
        }
        self.selected = if self.selected == 0 {
            item_count - 1
        } else {
            self.selected - 1
        };
    }

    pub fn select_next(&mut self, item_count: usize) {
        if item_count == 0 {
            return;
        }
        self.selected = (self.selected + 1) % item_count;
    }

    pub fn toggle_skip_selected(&mut self) {
        if let Some(slot) = self.skipped.get_mut(self.selected) {
            *slot = !*slot;
        }
    }

    pub fn active_count(&self) -> usize {
        self.skipped.iter().filter(|&&s| !s).count()
    }
}

/// Render the compact top pipeline header (`● REC ▸ Transcribe ▸ Structure ▸ Commit  [repo: name]`).
/// Without `audio_stages` (typed input) the recording and transcription stages are left out.
pub fn render_header(
    stage: PipelineStage,
    repo_badge: Option<&str>,
    color: bool,
    paused: bool,
    audio_stages: bool,
) -> String {
    let rec = match stage {
        PipelineStage::Recording if paused => style::amber(color, "❚❚ PAUSED"),
        PipelineStage::Recording => style::red(color, "● REC"),
        _ => style::dim(color, "✓ Rec"),
    };
    let trans = match stage {
        PipelineStage::Transcribing => style::cyan_bold(color, "● Transcribe"),
        PipelineStage::Structuring | PipelineStage::Review | PipelineStage::Committing => {
            style::dim(color, "✓ Transcribe")
        }
        _ => style::dim(color, "Transcribe"),
    };
    let struc = match stage {
        PipelineStage::Structuring => style::cyan_bold(color, "● Structure"),
        PipelineStage::Review | PipelineStage::Committing => style::dim(color, "✓ Structure"),
        _ => style::dim(color, "Structure"),
    };
    let commit = match stage {
        PipelineStage::Review => style::green(color, "● Review"),
        PipelineStage::Committing => style::green(color, "● Commit"),
        _ => style::dim(color, "Commit"),
    };

    let sep = style::dim(color, " ▸ ");
    let mut line = if audio_stages {
        format!("{rec}{sep}{trans}{sep}{struc}{sep}{commit}")
    } else {
        format!("{struc}{sep}{commit}")
    };
    if let Some(repo) = repo_badge {
        let safe_repo = sanitize_display_text(repo);
        let badge = style::purple(color, &format!("[repo: {safe_repo}]"));
        line.push_str(&format!("  {badge}"));
    }
    line
}

/// Display width of `text` in terminal columns, ignoring colour codes.
pub fn display_width(text: &str) -> usize {
    UnicodeWidthStr::width(strip_ansi(text).as_str())
}

/// One entry of a view's key-hint bar.
#[derive(Debug, Clone)]
pub struct KeyHint {
    text: String,
    /// Shorter text used when the bar does not fit.
    short: Option<String>,
    /// [`ESSENTIAL`] for the hints a bar always keeps (the primary action and cancel); hints
    /// with larger numbers are shortened and then dropped first.
    priority: u8,
}

/// Priority of a hint that is never dropped.
pub const ESSENTIAL: u8 = 0;

impl KeyHint {
    pub fn new(text: impl Into<String>, priority: u8) -> Self {
        Self {
            text: text.into(),
            short: None,
            priority,
        }
    }

    pub fn or_short(mut self, short: impl Into<String>) -> Self {
        self.short = Some(short.into());
        self
    }
}

const HINT_INDENT: &str = "  ";
const HINT_SEPARATOR: &str = " · ";
/// Ends a key-hint bar that had to leave hints out.
const MORE_KEYS: &str = "…";

/// Lay out `hints` (in display order) on one row of at most `width` columns, indented by two.
/// While the bar is too wide, the least important hints are first shortened and then dropped
/// (ending the bar with `…`); essential hints always stay. Returns plain text.
pub fn fit_key_hints(hints: &[KeyHint], width: usize) -> String {
    let mut shortened = vec![false; hints.len()];
    let mut shown = vec![true; hints.len()];
    let layout = |shortened: &[bool], shown: &[bool]| {
        let mut parts: Vec<&str> = hints
            .iter()
            .enumerate()
            .filter(|(i, _)| shown[*i])
            .map(|(i, h)| match (&h.short, shortened[i]) {
                (Some(short), true) => short.as_str(),
                _ => h.text.as_str(),
            })
            .collect();
        if shown.iter().any(|s| !s) {
            parts.push(MORE_KEYS);
        }
        format!("{HINT_INDENT}{}", parts.join(HINT_SEPARATOR))
    };

    // Least important first; among equals, the later hint gives way first.
    let mut order: Vec<usize> = (0..hints.len()).collect();
    order.sort_by_key(|&i| (std::cmp::Reverse(hints[i].priority), std::cmp::Reverse(i)));

    let mut line = layout(&shortened, &shown);
    for &i in &order {
        if display_width(&line) <= width {
            return line;
        }
        if hints[i].short.is_some() {
            shortened[i] = true;
            line = layout(&shortened, &shown);
        }
    }
    for &i in &order {
        if display_width(&line) <= width || hints[i].priority == ESSENTIAL {
            break;
        }
        shown[i] = false;
        line = layout(&shortened, &shown);
    }
    line
}

/// The first of `variants` (longest first) that fits `width` columns after the two-column
/// indent, or the last one.
fn first_fitting<'a>(variants: &[&'a str], width: usize) -> &'a str {
    variants
        .iter()
        .copied()
        .find(|v| display_width(v) + HINT_INDENT.len() <= width)
        .unwrap_or_else(|| variants.last().copied().unwrap_or_default())
}

/// The question that replaces the recording's key hints after the first cancel key.
const RECORDING_DISCARD_NOTICE: [&str; 4] = [
    "⚠ Discard this recording? [y] yes · [Esc] keep recording · [Enter] send it",
    "⚠ Discard this recording? [y] yes · [Esc] keep recording",
    "⚠ Discard recording? [y] yes · [Esc] no",
    "⚠ Discard? [y] yes · [Esc] no",
];

/// The question that replaces Review's key hints after the first cancel key.
const REVIEW_DISCARD_NOTICE: [&str; 3] = [
    "⚠ Discard this capture? [y] yes · [Esc] keep reviewing",
    "⚠ Discard this capture? [y] yes · [Esc] no",
    "⚠ Discard? [y] yes · [Esc] no",
];

/// The question shown below the transcribing or structuring progress after the first Esc, while
/// a long recording is processed.
const PROCESSING_DISCARD_NOTICE: [&str; 4] = [
    "⚠ Discard the recording? [y] yes · [Esc] keep it (processing continues)",
    "⚠ Discard the recording? [y] yes · [Esc] keep it",
    "⚠ Discard recording? [y] yes · [Esc] no",
    "⚠ Discard? [y] yes · [Esc] no",
];

/// The row added below the transcribing or structuring progress after the first Esc on a long
/// recording, asking whether to discard it. Fits `width` columns.
pub fn render_processing_discard_notice(width: usize, color: bool) -> String {
    format!(
        "{HINT_INDENT}{}",
        style::amber(color, first_fitting(&PROCESSING_DISCARD_NOTICE, width))
    )
}

/// Compute a responsive waveform bar width that prevents wrapping on narrow splits/overlays.
pub fn responsive_waveform_width(term_cols: usize) -> usize {
    term_cols.saturating_sub(38).clamp(12, 36)
}

/// How many Review cards fit a terminal of `rows` rows: a card takes about three rows and the
/// header, transcript, warning, blank lines and key hints about nine. At least two.
pub fn review_visible_cards(rows: usize) -> usize {
    (rows.saturating_sub(9) / 3).max(2)
}

/// How many task rows the Today view shows in a terminal of `rows` rows: what its eight rows of
/// chrome leave (header, status, two blank lines, the two scroll markers, the key hints and the
/// row the cursor rests on). At least three.
pub fn today_viewport_rows(rows: usize) -> usize {
    rows.saturating_sub(8).max(3)
}

/// Recording frame with live waveform, VU meter, timer, quiet-mic warning, and key hints (or,
/// after a first cancel key, the notice asking for a second press). Fits `width` columns.
#[allow(clippy::too_many_arguments)]
pub fn render_recording_frame(
    meter: &WaveformMeter,
    elapsed: Duration,
    paused: bool,
    repo_badge: Option<&str>,
    stream_warning: Option<&str>,
    confirm_discard: bool,
    width: usize,
    color: bool,
) -> Vec<String> {
    let header = render_header(PipelineStage::Recording, repo_badge, color, paused, true);
    let bars = meter.render_bars(color, paused);
    let vu = meter.render_vu(color, paused);
    let timer = format_mm_ss_t(elapsed);
    let timer_styled = if paused {
        style::amber(color, &timer)
    } else {
        style::white_bold(color, &timer)
    };

    let mut wave_line = format!("  {bars}  {vu}  {timer_styled}");
    if let Some(err) = stream_warning {
        let safe_err = sanitize_display_text(err);
        wave_line.push_str(&format!(
            "  {}",
            style::red(color, &format!("mic: {safe_err}"))
        ));
    } else if meter.is_quiet_warning() && !paused {
        wave_line.push_str(&format!("  {}", style::amber(color, "quiet mic?")));
    }

    let hints = if confirm_discard {
        format!(
            "{HINT_INDENT}{}",
            style::amber(color, first_fitting(&RECORDING_DISCARD_NOTICE, width))
        )
    } else {
        let pause = if paused {
            "Space resume"
        } else {
            "Space pause"
        };
        let hints = [
            KeyHint::new("Enter send", ESSENTIAL),
            KeyHint::new(pause, 1),
            KeyHint::new("Esc/q cancel", ESSENTIAL),
        ];
        style::dim(color, &fit_key_hints(&hints, width))
    };

    vec![header, wave_line, hints]
}

fn spinner_glyph(tick: usize, animations: bool) -> &'static str {
    if animations {
        SPINNER_FRAMES[tick % SPINNER_FRAMES.len()]
    } else {
        "·"
    }
}

/// Transcription progress frame (`⠋ Transcribing · whisper-large-v3 · 0.4s`).
pub fn render_transcribing_frame(
    tick: usize,
    model: &str,
    elapsed: Duration,
    repo_badge: Option<&str>,
    color: bool,
    animations: bool,
) -> Vec<String> {
    let header = render_header(PipelineStage::Transcribing, repo_badge, color, false, true);
    let spin = style::cyan_bold(color, spinner_glyph(tick, animations));
    let secs = format!("{:.1}s", elapsed.as_secs_f64());
    let safe_model = sanitize_display_text(model);
    let detail = style::muted(color, &format!("Transcribing · {safe_model} · {secs}"));
    vec![header, format!("  {spin} {detail}")]
}

/// Structuring progress frame: the transcript (first 120 characters, dimmed) above the spinner.
#[allow(clippy::too_many_arguments)]
pub fn render_structuring_frame(
    tick: usize,
    transcript: &str,
    model: &str,
    elapsed: Duration,
    repo_badge: Option<&str>,
    color: bool,
    animations: bool,
    audio_stages: bool,
) -> Vec<String> {
    let header = render_header(
        PipelineStage::Structuring,
        repo_badge,
        color,
        false,
        audio_stages,
    );
    let safe_raw = sanitize_display_text(transcript.trim());
    let quoted = format!("“{}”", truncate_chars(&safe_raw, 120));
    let transcript_line = format!("  {}", style::dim(color, &quoted));

    let spin = style::cyan_bold(color, spinner_glyph(tick, animations));
    let secs = format!("{:.1}s", elapsed.as_secs_f64());
    let safe_model = sanitize_display_text(model);
    let detail = style::muted(color, &format!("Structuring · {safe_model} · {secs}"));
    vec![header, transcript_line, format!("  {spin} {detail}")]
}

/// The Review frame: one card per proposed item (kind badge, metadata pills, related-task hint,
/// skipped state), the optional `[d]` preview of the `task` commands a commit would run, a window
/// of at most `state.max_visible_cards` cards around the selection, and a key-hint bar that fits
/// `width` columns.
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
pub fn render_review_frame(
    transcript: Option<&str>,
    items: &[StructuredItem],
    commit_opts: &CommitOptions,
    repo_badge: Option<&str>,
    state: &ReviewViewState,
    warning: Option<&str>,
    now: DateTime<Local>,
    width: usize,
    color: bool,
) -> Vec<String> {
    render_review_selection(
        transcript,
        items,
        commit_opts,
        repo_badge,
        state,
        warning,
        now,
        width,
        color,
    )
    .lines
}

/// The Review frame with explicit card boundaries for the interactive renderer.
#[allow(clippy::too_many_arguments)]
pub fn render_review_selection(
    transcript: Option<&str>,
    items: &[StructuredItem],
    commit_opts: &CommitOptions,
    repo_badge: Option<&str>,
    state: &ReviewViewState,
    warning: Option<&str>,
    now: DateTime<Local>,
    width: usize,
    color: bool,
) -> SelectionFrame {
    let mut lines = Vec::new();
    lines.push(render_header(
        PipelineStage::Review,
        repo_badge,
        color,
        false,
        state.audio_stages,
    ));

    if let Some(raw) = transcript.filter(|s| !s.trim().is_empty()) {
        let safe_raw = sanitize_display_text(raw.trim());
        let quoted = format!("“{}”", truncate_chars(&safe_raw, 110));
        lines.push(format!("  {}", style::dim(color, &quoted)));
    }

    let active: Vec<_> = items
        .iter()
        .enumerate()
        .filter(|(idx, _)| !state.skipped.get(*idx).copied().unwrap_or(false))
        .map(|(_, item)| item.clone())
        .collect();
    let has_unresolved_active_target = items.iter().enumerate().any(|(idx, _)| {
        !state.skipped.get(idx).copied().unwrap_or(false)
            && state.unresolved_targets.get(idx).copied().unwrap_or(false)
    });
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
            style::amber(color, &safe_warn)
        ));
    }

    lines.push(String::new());

    let multi = items.len() > 1;
    let (win_start, win_end) =
        viewport_window(items.len(), state.selected, state.max_visible_cards);
    if win_start > 0 {
        lines.push(format!(
            "  {}",
            style::dim(color, &format!("↑ {win_start} more above"))
        ));
    }

    let mut cards = Vec::new();
    let mut planned_index = win_start
        - state
            .skipped
            .iter()
            .take(win_start)
            .filter(|&&skip| skip)
            .count();
    let commit_opts = plan.as_ref().map_or(commit_opts, |p| p.options());
    for (idx, item) in items.iter().enumerate().take(win_end).skip(win_start) {
        let start = lines.len();
        let is_selected = idx == state.selected;
        let is_skipped = state.skipped.get(idx).copied().unwrap_or(false);
        let planned = if is_skipped {
            None
        } else {
            let index = planned_index;
            planned_index += 1;
            plan.as_ref()
                .map(|p| (&p.items()[index], &p.operations()[index]))
        };
        let item = planned.map_or(item, |(item, _)| item);
        let pointer = if is_selected {
            style::cyan_bold(color, "▸")
        } else {
            " ".to_string()
        };

        let badge = if is_skipped {
            style::dim(color, "⊘ SKIP   ")
        } else {
            match item.kind {
                ItemKind::Todo => style::green(color, "+ TODO   "),
                ItemKind::Finding => style::amber(color, "◆ FINDING"),
                ItemKind::Complete => style::cyan_bold(color, "✓ DONE   "),
                ItemKind::Update => style::cyan_bold(color, "✎ EDIT   "),
                ItemKind::Annotate => style::cyan(color, "✎ NOTE   "),
                ItemKind::Start => style::green(color, "▶ START  "),
                ItemKind::Stop => style::amber(color, "■ STOP   "),
            }
        };

        let target_info = state.target_tasks.get(idx).and_then(|t| t.as_ref());
        let target_prefix = if let Some(info) = target_info {
            let label = if let Some(id) = info.id {
                format!("#{id} ")
            } else if let Some(t) = item
                .target
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let safe_t = sanitize_display_text(t);
                let short: String = safe_t.chars().take(8).collect();
                format!("[{short}] ")
            } else {
                String::new()
            };
            if label.is_empty() {
                String::new()
            } else if is_skipped {
                style::dim(color, &label)
            } else {
                style::cyan(color, &label)
            }
        } else {
            item.target
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .map(|t| {
                    let safe_t = sanitize_display_text(t.trim());
                    let label = if safe_t.chars().all(|c| c.is_ascii_digit()) {
                        format!("#{safe_t} ")
                    } else {
                        let short: String = safe_t.chars().take(8).collect();
                        format!("[{short}] ")
                    };
                    if is_skipped {
                        style::dim(color, &label)
                    } else {
                        style::cyan(color, &label)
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
                ItemKind::Complete | ItemKind::Annotate if !safe_desc.is_empty() => {
                    Some(format!("note: {safe_desc}"))
                }
                ItemKind::Update if !safe_desc.is_empty() && safe_desc != title => {
                    Some(format!("rename: {safe_desc}"))
                }
                _ => None,
            };
            (title, detail)
        } else {
            let title = if safe_desc.is_empty() {
                match item.kind {
                    ItemKind::Complete => "(mark task complete)".to_string(),
                    ItemKind::Start => "(start active timer)".to_string(),
                    ItemKind::Stop => "(stop active timer)".to_string(),
                    ItemKind::Update => "(update task metadata)".to_string(),
                    _ => safe_desc,
                }
            } else {
                safe_desc
            };
            (title, None)
        };

        let desc = if is_skipped {
            style::dim(color, &desc_text)
        } else {
            style::white_bold(color, &desc_text)
        };
        lines.push(format!("{pointer} {badge}  {target_prefix}{desc}"));

        if !is_skipped {
            if let Some(detail) = action_detail {
                lines.push(format!(
                    "             {}",
                    style::dim(color, &format!("↳ {detail}"))
                ));
            }
            let pills = build_metadata_pills(item, commit_opts, now, color);
            if !pills.is_empty() {
                lines.push(format!("             {}", pills.join("  ")));
            }

            if let Some(Some(hint)) = state.related_hints.get(idx) {
                let safe_hint = sanitize_display_text(hint);
                lines.push(format!(
                    "             {}",
                    style::amber(color, &format!("↳ {safe_hint}"))
                ));
            }

            if state.show_raw_commands
                && let Some((_, operation)) = planned
            {
                for cmd in preview_operation(operation) {
                    let safe_cmd = sanitize_display_text(&cmd);
                    lines.push(format!(
                        "             {}",
                        style::dim(color, &format!("$ {safe_cmd}"))
                    ));
                }
            }
        }

        cards.push(start..lines.len());
        if idx + 1 < win_end {
            lines.push(String::new());
        }
    }

    if win_end < items.len() {
        lines.push(format!(
            "  {}",
            style::dim(color, &format!("↓ {} more below", items.len() - win_end))
        ));
    }

    lines.push(String::new());
    let finish = |lines| SelectionFrame {
        lines,
        cards,
        first: win_start,
        selected: state.selected,
        total: items.len(),
        status,
        enabled: plan.is_some(),
    };
    if state.confirm_discard {
        lines.push(format!(
            "{HINT_INDENT}{}",
            style::amber(color, first_fitting(&REVIEW_DISCARD_NOTICE, width))
        ));
        return finish(lines);
    }
    let active = state.active_count();
    let mut controls = if plan.is_none() {
        Vec::new()
    } else {
        let commit_hint = if multi && active < items.len() {
            format!("[Enter] commit ({active}/{})", items.len())
        } else {
            "[Enter] commit".to_string()
        };
        vec![KeyHint::new(commit_hint, ESSENTIAL)]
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
    controls.push(KeyHint::new(
        "[e] edit",
        if plan.is_none() { ESSENTIAL } else { 2 },
    ));
    if state.allow_rerecord {
        controls.push(KeyHint::new("[r] re-record", 3));
    }
    controls.push(KeyHint::new("[Esc/q] cancel", ESSENTIAL));

    lines.push(style::dim(color, &fit_key_hints(&controls, width)));
    finish(lines)
}

fn viewport_window(total: usize, selected: usize, max_visible: Option<usize>) -> (usize, usize) {
    let Some(cap) = max_visible.filter(|&c| c > 0 && c < total) else {
        return (0, total);
    };
    let half = cap / 2;
    let mut start = selected.saturating_sub(half);
    if start + cap > total {
        start = total.saturating_sub(cap);
    }
    (start, (start + cap).min(total))
}

fn build_metadata_pills(
    item: &StructuredItem,
    opts: &CommitOptions,
    now: DateTime<Local>,
    color: bool,
) -> Vec<String> {
    let mut pills = Vec::new();
    match item.kind {
        ItemKind::Todo | ItemKind::Finding => match item.project.as_deref() {
            Some("") => pills.push(style::cyan(color, "proj:global")),
            Some(p) => pills.push(style::purple(
                color,
                &format!("proj:{}", sanitize_display_text(p)),
            )),
            None => {
                if let Some(p) = opts.default_project.as_deref() {
                    pills.push(style::purple(
                        color,
                        &format!("proj:{}", sanitize_display_text(p)),
                    ));
                }
            }
        },
        ItemKind::Update => match item.project.as_deref() {
            Some("") => pills.push(style::cyan(color, "proj:(clear)")),
            Some(p) => pills.push(style::purple(
                color,
                &format!("proj:{}", sanitize_display_text(p)),
            )),
            None => {}
        },
        _ => {}
    }

    if matches!(item.kind, ItemKind::Todo | ItemKind::Update)
        && let Some(due) = item.due.as_deref()
    {
        let pill = format_dated_due_pill(due, now);
        pills.push(style::cyan(
            color,
            &format!("due:{}", sanitize_display_text(&pill)),
        ));
    }
    if matches!(item.kind, ItemKind::Todo | ItemKind::Update)
        && let Some(wait) = item.wait.as_deref()
    {
        let pill = format_dated_due_pill(wait, now);
        pills.push(style::amber(
            color,
            &format!("wait:{}", sanitize_display_text(&pill)),
        ));
    }
    if matches!(item.kind, ItemKind::Todo | ItemKind::Update)
        && let Some(prio) = item.priority
    {
        let label = format!("P:{}", prio.as_str());
        let styled = match prio {
            Priority::H => style::red(color, &label),
            Priority::M => style::amber(color, &label),
            Priority::L => style::dim(color, &label),
        };
        pills.push(styled);
    }

    let mut all_tags = Vec::new();
    if item.kind == ItemKind::Finding {
        all_tags.push(opts.finding_tag.clone());
    }
    if matches!(item.kind, ItemKind::Todo | ItemKind::Finding) {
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
    for tag in all_tags {
        let safe_tag = sanitize_display_text(&tag);
        pills.push(style::muted(color, &format!("#{safe_tag}")));
    }
    pills
}

/// Compact permanent scrollback receipt printed after transient chrome is cleared.
pub fn render_permanent_receipt(
    committed: &[CommittedItem],
    finding_tag: &str,
    perf_badge: Option<&str>,
    now: DateTime<Local>,
    color: bool,
) -> String {
    let mut out = Vec::new();
    for item in committed {
        let id_str = item
            .id
            .map(|n| format!("#{n}"))
            .or_else(|| item.uuid.as_deref().map(|u| format!("[{}]", short_id(u))))
            .unwrap_or_else(|| "saved".to_string());

        let mark = match item.kind {
            CommittedKind::Todo => style::green(color, &format!("✓ {id_str}")),
            CommittedKind::Finding => style::amber(
                color,
                &format!("◆ logged (+{})", sanitize_display_text(finding_tag)),
            ),
            CommittedKind::Complete => style::cyan_bold(color, &format!("✓ done {id_str}")),
            CommittedKind::Update => style::cyan_bold(color, &format!("✎ updated {id_str}")),
            CommittedKind::Annotate => style::cyan(color, &format!("✎ noted {id_str}")),
            CommittedKind::Start => style::green(color, &format!("▶ started {id_str}")),
            CommittedKind::Stop => style::amber(color, &format!("■ stopped {id_str}")),
            CommittedKind::Snooze => style::amber(color, &format!("⏸ snoozed {id_str}")),
            CommittedKind::Delete => style::amber(color, &format!("✗ deleted {id_str}")),
        };

        let mut suffix = Vec::new();
        if let Some(proj) = &item.project {
            suffix.push(style::purple(
                color,
                &format!("proj:{}", sanitize_display_text(proj)),
            ));
        }
        if let Some(due) = &item.due {
            suffix.push(style::cyan(
                color,
                &format!("due:{}", sanitize_display_text(&format_due_pill(due, now))),
            ));
        }
        if let Some(wait) = &item.wait {
            suffix.push(style::amber(
                color,
                &format!(
                    "wait:{}",
                    sanitize_display_text(&format_due_pill(wait, now))
                ),
            ));
        }
        if let Some(prio) = item.priority {
            suffix.push(style::muted(color, &format!("P:{}", prio.as_str())));
        }

        let safe_desc = sanitize_display_text(&item.description);
        if suffix.is_empty() {
            out.push(format!("{mark}  {safe_desc}"));
        } else {
            out.push(format!("{mark}  {safe_desc}  {}", suffix.join(" · ")));
        }
        if let Some(warn) = &item.warning {
            out.push(format!(
                "  {}",
                style::amber(color, &format!("⚠ {}", sanitize_display_text(warn)))
            ));
        }
    }

    let undo = !committed.is_empty() && committed.iter().all(CommittedItem::undo_available);
    match (undo, perf_badge.filter(|s| !s.trim().is_empty())) {
        (true, Some(badge)) => out.push(format!(
            "{}{badge}",
            style::dim(color, "  undo: taskvoice undo · ")
        )),
        (true, None) => out.push(style::dim(color, "  undo: taskvoice undo")),
        (false, Some(badge)) => out.push(format!("  {badge}")),
        (false, None) => {}
    }
    out.join("\n")
}

/// Render the `taskvoice ask` thinking spinner.
pub fn render_thinking_frame(
    tick: usize,
    question: &str,
    model: &str,
    elapsed: Duration,
    scope: &str,
    color: bool,
    animations: bool,
) -> Vec<String> {
    let spin = style::cyan_bold(color, spinner_glyph(tick, animations));
    let secs = format!("{:.1}s", elapsed.as_secs_f64());
    let safe_q = sanitize_display_text(question);
    let safe_model = sanitize_display_text(model);
    let safe_scope = sanitize_display_text(scope);
    let q_line = format!(
        "  {}",
        style::dim(color, &format!("? {}", truncate_chars(&safe_q, 100)))
    );
    let status = format!(
        "  {spin} {}  {}",
        style::muted(color, &format!("Querying {safe_model} · {secs}")),
        style::purple(color, &format!("[{safe_scope}]"))
    );
    vec![q_line, status]
}

/// A `taskvoice ask` answer for the terminal: Markdown lightly styled when `color` is set,
/// otherwise only sanitized line by line.
pub fn render_markdown_answer(markdown: &str, scope: &str, color: bool) -> String {
    if !color {
        return markdown
            .lines()
            .map(sanitize_display_text)
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();
    }

    let mut out = vec![render_answer_header(scope), String::new()];
    out.extend(markdown.lines().map(|line| render_answer_line(line, true)));
    out.join("\n")
}

/// The first line of a coloured `taskvoice ask` answer: `◆ taskvoice ask [scope]`.
pub fn render_answer_header(scope: &str) -> String {
    let safe_scope = sanitize_display_text(scope);
    format!(
        "{} {}",
        style::cyan_bold(true, "◆ taskvoice ask"),
        style::purple(true, &format!("[{safe_scope}]"))
    )
}

/// One line of a `taskvoice ask` answer, sanitized, and lightly styled when `color` is set, so
/// an answer can be shown line by line as it arrives.
pub fn render_answer_line(line: &str, color: bool) -> String {
    let clean = sanitize_display_text(line);
    let trimmed = clean.trim_end();
    if !color {
        return trimmed.to_string();
    }
    if let Some(h) = trimmed.strip_prefix("### ") {
        style::cyan_bold(true, h)
    } else if let Some(h) = trimmed.strip_prefix("## ") {
        style::cyan_bold(true, h)
    } else if let Some(h) = trimmed.strip_prefix("# ") {
        style::white_bold(true, h)
    } else if let Some(bullet) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
    {
        format!(
            "  {} {}",
            style::green(true, "•"),
            highlight_inline_tokens(bullet)
        )
    } else {
        highlight_inline_tokens(trimmed)
    }
}

/// Style matched inline code (`` `...` ``), bold (`**...**`), emphasis (`*...*`, in italics)
/// and task IDs (`#42`) without bleeding color when a delimiter is unmatched.
fn highlight_inline_tokens(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 32);
    let mut rest = line;

    while !rest.is_empty() {
        if let Some(after_tick) = rest.strip_prefix('`') {
            if let Some(end) = after_tick.find('`') {
                let code = &after_tick[..end];
                out.push_str(&style::cyan(true, code));
                rest = &after_tick[end + 1..];
                continue;
            }
            out.push('`');
            rest = after_tick;
            continue;
        }

        if let Some(after_stars) = rest.strip_prefix("**") {
            if let Some(end) = after_stars.find("**")
                && end > 0
            {
                let bold_txt = &after_stars[..end];
                out.push_str(&style::white_bold(true, bold_txt));
                rest = &after_stars[end + 2..];
                continue;
            }
            out.push_str("**");
            rest = after_stars;
            continue;
        }

        let before = line[..line.len() - rest.len()].chars().next_back();
        if let Some((emphasis, after)) = single_emphasis(rest, before) {
            out.push_str(&style::paint(true, "3", emphasis));
            rest = after;
            continue;
        }

        if let Some(after_hash) = rest.strip_prefix('#') {
            let digits_len = after_hash
                .bytes()
                .take_while(|b| b.is_ascii_digit())
                .count();
            if digits_len > 0 {
                let token = &rest[..1 + digits_len];
                out.push_str(&style::green(true, token));
                rest = &after_hash[digits_len..];
                continue;
            }
        }

        let ch = rest.chars().next().unwrap();
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }

    out
}

/// The emphasized text and what follows it when `rest` starts with `*text*` that Markdown reads
/// as emphasis: the opening star follows no letter or digit (`before`) and comes right before
/// text, the closing one comes right after text and before no letter, digit or star, and no
/// code span lies between. So `2 * 3 * 4`, `*.rs`, `a*b*c` and `**` stay as written.
fn single_emphasis(rest: &str, before: Option<char>) -> Option<(&str, &str)> {
    let inner = rest.strip_prefix('*')?;
    let first = inner.chars().next()?;
    if first.is_whitespace() || first == '*' || before.is_some_and(char::is_alphanumeric) {
        return None;
    }
    for (at, ch) in inner.char_indices().skip(1) {
        match ch {
            '`' => return None,
            '*' => {
                let text = &inner[..at];
                let after = &inner[at + 1..];
                let closes = !text.ends_with(char::is_whitespace)
                    && !after.starts_with(|c: char| c.is_alphanumeric() || c == '*');
                if closes {
                    return Some((text, after));
                }
            }
            _ => {}
        }
    }
    None
}

/// Table for `taskvoice findings` (alias `notes`), newest first as given, with annotations under
/// each finding for `-v`. With a `query`, its matches in descriptions and (with `verbose`)
/// annotations are shown bold and underlined.
pub fn render_findings_table(
    findings: &[TwTask],
    scope: &str,
    finding_tag: &str,
    show_project: bool,
    verbose: bool,
    query: Option<&SearchQuery>,
    color: bool,
) -> String {
    let safe_scope = sanitize_display_text(scope);
    let safe_ftag = sanitize_display_text(finding_tag);
    if findings.is_empty() {
        return format!("No logged +{safe_ftag} entries found in {safe_scope}.");
    }

    let mut lines = Vec::new();
    lines.push(format!(
        "{} {} {}",
        style::amber(color, &format!("◆ Findings (+{safe_ftag})")),
        style::purple(color, &format!("[{safe_scope}]")),
        style::dim(
            color,
            &format!("· {}", count_noun(findings.len(), "entry", "entries"))
        )
    ));
    lines.push(String::new());

    for f in findings {
        let date = f
            .end_iso()
            .or_else(|| f.entry_iso())
            .map(|s| s.get(..10).unwrap_or(&s).to_string())
            .unwrap_or_else(|| "----------".to_string());
        let proj_col = if show_project {
            let p = sanitize_display_text(f.project.as_deref().unwrap_or("-"));
            format!("  {}", style::purple(color, &format!("{p:<14}")))
        } else {
            String::new()
        };
        let extra_tags: Vec<String> = f
            .tags
            .iter()
            .filter(|t| t.as_str() != finding_tag)
            .map(|t| style::muted(color, &format!("#{}", sanitize_display_text(t))))
            .collect();
        let tags_str = if extra_tags.is_empty() {
            String::new()
        } else {
            format!("  {}", extra_tags.join(" "))
        };
        lines.push(format!(
            "  {}{proj_col}  {}{tags_str}",
            style::dim(color, &date),
            highlight_matches(color, &sanitize_display_text(&f.description), query, plain)
        ));

        if verbose && !f.annotations.is_empty() {
            for ann in &f.annotations {
                let text = format!("    ↳ {}", sanitize_display_text(&ann.description));
                let base = if text.starts_with("    ↳ git:") {
                    style::cyan
                } else {
                    style::dim
                };
                lines.push(highlight_matches(color, &text, query, base));
            }
        }
    }

    lines.join("\n")
}

fn plain(_color: bool, text: &str) -> String {
    text.to_string()
}

/// `text` (already sanitized for display) styled with `base`, with every match of `query` also
/// bold and underlined. Each span is styled on its own, so the reset after a highlighted word
/// does not drop the line's style. Without colour the text is returned as it is.
pub(crate) fn highlight_matches(
    color: bool,
    text: &str,
    query: Option<&SearchQuery>,
    base: fn(bool, &str) -> String,
) -> String {
    let ranges = match query {
        Some(query) if color => query.highlight_ranges(text),
        _ => return base(color, text),
    };
    if ranges.is_empty() {
        return base(color, text);
    }
    let mut out = String::with_capacity(text.len() + ranges.len() * 16);
    let mut at = 0;
    for range in ranges {
        if range.start > at {
            out.push_str(&base(color, &text[at..range.start]));
        }
        out.push_str(&base(
            color,
            &style::paint(color, "1;4", &text[range.clone()]),
        ));
        at = range.end;
    }
    if at < text.len() {
        out.push_str(&base(color, &text[at..]));
    }
    out
}

/// How serious a status message in the Today and Triage views is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Information,
    Warning,
    Error,
    /// A question the next key answers (`Delete …? Press [y] …`).
    Confirmation,
}

/// The status line of the Today and Triage views.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusMessage {
    pub severity: Severity,
    pub text: String,
}

impl StatusMessage {
    pub fn information(text: impl Into<String>) -> Self {
        Self::with(Severity::Information, text)
    }

    pub fn warning(text: impl Into<String>) -> Self {
        Self::with(Severity::Warning, text)
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self::with(Severity::Error, text)
    }

    pub fn confirmation(text: impl Into<String>) -> Self {
        Self::with(Severity::Confirmation, text)
    }

    fn with(severity: Severity, text: impl Into<String>) -> Self {
        Self {
            severity,
            text: text.into(),
        }
    }
}

/// Render a status line. Each severity has its own prefix as well as its own colour, so the
/// meaning survives without colour: information as is, `⚠` for warnings, `error:` for errors
/// and `?` for a question waiting for its answer.
pub fn render_status_line(msg: &StatusMessage, color: bool) -> String {
    let text = sanitize_display_text(&msg.text);
    let styled = match msg.severity {
        Severity::Information => style::green(color, &text),
        Severity::Warning => style::amber(color, &format!("⚠ {text}")),
        Severity::Error => style::red(color, &format!("error: {text}")),
        Severity::Confirmation => style::cyan_bold(color, &format!("? {text}")),
    };
    format!("  {styled}")
}

/// The daily focus view for `taskvoice today` / `taskvoice focus`. With a selection it
/// shows at most `viewport_rows` tasks around it and a key-hint bar fitting `width` columns.
#[allow(clippy::too_many_arguments)]
pub fn render_today_frame(
    tasks: &[TwTask],
    waiting_count: usize,
    scope: &str,
    selected: Option<usize>,
    show_project: bool,
    status_msg: Option<&StatusMessage>,
    now: DateTime<Local>,
    viewport_rows: usize,
    width: usize,
    color: bool,
) -> Vec<String> {
    render_today_selection(
        tasks,
        waiting_count,
        scope,
        selected,
        show_project,
        status_msg,
        now,
        viewport_rows,
        width,
        color,
    )
    .lines
}

/// The Today frame with explicit card boundaries for the interactive renderer.
#[allow(clippy::too_many_arguments)]
pub fn render_today_selection(
    tasks: &[TwTask],
    waiting_count: usize,
    scope: &str,
    selected: Option<usize>,
    show_project: bool,
    status_msg: Option<&StatusMessage>,
    now: DateTime<Local>,
    viewport_rows: usize,
    width: usize,
    color: bool,
) -> SelectionFrame {
    let mut lines = Vec::new();
    let safe_scope = sanitize_display_text(scope);
    let active_count = tasks.iter().filter(|t| t.is_active()).count();
    let mut meta = format!("· {} ready", tasks.len());
    if active_count > 0 {
        meta.push_str(&format!(" · {active_count} active"));
    }
    if waiting_count > 0 {
        meta.push_str(&format!(" · {waiting_count} waiting"));
    }
    lines.push(format!(
        "{} {} {}",
        style::cyan_bold(color, "◆ taskvoice today"),
        style::purple(color, &format!("[{safe_scope}]")),
        style::dim(color, &meta)
    ));

    let status = status_msg.map(|_| lines.len());
    if let Some(msg) = status_msg {
        lines.push(render_status_line(msg, color));
    }

    lines.push(String::new());

    let mut cards = Vec::new();
    let (win_start, win_end) = match selected {
        Some(sel) => viewport_window(tasks.len(), sel, Some(viewport_rows)),
        None => (0, tasks.len()),
    };
    if tasks.is_empty() {
        lines.push(format!(
            "  {}",
            style::muted(color, "All clear — no ready tasks in this scope.")
        ));
    } else {
        if win_start > 0 {
            lines.push(format!(
                "  {}",
                style::dim(color, &format!("↑ {win_start} more above"))
            ));
        }

        for (idx, task) in tasks.iter().enumerate().take(win_end).skip(win_start) {
            let is_sel = selected == Some(idx);
            let pointer = if is_sel {
                style::cyan_bold(color, "▸")
            } else {
                " ".to_string()
            };
            let active_mark = if task.is_active() {
                style::green(color, "▶ ")
            } else {
                "  ".to_string()
            };
            let id_col = task
                .id
                .map(|id| format!("#{id:<3}"))
                .unwrap_or_else(|| format!("[{}]", sanitize_display_text(short_id(&task.uuid))));
            let id_styled = if task.is_active() {
                style::green(color, &id_col)
            } else if task.is_overdue_at(now.into()) {
                style::red(color, &id_col)
            } else {
                style::cyan(color, &id_col)
            };

            let desc = sanitize_display_text(&task.description);
            let desc_styled = if is_sel || task.is_active() {
                style::white_bold(color, &desc)
            } else {
                desc
            };

            let mut pills = Vec::new();
            if show_project && let Some(p) = task.project.as_deref() {
                pills.push(style::purple(
                    color,
                    &format!("proj:{}", sanitize_display_text(p)),
                ));
            }
            if let Some(due) = task.due_iso() {
                let pill = sanitize_display_text(&format_due_pill(&due, now));
                if task.is_overdue_at(now.into()) {
                    pills.push(style::red(color, &format!("overdue:{pill}")));
                } else {
                    pills.push(style::cyan(color, &format!("due:{pill}")));
                }
            }
            if let Some(prio) = task.priority.as_deref() {
                let styled = match prio {
                    "H" => style::red(color, "P:H"),
                    "M" => style::amber(color, "P:M"),
                    _ => style::dim(color, &format!("P:{}", sanitize_display_text(prio))),
                };
                pills.push(styled);
            }
            if let Some(stale) = task.untouched_days(now.into()).filter(|&d| d >= 14) {
                pills.push(style::amber(color, &format!("{stale}d stale")));
            }
            for t in task.tags.iter().take(3) {
                pills.push(style::muted(
                    color,
                    &format!("#{}", sanitize_display_text(t)),
                ));
            }

            let suffix = if pills.is_empty() {
                String::new()
            } else {
                format!("  {}", pills.join(" "))
            };
            let start = lines.len();
            lines.push(format!(
                "{pointer} {active_mark}{id_styled} {desc_styled}{suffix}"
            ));
            cards.push(start..lines.len());
        }

        if win_end < tasks.len() {
            lines.push(format!(
                "  {}",
                style::dim(color, &format!("↓ {} more below", tasks.len() - win_end))
            ));
        }
    }

    lines.push(String::new());
    let hints = [
        KeyHint::new("[↑/↓] select", 1),
        KeyHint::new("[s] start/stop", 2),
        KeyHint::new("[d] done", ESSENTIAL),
        KeyHint::new("[w] wait +7d", 3).or_short("[w] wait"),
        KeyHint::new("[a] note", 4),
        KeyHint::new("[x] del", 5),
        KeyHint::new("[q] quit", ESSENTIAL),
    ];
    lines.push(style::dim(color, &fit_key_hints(&hints, width)));
    SelectionFrame {
        lines,
        cards,
        first: win_start,
        selected: selected.unwrap_or(0),
        total: tasks.len(),
        status,
        enabled: selected.is_some(),
    }
}

/// The one-task-at-a-time view for `taskvoice triage`, with a key-hint bar
/// fitting `width` columns.
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
pub fn render_triage_frame(
    task: &TwTask,
    index: usize,
    total: usize,
    scope: &str,
    status_msg: Option<&StatusMessage>,
    now: DateTime<Local>,
    width: usize,
    color: bool,
) -> Vec<String> {
    render_triage_selection(task, index, total, scope, status_msg, now, width, color).lines
}

/// The Triage frame with explicit card boundaries for the interactive renderer.
#[allow(clippy::too_many_arguments)]
pub fn render_triage_selection(
    task: &TwTask,
    index: usize,
    total: usize,
    scope: &str,
    status_msg: Option<&StatusMessage>,
    now: DateTime<Local>,
    width: usize,
    color: bool,
) -> SelectionFrame {
    let mut lines = Vec::new();
    let safe_scope = sanitize_display_text(scope);
    lines.push(format!(
        "{} {} {}",
        style::amber(color, "◆ taskvoice triage"),
        style::purple(color, &format!("[{safe_scope}]")),
        style::dim(color, &format!("· {}/{total}", index + 1))
    ));
    let status = status_msg.map(|_| lines.len());
    if let Some(msg) = status_msg {
        lines.push(render_status_line(msg, color));
    }
    lines.push(String::new());

    let start = lines.len();
    let id_badge = task
        .id
        .map(|id| format!("#{id}"))
        .unwrap_or_else(|| format!("[{}]", sanitize_display_text(short_id(&task.uuid))));
    lines.push(format!(
        "  {}  {}",
        style::cyan_bold(color, &id_badge),
        style::white_bold(color, &sanitize_display_text(&task.description))
    ));

    let mut pills = Vec::new();
    if let Some(p) = task.project.as_deref() {
        pills.push(style::purple(
            color,
            &format!("proj:{}", sanitize_display_text(p)),
        ));
    }
    if let Some(days) = task.untouched_days(now.into()) {
        pills.push(style::amber(color, &format!("untouched {days}d")));
    }
    if let Some(due) = task.due_iso() {
        let pill = sanitize_display_text(&format_due_pill(&due, now));
        if task.is_overdue_at(now.into()) {
            pills.push(style::red(color, &format!("overdue:{pill}")));
        } else {
            pills.push(style::cyan(color, &format!("due:{pill}")));
        }
    }
    if let Some(prio) = task.priority.as_deref() {
        pills.push(style::muted(
            color,
            &format!("P:{}", sanitize_display_text(prio)),
        ));
    }
    for t in &task.tags {
        pills.push(style::muted(
            color,
            &format!("#{}", sanitize_display_text(t)),
        ));
    }
    if !pills.is_empty() {
        lines.push(format!("      {}", pills.join("  ")));
    }

    for ann in task.annotations.iter().take(2) {
        lines.push(format!(
            "      {}",
            style::dim(
                color,
                &format!("↳ {}", sanitize_display_text(&ann.description))
            )
        ));
    }

    let end = lines.len();
    lines.push(String::new());
    let hints = [
        KeyHint::new("[d] done", ESSENTIAL),
        KeyHint::new("[w] wait +7d", 1).or_short("[w] +7d"),
        KeyHint::new("[W] wait +30d", 4).or_short("[W] +30d"),
        KeyHint::new("[p] promote P:H", 3).or_short("[p] P:H"),
        KeyHint::new("[k] keep", ESSENTIAL),
        KeyHint::new("[x] drop", 2),
        KeyHint::new("[q] quit", ESSENTIAL),
    ];
    lines.push(style::dim(color, &fit_key_hints(&hints, width)));
    SelectionFrame {
        lines,
        cards: std::iter::once(start..end).collect(),
        first: index,
        selected: index,
        total,
        status,
        enabled: true,
    }
}

/// Render the `taskvoice digest` report in Markdown: what was completed and found in the last
/// `since_days` days, the open-task counts, and the LLM `summary` when there is one.
#[allow(clippy::too_many_arguments)]
pub fn render_digest_markdown(
    completed: &[TwTask],
    findings: &[TwTask],
    active_count: usize,
    ready_count: usize,
    stale_count: usize,
    scope: &str,
    since_days: u64,
    finding_tag: &str,
    summary: Option<&str>,
) -> String {
    let safe_scope = sanitize_display_text(scope);
    let mut out = Vec::new();
    out.push(format!("# Digest — {safe_scope} (last {since_days}d)"));
    out.push(String::new());
    out.push(format!(
        "_Completed: {} · Findings (+{}): {} · Active: {} · Open ready: {} · Stale (≥14d): {}_",
        completed.len(),
        sanitize_display_text(finding_tag),
        findings.len(),
        active_count,
        ready_count,
        stale_count
    ));
    out.push(String::new());

    if let Some(sum) = summary.filter(|s| !s.trim().is_empty()) {
        out.push("## Summary".to_string());
        out.push(String::new());
        let safe_sum = sum
            .trim()
            .lines()
            .map(sanitize_display_text)
            .collect::<Vec<_>>()
            .join("\n");
        out.push(safe_sum);
        out.push(String::new());
    }

    out.push(format!(
        "## Findings (+{})",
        sanitize_display_text(finding_tag)
    ));
    out.push(String::new());
    if findings.is_empty() {
        out.push("_No findings logged in this window._".to_string());
    } else {
        for f in findings {
            let date = f
                .end_iso()
                .or_else(|| f.entry_iso())
                .map(|s| s.get(..10).unwrap_or(&s).to_string())
                .unwrap_or_default();
            let git_ann = f
                .annotations
                .iter()
                .find(|a| a.description.starts_with("git:"))
                .map(|a| format!(" (`{}`)", sanitize_display_text(&a.description)))
                .unwrap_or_default();
            out.push(format!(
                "- `{date}` {}{git_ann}",
                sanitize_display_text(&f.description)
            ));
        }
    }
    out.push(String::new());

    out.push("## Completed Tasks".to_string());
    out.push(String::new());
    if completed.is_empty() {
        out.push("_No tasks completed in this window._".to_string());
    } else {
        for t in completed {
            let date = t
                .end_iso()
                .map(|s| s.get(..10).unwrap_or(&s).to_string())
                .unwrap_or_default();
            out.push(format!(
                "- `{date}` {}",
                sanitize_display_text(&t.description)
            ));
        }
    }

    out.join("\n")
}

// Keep the view names available for callers while Doctor owns the data and its wire format.
pub use crate::doctor::CheckStatus;

/// Original public input format for `render_doctor_frame`.
#[derive(Debug, Clone)]
#[cfg(test)]
pub struct DoctorRow {
    pub label: String,
    pub status: CheckStatus,
    pub detail: String,
}

/// Columns before a doctor row's detail: indent, icon, space, 18-column label, two spaces.
const DOCTOR_DETAIL_COLUMN: usize = 24;

/// Render the animated `taskvoice doctor` checklist frame. Details longer than the space left in
/// `width` columns wrap at word boundaries, continuing under the detail column.
#[cfg(test)]
pub fn render_doctor_frame(
    rows: &[DoctorRow],
    tick: usize,
    color: bool,
    animations: bool,
    width: usize,
) -> Vec<String> {
    let checks: Vec<_> = rows
        .iter()
        .map(|row| crate::doctor::DoctorCheckResult::new(&row.label, row.status, &row.detail))
        .collect();
    render_doctor_checks(&checks, tick, color, animations, width)
}

/// Live checks and the final checklist read the same typed rows as JSON. Each row shows its
/// summary: the detail without the advice that `doctor` lists under "Next steps".
pub(crate) fn render_doctor_checks(
    rows: &[crate::doctor::DoctorCheckResult],
    tick: usize,
    color: bool,
    animations: bool,
    width: usize,
) -> Vec<String> {
    let mut lines = Vec::with_capacity(rows.len() + 2);
    lines.push(style::cyan_bold(color, "◆ taskvoice doctor"));
    lines.push(String::new());

    for row in rows {
        let icon = match row.status {
            CheckStatus::Pending => style::dim(color, "○"),
            CheckStatus::Running => style::cyan_bold(color, spinner_glyph(tick, animations)),
            CheckStatus::Pass => style::green(color, "✓"),
            CheckStatus::Warn => style::amber(color, "⚠"),
            CheckStatus::Fail => style::red(color, "✗"),
            CheckStatus::Skip => style::muted(color, "○"),
        };
        let label = format!("{:<18}", row.name);
        let paint = |text: &str| match row.status {
            CheckStatus::Fail => style::red(color, text),
            CheckStatus::Warn => style::amber(color, text),
            CheckStatus::Pass | CheckStatus::Skip => style::muted(color, text),
            _ => style::dim(color, text),
        };
        let detail_width = width.saturating_sub(DOCTOR_DETAIL_COLUMN).max(16);
        let wrapped = wrap_words(&sanitize_display_text(&row.summary), detail_width);
        let mut wrapped = wrapped.iter();
        lines.push(format!(
            "  {icon} {}  {}",
            style::white_bold(color, &label),
            paint(wrapped.next().map(String::as_str).unwrap_or_default())
        ));
        for continuation in wrapped {
            lines.push(format!(
                "{}{}",
                " ".repeat(DOCTOR_DETAIL_COLUMN),
                paint(continuation)
            ));
        }
    }
    lines
}

/// Word-wrap `text` into lines of at most `width` columns. Runs of spaces between words become
/// line breaks or single spaces; a word wider than `width` is split, after its last `/` that
/// fits when it has one (so a path breaks between directories), else where the line ends.
pub fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut line_width = 0;
    for word in text.split_whitespace() {
        let mut word = word;
        loop {
            let word_width = UnicodeWidthStr::width(word);
            let gap = usize::from(!line.is_empty());
            if line_width + gap + word_width <= width {
                if gap == 1 {
                    line.push(' ');
                }
                line.push_str(word);
                line_width += gap + word_width;
                break;
            }
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
                line_width = 0;
                continue;
            }
            // A word wider than a whole line: split on whole grapheme clusters so ZWJ emoji and
            // combining marks are never torn apart or mismeasured.
            let mut taken = 0;
            let mut split_at = 0;
            for (idx, cluster) in word.grapheme_indices(true) {
                let w = UnicodeWidthStr::width(cluster);
                if taken + w > width && split_at > 0 {
                    break;
                }
                taken += w;
                split_at = idx + cluster.len();
            }
            if split_at < word.len()
                && let Some(slash) = word[..split_at].rfind('/').filter(|&at| at > 0)
            {
                split_at = slash + 1;
            }
            lines.push(word[..split_at].to_string());
            word = &word[split_at..];
            if word.is_empty() {
                break;
            }
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

pub fn format_mm_ss_t(d: Duration) -> String {
    let total_tenths = d.as_millis() / 100;
    let tenths = total_tenths % 10;
    let total_secs = total_tenths / 10;
    let secs = total_secs % 60;
    let mins = total_secs / 60;
    format!("{mins:02}:{secs:02}.{tenths}")
}

pub fn format_hh_mm_ss(d: Duration) -> String {
    let total_secs = d.as_secs();
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    format!("{hours:02}:{mins:02}:{secs:02}")
}

/// Live telemetry passed into `render_meeting_recording_frame`.
pub struct MeetingRecordingStatus<'a> {
    pub title: &'a str,
    pub elapsed: Duration,
    pub paused: bool,
    pub live_transcribe: bool,
    pub chunks_saved: usize,
    pub chunks_transcribed: usize,
    pub chunks_failed: usize,
    pub in_flight: bool,
    pub word_count: usize,
    pub bookmark_count: usize,
    pub last_snippet: Option<&'a str>,
    pub last_error: Option<&'a str>,
    pub stream_warning: Option<&'a str>,
    /// Writing audio chunks to disk fell behind at least once; the audio was held in memory.
    pub disk_writer_behind: bool,
    pub bookmark_input: Option<&'a str>,
    pub confirm_discard: bool,
    pub flash_message: Option<&'a str>,
}

fn render_meeting_header(
    active_step: usize,
    repo_badge: Option<&str>,
    color: bool,
    paused: bool,
) -> String {
    let rec = match active_step {
        0 if paused => style::amber(color, "❚❚ PAUSED"),
        0 => style::red(color, "● MEETING"),
        _ => style::dim(color, "✓ Record"),
    };
    let trans = match active_step {
        1 => style::cyan_bold(color, "● Transcribe"),
        2.. => style::dim(color, "✓ Transcribe"),
        _ => style::dim(color, "Transcribe"),
    };
    let summ = match active_step {
        2 => style::cyan_bold(color, "● Summarize"),
        3.. => style::dim(color, "✓ Summarize"),
        _ => style::dim(color, "Summarize"),
    };
    let rev = match active_step {
        3 => style::green(color, "● Review"),
        _ => style::dim(color, "Review"),
    };
    let sep = style::dim(color, " ▸ ");
    let mut line = format!("{rec}{sep}{trans}{sep}{summ}{sep}{rev}");
    if let Some(repo) = repo_badge {
        let safe_repo = sanitize_display_text(repo);
        line.push_str(&format!(
            "  {}",
            style::purple(color, &format!("[proj: {safe_repo}]"))
        ));
    }
    line
}

/// Live inline recording frame for `taskvoice meeting`.
pub fn render_meeting_recording_frame(
    meter: &WaveformMeter,
    st: &MeetingRecordingStatus<'_>,
    repo_badge: Option<&str>,
    color: bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(render_meeting_header(0, repo_badge, color, st.paused));

    let bars = meter.render_bars(color, st.paused);
    let vu = meter.render_vu(color, st.paused);
    let timer = format_hh_mm_ss(st.elapsed);
    let timer_styled = if st.paused {
        style::amber(color, &timer)
    } else {
        style::white_bold(color, &timer)
    };
    let mut wave_line = format!("  {bars}  {vu}  {timer_styled}");
    if let Some(err) = st.stream_warning {
        wave_line.push_str(&format!(
            "  {}",
            style::red(color, &format!("mic: {}", sanitize_display_text(err)))
        ));
    } else if meter.is_quiet_warning() && !st.paused {
        wave_line.push_str(&format!("  {}", style::amber(color, "quiet mic?")));
    }
    lines.push(wave_line);

    // Compact live chunk + bookmark status line
    let mut stats = Vec::new();
    if st.live_transcribe {
        let chunk_str = if st.in_flight {
            format!(
                "chunks: {}/{} (transcribing…)",
                st.chunks_transcribed, st.chunks_saved
            )
        } else {
            format!("chunks: {}/{}", st.chunks_transcribed, st.chunks_saved)
        };
        stats.push(chunk_str);
        if st.word_count > 0 {
            stats.push(count_noun(st.word_count, "word", "words"));
        }
    } else {
        stats.push(format!("chunks saved: {} (offline mode)", st.chunks_saved));
    }
    if st.chunks_failed > 0 {
        stats.push(format!("{} retry-queued", st.chunks_failed));
    }
    if st.disk_writer_behind {
        stats.push("⚠ chunk writes fell behind (audio kept)".to_string());
    }
    if st.bookmark_count > 0 {
        stats.push(format!("★ {} bookmark(s)", st.bookmark_count));
    }
    lines.push(format!("  {}", style::muted(color, &stats.join(" · "))));

    if let Some(err) = st.last_error {
        let safe = truncate_chars(&sanitize_display_text(err), 92);
        lines.push(format!(
            "  {}",
            style::amber(color, &format!("⚠ ASR retry queued: {safe}"))
        ));
    } else if let Some(snippet) = st.last_snippet {
        let safe = truncate_chars(&sanitize_display_text(snippet), 92);
        lines.push(format!("  {}", style::dim(color, &format!("“{safe}”"))));
    } else if !st.title.trim().is_empty() {
        let safe_title = truncate_chars(&sanitize_display_text(st.title), 80);
        lines.push(format!("  {}", style::dim(color, &safe_title)));
    }

    if let Some(flash) = st.flash_message {
        lines.push(format!(
            "  {}",
            style::cyan(color, &sanitize_display_text(flash))
        ));
    }

    if let Some(draft) = st.bookmark_input {
        let safe_draft = sanitize_display_text(draft);
        lines.push(format!(
            "  {} {}█  {}",
            style::cyan_bold(color, "★ Bookmark note:"),
            style::white_bold(color, &safe_draft),
            style::dim(color, "(Enter save · Esc cancel)")
        ));
    } else if st.confirm_discard {
        lines.push(format!(
            "  {}",
            style::amber(
                color,
                "⚠ Discard this meeting recording? [y] yes · [Esc] keep recording · [Enter] finish & save"
            )
        ));
    } else {
        let pause_hint = if st.paused {
            "Space resume"
        } else {
            "Space pause"
        };
        lines.push(format!(
            "  {}",
            style::dim(
                color,
                &format!("Enter finish · {pause_hint} · m bookmark · b note bookmark · Esc cancel")
            )
        ));
    }

    lines
}

/// Chunked transcription progress frame for `taskvoice meeting`.
#[allow(clippy::too_many_arguments)]
pub fn render_meeting_transcribing_frame(
    tick: usize,
    completed_chunks: usize,
    total_chunks: usize,
    model: &str,
    elapsed: Duration,
    repo_badge: Option<&str>,
    color: bool,
    animations: bool,
) -> Vec<String> {
    let header = render_meeting_header(1, repo_badge, color, false);
    let spin = style::cyan_bold(color, spinner_glyph(tick, animations));
    let secs = format!("{:.1}s", elapsed.as_secs_f64());
    let safe_model = sanitize_display_text(model);
    let detail = style::muted(
        color,
        &format!(
            "Transcribing chunks ({}/{}) · {safe_model} · {secs}",
            completed_chunks.min(total_chunks),
            total_chunks
        ),
    );
    vec![header, format!("  {spin} {detail}")]
}

/// Meeting LLM summarization spinner frame.
pub fn render_meeting_summarizing_frame(
    tick: usize,
    word_count: usize,
    model: &str,
    elapsed: Duration,
    repo_badge: Option<&str>,
    color: bool,
    animations: bool,
) -> Vec<String> {
    let header = render_meeting_header(2, repo_badge, color, false);
    let spin = style::cyan_bold(color, spinner_glyph(tick, animations));
    let secs = format!("{:.1}s", elapsed.as_secs_f64());
    let safe_model = sanitize_display_text(model);
    let detail = style::muted(
        color,
        &format!("Summarizing meeting ({word_count} words) · {safe_model} · {secs}"),
    );
    vec![header, format!("  {spin} {detail}")]
}

/// Summary printed to scrollback once a meeting is summarized and saved.
pub fn render_meeting_summary_card(
    record: &MeetingRecord,
    markdown_path: &Path,
    color: bool,
) -> String {
    let mut lines = Vec::new();
    let safe_title = sanitize_display_text(&record.title);
    let mut meta = Vec::new();
    if let Some(dur) = record.duration_secs {
        meta.push(format_human_duration(dur));
    }
    if let Some(ref proj) = record.project {
        meta.push(format!("proj:{}", sanitize_display_text(proj)));
    }
    meta.push(format!("id:{}", record.id));

    lines.push(format!(
        "{}  {}",
        style::cyan_bold(color, &format!("◆ {safe_title}")),
        style::dim(color, &meta.join(" · "))
    ));

    if let Some(ref warn) = record.warning {
        lines.push(format!(
            "  {} {}",
            style::amber(color, "⚠"),
            style::amber(color, &sanitize_display_text(warn))
        ));
    }

    if let Some(ref analysis) = record.analysis {
        lines.push(String::new());
        lines.push(format!("  {}", sanitize_display_text(&analysis.summary)));

        if !analysis.key_decisions.is_empty() {
            lines.push(String::new());
            lines.push(format!("  {}", style::white_bold(color, "Key Decisions")));
            for d in &analysis.key_decisions {
                lines.push(format!(
                    "    {} {}",
                    style::green(color, "•"),
                    sanitize_display_text(d)
                ));
            }
        }

        if !analysis.open_questions.is_empty() {
            lines.push(String::new());
            lines.push(format!("  {}", style::white_bold(color, "Open Questions")));
            for q in &analysis.open_questions {
                lines.push(format!(
                    "    {} {}",
                    style::amber(color, "?"),
                    sanitize_display_text(q)
                ));
            }
        }
    }

    lines.push(String::new());
    lines.push(format!(
        "  {} {}",
        style::dim(color, "saved:"),
        style::cyan(
            color,
            &sanitize_display_text(&markdown_path.display().to_string())
        )
    ));
    lines.join("\n")
}

/// Table view for `taskvoice meeting list`.
pub fn render_meetings_table(
    entries: &[MeetingListEntry],
    scope: &str,
    show_project: bool,
    color: bool,
) -> String {
    let safe_scope = sanitize_display_text(scope);
    if entries.is_empty() {
        return format!(
            "No meetings recorded in {safe_scope}. Start one with `taskvoice meeting`."
        );
    }

    let mut lines = Vec::new();
    lines.push(format!(
        "{} {} {}",
        style::cyan_bold(color, "◆ Meetings"),
        style::purple(color, &format!("[{safe_scope}]")),
        style::dim(
            color,
            &format!("· {}", count_noun(entries.len(), "session", "sessions"))
        )
    ));
    lines.push(String::new());

    for entry in entries {
        let date = entry
            .created_at
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M")
            .to_string();
        let dur = entry
            .duration_secs
            .map(format_human_duration)
            .unwrap_or_else(|| "-".to_string());
        let proj_col = if show_project {
            let p = sanitize_display_text(entry.project.as_deref().unwrap_or("-"));
            format!("  {}", style::purple(color, &format!("{p:<14}")))
        } else {
            String::new()
        };
        let status_pill = match entry.status {
            crate::meeting::store::MeetingStatus::Summarized => {
                style::green(color, entry.status.label())
            }
            crate::meeting::store::MeetingStatus::PartialAsrError
            | crate::meeting::store::MeetingStatus::LlmFallback => {
                style::amber(color, entry.status.label())
            }
            _ => style::dim(color, entry.status.label()),
        };
        let task_info = format!(
            "{} task(s) · {}w",
            entry.extracted_item_count, entry.word_count
        );
        lines.push(format!(
            "  {}  {}  {:>7}{proj_col}  {}  {}  {}",
            style::dim(color, &sanitize_display_text(&entry.id)),
            style::dim(color, &date),
            style::muted(color, &dur),
            style::white_bold(
                color,
                &truncate_chars(&sanitize_display_text(&entry.title), 46)
            ),
            status_pill,
            style::dim(color, &task_info),
        ));
    }

    lines.push(String::new());
    lines.push(format!(
        "  {}",
        style::dim(
            color,
            "inspect: taskvoice meeting show <id|latest> [--transcript] · reprocess: taskvoice meeting reprocess <id>"
        )
    ));
    lines.join("\n")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let prefix: String = s.chars().take(max_chars).collect();
        format!("{prefix}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::taskwarrior::TwAnnotation;

    #[test]
    fn typed_input_header_shows_only_the_stages_that_happen() {
        let typed =
            render_structuring_frame(0, "fix bug", "m", Duration::ZERO, None, false, false, false);
        assert_eq!(typed[0], "● Structure ▸ Commit");
        let spoken =
            render_structuring_frame(0, "fix bug", "m", Duration::ZERO, None, false, false, true);
        assert_eq!(spoken[0], "✓ Rec ▸ ✓ Transcribe ▸ ● Structure ▸ Commit");

        let mut state = ReviewViewState::new(0, false, false);
        state.audio_stages = false;
        let review = render_review_frame(
            Some("fix bug"),
            &[],
            &CommitOptions::default(),
            None,
            &state,
            None,
            Local::now(),
            160,
            false,
        );
        assert_eq!(review[0], "✓ Structure ▸ ● Review");
    }

    /// P4a: Review names the resolved day, so a capture retried days later shows which date
    /// "tomorrow" became.
    #[test]
    fn review_cards_name_the_day_even_for_today_and_tomorrow() {
        let items = vec![StructuredItem {
            kind: ItemKind::Todo,
            description: "Submit the camera-ready".into(),
            target: None,
            project: None,
            due: Some("2026-12-07T23:59:59".into()),
            wait: Some("2026-12-06T09:00:00".into()),
            priority: None,
            tags: vec![],
        }];
        let now = chrono::TimeZone::with_ymd_and_hms(&Local, 2026, 12, 6, 10, 0, 0)
            .single()
            .unwrap();
        let state = ReviewViewState::new(items.len(), false, false);
        let frame = render_review_frame(
            None,
            &items,
            &CommitOptions::default(),
            None,
            &state,
            None,
            now,
            160,
            false,
        )
        .join("\n");
        assert!(frame.contains("due:Mon Dec 07 · tomorrow"), "{frame}");
        assert!(frame.contains("wait:Sun Dec 06 09:00 · today"), "{frame}");
    }

    #[test]
    fn review_frame_renders_badges_pills_hints_global_and_command_drawer() {
        let items = vec![
            StructuredItem {
                kind: ItemKind::Todo,
                description: "Benchmark RoPE".into(),
                target: None,
                project: None,
                due: Some("2026-12-11T23:59:59".into()),
                wait: Some("2026-12-08T09:00:00".into()),
                priority: Some(Priority::H),
                tags: vec!["perf".into()],
            },
            StructuredItem {
                kind: ItemKind::Finding,
                description: "lr=3e-4 diverged".into(),
                target: None,
                project: Some(String::new()),
                due: None,
                wait: None,
                priority: None,
                tags: vec![],
            },
            StructuredItem {
                kind: ItemKind::Complete,
                description: "Send rebuttal".into(),
                target: Some("42".into()),
                project: None,
                due: None,
                wait: None,
                priority: None,
                tags: vec![],
            },
        ];
        let opts = CommitOptions {
            default_project: Some("my-paper".into()),
            default_tags: vec![],
            default_due_time: "23:59:59".into(),
            finding_tag: "finding".into(),
            raw_transcript: Some("benchmark rope and lr diverged".into()),
            source_annotation: None,
            git_ref: Some("main@abc1234".into()),
            extra_tag: None,
        };

        let mut state = ReviewViewState::new(items.len(), false, true);
        state.related_hints[0] = Some("similar to #11 \"Benchmark RoPE kernels\"".into());

        let plain_closed = render_review_frame(
            Some("benchmark rope and lr diverged"),
            &items,
            &opts,
            Some("my-paper"),
            &state,
            None,
            Local::now(),
            160,
            false,
        )
        .join("\n");
        assert!(plain_closed.contains("+ TODO"));
        assert!(plain_closed.contains("◆ FINDING"));
        assert!(plain_closed.contains("✓ DONE"));
        assert!(plain_closed.contains("#42 Send rebuttal"));
        assert!(plain_closed.contains("proj:my-paper"));
        assert!(plain_closed.contains("proj:global"));
        assert!(plain_closed.contains("wait:"));
        assert!(plain_closed.contains("P:H"));
        assert!(plain_closed.contains("similar to #11"));
        assert!(plain_closed.contains("[g] global"));
        assert!(plain_closed.contains("[p] prio"));
        assert!(!plain_closed.contains("$ task add"));

        // Skip second item and open command drawer.
        state.select_next(items.len());
        state.toggle_skip_selected();
        state.show_raw_commands = true;
        let plain_open = render_review_frame(
            None,
            &items,
            &opts,
            Some("my-paper"),
            &state,
            None,
            Local::now(),
            160,
            false,
        )
        .join("\n");
        assert!(plain_open.contains("$ task add project:my-paper"));
        assert!(
            plain_open
                .contains("$ task <new> annotate -- 'transcript: benchmark rope and lr diverged'")
        );
        assert!(plain_open.contains("⊘ SKIP"));
        assert!(plain_open.contains("[Enter] commit (2/3)"));
    }

    #[test]
    fn receipt_is_compact_and_shows_ids_perf_badge_and_undo_hint() {
        let committed = vec![
            CommittedItem {
                kind: CommittedKind::Todo,
                id: Some(42),
                uuid: Some("11111111-1111-4111-8111-111111111111".into()),
                description: "Finish ablation table".into(),
                project: Some("my-paper".into()),
                due: Some("2026-12-11T23:59:59".into()),
                wait: None,
                priority: Some(Priority::H),
                tags: vec![],
                annotation: None,
                warning: None,
                prior_state: None,
                undo: Some(crate::history::UndoEffect::fixture()),
            },
            CommittedItem {
                kind: CommittedKind::Finding,
                id: None,
                uuid: Some("22222222-2222-4222-8222-222222222222".into()),
                description: "Cosine warmup already tested".into(),
                project: Some("my-paper".into()),
                due: None,
                wait: None,
                priority: None,
                tags: vec!["finding".into()],
                annotation: None,
                warning: Some("annotation failed".into()),
                prior_state: None,
                undo: Some(crate::history::UndoEffect::fixture()),
            },
        ];

        let receipt =
            render_permanent_receipt(&committed, "finding", Some("1.2s"), Local::now(), false);
        let lines: Vec<&str> = receipt.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[0].contains("✓ #42"));
        assert!(lines[1].contains("◆ logged (+finding)"));
        assert!(lines[2].contains("⚠ annotation failed"));
        assert!(lines[3].contains("undo: taskvoice undo · 1.2s"));

        let mut unidentified = committed;
        unidentified[0].uuid = None;
        let receipt =
            render_permanent_receipt(&unidentified, "finding", Some("1.2s"), Local::now(), false);
        assert!(receipt.contains("1.2s") && !receipt.contains("taskvoice undo"));
        assert!(
            !render_permanent_receipt(&[], "finding", None, Local::now(), false).contains("undo")
        );
    }

    #[test]
    fn markdown_answer_handles_unmatched_delimiters_safely() {
        let styled = render_markdown_answer(
            "- Formula 2 * 3 = 6 and stray `backtick plus **bold** and #42",
            "paper",
            true,
        );
        // Unmatched backtick must remain literal and not swallow **bold** or #42 styling.
        let stripped = strip_ansi(&styled);
        assert!(stripped.contains("Formula 2 * 3 = 6 and stray `backtick plus bold and #42"));
        assert!(styled.contains("\x1b[1;39mbold\x1b[0m"));
        assert!(styled.contains("\x1b[1;32m#42\x1b[0m"));
    }

    #[test]
    fn findings_table_today_triage_digest_and_doctor_views_render_cleanly() {
        assert_eq!(
            render_findings_table(&[], "my-repo", "note", false, false, None, false),
            "No logged +note entries found in my-repo."
        );

        let sample = vec![TwTask {
            id: Some(7),
            uuid: "11111111-1111-4111-8111-111111111111".into(),
            description: "AdamW lr=1e-2 diverged".into(),
            status: "completed".into(),
            project: Some("paper".into()),
            due: None,
            wait: None,
            scheduled: None,
            start: None,
            entry: Some("20261206T080000Z".into()),
            end: Some("20261206T080000Z".into()),
            modified: None,
            priority: Some("H".into()),
            tags: vec!["finding".into(), "opt".into()],
            annotations: vec![TwAnnotation {
                entry: None,
                description: "git: main@abc1234".into(),
            }],
            depends: vec![],
            urgency: Some(5.0),
        }];
        let table =
            render_findings_table(&sample, "all projects", "finding", true, true, None, false);
        assert!(table.contains("◆ Findings (+finding) [all projects] · 1 entry"));
        assert!(table.contains("AdamW lr=1e-2 diverged"));
        assert!(table.contains("#opt"));
        assert!(table.contains("git: main@abc1234"));

        // Matches are bold and underlined only with colour, and the annotation keeps its style
        // after a highlighted word.
        let query = SearchQuery::parse("lr=1e-2 main").unwrap();
        let plain =
            render_findings_table(&sample, "p", "finding", false, true, Some(&query), false);
        assert!(!plain.contains('\x1b'), "{plain:?}");
        assert!(plain.contains("AdamW lr=1e-2 diverged"));
        let styled =
            render_findings_table(&sample, "p", "finding", false, true, Some(&query), true);
        let mark = |s: &str| style::paint(true, "1;4", s);
        assert!(
            styled.contains(&format!("AdamW {} diverged", mark("lr=1e-2"))),
            "{styled:?}"
        );
        let annotation = [
            style::cyan(true, "    ↳ git: "),
            style::cyan(true, &mark("main")),
            style::cyan(true, "@abc1234"),
        ]
        .concat();
        assert!(styled.contains(&annotation), "{styled:?}");
        assert_eq!(strip_ansi(&styled), plain);

        let today = render_today_frame(
            &sample,
            2,
            "paper",
            Some(0),
            false,
            None,
            Local::now(),
            12,
            160,
            false,
        )
        .join("\n");
        assert!(today.contains("◆ taskvoice today"));
        assert!(today.contains("2 waiting"));
        assert!(today.contains("#7"));

        let triage = render_triage_frame(&sample[0], 0, 3, "paper", None, Local::now(), 160, false)
            .join("\n");
        assert!(triage.contains("taskvoice triage"));
        assert!(triage.contains("1/3"));

        let digest = render_digest_markdown(
            &sample,
            &sample,
            1,
            3,
            1,
            "paper",
            7,
            "finding",
            Some("Good progress on ablation runs."),
        );
        assert!(digest.contains("# Digest — paper (last 7d)"));
        assert!(digest.contains("Good progress on ablation runs."));
        assert!(digest.contains("git: main@abc1234"));

        let doc = render_doctor_frame(
            &[DoctorRow {
                label: "ASR endpoint".into(),
                status: CheckStatus::Running,
                detail: "probing…".into(),
            }],
            0,
            false,
            false,
            80,
        )
        .join("\n");
        assert!(doc.contains("taskvoice doctor"));
        assert!(doc.contains("ASR endpoint"));

        assert_eq!(responsive_waveform_width(50), 12);
        assert_eq!(responsive_waveform_width(120), 36);
    }

    #[test]
    fn meeting_views_render_recording_summary_and_table_cleanly() {
        let meter = WaveformMeter::new(16);
        let status = MeetingRecordingStatus {
            title: "Weekly Research Sync",
            elapsed: Duration::from_secs(3665),
            paused: false,
            live_transcribe: true,
            chunks_saved: 3,
            chunks_transcribed: 2,
            chunks_failed: 0,
            in_flight: true,
            word_count: 412,
            bookmark_count: 1,
            last_snippet: Some("…run the RoPE ablation by Friday"),
            last_error: None,
            stream_warning: None,
            disk_writer_behind: false,
            bookmark_input: None,
            confirm_discard: false,
            flash_message: Some("★ Bookmarked 01:01:05"),
        };
        let frame =
            render_meeting_recording_frame(&meter, &status, Some("paper"), false).join("\n");
        assert!(frame.contains("MEETING"));
        assert!(frame.contains("01:01:05"));
        assert!(frame.contains("chunks: 2/3 (transcribing…)"));
        assert!(frame.contains("412 words"));
        assert!(frame.contains("★ 1 bookmark(s)"));
        assert!(frame.contains("RoPE ablation"));

        let now = chrono::Utc::now();
        let rec = MeetingRecord {
            id: "20261206-120000-abc123".into(),
            created_at: now,
            updated_at: now,
            title: "Weekly Research Sync".into(),
            project: Some("paper".into()),
            attendees: vec!["Alice".into()],
            duration_secs: Some(900.0),
            source: "mic".into(),
            status: crate::meeting::store::MeetingStatus::Summarized,
            bookmarks: vec![],
            chunks: vec![],
            transcript: "hello world".into(),
            analysis: Some(crate::llm::MeetingAnalysis {
                title: "Weekly Research Sync".into(),
                summary: "Aligned on paper deadline.".into(),
                key_decisions: vec!["Freeze baselines Wednesday".into()],
                discussion_topics: vec![],
                open_questions: vec!["Who owns appendix tables?".into()],
                items: vec![],
            }),
            markdown_path: Some(std::path::PathBuf::from("/tmp/meeting.md")),
            keep_audio: None,
            source_cwd: None,
            source_meetings_dir: None,
            instructions: None,
            committed_task_count: 2,
            committed_uuids: vec![],
            progress: Default::default(),
            warning: None,
        };
        let card = render_meeting_summary_card(&rec, Path::new("/tmp/meeting.md"), false);
        assert!(card.contains("◆ Weekly Research Sync"));
        assert!(card.contains("Freeze baselines Wednesday"));
        assert!(card.contains("Who owns appendix tables?"));
        assert!(card.contains("/tmp/meeting.md"));

        let entries = vec![MeetingListEntry::from(&rec)];
        let table = render_meetings_table(&entries, "paper", false, false);
        assert!(table.contains("◆ Meetings [paper] · 1 session"));
        assert!(!table.contains("1 sessions"), "{table}");
        assert!(table.contains("20261206-120000-abc123"));
        assert!(table.contains("Weekly Research Sync"));
    }

    #[test]
    fn today_plain_renders_15_rows_review_resets_skip_and_digest_sanitizes_summary() {
        let tasks: Vec<TwTask> = (1..=15)
            .map(|n| TwTask {
                id: Some(n),
                uuid: format!("{n:08}-1111-4111-8111-111111111111"),
                description: format!("Task number {n}"),
                status: "pending".into(),
                project: Some("paper".into()),
                due: None,
                wait: None,
                scheduled: None,
                start: None,
                entry: None,
                end: None,
                modified: None,
                priority: None,
                tags: vec![],
                annotations: vec![],
                depends: vec![],
                urgency: Some(1.0),
            })
            .collect();

        // The plain render (`selected: None`) does not panic on more than 12 tasks and shows all 15.
        let plain = render_today_frame(
            &tasks,
            1,
            "paper",
            None,
            false,
            None,
            Local::now(),
            12,
            80,
            false,
        )
        .join("\n");
        for n in 1..=15 {
            assert!(
                plain.contains(&format!("Task number {n}")),
                "missing task {n} in plain today frame"
            );
        }

        // `sync_after_edit` must reset skipped flags even when item count is unchanged.
        let mut rv = ReviewViewState::new(3, false, false);
        rv.skipped[1] = true;
        rv.sync_after_edit(3);
        assert_eq!(rv.skipped, vec![false, false, false]);

        // `render_digest_markdown` strips ANSI control escapes from LLM summary while keeping newlines.
        let digest = render_digest_markdown(
            &[],
            &[],
            0,
            0,
            0,
            "paper",
            7,
            "finding",
            Some("- \x1b[31mRed bullet\x1b[0m\n- Second bullet"),
        );
        assert!(!digest.contains('\x1b'));
        assert!(digest.contains("- Red bullet\n- Second bullet"));
    }

    fn stale_task(n: u64) -> TwTask {
        TwTask {
            id: Some(n),
            uuid: format!("{n:08}-1111-4111-8111-111111111111"),
            description: format!("Task number {n}"),
            status: "pending".into(),
            project: Some("paper".into()),
            due: None,
            wait: None,
            scheduled: None,
            start: None,
            entry: None,
            end: None,
            modified: None,
            priority: None,
            tags: vec![],
            annotations: vec![],
            depends: vec![],
            urgency: Some(1.0),
        }
    }

    fn todo(description: &str) -> StructuredItem {
        StructuredItem {
            kind: ItemKind::Todo,
            description: description.into(),
            target: None,
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
        }
    }

    fn measured_selection(frame: &SelectionFrame, size: (u16, u16)) -> String {
        let layout = frame.layout(size);
        let actual: usize = layout
            .lines
            .iter()
            .map(|line| crate::ui::renderer::visual_rows(line, usize::from(size.0)))
            .sum();
        assert_eq!(actual, layout.rows, "{size:?} {:?}", layout.lines);
        assert!(actual < usize::from(size.1), "{size:?} {:?}", layout.lines);
        assert!(layout.can_act);
        strip_ansi(&layout.lines.join("\n"))
    }

    #[test]
    fn today_and_triage_keep_the_selected_task_visible_after_wrapping_and_resize() {
        let tasks: Vec<_> = (1..=16)
            .map(|i| {
                let mut task = stale_task(i);
                task.description = format!("Target {i} {}", "漢e\u{301}".repeat(30));
                task
            })
            .collect();
        let question = StatusMessage::confirmation("[y] delete selected task?");
        for selected in [15, 14, 8, 0] {
            let task = &tasks[selected];
            let today = render_today_selection(
                &tasks,
                0,
                "paper",
                Some(selected),
                true,
                Some(&question),
                Local::now(),
                today_viewport_rows(24),
                80,
                true,
            );
            let triage = render_triage_selection(
                task,
                selected,
                tasks.len(),
                "paper",
                Some(&question),
                Local::now(),
                80,
                true,
            );
            for size in [(80, 24), (40, 8), (24, 6), (50, 20)] {
                let expected = format!("Target {} ", selected + 1);
                let list = measured_selection(&today, size);
                let card = measured_selection(&triage, size);
                assert!(
                    list.lines()
                        .any(|line| line.starts_with('▸') && line.contains(&expected)),
                    "{list}"
                );
                assert!(card.contains(&expected), "{card}");
                assert!(list.contains("[y]") && card.contains("[y]"));
            }
            for size in [(10, 4), (80, 2), (23, 12)] {
                assert!(!today.layout(size).can_act);
                assert!(!triage.layout(size).can_act);
            }
        }
    }

    #[test]
    fn expanded_review_keeps_the_selected_card_and_uses_the_active_batch_for_commands() {
        let mut items: Vec<_> = (1..=7)
            .map(|i| todo(&format!("Target {i} {}", "漢".repeat(90))))
            .collect();
        items[0].project = Some("home".into());
        let opts = CommitOptions {
            default_project: Some("work".into()),
            raw_transcript: Some("synthetic capture".into()),
            ..Default::default()
        };
        let mut state = ReviewViewState::new(items.len(), true, false);
        state.selected = items.len() - 1;
        state.max_visible_cards = Some(5);
        let render = |state: &ReviewViewState, items: &[StructuredItem]| {
            render_review_selection(
                Some("transcript"),
                items,
                &opts,
                Some("repo"),
                state,
                Some("warning"),
                Local::now(),
                80,
                true,
            )
        };
        let frame = render(&state, &items);
        assert!(
            !frame
                .lines
                .join("\n")
                .contains("transcript: synthetic capture")
        );
        for size in [(80, 24), (40, 8), (24, 6)] {
            let display = measured_selection(&frame, size);
            assert!(
                display
                    .lines()
                    .any(|l| l.starts_with('▸') && l.contains("Target 7")),
                "{display}"
            );
            assert!(
                display.contains("warning") && display.contains("[Enter]"),
                "{display}"
            );
        }
        state.skipped[0] = true;
        let frame = render(&state, &items);
        assert!(
            frame
                .lines
                .join("\n")
                .contains("transcript: synthetic capture")
        );
        items[6].project = Some("🎉".into());
        let invalid = render(&state, &items);
        assert!(!invalid.layout((80, 24)).can_act);
        assert!(invalid.lines.join("\n").contains("Cannot commit"));
        assert!(!invalid.lines.join("\n").contains("[Enter] commit"));
    }

    /// The key-hint bar of each view at `width`, with the texts that must always be in it.
    fn hint_bars(width: usize) -> Vec<(&'static str, String, Vec<&'static str>)> {
        let meter = WaveformMeter::new(responsive_waveform_width(width));
        let last = |lines: Vec<String>| lines.last().cloned().unwrap();
        let mut bars = Vec::new();
        for paused in [false, true] {
            bars.push((
                "recording",
                last(render_recording_frame(
                    &meter,
                    Duration::from_secs(3),
                    paused,
                    Some("paper"),
                    None,
                    false,
                    width,
                    false,
                )),
                vec!["Enter send", "Esc/q cancel"],
            ));
        }
        let items = [todo("one"), todo("two"), todo("three")];
        let mut state = ReviewViewState::new(items.len(), true, true);
        state.skipped[1] = true;
        for (name, items) in [("review", &items[..]), ("review single", &items[..1])] {
            bars.push((
                name,
                last(render_review_frame(
                    None,
                    items,
                    &CommitOptions::default(),
                    None,
                    &state,
                    None,
                    Local::now(),
                    width,
                    false,
                )),
                vec!["[Enter] commit", "[Esc/q] cancel"],
            ));
        }
        let tasks: Vec<TwTask> = (1..=3).map(stale_task).collect();
        bars.push((
            "today",
            last(render_today_frame(
                &tasks,
                0,
                "paper",
                Some(0),
                false,
                None,
                Local::now(),
                12,
                width,
                false,
            )),
            vec!["[d] done", "[q] quit"],
        ));
        bars.push((
            "triage",
            last(render_triage_frame(
                &tasks[0],
                0,
                3,
                "paper",
                None,
                Local::now(),
                width,
                false,
            )),
            vec!["[d] done", "[k] keep", "[q] quit"],
        ));
        bars
    }

    #[test]
    fn key_hint_bars_fit_one_row_and_keep_the_primary_action_and_cancel() {
        for width in [60, 80, 120] {
            for (view, bar, required) in hint_bars(width) {
                assert!(!bar.contains('\n'), "{view} at {width}: {bar:?}");
                assert!(
                    display_width(&bar) <= width,
                    "{view} at {width} is {} columns: {bar:?}",
                    display_width(&bar)
                );
                for key in required {
                    assert!(bar.contains(key), "{view} at {width} lacks {key}: {bar:?}");
                }
            }
        }
        // At 120 columns the recording, Today and Triage bars show every hint.
        for (view, bar, _) in hint_bars(120) {
            if !view.starts_with("review") {
                assert!(!bar.ends_with(MORE_KEYS), "{view}: {bar:?}");
            }
        }
    }

    #[test]
    fn fit_key_hints_shortens_then_drops_the_least_important_hints_first() {
        let hints = [
            KeyHint::new("[Enter] commit", ESSENTIAL),
            KeyHint::new("[a] alpha", 2).or_short("[a] a"),
            KeyHint::new("[b] bravo", 1),
            KeyHint::new("[c] charlie", 3).or_short("[c] c"),
            KeyHint::new("[Esc] cancel", ESSENTIAL),
        ];
        let full = "  [Enter] commit · [a] alpha · [b] bravo · [c] charlie · [Esc] cancel";
        assert_eq!(fit_key_hints(&hints, 200), full);
        assert_eq!(fit_key_hints(&hints, display_width(full)), full);
        // One column less: the least important hint is shortened first.
        assert_eq!(
            fit_key_hints(&hints, display_width(full) - 1),
            "  [Enter] commit · [a] alpha · [b] bravo · [c] c · [Esc] cancel"
        );
        assert_eq!(
            fit_key_hints(&hints, 60),
            "  [Enter] commit · [a] a · [b] bravo · [c] c · [Esc] cancel"
        );
        // Then hints are dropped, least important first, and the bar says so.
        assert_eq!(
            fit_key_hints(&hints, 55),
            "  [Enter] commit · [a] a · [b] bravo · [Esc] cancel · …"
        );
        assert_eq!(
            fit_key_hints(&hints, 50),
            "  [Enter] commit · [b] bravo · [Esc] cancel · …"
        );
        assert_eq!(
            fit_key_hints(&hints, 40),
            "  [Enter] commit · [Esc] cancel · …"
        );
        // Essential hints stay even when they do not fit.
        assert_eq!(
            fit_key_hints(&hints, 10),
            "  [Enter] commit · [Esc] cancel · …"
        );
    }

    #[test]
    fn discard_notices_replace_the_hints_and_fit_the_width() {
        let meter = WaveformMeter::new(16);
        for width in [40, 60, 80, 120] {
            let recording = render_recording_frame(
                &meter,
                Duration::from_secs(30),
                false,
                None,
                None,
                true,
                width,
                false,
            );
            let notice = recording.last().unwrap();
            assert!(
                notice.contains("Discard")
                    && notice.contains("[y] yes")
                    && notice.contains("[Esc]"),
                "{notice}"
            );
            assert!(display_width(notice) <= width, "{width}: {notice:?}");
            assert!(!notice.contains("Space pause"));

            let mut state = ReviewViewState::new(1, false, false);
            state.confirm_discard = true;
            let review = render_review_frame(
                None,
                &[todo("one")],
                &CommitOptions::default(),
                None,
                &state,
                None,
                Local::now(),
                width,
                false,
            );
            let notice = review.last().unwrap();
            assert!(
                notice.contains("Discard")
                    && notice.contains("[y] yes")
                    && notice.contains("[Esc]"),
                "{notice}"
            );
            assert!(display_width(notice) <= width, "{width}: {notice:?}");
            assert!(!notice.contains("[Enter] commit"));
        }
        let wide = render_recording_frame(
            &meter,
            Duration::from_secs(30),
            false,
            None,
            None,
            true,
            120,
            false,
        );
        assert_eq!(
            wide.last().unwrap(),
            "  ⚠ Discard this recording? [y] yes · [Esc] keep recording · [Enter] send it"
        );
    }

    #[test]
    fn the_processing_discard_question_fits_the_width_and_names_only_esc() {
        for width in [40, 60, 80, 120] {
            let notice = render_processing_discard_notice(width, false);
            assert!(
                notice.contains("Discard")
                    && notice.contains("[y] yes")
                    && notice.contains("[Esc]"),
                "{notice}"
            );
            assert!(display_width(&notice) <= width, "{width}: {notice:?}");
            assert!(!notice.contains('q'), "q does not cancel here: {notice}");
        }
        assert_eq!(
            render_processing_discard_notice(80, false),
            "  ⚠ Discard the recording? [y] yes · [Esc] keep it (processing continues)"
        );
        assert_eq!(
            render_processing_discard_notice(60, false),
            "  ⚠ Discard the recording? [y] yes · [Esc] keep it"
        );
        assert_eq!(
            render_processing_discard_notice(45, false),
            "  ⚠ Discard recording? [y] yes · [Esc] no"
        );
        assert_eq!(
            render_processing_discard_notice(40, false),
            "  ⚠ Discard? [y] yes · [Esc] no"
        );
    }

    #[test]
    fn layout_follows_the_terminal_size() {
        assert_eq!(review_visible_cards(10), 2);
        assert_eq!(review_visible_cards(24), 5);
        assert_eq!(review_visible_cards(60), 17);
        assert_eq!(today_viewport_rows(10), 3);
        assert_eq!(today_viewport_rows(24), 16);
        assert_eq!(today_viewport_rows(50), 42);
        assert_eq!(responsive_waveform_width(40), 12);
        assert_eq!(responsive_waveform_width(60), 22);

        // The Today view shows as many tasks as its viewport holds, and fits the terminal.
        let tasks: Vec<TwTask> = (1..=60).map(stale_task).collect();
        for rows in [10, 24, 50] {
            let frame = render_today_frame(
                &tasks,
                0,
                "paper",
                Some(0),
                false,
                Some(&StatusMessage::information("✓ completed Task number 0")),
                Local::now(),
                today_viewport_rows(rows),
                80,
                false,
            );
            let shown = frame
                .iter()
                .filter(|l| l.contains("Task number") && !l.contains("completed"))
                .count();
            assert_eq!(shown, today_viewport_rows(rows), "{rows} rows");
            if rows >= 24 {
                assert!(frame.len() < rows, "{rows} rows: {} lines", frame.len());
            }
        }
    }

    #[test]
    fn status_line_severity_shows_without_colour() {
        let render = |msg: StatusMessage| render_status_line(&msg, false);
        assert_eq!(
            render(StatusMessage::information("✓ completed Write intro")),
            "  ✓ completed Write intro"
        );
        assert_eq!(
            render(StatusMessage::warning("deferred (annotation failed)")),
            "  ⚠ deferred (annotation failed)"
        );
        assert_eq!(
            render(StatusMessage::error("task exited with 1")),
            "  error: task exited with 1"
        );
        assert_eq!(
            render(StatusMessage::confirmation(
                "Delete #3? Press [y] to confirm"
            )),
            "  ? Delete #3? Press [y] to confirm"
        );
        // With colour each severity has its own colour too.
        let coloured: Vec<String> = [
            StatusMessage::information("x"),
            StatusMessage::warning("x"),
            StatusMessage::error("x"),
            StatusMessage::confirmation("x"),
        ]
        .into_iter()
        .map(|m| render_status_line(&m, true))
        .collect();
        assert!(coloured[0].contains("\x1b[1;32m"));
        assert!(coloured[1].contains("\x1b[1;33m"));
        assert!(coloured[2].contains("\x1b[1;31m"));
        assert!(coloured[3].contains("\x1b[1;36m"));
    }

    #[test]
    fn doctor_details_wrap_at_words_under_the_detail_column() {
        assert_eq!(wrap_words("", 10), vec![String::new()]);
        assert_eq!(wrap_words("one two three", 7), vec!["one two", "three"]);
        assert_eq!(wrap_words("one  two", 20), vec!["one two"]);
        // A path wider than the line breaks after a `/`, never inside a directory name.
        assert_eq!(
            wrap_words("see /a/very/long/path/name now", 10),
            vec!["see", "/a/very/", "long/path/", "name now"]
        );
        assert_eq!(
            wrap_words("~/.config/taskvoice/config.toml", 12),
            vec!["~/.config/", "taskvoice/", "config.toml"]
        );
        // A word without a separator is still split where the line ends.
        assert_eq!(wrap_words("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
        assert_eq!(wrap_words("漢字漢字", 5), vec!["漢字", "漢字"]);

        let detail = "set TASKVOICE_ASR_API_KEY or `asr.api_key_env` in the config file, then run taskvoice doctor again";
        let frame = render_doctor_frame(
            &[DoctorRow {
                label: "ASR endpoint".into(),
                status: CheckStatus::Fail,
                detail: detail.into(),
            }],
            0,
            false,
            false,
            60,
        );
        let rows = &frame[2..];
        assert!(rows.len() > 1, "{frame:?}");
        assert!(rows[0].starts_with("  ✗ ASR endpoint"), "{}", rows[0]);
        for row in rows {
            assert!(display_width(row) <= 60, "{row:?}");
        }
        for continuation in &rows[1..] {
            assert!(continuation.starts_with(&" ".repeat(DOCTOR_DETAIL_COLUMN)));
            assert!(!continuation[DOCTOR_DETAIL_COLUMN..].starts_with(' '));
        }
        let rejoined: Vec<&str> = rows
            .iter()
            .enumerate()
            .map(|(i, r)| {
                if i == 0 {
                    &r[DOCTOR_DETAIL_COLUMN + 2..]
                } else {
                    r.trim()
                }
            })
            .collect();
        assert_eq!(rejoined.join(" "), detail);
    }

    #[test]
    fn review_cards_show_existing_task_description_instead_of_uuid_prefix() {
        let make_task = |id: Option<u64>, uuid: &str, desc: &str| TwTask {
            id,
            uuid: uuid.into(),
            description: desc.into(),
            status: "pending".into(),
            project: Some("paper".into()),
            due: None,
            wait: None,
            priority: None,
            urgency: None,
            tags: vec![],
            annotations: vec![],
            entry: None,
            modified: None,
            end: None,
            start: None,
            depends: vec![],
            scheduled: None,
        };
        let open_tasks = vec![
            make_task(
                Some(3),
                "8045d1d7-aaaa-bbbb-cccc-dddddddddddd",
                "Fix the tokenizer test",
            ),
            make_task(
                None,
                "99990000-1111-2222-3333-444444444444",
                "Waiting benchmark",
            ),
        ];
        let items = vec![
            StructuredItem {
                kind: ItemKind::Complete,
                description: "Fixed on main".into(),
                target: Some("8045d1d7-aaaa-bbbb-cccc-dddddddddddd".into()),
                project: None,
                due: None,
                wait: None,
                priority: None,
                tags: vec![],
            },
            StructuredItem {
                kind: ItemKind::Start,
                description: String::new(),
                target: Some("8045d1d7".into()),
                project: None,
                due: None,
                wait: None,
                priority: None,
                tags: vec![],
            },
            StructuredItem {
                kind: ItemKind::Update,
                description: "Fix tokenizer UTF-8 edge case".into(),
                target: Some("3".into()),
                project: None,
                due: Some("2026-12-20".into()),
                wait: None,
                priority: None,
                tags: vec![],
            },
            StructuredItem {
                kind: ItemKind::Annotate,
                description: "Waiting on review".into(),
                target: Some("99990000-1111-2222-3333-444444444444".into()),
                project: None,
                due: None,
                wait: None,
                priority: None,
                tags: vec![],
            },
            StructuredItem {
                kind: ItemKind::Stop,
                description: String::new(),
                target: Some("deadbeef-0000-0000-0000-000000000000".into()),
                project: None,
                due: None,
                wait: None,
                priority: None,
                tags: vec![],
            },
        ];

        let mut state = ReviewViewState::new(items.len(), false, false);
        state.target_tasks = resolve_review_targets(&items, &open_tasks);
        let opts = CommitOptions::default();
        let frame = render_review_frame(
            None,
            &items,
            &opts,
            None,
            &state,
            None,
            Local::now(),
            100,
            false,
        );
        let joined = frame.join("\n");

        // Resolved UUID shows #3 + existing description, with closing note below (no UUID prefix).
        assert!(
            joined.contains("✓ DONE     #3 Fix the tokenizer test"),
            "{joined}"
        );
        assert!(joined.contains("↳ note: Fixed on main"), "{joined}");
        assert!(!joined.contains("[8045d1d7]"), "{joined}");

        // Prefix-resolved Start shows #3 + existing description (not "(start active timer)").
        assert!(
            joined.contains("▶ START    #3 Fix the tokenizer test"),
            "{joined}"
        );
        assert!(!joined.contains("(start active timer)"), "{joined}");

        // Numeric-ID Update shows existing description + rename subline.
        assert!(
            joined.contains("✎ EDIT     #3 Fix the tokenizer test"),
            "{joined}"
        );
        assert!(
            joined.contains("↳ rename: Fix tokenizer UTF-8 edge case"),
            "{joined}"
        );

        // Waiting task without numeric ID still shows its description alongside [short-uuid].
        assert!(
            joined.contains("✎ NOTE     [99990000] Waiting benchmark"),
            "{joined}"
        );
        assert!(joined.contains("↳ note: Waiting on review"), "{joined}");

        // Unknown target falls back cleanly to [short-uuid] + placeholder.
        assert!(
            joined.contains("■ STOP     [deadbeef] (stop active timer)"),
            "{joined}"
        );
    }
}
