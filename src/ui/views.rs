//! Pure rendering of the terminal views: the capture pipeline frames (recording,
//! transcription, structuring, Review), receipts, `ask` answers, the `today`/`triage`/`findings`
//! views and the `digest` and `standup` reports, plus the pieces other screens share: the stage
//! stepper, the key-hint bar and rows that wrap beneath their own text. Meeting mode and
//! `doctor` draw their own screens in `meeting::presentation` and `doctor::presentation`, as
//! `perf::presentation` does for timings.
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
#[cfg(test)]
pub(crate) mod doc_frames;
mod help;
mod hints;
mod inbox;
mod lists;
mod markdown;
mod review;
mod standup;
mod stepper;
#[cfg(test)]
mod tests;
mod text;
mod values;

pub(crate) use answer::render_spoken_question;
pub use answer::{render_answer_header, render_markdown_answer, render_thinking_frame};
pub(crate) use capture::render_meter_row;
pub use capture::{
    AfterRecording, CaptureInput, RecordingStatus, UnstructuredWords, render_permanent_receipt,
    render_processing_keys, render_recording_frame, render_structuring_frame,
    render_transcribing_frame, render_unstructured_choice_frame, responsive_waveform_width,
};
pub(crate) use capture::{MicrophoneStatus, pause_hint, render_recording_header};
pub use help::{HelpGroup, HelpOverlay};
pub use hints::LeavingReview;
pub(crate) use hints::{ESSENTIAL, KeyHint, SHORTEST_DISCARD_NOTICE, fit_notice, render_key_hints};
pub(crate) use inbox::render_inbox_entry;
pub use inbox::{InboxOrigin, InboxRow, InboxText, render_inbox_list};
#[cfg(test)]
pub use lists::Severity;
pub use lists::{
    DigestReport, Footer, PromptLine, StatusMessage, TodayView, TriageView, arrange_today,
    render_digest_markdown, render_findings_table, render_today_list, render_today_selection,
    render_triage_selection,
};
pub(crate) use markdown::{MarkdownBlockState, printed_document, render_answer_line_in};
pub use review::{
    CardField, CardView, FormView, LEFT_OUT_ROWS, ReviewTargetInfo, ReviewViewState, kind_label,
    plain_item_line, render_review_help, render_review_selection, render_transcript_overlay,
    review_transcript_is_cut, review_visible_cards,
};
pub use standup::{
    BlockedTask, StandupReport, StandupWindow, WindowReason, render_standup_markdown,
};
pub(crate) use stepper::{Paint, Step, StepState, fit_stepper};
pub(crate) use text::{
    Run, display_width, fit_width, flow, highlight_matches, plain, quote_rows, spinner_glyph,
    truncate_chars, wrap_prose, wrap_words,
};

use std::time::Duration;

use chrono::{DateTime, Local};

use crate::ui::{UiContext, sanitize_display_text, style};

/// What a frame is drawn for: the time that relative dates (`due:Wed Dec 23 · tomorrow`, `3d stale`) count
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

    /// A frame for a command's output on stdout, drawn now in stdout's colours. Long rows wrap
    /// at the terminal's width only when stdout is the interactive terminal; printed to a pipe,
    /// a file or with `--plain`, every row stays whole so scripts see one line per item.
    pub fn stdout(ui: UiContext) -> Self {
        Self {
            now: Local::now(),
            width: if ui.interactive_lists {
                ui.current_width()
            } else {
                usize::MAX
            },
            color: ui.stdout_color,
            animations: false,
        }
    }

    /// Like [`Self::stdout`] for messages on stderr, which wrap only when it is a terminal.
    pub(crate) fn stderr(ui: UiContext) -> Self {
        Self::new(ui, super::stderr_columns())
    }

    /// `lead` (a mark, or spaces), then `text` broken between words with its later lines under
    /// its start. In a pipe it stays one line.
    pub(crate) fn hanging(&self, lead: &str, text: &str) -> String {
        let used = display_width(lead);
        format!("{lead}{}", text::wrap_hanging(text, self.width, used, used))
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

    /// The spinner row under a header (`  ⠋ Transcribing · whisper-large-v3 · 0.4s`) for the
    /// work named by `label`, fitted to `env.width`: when it is too wide the model name goes
    /// first, then `label` is shortened.
    pub fn row(&self, label: &str, env: RenderEnv) -> String {
        let spin = style::cyan(env.color, spinner_glyph(self.tick, env.animations));
        let secs = format!("{:.1}s", self.elapsed.as_secs_f64());
        let model = sanitize_display_text(crate::config::shown_model(self.model));
        // The indent, the spinner and the space after it.
        let room = env.width.saturating_sub(4);
        let mut detail = format!("{label} · {model} · {secs}");
        if text::display_width(&detail) > room {
            let tail = format!(" · {secs}");
            let label = text::fit_width(label, room.saturating_sub(text::display_width(&tail)));
            detail = format!("{label}{tail}");
        }
        format!("  {spin} {}", style::muted(env.color, &detail))
    }
}
