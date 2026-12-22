//! Pure rendering of the terminal views: the capture pipeline frames (recording,
//! transcription, structuring, Review), receipts, `ask` answers, the `today`/`triage`/`findings`
//! views, the `digest` report and the `doctor` checklist. Meeting mode renders its own frames in
//! `meeting::presentation`, as `perf::presentation` does for timings.
//!
//! Functions here only build lines of text from their arguments; they do not read input, run
//! Taskwarrior or write to a stream, which is what keeps them unit-testable. Every piece of text
//! that came from speech, the LLM or Taskwarrior is passed through
//! [`sanitize_display_text`](crate::ui::sanitize_display_text)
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
pub(crate) use hints::{ESSENTIAL, KeyHint, fit_key_hints, fit_notice};
pub use lists::{
    DigestReport, Severity, StatusMessage, TodayView, render_digest_markdown,
    render_findings_table, render_today_frame, render_today_selection, render_triage_selection,
    today_viewport_rows,
};
pub use review::{
    CardView, ReviewTargetInfo, ReviewViewState, render_review_selection, review_visible_cards,
};
#[cfg(test)]
pub(crate) use text::display_width;
pub(crate) use text::{highlight_matches, spinner_glyph, truncate_chars, wrap_words};

use std::time::Duration;

use chrono::{DateTime, Local};

use crate::ui::UiContext;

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
