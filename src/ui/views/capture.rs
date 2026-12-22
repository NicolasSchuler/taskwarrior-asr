//! The capture pipeline: the stage header, the recording, transcribing and structuring frames,
//! and the permanent receipt printed after a commit.

use std::cmp::Ordering;
use std::time::Duration;

use super::hints::{
    ESSENTIAL, KeyHint, PROCESSING_DISCARD_NOTICE, RECORDING_DISCARD_NOTICE, fit_notice,
    render_key_hints,
};
use super::stepper::{Paint, Step, StepState, fit_stepper};
use super::text::{Run, display_width, fit_width, flow, format_mm_ss_t, plain, quote_rows};
use super::{Progress, RenderEnv};
use crate::domain::CommittedKind;
use crate::history::CommittedItem;
use crate::taskwarrior::{format_due_pill, short_id};
use crate::ui::input::ProcessingInput;
use crate::ui::waveform::WaveformMeter;
use crate::ui::{sanitize_display_text, style};

/// Where a capture's words came from, which decides the stepper's first steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureInput {
    /// Recorded from the microphone: `Rec ▸ Transcribe ▸ …`.
    Microphone,
    /// An audio file (`record --file`, or a saved recording `retry` runs again):
    /// `File ▸ Transcribe ▸ …`.
    File,
    /// Typed text, a saved transcript or saved items: no recording or transcription steps.
    Text,
    /// A spoken question, which is answered, not saved: `Transcribe ▸ Answer`.
    Question,
}

impl From<ProcessingInput> for CaptureInput {
    fn from(input: ProcessingInput) -> Self {
        match input {
            ProcessingInput::Microphone(_) => Self::Microphone,
            ProcessingInput::File => Self::File,
            ProcessingInput::Text => Self::Text,
            ProcessingInput::Question => Self::Question,
        }
    }
}

/// The capture stages in the order they run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PipelineStage {
    Recording,
    Transcribing,
    Structuring,
    Review,
}

/// The capture stepper (`● REC ▸ Transcribe ▸ Structure ▸ Review  [proj:name]`), shrunk to
/// fit `env.width` as [`fit_stepper`] describes. An audio file starts with `File` instead of
/// `Rec`; typed input leaves the recording and transcription stages out, and a question has only
/// its own two.
pub(super) fn render_header(
    stage: PipelineStage,
    repo_badge: Option<&str>,
    paused: bool,
    input: CaptureInput,
    env: RenderEnv,
) -> String {
    let step = |own: PipelineStage, label, active, paint| {
        let state = match stage.cmp(&own) {
            Ordering::Less => StepState::Upcoming,
            Ordering::Equal => StepState::Active(paint),
            Ordering::Greater => StepState::Done,
        };
        let label = if matches!(state, StepState::Active(_)) {
            active
        } else {
            label
        };
        Step { label, state }
    };
    let (rec, rec_paint): (&str, Paint) = if paused {
        ("❚❚ PAUSED", style::amber)
    } else {
        ("● REC", style::red)
    };
    let mut steps = Vec::with_capacity(4);
    let first = match input {
        CaptureInput::Microphone => Some(step(PipelineStage::Recording, "Rec", rec, rec_paint)),
        CaptureInput::File => Some(step(
            PipelineStage::Recording,
            "File",
            "● File",
            style::cyan,
        )),
        CaptureInput::Text | CaptureInput::Question => None,
    };
    steps.extend(first);
    if input != CaptureInput::Text {
        steps.push(step(
            PipelineStage::Transcribing,
            "Transcribe",
            "● Transcribe",
            style::cyan,
        ));
    }
    if input == CaptureInput::Question {
        steps.push(step(
            PipelineStage::Structuring,
            "Answer",
            "● Answer",
            style::cyan,
        ));
    } else {
        steps.push(step(
            PipelineStage::Structuring,
            "Structure",
            "● Structure",
            style::cyan,
        ));
        steps.push(step(
            PipelineStage::Review,
            "Review",
            "● Review",
            style::green,
        ));
    }
    fit_stepper(&steps, repo_badge, env.width, env.color)
}

/// The row added below the transcribing or structuring progress after the first Esc on a long
/// recording, asking whether to discard it. Fits `width` columns.
pub fn render_processing_discard_notice(width: usize, color: bool) -> String {
    fit_notice(&PROCESSING_DISCARD_NOTICE, width, color)
}

/// Below this many columns the recording row leaves the VU meter out and gives its room to the
/// waveform.
const VU_MIN_WIDTH: usize = 50;

/// How many waveform bars the recording row has room for in `term_cols` columns, next to the
/// timer and a short microphone warning (and the VU meter from 50 columns).
pub fn responsive_waveform_width(term_cols: usize) -> usize {
    if term_cols >= VU_MIN_WIDTH {
        term_cols.saturating_sub(38).clamp(12, 36)
    } else {
        term_cols.saturating_sub(26).max(4)
    }
}

/// The meter rows of the recording frames: waveform, VU meter (from 50 columns), `timer` and a
/// short "quiet mic?" hint, then a microphone error on a row of its own (cut to `env.width`),
/// so it never wraps onto the waveform.
pub(crate) fn render_meter_row(
    meter: &WaveformMeter,
    timer: &str,
    paused: bool,
    stream_warning: Option<&str>,
    env: RenderEnv,
) -> Vec<String> {
    let RenderEnv { width, color, .. } = env;
    let mut row = format!("  {}", meter.render_bars(color, paused));
    if width >= VU_MIN_WIDTH {
        row.push_str("  ");
        row.push_str(&meter.render_vu(color, paused));
    }
    row.push_str("  ");
    row.push_str(&if paused {
        style::amber(color, timer)
    } else {
        style::white_bold(color, timer)
    });
    if stream_warning.is_none() && meter.is_quiet_warning() && !paused {
        let room = width.saturating_sub(display_width(&row) + 2);
        if room > 0 {
            row.push_str("  ");
            row.push_str(&style::amber(color, &fit_width("quiet mic?", room)));
        }
    }
    let mut rows = vec![row];
    if let Some(err) = stream_warning {
        let text = format!("mic: {}", sanitize_display_text(err));
        rows.push(format!(
            "  {} {}",
            style::red(color, "⚠"),
            style::red(color, &fit_width(&text, width.saturating_sub(4)))
        ));
    }
    rows
}

/// What the recording frame shows besides the meter.
#[derive(Debug, Clone, Copy)]
pub struct RecordingStatus<'a> {
    pub elapsed: Duration,
    pub paused: bool,
    /// The microphone stream reported a problem.
    pub stream_warning: Option<&'a str>,
    /// The first cancel key was pressed: the key hints ask whether to discard the recording.
    pub confirm_discard: bool,
    /// Quiet after speech with `audio.stop_after_silence_secs` set: the recording stops in this
    /// many seconds unless speech resumes. Replaces the key hints.
    pub stopping_in_secs: Option<u64>,
}

/// Recording frame with live waveform, VU meter, timer, quiet-mic warning, and key hints (or,
/// after a first cancel key, the notice asking for a second press). Fits `env.width` columns.
pub fn render_recording_frame(
    meter: &WaveformMeter,
    status: &RecordingStatus<'_>,
    repo_badge: Option<&str>,
    env: RenderEnv,
) -> Vec<String> {
    let RecordingStatus {
        elapsed,
        paused,
        stream_warning,
        confirm_discard,
        stopping_in_secs,
    } = *status;
    let RenderEnv { width, color, .. } = env;
    let header = render_header(
        PipelineStage::Recording,
        repo_badge,
        paused,
        CaptureInput::Microphone,
        env,
    );
    let meter_rows = render_meter_row(meter, &format_mm_ss_t(elapsed), paused, stream_warning, env);

    let hints = if confirm_discard {
        fit_notice(&RECORDING_DISCARD_NOTICE, width, color)
    } else if let Some(secs) = stopping_in_secs.filter(|_| !paused) {
        let notices = [
            format!("Stopping in {secs}s · speak to keep recording · Enter send now"),
            format!("Stopping in {secs}s · speak to keep recording"),
            format!("Stopping in {secs}s · speak to continue"),
            format!("Stopping in {secs}s"),
        ];
        let notices: Vec<&str> = notices.iter().map(String::as_str).collect();
        fit_notice(&notices, width, color)
    } else {
        let pause = if paused {
            "Space resume"
        } else {
            "Space pause"
        };
        let hints = [
            KeyHint::new("Enter send", ESSENTIAL),
            KeyHint::new(pause, 1),
            KeyHint::new("Esc/q cancel", ESSENTIAL).or_short("Esc cancel"),
        ];
        render_key_hints(&hints, width, color)
    };

    let mut rows = vec![header];
    rows.extend(meter_rows);
    rows.push(hints);
    rows
}

/// Transcription progress frame (`⠋ Transcribing · whisper-large-v3 · 0.4s`) for a recording or
/// an audio file (`input`).
pub fn render_transcribing_frame(
    progress: Progress<'_>,
    repo_badge: Option<&str>,
    input: CaptureInput,
    env: RenderEnv,
) -> Vec<String> {
    let header = render_header(PipelineStage::Transcribing, repo_badge, false, input, env);
    vec![header, progress.row("Transcribing", env)]
}

/// Structuring progress frame: the transcript (at most two rows, dimmed) above the spinner.
/// `input` decides the header's first steps.
pub fn render_structuring_frame(
    progress: Progress<'_>,
    transcript: &str,
    repo_badge: Option<&str>,
    input: CaptureInput,
    env: RenderEnv,
) -> Vec<String> {
    let color = env.color;
    let header = render_header(PipelineStage::Structuring, repo_badge, false, input, env);
    let safe_raw = sanitize_display_text(transcript.trim());
    let mut rows = vec![header];
    rows.extend(quote_rows(&safe_raw, 2, env.width, color));
    rows.push(progress.row("Structuring", env));
    rows
}

/// The question asked when the language model could not structure a capture: the transcript (at
/// most two rows, dimmed), why (`summary`, such as `LLM unreachable (host)`), and the three
/// answers: Review the words as one task, save them for `taskvoice retry`, or discard them.
pub fn render_unstructured_choice_frame(
    summary: &str,
    transcript: &str,
    repo_badge: Option<&str>,
    input: CaptureInput,
    env: RenderEnv,
) -> Vec<String> {
    let RenderEnv { width, color, .. } = env;
    let header = render_header(PipelineStage::Structuring, repo_badge, false, input, env);
    let mut rows = vec![header];
    rows.extend(quote_rows(
        &sanitize_display_text(transcript.trim()),
        2,
        width,
        color,
    ));
    let why = format!(
        "{}: your words are not structured",
        sanitize_display_text(summary)
    );
    rows.push(format!(
        "  {} {}",
        style::amber(color, "⚠"),
        fit_width(&why, width.saturating_sub(4))
    ));
    let hints = [
        KeyHint::new("Enter review as one task", ESSENTIAL).or_short("Enter review"),
        KeyHint::new("s save for later", ESSENTIAL).or_short("s save"),
        KeyHint::new("Esc discard", ESSENTIAL),
    ];
    rows.push(render_key_hints(&hints, width, color));
    rows
}

/// Compact permanent scrollback receipt printed after transient chrome is cleared. Long rows
/// wrap under their own text at `env.width` (see [`RenderEnv::stdout`]).
pub fn render_permanent_receipt(
    committed: &[CommittedItem],
    finding_tag: &str,
    perf_badge: Option<&str>,
    env: RenderEnv,
) -> String {
    let RenderEnv {
        now, width, color, ..
    } = env;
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
            CommittedKind::Complete => style::cyan(color, &format!("✓ done {id_str}")),
            CommittedKind::Update => style::cyan(color, &format!("✎ updated {id_str}")),
            CommittedKind::Annotate => style::cyan(color, &format!("✎ noted {id_str}")),
            CommittedKind::Start => style::green(color, &format!("▶ started {id_str}")),
            CommittedKind::Stop => style::amber(color, &format!("■ stopped {id_str}")),
            CommittedKind::Snooze => style::amber(color, &format!("⏸ snoozed {id_str}")),
            CommittedKind::Delete => style::amber(color, &format!("✗ deleted {id_str}")),
        };

        let mut suffix: Vec<(String, Paint)> = Vec::new();
        if let Some(proj) = &item.project {
            suffix.push((
                format!("proj:{}", sanitize_display_text(proj)),
                style::purple,
            ));
        }
        if let Some(due) = &item.due {
            let pill = sanitize_display_text(&format_due_pill(due, now));
            suffix.push((format!("due:{pill}"), style::cyan));
        }
        if let Some(wait) = &item.wait {
            let pill = sanitize_display_text(&format_due_pill(wait, now));
            suffix.push((format!("wait:{pill}"), style::amber));
        }
        if let Some(prio) = item.priority {
            suffix.push((format!("P:{}", prio.as_str()), style::muted));
        }

        let safe_desc = sanitize_display_text(&item.description);
        let lead = format!("{mark}  ");
        let mut runs = vec![Run::words(&safe_desc, plain).gap(0)];
        runs.extend(suffix.iter().map(|(text, paint)| Run::pill(text, *paint)));
        out.extend(flow(&lead, &runs, display_width(&lead), width, color));
        if let Some(warn) = &item.warning {
            let warn = sanitize_display_text(warn);
            out.extend(flow(
                &format!("  {}", style::amber(color, "⚠ ")),
                &[Run::words(&warn, style::muted).gap(0)],
                4,
                width,
                color,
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
