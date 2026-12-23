//! The capture pipeline: the stage header, the recording, transcribing and structuring frames,
//! and the permanent receipt printed after a commit.

use std::cmp::Ordering;
use std::time::Duration;

use chrono::{DateTime, Local};

use super::hints::{
    ESSENTIAL, KeyHint, LeavingReview, PROCESSING_DISCARD_NOTICE, RECORDING_DISCARD_NOTICE,
    WORDS_DISCARD_NOTICE, fit_notice, render_key_choices, render_key_hints,
};
use super::stepper::{Paint, Step, StepState, fit_stepper};
use super::text::{Run, display_width, fit_width, flow, format_mm_ss_t, plain, quote_rows};
use super::values::{date_text, priority_text, project_text};
use super::{Progress, RenderEnv};
use crate::domain::{CommittedKind, Field};
use crate::history::{CommittedItem, PriorTaskState};
use crate::taskwarrior::short_id;
use crate::ui::input::ProcessingInput;
use crate::ui::waveform::WaveformMeter;
use crate::ui::{sanitize_display_text, style};

/// Where a capture's words came from, which decides the stepper's first steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureInput {
    /// Recorded from the microphone: `Record ▸ Transcribe ▸ …`.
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

/// The stages after the recording, in the order they run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PipelineStage {
    Transcribing,
    Structuring,
    Review,
}

/// The first row of a capture's frames: the stage at work among the others
/// (`✓ Record ▸ ● Transcribe ▸ Sort ▸ Review  [paper]`), shrunk to fit `env.width` as
/// [`fit_stepper`] describes. Only the stages a capture goes through are listed: an audio file
/// starts with `File`, typed input with `Sort`, and a question has two of its own.
pub(super) fn render_header(
    stage: PipelineStage,
    repo_badge: Option<&str>,
    input: CaptureInput,
    env: RenderEnv,
) -> String {
    use PipelineStage::{Review, Structuring, Transcribing};
    let recorded = match input {
        CaptureInput::Microphone => Some("Record"),
        CaptureInput::File => Some("File"),
        CaptureInput::Text | CaptureInput::Question => None,
    };
    let mut steps = Vec::with_capacity(4);
    steps.extend(recorded.map(|label| Step {
        label,
        state: StepState::Done,
    }));
    let mut push = |own: PipelineStage, label, active, paint| {
        steps.push(match stage.cmp(&own) {
            Ordering::Less => Step {
                label,
                state: StepState::Upcoming,
            },
            Ordering::Equal => Step {
                label: active,
                state: StepState::Active(paint),
            },
            Ordering::Greater => Step {
                label,
                state: StepState::Done,
            },
        });
    };
    if input != CaptureInput::Text {
        push(
            Transcribing,
            "Transcribe",
            "● Transcribe",
            style::cyan as Paint,
        );
    }
    if input == CaptureInput::Question {
        push(Structuring, "Answer", "● Answer", style::cyan);
    } else {
        push(Structuring, "Sort", "● Sort", style::cyan);
        push(Review, "Review", "● Review", style::green);
    }
    fit_stepper(&steps, repo_badge, env.width, env.color)
}

/// The first row while the microphone records: that it does (`● Recording`, or `❚❚ Paused`),
/// without the stages that follow, so nothing competes with the level and the timer.
pub(crate) fn render_recording_header(
    recording: &str,
    repo_badge: Option<&str>,
    paused: bool,
    env: RenderEnv,
) -> String {
    let active = format!("● {recording}");
    let (label, paint): (&str, Paint) = if paused {
        ("❚❚ Paused", style::amber)
    } else {
        (&active, style::red)
    };
    let steps = [Step {
        label,
        state: StepState::Active(paint),
    }];
    fit_stepper(&steps, repo_badge, env.width, env.color)
}

/// The row below the transcribing or structuring progress: how to stop, or after the first Esc
/// on a long recording (`asking`), whether to discard it. `verb` names what Esc does with the
/// capture. Fits `width` columns.
pub fn render_processing_keys(asking: bool, verb: &str, width: usize, color: bool) -> String {
    if asking {
        return fit_notice(&PROCESSING_DISCARD_NOTICE, width, color);
    }
    let hint = KeyHint::new(format!("[Esc] {verb}"), ESSENTIAL);
    render_key_hints(&[hint], width, color)
}

/// How many waveform bars the recording row has room for in `term_cols` columns, next to the
/// timer.
pub fn responsive_waveform_width(term_cols: usize) -> usize {
    term_cols.saturating_sub(18).clamp(4, 48)
}

/// The rows every recording screen shares: the level and `timer`, then at most one row about the
/// microphone, an error it reported or, when nothing is heard, which one is listening.
pub(crate) fn render_meter_row(
    meter: &WaveformMeter,
    timer: &str,
    paused: bool,
    microphone: MicrophoneStatus<'_>,
    env: RenderEnv,
) -> Vec<String> {
    let RenderEnv { width, color, .. } = env;
    let timer = if paused {
        style::amber(color, timer)
    } else {
        style::white_bold(color, timer)
    };
    let mut rows = vec![format!("  {}  {timer}", meter.render_bars(color, paused))];
    let name = sanitize_display_text(microphone.name);
    let (paint, text): (Paint, String) = if let Some(err) = microphone.error {
        (style::red, format!("mic: {}", sanitize_display_text(err)))
    } else if meter.is_quiet_warning() && !paused {
        (
            style::amber,
            format!("No sound from {name}. Another microphone: taskvoice init"),
        )
    } else {
        return rows;
    };
    let short = format!("No sound from {name}");
    let room = width.saturating_sub(4);
    let text = if microphone.error.is_none() && display_width(&text) > room {
        fit_width(&short, room)
    } else {
        fit_width(&text, room)
    };
    rows.push(format!(
        "  {} {}",
        paint(color, "⚠"),
        style::muted(color, &text)
    ));
    rows
}

/// The microphone a recording screen listens to.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MicrophoneStatus<'a> {
    pub(crate) name: &'a str,
    /// The problem its stream reported.
    pub(crate) error: Option<&'a str>,
}

/// What Enter leads to once the recording ends, which names the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterRecording {
    Review,
    /// `--yes`: saved without Review.
    Save,
    /// A spoken question.
    Answer,
}

impl AfterRecording {
    fn verb(self) -> &'static str {
        match self {
            Self::Review => "review",
            Self::Save => "save",
            Self::Answer => "ask",
        }
    }
}

/// What the recording frame shows besides the meter.
#[derive(Debug, Clone, Copy)]
pub struct RecordingStatus<'a> {
    pub elapsed: Duration,
    pub paused: bool,
    /// The name of the microphone in use.
    pub microphone: &'a str,
    /// The microphone stream reported a problem.
    pub stream_warning: Option<&'a str>,
    /// The first cancel key was pressed: the key hints ask whether to discard the recording.
    pub confirm_discard: bool,
    /// Quiet after speech with `audio.stop_after_silence_secs` set: the recording stops in this
    /// many seconds unless speech resumes. Replaces the key hints.
    pub stopping_in_secs: Option<u64>,
    pub then: AfterRecording,
}

/// Recording frame: that it records, the live level, the timer, a microphone problem, and the
/// keys (or, after a first cancel key, the question whether to discard the recording). Fits
/// `env.width` columns.
pub fn render_recording_frame(
    meter: &WaveformMeter,
    status: &RecordingStatus<'_>,
    repo_badge: Option<&str>,
    env: RenderEnv,
) -> Vec<String> {
    let RecordingStatus {
        elapsed,
        paused,
        microphone,
        stream_warning,
        confirm_discard,
        stopping_in_secs,
        then,
    } = *status;
    let RenderEnv { width, color, .. } = env;
    let mut rows = vec![render_recording_header(
        "Recording",
        repo_badge,
        paused,
        env,
    )];
    let microphone = MicrophoneStatus {
        name: microphone,
        error: stream_warning,
    };
    rows.extend(render_meter_row(
        meter,
        &format_mm_ss_t(elapsed),
        paused,
        microphone,
        env,
    ));

    rows.push(if confirm_discard {
        fit_notice(&RECORDING_DISCARD_NOTICE, width, color)
    } else if let Some(secs) = stopping_in_secs.filter(|_| !paused) {
        let now = then.verb();
        let notices = [
            format!("Stopping in {secs}s · speak to keep recording · [Enter] {now} now"),
            format!("Stopping in {secs}s · speak to keep recording"),
            format!("Stopping in {secs}s · speak to continue"),
            format!("Stopping in {secs}s"),
        ];
        let notices: Vec<&str> = notices.iter().map(String::as_str).collect();
        fit_notice(&notices, width, color)
    } else {
        let hints = [
            // `next` still says that Review follows where `review` does not fit.
            KeyHint::new(format!("[Enter] {}", then.verb()), ESSENTIAL).or_short(match then {
                AfterRecording::Review => "[Enter] next".to_string(),
                other => format!("[Enter] {}", other.verb()),
            }),
            pause_hint(paused),
            KeyHint::new("[Esc] discard", ESSENTIAL),
        ];
        render_key_hints(&hints, width, color)
    });
    rows
}

/// `[Space] pause`, or `resume` while a recording is paused.
pub(crate) fn pause_hint(paused: bool) -> KeyHint {
    KeyHint::new(
        if paused {
            "[Space] resume"
        } else {
            "[Space] pause"
        },
        1,
    )
}

/// Transcription progress frame (`⠋ Transcribing · whisper-large-v3 · 0.4s`) for a recording or
/// an audio file (`input`).
pub fn render_transcribing_frame(
    progress: Progress<'_>,
    repo_badge: Option<&str>,
    input: CaptureInput,
    env: RenderEnv,
) -> Vec<String> {
    let header = render_header(PipelineStage::Transcribing, repo_badge, input, env);
    vec![header, progress.row("Transcribing", env)]
}

/// Structuring progress frame: the transcript (at most two rows) above the spinner.
/// `input` decides the header's first steps.
pub fn render_structuring_frame(
    progress: Progress<'_>,
    transcript: &str,
    repo_badge: Option<&str>,
    input: CaptureInput,
    env: RenderEnv,
) -> Vec<String> {
    let color = env.color;
    let header = render_header(PipelineStage::Structuring, repo_badge, input, env);
    let safe_raw = sanitize_display_text(transcript.trim());
    let mut rows = vec![header];
    rows.extend(quote_rows(&safe_raw, 2, env.width, color));
    rows.push(progress.row("Sorting into tasks", env));
    rows
}

/// Words the language model could not sort into tasks, for the question what to do with them.
#[derive(Debug, Clone, Copy)]
pub struct UnstructuredWords<'a> {
    pub transcript: &'a str,
    /// What happened, such as `The language model is not reachable (host). Your words are kept.`
    pub problem: &'a str,
    /// What usually fixes it, or why what was asked for cannot be done.
    pub details: &'a [String],
    /// Offer to ask the model again, now or later. Not when it has answered: it would say the same.
    pub can_ask_again: bool,
    /// What happens when the user presses Esc: fresh captures are discarded, inbox captures stay.
    pub leaving: LeavingReview,
    pub input: CaptureInput,
}

/// The question asked when the language model could not sort a capture into tasks, or found
/// nothing to save in it: the transcript (one or two rows), what happened, what helps, and the
/// answers, all of them at any width.
/// With `asks_to_discard` the question whether to discard the words takes the answers' place.
pub fn render_unstructured_choice_frame(
    words: &UnstructuredWords<'_>,
    repo_badge: Option<&str>,
    asks_to_discard: bool,
    env: RenderEnv,
) -> Vec<String> {
    let RenderEnv { width, color, .. } = env;
    let mut rows = vec![render_header(
        PipelineStage::Structuring,
        repo_badge,
        words.input,
        env,
    )];
    let transcript = sanitize_display_text(words.transcript.trim());
    // A narrow window is often a short one too: what happened matters more there than a quote.
    if width >= 40 {
        rows.extend(quote_rows(&transcript, 2, width, color));
    }
    let problem = sanitize_display_text(words.problem);
    let runs = [Run::words(&problem, style::muted).gap(0)];
    rows.extend(flow(
        &format!("  {} ", style::amber(color, "⚠")),
        &runs,
        4,
        width,
        color,
    ));
    for detail in words.details {
        let detail = sanitize_display_text(detail);
        let runs = [Run::words(&detail, style::muted).gap(0)];
        rows.extend(flow(
            &format!("    {} ", style::dim(color, "↳")),
            &runs,
            6,
            width,
            color,
        ));
    }
    rows.push(String::new());
    if asks_to_discard {
        rows.push(fit_notice(&WORDS_DISCARD_NOTICE, width, color));
        return rows;
    }
    let in_inbox = words.leaving == LeavingReview::KeepsInInbox;
    let answers: &[&str] = match (words.can_ask_again, in_inbox) {
        (true, false) => &[
            "[r] try again",
            "[Enter] review as one task",
            "[s] keep in the inbox",
            "[Esc] discard",
        ],
        (true, true) => &["[r] try again", "[Enter] review as one task", "[Esc] leave"],
        (false, false) => &["[Enter] review as one task", "[Esc] discard"],
        (false, true) => &["[Enter] review as one task", "[Esc] leave"],
    };
    let hints: Vec<KeyHint> = answers
        .iter()
        .map(|answer| KeyHint::new(*answer, ESSENTIAL))
        .collect();
    rows.extend(render_key_choices(&hints, width, color));
    rows
}

/// The receipt that stays in the terminal once changes are saved: a row per item with what was
/// set, for an edit as `old → new`, and how to undo them. `word_for_word` says that no model
/// sorted the words. Long rows wrap under their own text at `env.width` (see
/// [`RenderEnv::stdout`]).
pub fn render_permanent_receipt(
    committed: &[CommittedItem],
    finding_tag: &str,
    word_for_word: bool,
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
            .or_else(|| {
                item.uuid
                    .as_deref()
                    .map(|u| format!("[{}]", sanitize_display_text(short_id(u))))
            })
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
            CommittedKind::Snooze => style::amber(color, &format!("⏸ waiting {id_str}")),
            CommittedKind::Delete => style::amber(color, &format!("✗ deleted {id_str}")),
        };

        let safe_desc = sanitize_display_text(&item.description);
        let lead = format!("{mark}  ");
        let mut runs = vec![Run::words(&safe_desc, plain).gap(0)];
        let old_title = edited_from(item)
            .filter(|old| old.description != item.description)
            .map(|old| format!("was: {}", sanitize_display_text(&old.description)));
        if let Some(old_title) = &old_title {
            runs.push(Run::words(old_title, style::muted).gap(2));
        }
        let pills = receipt_pills(item, finding_tag, now);
        runs.extend(pills.iter().map(|text| Run::pill(text, style::muted)));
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

    if word_for_word {
        let dated = committed.iter().any(|item| item.due.is_some());
        let said = if dated {
            "  saved word for word"
        } else {
            "  saved word for word, without a date"
        };
        out.push(style::muted(color, said));
    }
    if !committed.is_empty() && committed.iter().all(CommittedItem::undo_available) {
        out.push(style::muted(color, "  undo: taskvoice undo"));
    }
    out.join("\n")
}

/// The task as it was before the edit `item` records.
fn edited_from(item: &CommittedItem) -> Option<&PriorTaskState> {
    item.prior_state
        .as_ref()
        .filter(|_| item.kind == CommittedKind::Update)
}

/// What `item` set: project, dates, priority and tags. Of an edit, only what changed: a value
/// after the old one, cleared values (`old → none`), and the tags added or removed.
fn receipt_pills(item: &CommittedItem, finding_tag: &str, now: DateTime<Local>) -> Vec<String> {
    let old = edited_from(item);
    let cleared = |field: Field| {
        old.is_some()
            && item
                .undo
                .as_deref()
                .is_some_and(|undo| undo.field_was_cleared(field))
    };
    // How a value reads: alone, or after the old one, or not at all when the edit kept it.
    // For dates and priority, setting a previously unset field shows the new value alone (matching
    // Review cards); for project, moving out of "no project" keeps `no project → proj:...`.
    let value = |new: Option<&str>, field: OldValue, show_from_none: bool, text: &ValueText<'_>| {
        new?;
        let Some(old) = old.map(field) else {
            return text(new, None);
        };
        if old.is_none() && !show_from_none {
            return text(new, None);
        }
        let kept = text(new, None) == text(Some(old.unwrap_or_default()), None);
        (!kept).then(|| text(new, Some(old))).flatten()
    };
    let date = |new: Option<&str>, old: Option<Option<&str>>| date_text(new, old, now);
    let project_new = item
        .project
        .as_deref()
        .or_else(|| cleared(Field::Project).then_some(""));
    let due_new = item
        .due
        .as_deref()
        .or_else(|| cleared(Field::Due).then_some(""));
    let wait_new = item
        .wait
        .as_deref()
        .or_else(|| cleared(Field::Wait).then_some(""));
    let priority_new = item
        .priority
        .map(|priority| priority.as_str())
        .or_else(|| cleared(Field::Priority).then_some(""));
    let due = value(due_new, |old| old.due.as_deref(), false, &date);
    let wait = value(wait_new, |old| old.wait.as_deref(), false, &date);
    let priority = value(
        priority_new,
        |old| old.priority.as_deref(),
        false,
        &priority_text,
    );

    let mut pills = Vec::new();
    pills.extend(value(
        project_new,
        |old| old.project.as_deref(),
        true,
        &project_text,
    ));
    pills.extend(due.map(|due| format!("due:{due}")));
    pills.extend(wait.map(|wait| format!("wait:{wait}")));
    pills.extend(priority.map(|priority| format!("P:{priority}")));
    let known = |tag: &String| {
        (item.kind == CommittedKind::Finding && tag == finding_tag)
            || old.is_some_and(|old| old.tags.contains(tag))
    };
    let tags = item.tags.iter().filter(|tag| !known(tag));
    pills.extend(tags.map(|tag| format!("#{}", sanitize_display_text(tag))));
    if let Some(undo) = item.undo.as_deref().filter(|_| old.is_some()) {
        for tag in undo.removed_tags() {
            pills.push(format!("−#{}", sanitize_display_text(tag)));
        }
    }
    pills
}

/// Reads one field of a task as it was before an edit.
type OldValue = fn(&PriorTaskState) -> Option<&str>;

/// A value in words, after an old one if there is one.
type ValueText<'a> = dyn Fn(Option<&str>, Option<Option<&str>>) -> Option<String> + 'a;
