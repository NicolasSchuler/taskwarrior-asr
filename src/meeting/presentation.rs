//! Terminal rendering of meeting mode: the live recording, chunk transcription and
//! summarizing frames, the summary card printed once a meeting is saved, and the
//! `meeting list` table. Like the other views these only build lines of text from their
//! arguments; every piece of text that came from speech, the LLM or a session file passes
//! through [`sanitize_display_text`] first.

use std::cmp::Ordering;
use std::path::Path;
use std::time::Duration;

use chrono::Local;

use super::store::{
    MeetingListEntry, MeetingRecord, MeetingStatus, format_human_duration, format_offset_ts,
};
use crate::ui::views::{
    CaptureInput, ESSENTIAL, KeyHint, MicrophoneStatus, Paint, Progress, RenderEnv, Run,
    SHORTEST_DISCARD_NOTICE, Step, StepState, display_width, fit_notice, fit_stepper, fit_width,
    flow, pause_hint, plain, render_key_hints, render_meter_row, render_recording_header,
    truncate_chars,
};
use crate::ui::waveform::WaveformMeter;
use crate::ui::{count_noun, sanitize_display_text, style};
use unicode_segmentation::UnicodeSegmentation;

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
    pub bookmark_count: usize,
    pub last_snippet: Option<&'a str>,
    pub last_error: Option<&'a str>,
    /// The name of the microphone in use.
    pub microphone: &'a str,
    pub stream_warning: Option<&'a str>,
    /// Writing audio chunks to disk fell behind at least once; the audio was held in memory.
    pub disk_writer_behind: bool,
    /// With `--system-audio`: where the computer's sound comes from (`the output \`Speakers\``).
    pub system_source: Option<&'a str>,
    /// With `--system-audio`: for how many seconds the computer has given no sound.
    pub system_silent_secs: Option<f64>,
    /// With `--system-audio`: the last error its stream reported.
    pub system_audio_error: Option<&'a str>,
    pub bookmark_input: Option<&'a str>,
    pub confirm_discard: bool,
    pub flash_message: Option<&'a str>,
}

/// The meeting stepper (`✓ Record ▸ ● Transcribe ▸ Summarize ▸ Review  [name]`) at stage
/// `active_step`, counted from 0, shrunk to fit `env.width`. As in the capture stepper, an audio
/// file starts with `File` and a transcript has neither of the first two stages.
fn render_meeting_header(
    active_step: usize,
    input: CaptureInput,
    repo_badge: Option<&str>,
    env: RenderEnv,
) -> String {
    let first = match input {
        CaptureInput::File => "File",
        _ => "Record",
    };
    let skipped = if input == CaptureInput::Text { 2 } else { 0 };
    let stages: [(&str, &str, Paint); 4] = [
        (first, first, style::muted),
        ("Transcribe", "● Transcribe", style::cyan),
        ("Summarize", "● Summarize", style::cyan),
        ("Review", "● Review", style::green),
    ];
    let steps: Vec<Step<'_>> = stages
        .iter()
        .enumerate()
        .skip(skipped)
        .map(|(at, &(label, active, paint))| match at.cmp(&active_step) {
            Ordering::Less => Step {
                label,
                state: StepState::Done,
            },
            Ordering::Equal => Step {
                label: active,
                state: StepState::Active(paint),
            },
            Ordering::Greater => Step {
                label,
                state: StepState::Upcoming,
            },
        })
        .collect();
    fit_stepper(&steps, repo_badge, env.width, env.color)
}

/// How `record`'s words were obtained, for the meeting stepper.
pub(super) fn meeting_input(record: &MeetingRecord) -> CaptureInput {
    match record.source.as_str() {
        "transcript" => CaptureInput::Text,
        "file" => CaptureInput::File,
        _ => CaptureInput::Microphone,
    }
}

/// Seconds without any sound from the computer after which a recording with `--system-audio`
/// says so: long enough for a pause in a call, short enough to notice a missing permission early.
pub(super) const SYSTEM_SILENCE_NOTICE_SECS: f64 = 10.0;

/// What a recording with `--system-audio` says once the computer has given no sound (exact
/// zeros, or nothing at all) for [`SYSTEM_SILENCE_NOTICE_SECS`]: what macOS gives a program that
/// may not record system audio, but also a call where nobody speaks.
pub(super) fn system_silence_notice(silent_secs: Option<f64>) -> Option<String> {
    let secs = silent_secs.filter(|&secs| secs >= SYSTEM_SILENCE_NOTICE_SECS)?;
    Some(format!(
        "No sound from the computer for {}: if the call is playing, taskvoice may not be allowed to record it",
        format_human_duration(secs)
    ))
}

/// The question that replaces the meeting recording's key hints after the first cancel key.
const MEETING_DISCARD_NOTICE: [&str; 5] = [
    "⚠ Discard this meeting recording? [y] yes · [Esc] keep recording · [Enter] save it",
    "⚠ Discard this meeting recording? [y] yes · [Esc] keep recording",
    "⚠ Discard recording? [y] yes · [Esc] no",
    "⚠ Discard? [y] yes · [Esc] no",
    SHORTEST_DISCARD_NOTICE,
];

/// Audio parts waiting for transcription from which the live screen says it is behind: one or two
/// are always on their way.
const CHUNKS_BEHIND: usize = 3;

/// Live inline recording frame for `taskvoice meeting`: header, meter and timer, what is behind
/// and the bookmarks, the latest words heard, and key hints fitting `env.width` columns (or,
/// after a first cancel key, the question whether to discard the recording).
pub fn render_meeting_recording_frame(
    meter: &WaveformMeter,
    st: &MeetingRecordingStatus<'_>,
    repo_badge: Option<&str>,
    env: RenderEnv,
) -> Vec<String> {
    let RenderEnv { width, color, .. } = env;
    let mut lines = Vec::new();
    lines.push(render_recording_header(
        "Recording meeting",
        repo_badge,
        st.paused,
        env,
    ));

    lines.extend(render_meter_row(
        meter,
        &format_hh_mm_ss(st.elapsed),
        st.paused,
        MicrophoneStatus {
            name: st.microphone,
            error: st.stream_warning,
        },
        env,
    ));

    // What differs from a recording where all goes well: nothing to say is no row.
    let mut stats = Vec::new();
    let behind = st.chunks_saved.saturating_sub(st.chunks_transcribed);
    if !st.live_transcribe {
        stats.push("transcribed after the meeting".to_string());
    } else if behind >= CHUNKS_BEHIND {
        stats.push(format!(
            "transcription is {behind} parts behind, it catches up later"
        ));
    }
    if st.disk_writer_behind {
        stats.push("⚠ saving fell behind (audio kept)".to_string());
    }
    if st.bookmark_count > 0 {
        stats.push(format!(
            "★ {}",
            count_noun(st.bookmark_count, "bookmark", "bookmarks")
        ));
    }
    // The live rows keep their height while recording, so long text is cut to the width.
    let room = width.saturating_sub(2);
    let row = |paint: Paint, text: &str| format!("  {}", paint(color, &fit_width(text, room)));
    if !stats.is_empty() {
        lines.push(row(style::muted, &stats.join(" · ")));
    }

    // The computer's side, one row: an error of its stream, else a long silence (not while
    // paused), else where it comes from.
    if let Some(source) = st.system_source {
        let warning = st
            .system_audio_error
            .map(|err| format!("Computer sound: {}", sanitize_display_text(err)))
            .or_else(|| {
                (!st.paused)
                    .then(|| system_silence_notice(st.system_silent_secs))
                    .flatten()
            });
        if let Some(warning) = warning {
            let text = fit_width(&warning, room.saturating_sub(2));
            lines.push(format!(
                "  {} {}",
                style::amber(color, "⚠"),
                style::muted(color, &text)
            ));
        } else {
            let source = sanitize_display_text(source);
            lines.push(row(
                style::muted,
                &format!("+ computer sound from {source}"),
            ));
        }
    }

    if let Some(err) = st.last_error {
        let safe = truncate_chars(&sanitize_display_text(err), 92);
        let text = format!("A part is not transcribed yet, it is tried again: {safe}");
        let text = fit_width(&text, room.saturating_sub(2));
        lines.push(format!(
            "  {} {}",
            style::amber(color, "⚠"),
            style::muted(color, &text)
        ));
    } else if let Some(snippet) = st.last_snippet {
        let safe = truncate_chars(&sanitize_display_text(snippet), 92);
        lines.push(row(style::muted, &format!("“{safe}”")));
    } else if !st.title.trim().is_empty() {
        let safe_title = truncate_chars(&sanitize_display_text(st.title), 80);
        lines.push(row(style::muted, &safe_title));
    }

    if let Some(flash) = st.flash_message {
        lines.push(row(style::cyan, &sanitize_display_text(flash)));
    }

    if let Some(draft) = st.bookmark_input {
        lines.push(render_bookmark_input(
            &sanitize_display_text(draft),
            width,
            color,
        ));
    } else if st.confirm_discard {
        lines.push(fit_notice(&MEETING_DISCARD_NOTICE, width, color));
    } else {
        let hints = [
            KeyHint::new("[Enter] save", ESSENTIAL),
            pause_hint(st.paused),
            KeyHint::new("[m] bookmark", 2),
            KeyHint::new("[b] bookmark with a note", 3).or_short("[b] with note"),
            KeyHint::new("[Esc] discard", ESSENTIAL),
        ];
        lines.push(render_key_hints(&hints, width, color));
    }

    lines
}

/// The bookmark note being typed: the label, the end of the draft that fits with the cursor,
/// and the keys while there is room for them.
fn render_bookmark_input(draft: &str, width: usize, color: bool) -> String {
    const KEYS: &str = "([Enter] save · [Esc] leave)";
    // The indent, the space after the label and the cursor.
    let room_after = |label: &str| width.saturating_sub(display_width(label) + 4);
    let label = if room_after("★ Bookmark note:") >= 12 {
        "★ Bookmark note:"
    } else {
        "★ Note:"
    };
    let room = room_after(label);
    let keys_fit = display_width(draft) + 2 + display_width(KEYS) <= room;
    let shown = if display_width(draft) <= room {
        draft.to_string()
    } else if room == 0 {
        String::new()
    } else {
        // Keep the end the user is typing at, after a `…`.
        let mut tail: Vec<&str> = Vec::new();
        let mut used = 1;
        for cluster in draft.graphemes(true).rev() {
            let w = display_width(cluster);
            if used + w > room {
                break;
            }
            used += w;
            tail.push(cluster);
        }
        tail.reverse();
        format!("…{}", tail.concat())
    };
    let mut row = format!(
        "  {} {}█",
        style::cyan(color, label),
        style::white_bold(color, &shown)
    );
    if keys_fit {
        row.push_str(&format!("  {}", style::muted(color, KEYS)));
    }
    row
}

/// Chunked transcription progress frame for `taskvoice meeting`.
pub fn render_meeting_transcribing_frame(
    progress: Progress<'_>,
    completed_chunks: usize,
    total_chunks: usize,
    input: CaptureInput,
    repo_badge: Option<&str>,
    env: RenderEnv,
) -> Vec<String> {
    let header = render_meeting_header(1, input, repo_badge, env);
    let mut label = "Transcribing the recording".to_string();
    // One short recording is sent whole, so it has no steps to count.
    if total_chunks > 1 {
        let done = completed_chunks.min(total_chunks);
        label.push_str(&format!(" ({done} of {total_chunks} parts done)"));
    }
    let keys = stop_key("the recording is kept", env);
    vec![header, progress.row(&label, env), keys]
}

/// The key row while a meeting is worked on: Esc stops, and what is `kept` then.
fn stop_key(kept: &str, env: RenderEnv) -> String {
    let hint = KeyHint::new(format!("[Esc] stop, {kept}"), ESSENTIAL).or_short("[Esc] stop");
    render_key_hints(&[hint], env.width, env.color)
}

/// The meeting stepper at its Review step, the header a meeting's Review keeps.
pub(crate) fn render_meeting_review_header(
    input: CaptureInput,
    repo_badge: Option<&str>,
    env: RenderEnv,
) -> String {
    render_meeting_header(3, input, repo_badge, env)
}

/// Meeting LLM summarization spinner frame.
pub fn render_meeting_summarizing_frame(
    progress: Progress<'_>,
    word_count: usize,
    input: CaptureInput,
    repo_badge: Option<&str>,
    env: RenderEnv,
) -> Vec<String> {
    let header = render_meeting_header(2, input, repo_badge, env);
    let label = format!(
        "Summarizing meeting ({})",
        count_noun(word_count, "word", "words")
    );
    let keys = stop_key("the transcript is kept", env);
    vec![header, progress.row(&label, env), keys]
}

/// Summary printed to scrollback once a meeting is summarized and saved. Long rows wrap under
/// their own text at `env.width` (see [`RenderEnv::stdout`]); the saved path stays whole.
pub fn render_meeting_summary_card(
    record: &MeetingRecord,
    markdown_path: &Path,
    env: RenderEnv,
) -> String {
    let RenderEnv { width, color, .. } = env;
    let mut lines = Vec::new();
    let title = sanitize_display_text(&record.title);
    let mut meta = Vec::new();
    if let Some(dur) = record.duration_secs {
        meta.push(format_human_duration(dur));
    }
    if let Some(ref proj) = record.project {
        meta.push(format!("proj:{}", sanitize_display_text(proj)));
    }
    meta.push(format!("id:{}", record.id));
    let mut runs = vec![Run::words(&title, style::white_bold).gap(0)];
    runs.extend(meta.iter().map(|m| Run::pill(m, style::muted)));
    let icon = format!("{} ", style::cyan(color, "◆"));
    lines.extend(flow(&icon, &runs, 2, width, color));

    // A row of text after `mark`, wrapping beneath its own start.
    let marked = |lead: String, indent: usize, text: &str, paint: Paint| {
        flow(
            &lead,
            &[Run::words(text, paint).gap(0)],
            indent,
            width,
            color,
        )
    };
    if let Some(ref warn) = record.warning {
        let lead = format!("  {} ", style::amber(color, "⚠"));
        lines.extend(marked(lead, 4, &sanitize_display_text(warn), style::muted));
    }

    if let Some(ref analysis) = record.analysis {
        lines.push(String::new());
        lines.extend(marked(
            "  ".to_string(),
            2,
            &sanitize_display_text(&analysis.summary),
            plain,
        ));

        if !analysis.key_decisions.is_empty() {
            lines.push(String::new());
            lines.push(format!("  {}", style::white_bold(color, "Key Decisions")));
            for (i, d) in analysis.key_decisions.iter().enumerate() {
                let lead = format!("    {} ", style::muted(color, "•"));
                let text = match analysis.decision_time(i) {
                    Some(secs) => format!(
                        "[{}] {}",
                        format_offset_ts(f64::from(secs)),
                        sanitize_display_text(d)
                    ),
                    None => sanitize_display_text(d),
                };
                lines.extend(marked(lead, 6, &text, plain));
            }
        }

        if !analysis.open_questions.is_empty() {
            lines.push(String::new());
            lines.push(format!("  {}", style::white_bold(color, "Open Questions")));
            for q in &analysis.open_questions {
                let lead = format!("    {} ", style::muted(color, "•"));
                lines.extend(marked(lead, 6, &sanitize_display_text(q), plain));
            }
        }
    }

    lines.push(String::new());
    // The path stays whole to be copied, on a row of its own when it does not fit beside its
    // label.
    let label = format!("  {}", style::muted(color, "saved:"));
    let path = sanitize_display_text(&crate::config::display_path(markdown_path));
    let gap = if display_width(&label) + 1 + display_width(&path) > width {
        "\n  "
    } else {
        " "
    };
    lines.push(format!("{label}{gap}{}", style::muted(color, &path)));
    lines.join("\n")
}

/// Table view for `taskvoice meeting list`. A row that is longer than `env.width` continues under
/// an indent (see [`RenderEnv::stdout`]).
pub fn render_meetings_table(
    entries: &[MeetingListEntry],
    scope: &str,
    show_project: bool,
    env: RenderEnv,
) -> String {
    let color = env.color;
    let safe_scope = sanitize_display_text(scope);
    if entries.is_empty() {
        return env.hanging(
            "",
            &format!("No meetings recorded in {safe_scope}. Start one with `taskvoice meeting`."),
        );
    }

    let mut lines = Vec::new();
    lines.push(format!(
        "{} {} {}",
        style::cyan(color, "◆ Meetings"),
        style::purple(color, &format!("[{safe_scope}]")),
        style::muted(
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
        let project = sanitize_display_text(entry.project.as_deref().unwrap_or("-"));
        let project = if show_project {
            format!("{project:<14}")
        } else {
            String::new()
        };
        let status_paint: Paint = match entry.status {
            MeetingStatus::Summarized => style::green,
            MeetingStatus::PartialAsrError | MeetingStatus::LlmFallback => style::amber,
            _ => style::muted,
        };
        // Findings and changes to tasks are among the items, so they are not all tasks.
        let saved = match (entry.extracted_item_count, entry.committed_task_count) {
            (0, 0) => String::new(),
            (_, 0) => ", none saved".to_owned(),
            (_, n) => format!(", {n} saved"),
        };
        let item_info = format!(
            "{}{saved} · {}",
            count_noun(entry.extracted_item_count, "item", "items"),
            count_noun(entry.word_count, "word", "words")
        );
        let id = sanitize_display_text(&entry.id);
        let duration = format!("{dur:>7}");
        let title = truncate_chars(&sanitize_display_text(&entry.title), 46);
        let runs = [
            Run::pill(&id, style::muted),
            Run::pill(&date, style::muted),
            Run::pill(&duration, style::muted),
            Run::pill(&project, style::purple),
            Run::words(&title, style::white_bold).gap(2),
            Run::pill(entry.status.label(), status_paint),
            Run::pill(&item_info, style::muted),
        ];
        lines.extend(flow("  ", &runs, 6, env.width, color));
    }

    lines.push(String::new());
    let hints = [
        Run::words(
            "inspect: taskvoice meeting show <id|latest> [--transcript] ·",
            style::muted,
        ),
        Run::words("reprocess: taskvoice meeting reprocess <id>", style::muted),
    ];
    lines.extend(flow("  ", &hints, 2, env.width, color));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::strip_ansi;
    use crate::ui::views::{display_width, responsive_waveform_width};

    fn recording(confirm_discard: bool, paused: bool) -> MeetingRecordingStatus<'static> {
        MeetingRecordingStatus {
            title: "Weekly paper sync",
            elapsed: Duration::from_secs(1182),
            paused,
            live_transcribe: true,
            chunks_saved: 4,
            chunks_transcribed: 3,
            bookmark_count: 2,
            last_snippet: None,
            last_error: None,
            microphone: "MacBook Pro Microphone",
            stream_warning: None,
            disk_writer_behind: false,
            system_source: None,
            system_silent_secs: None,
            system_audio_error: None,
            bookmark_input: None,
            confirm_discard,
            flash_message: None,
        }
    }

    /// The recording's key hints and its discard question fit one row at any width, keeping
    /// how to finish and how to cancel.
    #[test]
    fn meeting_recording_hints_fit_the_width() {
        let meter = WaveformMeter::new(12);
        for width in [30, 40, 60, 80, 120] {
            for paused in [false, true] {
                let frame = render_meeting_recording_frame(
                    &meter,
                    &recording(false, paused),
                    None,
                    RenderEnv::plain(width),
                );
                let hints = frame.last().unwrap();
                assert!(display_width(hints) <= width, "{width}: {hints:?}");
                assert!(
                    hints.contains("[Enter] save") && hints.contains("[Esc] discard"),
                    "{width}: {hints:?}"
                );
                let pause = if paused {
                    "[Space] resume"
                } else {
                    "[Space] pause"
                };
                assert_eq!(hints.contains(pause), width >= 50, "{width}: {hints:?}");
            }
            let frame = render_meeting_recording_frame(
                &meter,
                &recording(true, false),
                None,
                RenderEnv::plain(width),
            );
            let notice = frame.last().unwrap();
            assert!(display_width(notice) <= width, "{width}: {notice:?}");
            assert!(
                notice.contains("Discard") && notice.contains("yes") && notice.contains("Esc"),
                "{width}: {notice:?}"
            );
        }
        let wide = render_meeting_recording_frame(
            &meter,
            &recording(false, false),
            None,
            RenderEnv::plain(120),
        );
        assert_eq!(
            wide.last().unwrap(),
            "  [Enter] save · [Space] pause · [m] bookmark · [b] bookmark with a note · [Esc] discard"
        );
        let narrow = render_meeting_recording_frame(
            &meter,
            &recording(false, false),
            None,
            RenderEnv::plain(30),
        );
        assert_eq!(narrow.last().unwrap(), "  [Enter] save · [Esc] discard");
    }

    /// With `--system-audio` the recording says the computer is recorded too, and says so when
    /// no sound has come from it for a while or its stream failed, at any width.
    #[test]
    fn a_recording_with_the_computers_sound_says_when_none_comes() {
        let meter = WaveformMeter::new(12);
        let text = |status: &MeetingRecordingStatus<'_>, width| {
            render_meeting_recording_frame(&meter, status, None, RenderEnv::plain(width)).join("\n")
        };
        let mut status = recording(false, false);
        let without = render_meeting_recording_frame(&meter, &status, None, RenderEnv::plain(120));
        assert!(!without.join("\n").contains("computer"));

        status.system_source = Some("the output `MacBook Speakers`");
        status.system_silent_secs = Some(9.5);
        let with = render_meeting_recording_frame(&meter, &status, None, RenderEnv::plain(120));
        assert_eq!(with.len(), without.len() + 1);
        let frame = with.join("\n");
        assert!(
            frame.contains("+ computer sound from the output `MacBook Speakers`"),
            "{frame}"
        );
        assert!(!frame.contains("No sound"), "{frame}");

        // A long silence takes the same row.
        status.system_silent_secs = Some(12.0);
        let silent = render_meeting_recording_frame(&meter, &status, None, RenderEnv::plain(120));
        assert_eq!(silent.len(), with.len());
        let frame = silent.join("\n");
        assert!(
            frame.contains(
                "⚠ No sound from the computer for 12s: if the call is playing, taskvoice may not be allowed to record it"
            ),
            "{frame}"
        );
        assert!(!frame.contains("computer sound from"), "{frame}");
        // Paused, nothing is recorded, so nothing is missing.
        let paused = MeetingRecordingStatus {
            system_source: status.system_source,
            system_silent_secs: Some(60.0),
            ..recording(false, true)
        };
        assert!(!text(&paused, 120).contains("No sound"));

        // An error of the computer's stream is shown instead, cleaned of control characters.
        status.system_audio_error = Some("device \x1b[31mgone");
        status.system_source = Some("the output `\x1b[2JSpeakers`");
        let frame = text(&status, 120);
        assert!(frame.contains("⚠ Computer sound: device"), "{frame}");
        assert!(
            !frame.contains('\x1b') && !frame.contains("No sound"),
            "{frame}"
        );
        status.system_audio_error = None;
        status.system_silent_secs = Some(0.0);
        let frame = text(&status, 120);
        assert!(frame.contains("from the output `Speakers`"), "{frame}");
        assert!(!frame.contains('\x1b'), "{frame}");

        // Every row but the key hints, which fit from 30 columns.
        for width in [20, 30, 50, 80] {
            status.system_silent_secs = Some(3_600.0);
            let meter = WaveformMeter::new(responsive_waveform_width(width));
            let frame =
                render_meeting_recording_frame(&meter, &status, None, RenderEnv::plain(width));
            for row in &frame[..frame.len() - 1] {
                assert!(display_width(row) <= width, "{width}: {row:?}");
            }
        }
    }

    /// The meeting stepper shrinks like the capture one, and the meter and progress
    /// rows fit from 20 columns, with or without colour.
    #[test]
    fn meeting_headers_and_progress_rows_fit_narrow_terminals() {
        let progress = Progress {
            tick: 1,
            model: "whisper-large-v3-turbo-with-a-long-name",
            elapsed: Duration::from_millis(2500),
        };
        assert_eq!(
            render_meeting_transcribing_frame(
                progress,
                1,
                4,
                CaptureInput::Microphone,
                Some("paper"),
                RenderEnv::plain(120)
            )[0],
            "✓ Record ▸ ● Transcribe ▸ Summarize ▸ Review  [paper]"
        );
        // As for a capture: a file is not recorded, and a transcript not transcribed either.
        assert_eq!(
            render_meeting_transcribing_frame(
                progress,
                1,
                4,
                CaptureInput::File,
                Some("paper"),
                RenderEnv::plain(120)
            )[0],
            "✓ File ▸ ● Transcribe ▸ Summarize ▸ Review  [paper]"
        );
        assert_eq!(
            render_meeting_review_header(CaptureInput::Text, None, RenderEnv::plain(120)),
            "✓ Summarize ▸ ● Review"
        );
        assert_eq!(
            render_meeting_transcribing_frame(
                progress,
                1,
                4,
                CaptureInput::Microphone,
                Some("paper"),
                RenderEnv::plain(30)
            )[0],
            "✓ ▸ ● Transcribe  [paper]"
        );
        assert_eq!(
            render_meeting_summarizing_frame(
                progress,
                1,
                CaptureInput::Microphone,
                Some("paper"),
                RenderEnv::plain(120)
            )[1],
            "  · Summarizing meeting (1 word) · whisper-large-v3-turbo-with-a-long-name · 2.5s"
        );
        // Narrow: the model goes first, then the label is shortened; the time stays.
        assert_eq!(
            render_meeting_summarizing_frame(
                progress,
                1,
                CaptureInput::Microphone,
                Some("paper"),
                RenderEnv::plain(30)
            )[1],
            "  · Summarizing meetin… · 2.5s"
        );
        for width in [20, 30, 40, 50, 80, 120] {
            for color in [false, true] {
                let env = RenderEnv {
                    color,
                    ..RenderEnv::plain(width)
                };
                let meter = WaveformMeter::new(responsive_waveform_width(width));
                let mut status = recording(false, false);
                status.stream_warning = Some("the input device went away");
                status.last_snippet = Some("so the plan is to freeze the baselines on Wednesday");
                status.flash_message = Some("★ bookmarked at 00:19:42 with a note");
                let frame = render_meeting_recording_frame(&meter, &status, Some("paper"), env);
                // Every row but the key hints, which fit from 30 columns.
                let mut rows = frame[..frame.len() - 1].to_vec();
                if width >= 30 {
                    rows.push(frame[frame.len() - 1].clone());
                }
                status.bookmark_input = Some("freeze baselines before the rerun of everything");
                let typing = render_meeting_recording_frame(&meter, &status, Some("paper"), env);
                let input = strip_ansi(typing.last().unwrap());
                // The end being typed stays in view, next to the cursor.
                assert!(input.contains("thing█") && input.contains("★"), "{input}");
                rows.push(typing.last().unwrap().clone());
                rows.extend(render_meeting_transcribing_frame(
                    progress,
                    1,
                    4,
                    CaptureInput::File,
                    Some("paper"),
                    env,
                ));
                rows.extend(render_meeting_summarizing_frame(
                    progress,
                    2412,
                    CaptureInput::Text,
                    Some("paper"),
                    env,
                ));
                for row in &rows {
                    assert!(display_width(row) <= width, "{width}: {row:?}");
                }
            }
        }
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
            bookmark_count: 1,
            last_snippet: Some("…run the RoPE ablation by Friday"),
            last_error: None,
            microphone: "MacBook Pro Microphone",
            stream_warning: None,
            disk_writer_behind: false,
            system_source: None,
            system_silent_secs: None,
            system_audio_error: None,
            bookmark_input: None,
            confirm_discard: false,
            flash_message: Some("★ Bookmarked 01:01:05"),
        };
        let frame =
            render_meeting_recording_frame(&meter, &status, Some("paper"), RenderEnv::plain(120))
                .join("\n");
        assert!(frame.contains("● Recording meeting"));
        assert!(frame.contains("01:01:05"));
        // One part on its way to the server is how it always is: nothing to report.
        assert!(
            !frame.contains("behind") && !frame.contains("chunk"),
            "{frame}"
        );
        let slow = MeetingRecordingStatus {
            chunks_saved: 9,
            ..status
        };
        let frame_behind =
            render_meeting_recording_frame(&meter, &slow, Some("paper"), RenderEnv::plain(120))
                .join("\n");
        assert!(
            frame_behind.contains("transcription is 7 parts behind, it catches up later"),
            "{frame_behind}"
        );
        assert!(frame.contains("★ 1 bookmark"));
        assert!(!frame.contains("bookmark(s)"), "{frame}");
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
            status: MeetingStatus::Summarized,
            bookmarks: vec![],
            chunks: vec![],
            transcript: "hello world".into(),
            analysis: Some(crate::llm::MeetingAnalysis {
                left_out: Vec::new(),
                title: "Weekly Research Sync".into(),
                summary: "Aligned on paper deadline.".into(),
                key_decisions: vec!["Freeze baselines Wednesday".into()],
                discussion_topics: vec![],
                open_questions: vec!["Who owns appendix tables?".into()],
                items: vec![],
                decision_times: Vec::new(),
                speakers: Vec::new(),
            }),
            markdown_path: Some(std::path::PathBuf::from("/tmp/meeting.md")),
            keep_audio: None,
            speakers: None,
            source_cwd: None,
            source_meetings_dir: None,
            instructions: None,
            saved_tasks: Vec::new(),
            committed_task_count: 2,
            committed_uuids: vec![],
            progress: Default::default(),
            warning: None,
        };
        let card =
            render_meeting_summary_card(&rec, Path::new("/tmp/meeting.md"), RenderEnv::plain(80));
        assert!(card.contains("◆ Weekly Research Sync"));
        assert!(
            card.contains("15m 00s  proj:paper  id:20261206-120000-abc123"),
            "{card}"
        );
        assert!(card.contains("Freeze baselines Wednesday"));
        assert!(card.contains("Who owns appendix tables?"));
        assert!(card.contains("/tmp/meeting.md"));

        // In a narrow terminal the card wraps beneath each row's own text.
        let mut long = rec.clone();
        if let Some(analysis) = long.analysis.as_mut() {
            analysis.key_decisions =
                vec!["Freeze the baselines on Wednesday and rerun the ablations".into()];
        }
        let card =
            render_meeting_summary_card(&long, Path::new("/tmp/meeting.md"), RenderEnv::plain(40));
        let rows: Vec<&str> = card.lines().collect();
        assert_eq!(
            rows[..2],
            [
                "◆ Weekly Research Sync  15m 00s",
                "  proj:paper  id:20261206-120000-abc123"
            ]
        );
        let decision = rows.iter().position(|r| r.starts_with("    • ")).unwrap();
        assert_eq!(
            rows[decision..decision + 2],
            [
                "    • Freeze the baselines on Wednesday",
                "      and rerun the ablations",
            ]
        );
        for row in &rows {
            assert!(display_width(row) <= 40, "{row:?}");
        }

        let entries = vec![MeetingListEntry::from(&rec)];
        let table = render_meetings_table(&entries, "paper", false, RenderEnv::plain(80));
        assert!(table.contains("◆ Meetings [paper] · 1 session"));
        assert!(!table.contains("1 sessions"), "{table}");
        assert!(table.contains("20261206-120000-abc123"));
        assert!(table.contains("Weekly Research Sync"));
        // A finding is no task, and a proposed item is not a saved one.
        for (proposed, saved, shown) in [
            (0, 0, "0 items · 2 words"),
            (3, 0, "3 items, none saved · 2 words"),
            (3, 2, "3 items, 2 saved · 2 words"),
        ] {
            let mut entry = entries[0].clone();
            entry.extracted_item_count = proposed;
            entry.committed_task_count = saved;
            let table = render_meetings_table(&[entry], "paper", false, RenderEnv::plain(80));
            assert!(table.contains(shown), "{table}");
        }
        // Beside the terminal's edge a row continues under an indent; a script gets one line.
        let mut long = entries[0].clone();
        long.title = "Weekly sync about the new data split and figures".into();
        (long.extracted_item_count, long.committed_task_count) = (12, 11);
        for width in [40, 80] {
            let env = RenderEnv::plain(width);
            let table = render_meetings_table(&[long.clone()], "paper", true, env);
            for row in table.lines() {
                assert!(display_width(row) <= width, "{row:?} at {width}\n{table}");
            }
            assert!(table.contains("12 items, 11 saved · 2 words"), "{table}");
        }
        let table = render_meetings_table(&[long], "paper", true, RenderEnv::plain(usize::MAX));
        assert_eq!(table.lines().count(), 5, "{table}");
    }
}
