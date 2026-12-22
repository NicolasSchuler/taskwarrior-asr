//! The simulated meeting picture for the documentation (`demo/record-docs.sh`): the live
//! recording screen, chunk transcription, summarizing and the summary card, drawn by meeting
//! mode's own view functions with synthetic levels, words and summary. Nothing here opens a
//! microphone, reads keys or talks to a server. The helpers are shared with the capture
//! recording in `ui::views::doc_frames`.

use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{TimeZone, Utc};

use super::presentation::{
    MeetingRecordingStatus, render_meeting_recording_frame, render_meeting_summarizing_frame,
    render_meeting_summary_card, render_meeting_transcribing_frame,
};
use super::store::{MeetingRecord, MeetingStatus, format_offset_ts};
use crate::llm::MeetingAnalysis;
use crate::ui::views::doc_frames::{COLS, Cast, FRAME_SECS, env, push_speech};
use crate::ui::views::{CaptureInput, Progress, RenderEnv, responsive_waveform_width};
use crate::ui::waveform::WaveformMeter;

/// The picture's height: the command, the summary card and the room it needs.
const ROWS: usize = 16;
const REPO: &str = "paper";
const COMMAND: &str = r#"$ taskvoice meeting --title "Weekly paper sync" -a "Ana,Ben""#;
/// Where the simulated recording starts: three seconds before the twelfth two-minute chunk.
const START_SECS: f64 = 23.0 * 60.0 + 57.0;
const WORDS_BEFORE: usize = 3_412;
const SNIPPETS: [&str; 2] = [
    "Ana: so the old split leaks test sentences into the training data",
    "Ben: then we rerun the baseline first and submit on Friday",
];

/// One frame of the recording screen.
struct Moment {
    secs: f64,
    chunks_saved: usize,
    chunks_transcribed: usize,
    words: usize,
    bookmarks: usize,
    snippet: &'static str,
    flash: Option<String>,
}

fn recording_frame(meter: &WaveformMeter, at: &Moment) -> Vec<String> {
    let status = MeetingRecordingStatus {
        title: "Weekly paper sync",
        elapsed: Duration::from_secs_f64(at.secs),
        paused: false,
        live_transcribe: true,
        chunks_saved: at.chunks_saved,
        chunks_transcribed: at.chunks_transcribed,
        chunks_failed: 0,
        in_flight: at.chunks_transcribed < at.chunks_saved,
        word_count: at.words,
        bookmark_count: at.bookmarks,
        last_snippet: Some(at.snippet),
        last_error: None,
        stream_warning: None,
        disk_writer_behind: false,
        system_source: None,
        system_silent_secs: None,
        system_audio_error: None,
        bookmark_input: None,
        confirm_discard: false,
        flash_message: at.flash.as_deref(),
    };
    render_meeting_recording_frame(meter, &status, Some(REPO), env())
}

fn summary_record(duration_secs: f64) -> MeetingRecord {
    let created = Utc
        .with_ymd_and_hms(2026, 12, 22, 9, 0, 0)
        .single()
        .expect("a valid date");
    let analysis = MeetingAnalysis {
        title: "Weekly paper sync".into(),
        summary: "The team submits the draft on Friday and reruns the baseline on the new data \
                  split first."
            .into(),
        key_decisions: vec![
            "Submit the draft on Friday".into(),
            "Report every number on the new data split".into(),
        ],
        discussion_topics: Vec::new(),
        open_questions: vec!["Does the venue accept supplementary video?".into()],
        items: Vec::new(),
        decision_times: vec![Some(5 * 60 + 12), Some(21 * 60 + 5)],
        speakers: Vec::new(),
    };
    let record = serde_json::json!({
        "id": "20261222-090000-3f9a1c",
        "created_at": created,
        "updated_at": created,
        "title": "Weekly paper sync",
        "project": REPO,
        "attendees": ["Ana", "Ben"],
        "duration_secs": duration_secs,
        "source": "mic",
        "status": "summarized",
        "transcript": SNIPPETS.join("\n"),
    });
    let mut record: MeetingRecord = serde_json::from_value(record).expect("a meeting record");
    record.status = MeetingStatus::Summarized;
    record.analysis = Some(analysis);
    record
}

fn meeting_cast() -> Cast {
    let mut cast = Cast::new(ROWS);
    cast.out(0.0, &format!("{COMMAND}\r\n\x1b[?25l"));

    let mut meter = WaveformMeter::new(responsive_waveform_width(COLS));
    let start = Instant::now();
    // The meeting has been running for a while: fill the waveform before the first frame.
    let warm_up = 20;
    for frame in 0..warm_up {
        push_speech(&mut meter, start, frame);
    }
    let frames = 70;
    let chunk_at = 30; // 24:00, when the twelfth chunk is saved
    let transcribed_at = 45;
    let bookmark_at = 52;
    let mut words = WORDS_BEFORE;
    for frame in 0..=frames {
        push_speech(&mut meter, start, warm_up + frame);
        let secs = START_SECS + frame as f64 * FRAME_SECS;
        if frame >= transcribed_at && frame % 4 == 0 {
            words += 3;
        }
        let moment = Moment {
            secs,
            chunks_saved: if frame >= chunk_at { 12 } else { 11 },
            chunks_transcribed: if frame >= transcribed_at { 12 } else { 11 },
            words: if frame >= transcribed_at {
                words + 196
            } else {
                words
            },
            bookmarks: if frame >= bookmark_at { 2 } else { 1 },
            snippet: SNIPPETS[usize::from(frame >= transcribed_at)],
            flash: (frame >= bookmark_at)
                .then(|| format!("★ Bookmarked {}", format_offset_ts(START_SECS + 5.2))),
        };
        let rows = recording_frame(&meter, &moment);
        cast.frame(if frame == 0 { 0.3 } else { FRAME_SECS }, &rows);
    }
    let duration = START_SECS + frames as f64 * FRAME_SECS;

    for tick in 0..12 {
        let progress = Progress {
            tick,
            model: "whisper-large-v3",
            elapsed: Duration::from_secs_f64(tick as f64 * FRAME_SECS),
        };
        let done = if tick < 8 { 12 } else { 13 };
        let rows = render_meeting_transcribing_frame(
            progress,
            done,
            13,
            CaptureInput::Microphone,
            Some(REPO),
            env(),
        );
        cast.frame(FRAME_SECS, &rows);
    }
    for tick in 0..20 {
        let progress = Progress {
            tick,
            model: "qwen3-8b",
            elapsed: Duration::from_secs_f64(tick as f64 * FRAME_SECS),
        };
        let rows = render_meeting_summarizing_frame(
            progress,
            words + 230,
            CaptureInput::Microphone,
            Some(REPO),
            env(),
        );
        cast.frame(FRAME_SECS, &rows);
    }
    cast.clear(FRAME_SECS);
    let path = Path::new("~/.local/state/taskvoice/meetings/2026-12-22_weekly-paper-sync.md");
    let card = render_meeting_summary_card(
        &summary_record(duration),
        path,
        RenderEnv {
            width: COLS,
            ..env()
        },
    );
    cast.print(0.0, &card);
    cast
}

#[test]
#[ignore = "writes the simulated documentation recording; run by demo/record-docs.sh"]
fn write_simulated_meeting_cast() {
    meeting_cast()
        .write_to_doc_frames_dir("meeting.cast")
        .expect("write the meeting cast");
}

#[test]
fn the_simulated_meeting_ends_on_its_summary_card() {
    let text = meeting_cast().text();
    for part in [
        "MEETING",
        "chunks: 11/12 (transcribing…)",
        "★ Bookmarked 24:02",
        "Transcribing chunks (13/13)",
        "Summarizing meeting",
        "Key Decisions",
        "[05:12]",
        "Open Questions",
        "saved:",
    ] {
        assert!(text.contains(part), "missing {part}");
    }
}
