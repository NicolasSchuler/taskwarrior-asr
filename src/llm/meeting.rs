//! Meeting workflow. Condense long transcripts before selecting the final task context.

use super::prompt::{
    STATIC_MEETING_MAP_PROMPT, STATIC_MEETING_SYSTEM_PROMPT, instructions, meeting_prompt,
};
use super::schema::ReplyShape;
use super::transport::{ChatPrompt, RequestStats};
use super::validation::{parse_and_validate_meeting_analysis_opt, validate_map_segment_reply};
use super::{
    LlmClient, LlmError, MeetingAnalysis, MeetingAnalysisContext, MeetingAnalysisOutcome,
    WorkspaceSnapshot,
};

/// How the summary of a meeting starts while the language model has not written one. Saved with
/// the meeting, so `reprocess` can tell this text from a real summary.
pub(crate) const NO_SUMMARY_YET: &str = "No summary yet: the language model was not available.";

/// Longest meeting transcript, in characters, sent to the LLM in one prompt; longer ones are
/// summarized segment by segment first (map-reduce).
pub(super) const MEETING_DIRECT_MAX_CHARS: usize = 32_000;
/// Target segment length, in characters, for the map step of a long meeting transcript.
const MEETING_MAP_CHUNK_CHARS: usize = 22_000;
/// Smallest segment length, in characters, [`split_transcript_segments`] accepts as its cap.
const MIN_SEGMENT_CHARS: usize = 500;
/// Sampling temperature of each map-step request for a long meeting.
const MEETING_MAP_TEMPERATURE: f32 = 0.1;
/// Sampling temperature of the meeting-analysis request.
const MEETING_TEMPERATURE: f32 = 0.15;

impl LlmClient {
    /// Analyze a full meeting transcript into a summary, decisions, topics, open questions,
    /// and validated Taskwarrior items. A transcript longer than `MEETING_DIRECT_MAX_CHARS`
    /// characters is first summarized per segment (map) and the segment summaries are analysed
    /// together (reduce). Each request that returns invalid JSON is repaired once; any failure
    /// after that returns the fallback analysis, which keeps the transcript and bookmarks.
    pub async fn analyze_meeting_with_fallback(
        &self,
        transcript: &str,
        meeting_ctx: &MeetingAnalysisContext,
        ctx: &WorkspaceSnapshot,
    ) -> MeetingAnalysisOutcome {
        let trimmed = transcript.trim();
        let mut stats = RequestStats::default();
        let map_reduced = trimmed.chars().count() > MEETING_DIRECT_MAX_CHARS;
        let condensed;
        let effective_input = if map_reduced {
            match self.condense(trimmed, meeting_ctx, ctx, &mut stats).await {
                Ok(summary) => {
                    condensed = summary;
                    condensed.as_str()
                }
                Err((segment, err)) => {
                    return MeetingAnalysisOutcome::Fallback {
                        analysis: fallback_meeting_analysis(trimmed, meeting_ctx, ctx),
                        warning: format!(
                            "No summary (part {segment} of the transcript): {err}. The transcript and your marks are kept."
                        ),
                        usage: stats.usage,
                        error: err,
                    };
                }
            }
        } else {
            trimmed
        };

        // This selection is based on the text the model actually sees, including after reduction.
        let prompt = meeting_prompt(effective_input, meeting_ctx, ctx);
        let result = self.complete_validated(
            ChatPrompt {
                system: &STATIC_MEETING_SYSTEM_PROMPT,
                user: &prompt.user,
                temperature: MEETING_TEMPERATURE,
                shape: Some(ReplyShape::Meeting),
            },
            |reply, attempt| parse_and_validate_meeting_analysis_opt(reply, &ctx.default_due_time,
                meeting_ctx.title_hint.as_deref(), Some(&prompt.targets), attempt),
            |first, repaired| !first.items.is_empty() && repaired.items.is_empty(),
            |err| format!(
                "Your previous JSON output failed validation: {err}\n\
                 Return ONLY a valid JSON object matching the meeting schema (`title`, `summary`, `key_decisions`, `discussion_topics`, `open_questions`, `items`) with valid ISO dates (`YYYY-MM-DD` or `YYYY-MM-DDTHH:MM:SS` or `null`) and targets ONLY from workspace.open_tasks."
            ),
            &mut stats,
        ).await;
        match result {
            Ok(analysis) => MeetingAnalysisOutcome::Analyzed {
                analysis,
                repaired: stats.repaired,
                map_reduced,
                usage: stats.usage,
            },
            Err(err) => MeetingAnalysisOutcome::Fallback {
                analysis: fallback_meeting_analysis(trimmed, meeting_ctx, ctx),
                warning: format!("No summary: {err}. The transcript and your marks are kept."),
                usage: stats.usage,
                error: err,
            },
        }
    }

    async fn condense(
        &self,
        transcript: &str,
        meeting_ctx: &MeetingAnalysisContext,
        ctx: &WorkspaceSnapshot,
        stats: &mut RequestStats,
    ) -> Result<String, (usize, LlmError)> {
        let segments = split_transcript_segments(transcript, MEETING_MAP_CHUNK_CHARS);
        let mut partials = Vec::with_capacity(segments.len());
        let custom = instructions(ctx);
        let attendees = if meeting_ctx.attendees.is_empty() {
            "unspecified".to_string()
        } else {
            meeting_ctx.attendees.join(", ")
        };
        let vocabulary = ctx.vocabulary.join(", ");
        let count = segments.len();
        for (index, segment) in segments.into_iter().enumerate() {
            let number = index + 1;
            let user = format!(
                "Segment {number} of {count} (attendees: {attendees}; vocabulary: {vocabulary}):{custom}\n\n{segment}"
            );
            let json = self.complete_validated(
                ChatPrompt {
                    system: STATIC_MEETING_MAP_PROMPT,
                    user: &user,
                    temperature: MEETING_MAP_TEMPERATURE,
                    shape: Some(ReplyShape::MeetingSegment),
                },
                |reply, _| validate_map_segment_reply(reply),
                |_, _| false,
                |err| format!(
                    "Your segment summary failed JSON validation: {err}\nReturn ONLY a valid JSON object with `segment_summary`, `key_decisions`, `discussion_topics`, `open_questions`, and `candidate_actions`."
                ),
                stats,
            ).await.map_err(|err| (number, err))?;
            partials.push(format!("### Segment {number}/{count}\n{json}"));
        }
        Ok(format!(
            "Condensed chronological segment summaries from a long meeting:\n\n{}",
            partials.join("\n\n")
        ))
    }
}

fn fallback_meeting_analysis(
    transcript: &str,
    meeting_ctx: &MeetingAnalysisContext,
    ctx: &WorkspaceSnapshot,
) -> MeetingAnalysis {
    let title = meeting_ctx
        .title_hint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("Meeting Notes ({})", ctx.now.format("%Y-%m-%d %H:%M")));
    let word_count = transcript.split_whitespace().count();
    MeetingAnalysis {
        title,
        summary: format!(
            "{NO_SUMMARY_YET} The transcript ({word_count} words) is kept; `taskvoice meeting reprocess` tries again."
        ),
        key_decisions: Vec::new(),
        discussion_topics: Vec::new(),
        open_questions: Vec::new(),
        items: Vec::new(),
        left_out: Vec::new(),
        decision_times: Vec::new(),
        speakers: Vec::new(),
    }
}

/// Split a long transcript into segments of at most `max_chars` characters (at least 500),
/// breaking on newlines, then whitespace, and inside a word only when the word alone is longer.
pub fn split_transcript_segments(text: &str, max_chars: usize) -> Vec<String> {
    let cap = max_chars.max(MIN_SEGMENT_CHARS);
    let trimmed = text.trim();
    if trimmed.chars().count() <= cap {
        return vec![trimmed.to_string()];
    }

    let mut segments = Vec::new();
    let mut current = String::new();
    let mut current_chars = 0usize;

    for line in trimmed.lines() {
        let line_chars = line.chars().count();
        if current_chars > 0 && current_chars + line_chars + 1 > cap {
            segments.push(current.trim().to_string());
            current.clear();
            current_chars = 0;
        }
        if line_chars > cap {
            // Split very long single lines on word boundaries, and split continuous
            // unspaced tokens (e.g. CJK or long URLs) safely at UTF-8 char boundaries.
            for word in line.split_whitespace() {
                let w_chars = word.chars().count();
                if w_chars > cap {
                    if current_chars > 0 {
                        segments.push(current.trim().to_string());
                        current.clear();
                        current_chars = 0;
                    }
                    let chars: Vec<char> = word.chars().collect();
                    for chunk in chars.chunks(cap) {
                        segments.push(chunk.iter().collect());
                    }
                    continue;
                }
                if current_chars > 0 && current_chars + w_chars + 1 > cap {
                    segments.push(current.trim().to_string());
                    current.clear();
                    current_chars = 0;
                }
                if !current.is_empty() {
                    current.push(' ');
                    current_chars += 1;
                }
                current.push_str(word);
                current_chars += w_chars;
            }
            if !current.is_empty() {
                current.push('\n');
                current_chars += 1;
            }
        } else {
            if !current.is_empty() {
                current.push('\n');
                current_chars += 1;
            }
            current.push_str(line);
            current_chars += line_chars;
        }
    }

    if !current.trim().is_empty() {
        segments.push(current.trim().to_string());
    }
    segments
}
