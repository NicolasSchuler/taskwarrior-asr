//! The capture pipeline: the stage header, the recording, transcribing and structuring frames,
//! and the permanent receipt printed after a commit.

use std::time::Duration;

use chrono::{DateTime, Local};

use super::hints::{
    ESSENTIAL, HINT_INDENT, KeyHint, PROCESSING_DISCARD_NOTICE, RECORDING_DISCARD_NOTICE,
    first_fitting, fit_key_hints,
};
use super::text::{format_mm_ss_t, spinner_glyph, truncate_chars};
use super::{Progress, RenderEnv};
use crate::domain::CommittedKind;
use crate::history::CommittedItem;
use crate::taskwarrior::{format_due_pill, short_id};
use crate::ui::waveform::WaveformMeter;
use crate::ui::{sanitize_display_text, style};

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

/// What the recording frame shows besides the meter.
#[derive(Debug, Clone, Copy)]
pub struct RecordingStatus<'a> {
    pub elapsed: Duration,
    pub paused: bool,
    /// The microphone stream reported a problem.
    pub stream_warning: Option<&'a str>,
    /// The first cancel key was pressed: the key hints ask whether to discard the recording.
    pub confirm_discard: bool,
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
    } = *status;
    let RenderEnv { width, color, .. } = env;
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

/// Transcription progress frame (`⠋ Transcribing · whisper-large-v3 · 0.4s`).
pub fn render_transcribing_frame(
    progress: Progress<'_>,
    repo_badge: Option<&str>,
    env: RenderEnv,
) -> Vec<String> {
    let RenderEnv {
        color, animations, ..
    } = env;
    let header = render_header(PipelineStage::Transcribing, repo_badge, color, false, true);
    let spin = style::cyan_bold(color, spinner_glyph(progress.tick, animations));
    let secs = format!("{:.1}s", progress.elapsed.as_secs_f64());
    let safe_model = sanitize_display_text(progress.model);
    let detail = style::muted(color, &format!("Transcribing · {safe_model} · {secs}"));
    vec![header, format!("  {spin} {detail}")]
}

/// Structuring progress frame: the transcript (first 120 characters, dimmed) above the spinner.
/// `audio_stages` shows the recording and transcription stages in the header.
pub fn render_structuring_frame(
    progress: Progress<'_>,
    transcript: &str,
    repo_badge: Option<&str>,
    audio_stages: bool,
    env: RenderEnv,
) -> Vec<String> {
    let RenderEnv {
        color, animations, ..
    } = env;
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

    let spin = style::cyan_bold(color, spinner_glyph(progress.tick, animations));
    let secs = format!("{:.1}s", progress.elapsed.as_secs_f64());
    let safe_model = sanitize_display_text(progress.model);
    let detail = style::muted(color, &format!("Structuring · {safe_model} · {secs}"));
    vec![header, transcript_line, format!("  {spin} {detail}")]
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
