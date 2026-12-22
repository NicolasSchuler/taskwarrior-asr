//! Pure rendering of the terminal views: the capture pipeline frames (recording,
//! transcription, structuring, Review), receipts, `ask` answers, the `today`/`triage`/`findings`
//! views, the `digest` report and the `doctor` checklist. Meeting mode renders its own frames in
//! `meeting::presentation`, as `perf::presentation` does for timings.
//!
//! Functions here only build lines of text from their arguments; they do not read input, run
//! Taskwarrior or write to a stream, which is what keeps them unit-testable. Every piece of text
//! that came from speech, the LLM or Taskwarrior is passed through [`sanitize_display_text`]
//! before it is placed in a line, and interactive frames are laid out to fit the `width` they
//! are given so the [`InlineRenderer`](crate::ui::renderer::InlineRenderer) row accounting stays
//! correct.
//!
//! Each view lives in its own child module; callers use the names re-exported here.

mod answer;
mod capture;
mod hints;
mod lists;
mod review;
#[cfg(test)]
mod tests;
mod text;

pub use answer::{render_markdown_answer, render_thinking_frame};
pub use capture::{
    RecordingStatus, render_permanent_receipt, render_processing_discard_notice,
    render_recording_frame, render_structuring_frame, render_transcribing_frame,
    responsive_waveform_width,
};
pub use lists::{
    DigestReport, Severity, StatusMessage, TodayView, render_digest_markdown,
    render_findings_table, render_today_frame, render_today_selection, render_triage_selection,
    today_viewport_rows,
};
pub use review::{
    ReviewViewState, render_review_selection, resolve_review_targets, review_visible_cards,
};
pub(crate) use text::{highlight_matches, spinner_glyph, truncate_chars, wrap_words};

use std::time::Duration;

use chrono::{DateTime, Local};

use crate::ui::{UiContext, sanitize_display_text, style};

/// What a frame is drawn for: the time that relative dates (`due:Tomorrow`, `3d stale`) count
/// from, the columns the frame must fit, and whether it may use colour and animations. Build one
/// per frame.
#[derive(Debug, Clone, Copy)]
pub struct RenderEnv {
    pub now: DateTime<Local>,
    pub width: usize,
    pub color: bool,
    pub animations: bool,
}

impl RenderEnv {
    /// A frame for the interactive UI on stderr, drawn now and `width` columns wide.
    pub fn new(ui: UiContext, width: usize) -> Self {
        Self {
            now: Local::now(),
            width,
            color: ui.color,
            animations: ui.animations,
        }
    }

    /// Like [`RenderEnv::new`], at the terminal's current width.
    pub fn current(ui: UiContext) -> Self {
        Self::new(ui, ui.current_width())
    }

    /// A frame drawn now without colour or animations, for tests.
    #[cfg(test)]
    pub fn plain(width: usize) -> Self {
        Self {
            now: Local::now(),
            width,
            color: false,
            animations: false,
        }
    }
}

/// Where a spinner-driven progress frame is: the spinner step, the model at work, and how long
/// it has been working.
#[derive(Debug, Clone, Copy)]
pub struct Progress<'a> {
    pub tick: usize,
    pub model: &'a str,
    pub elapsed: Duration,
}

impl<'a> Progress<'a> {
    /// The first frame, before any time has passed.
    pub fn start(model: &'a str) -> Self {
        Self {
            tick: 0,
            model,
            elapsed: Duration::ZERO,
        }
    }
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
