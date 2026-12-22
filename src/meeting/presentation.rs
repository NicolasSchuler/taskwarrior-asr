//! Terminal rendering of meeting mode: the live recording, chunk transcription and
//! summarizing frames, the summary card printed once a meeting is saved, and the
//! `meeting list` table. Like the other views these only build lines of text from their
//! arguments; every piece of text that came from speech, the LLM or a session file passes
//! through [`sanitize_display_text`] first.

use std::path::Path;
use std::time::Duration;

use chrono::Local;

use super::model::{MeetingListEntry, MeetingRecord, MeetingStatus, format_human_duration};
use crate::ui::views::{
    ESSENTIAL, KeyHint, Progress, RenderEnv, fit_key_hints, fit_notice, spinner_glyph,
    truncate_chars,
};
use crate::ui::waveform::WaveformMeter;
use crate::ui::{count_noun, sanitize_display_text, style};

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

/// The question that replaces the meeting recording's key hints after the first cancel key.
const MEETING_DISCARD_NOTICE: [&str; 4] = [
    "⚠ Discard this meeting recording? [y] yes · [Esc] keep recording · [Enter] finish & save",
    "⚠ Discard this meeting recording? [y] yes · [Esc] keep recording",
    "⚠ Discard recording? [y] yes · [Esc] no",
    "⚠ Discard? [y] yes · [Esc] no",
];

/// Live inline recording frame for `taskvoice meeting`: header, meter and timer, chunk and
/// bookmark counts, the latest words heard, and key hints fitting `env.width` columns (or,
/// after a first cancel key, the question whether to discard the recording).
pub fn render_meeting_recording_frame(
    meter: &WaveformMeter,
    st: &MeetingRecordingStatus<'_>,
    repo_badge: Option<&str>,
    env: RenderEnv,
) -> Vec<String> {
    let RenderEnv { width, color, .. } = env;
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
        stats.push(format!(
            "★ {}",
            count_noun(st.bookmark_count, "bookmark", "bookmarks")
        ));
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
        lines.push(fit_notice(&MEETING_DISCARD_NOTICE, width, color));
    } else {
        let pause = if st.paused {
            "Space resume"
        } else {
            "Space pause"
        };
        let hints = [
            KeyHint::new("Enter finish", ESSENTIAL),
            KeyHint::new(pause, 1),
            KeyHint::new("m bookmark", 2),
            KeyHint::new("b note bookmark", 3).or_short("b note"),
            KeyHint::new("Esc cancel", ESSENTIAL),
        ];
        lines.push(style::dim(color, &fit_key_hints(&hints, width)));
    }

    lines
}

/// Chunked transcription progress frame for `taskvoice meeting`.
pub fn render_meeting_transcribing_frame(
    progress: Progress<'_>,
    completed_chunks: usize,
    total_chunks: usize,
    repo_badge: Option<&str>,
    env: RenderEnv,
) -> Vec<String> {
    let RenderEnv {
        color, animations, ..
    } = env;
    let header = render_meeting_header(1, repo_badge, color, false);
    let spin = style::cyan_bold(color, spinner_glyph(progress.tick, animations));
    let secs = format!("{:.1}s", progress.elapsed.as_secs_f64());
    let safe_model = sanitize_display_text(progress.model);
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
    progress: Progress<'_>,
    word_count: usize,
    repo_badge: Option<&str>,
    env: RenderEnv,
) -> Vec<String> {
    let RenderEnv {
        color, animations, ..
    } = env;
    let header = render_meeting_header(2, repo_badge, color, false);
    let spin = style::cyan_bold(color, spinner_glyph(progress.tick, animations));
    let secs = format!("{:.1}s", progress.elapsed.as_secs_f64());
    let safe_model = sanitize_display_text(progress.model);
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
        style::dim(color, &meta.join("  "))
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
            MeetingStatus::Summarized => style::green(color, entry.status.label()),
            MeetingStatus::PartialAsrError | MeetingStatus::LlmFallback => {
                style::amber(color, entry.status.label())
            }
            _ => style::dim(color, entry.status.label()),
        };
        let task_info = format!(
            "{} · {}",
            count_noun(entry.extracted_item_count, "task", "tasks"),
            count_noun(entry.word_count, "word", "words")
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::views::display_width;

    fn recording(confirm_discard: bool, paused: bool) -> MeetingRecordingStatus<'static> {
        MeetingRecordingStatus {
            title: "Weekly paper sync",
            elapsed: Duration::from_secs(1182),
            paused,
            live_transcribe: true,
            chunks_saved: 4,
            chunks_transcribed: 3,
            chunks_failed: 0,
            in_flight: true,
            word_count: 2412,
            bookmark_count: 2,
            last_snippet: None,
            last_error: None,
            stream_warning: None,
            disk_writer_behind: false,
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
        for width in [40, 50, 80, 120] {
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
                    hints.contains("Enter finish") && hints.contains("Esc cancel"),
                    "{width}: {hints:?}"
                );
                let pause = if paused {
                    "Space resume"
                } else {
                    "Space pause"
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
                notice.contains("Discard") && notice.contains("[y] yes"),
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
            "  Enter finish · Space pause · m bookmark · b note bookmark · Esc cancel"
        );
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
            render_meeting_recording_frame(&meter, &status, Some("paper"), RenderEnv::plain(120))
                .join("\n");
        assert!(frame.contains("MEETING"));
        assert!(frame.contains("01:01:05"));
        assert!(frame.contains("chunks: 2/3 (transcribing…)"));
        assert!(frame.contains("412 words"));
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
        assert!(
            card.contains("15m 00s  proj:paper  id:20261206-120000-abc123"),
            "{card}"
        );
        assert!(card.contains("Freeze baselines Wednesday"));
        assert!(card.contains("Who owns appendix tables?"));
        assert!(card.contains("/tmp/meeting.md"));

        let entries = vec![MeetingListEntry::from(&rec)];
        let table = render_meetings_table(&entries, "paper", false, false);
        assert!(table.contains("◆ Meetings [paper] · 1 session"));
        assert!(!table.contains("1 sessions"), "{table}");
        assert!(table.contains("20261206-120000-abc123"));
        assert!(table.contains("Weekly Research Sync"));
        assert!(table.contains("0 tasks · 2 words"), "{table}");
    }
}
