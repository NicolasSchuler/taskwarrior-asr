//! The `## ` sections of a meeting note, and replacing one of them while every other byte of the
//! file stays as the user left it.
//!
//! A section runs from its heading line to the next line that starts with `## ` (outside fenced
//! code) or the end of the file. Replacing one is refused when the result could be wrong: the
//! header no longer names the meeting, the heading appears more than once, or the heading is gone
//! although the section had content (the user removed or renamed it).

use crate::cli::MeetingSection;
use crate::llm::MeetingAnalysis;

/// A section of a meeting note that can be written again on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoteSection {
    Summary,
    Decisions,
    Topics,
    Actions,
    Questions,
}

impl NoteSection {
    /// The sections in the order a note shows them.
    pub(super) const ORDER: [Self; 5] = [
        Self::Summary,
        Self::Decisions,
        Self::Topics,
        Self::Actions,
        Self::Questions,
    ];

    /// The name `meeting reprocess --section` takes and `--json` reports.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Summary => "summary",
            Self::Decisions => "decisions",
            Self::Topics => "topics",
            Self::Actions => "actions",
            Self::Questions => "questions",
        }
    }

    /// Replace this section's part of `stored` with the same part of `fresh`; the other parts
    /// (and the title) stay.
    pub(super) fn replace_part(self, stored: &mut MeetingAnalysis, fresh: MeetingAnalysis) {
        match self {
            Self::Summary => stored.summary = fresh.summary,
            Self::Decisions => {
                stored.key_decisions = fresh.key_decisions;
                stored.decision_times = fresh.decision_times;
            }
            Self::Topics => stored.discussion_topics = fresh.discussion_topics,
            Self::Actions => stored.items = fresh.items,
            Self::Questions => stored.open_questions = fresh.open_questions,
        }
    }

    pub(super) fn heading(self) -> &'static str {
        match self {
            Self::Summary => "## Executive Summary",
            Self::Decisions => "## Key Decisions",
            Self::Topics => "## Discussion Topics",
            Self::Actions => "## Action Items & Findings",
            Self::Questions => "## Open Questions",
        }
    }
}

impl From<MeetingSection> for NoteSection {
    fn from(section: MeetingSection) -> Self {
        match section {
            MeetingSection::Summary => Self::Summary,
            MeetingSection::Decisions => Self::Decisions,
            MeetingSection::Topics => Self::Topics,
            MeetingSection::Actions => Self::Actions,
            MeetingSection::Questions => Self::Questions,
        }
    }
}

/// Headings a note shows after the sections above, in order.
const LATER_HEADINGS: [&str; 3] = ["## Bookmarks", "## Speakers", "## Transcript"];

/// Why a section of a note cannot be replaced.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum SpliceError {
    #[error("its header no longer names meeting `{0}`")]
    NotThisMeeting(String),
    #[error("it has the heading `{0}` more than once")]
    Duplicated(&'static str),
    #[error("the heading `{0}` is gone although that section had content")]
    Missing(&'static str),
}

/// Whether the note's generated header (its third line) names meeting `id`.
pub(super) fn names_meeting(note: &str, id: &str) -> bool {
    let identity = format!(" · ID: {id}_");
    note.lines()
        .nth(2)
        .map(|line| line.trim_end_matches('\r'))
        .is_some_and(|line| line.starts_with("_Date: ") && line.ends_with(&identity))
}

/// Byte offsets of the lines that start a `## ` section, outside fenced code, with their text.
/// Follows CommonMark §4.5 fenced code rules: opening fence length (`>= 3`), matching fence char,
/// no backtick in a backtick fence's info string (so an inline ```` ```code``` ```` span does not
/// open a fence), and closing fence at least as long as the opener with only trailing whitespace.
fn headings(note: &str) -> Vec<(usize, &str)> {
    let mut found = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    let mut start = 0;
    for line in note.split_inclusive('\n') {
        let text = line.trim_end_matches(['\n', '\r']);
        let indented = text.trim_start_matches(' ');
        let leading_spaces = text.len() - indented.len();
        let marker = if leading_spaces <= 3 {
            let bytes = indented.as_bytes();
            bytes
                .first()
                .copied()
                .filter(|&b| b == b'`' || b == b'~')
                .and_then(|ch| {
                    let run_len = bytes.iter().take_while(|&&b| b == ch).count();
                    (run_len >= 3).then_some((ch, run_len, &indented[run_len..]))
                })
        } else {
            None
        };
        match (fence, marker) {
            (None, Some((ch, run_len, rest))) => {
                if ch == b'~' || !rest.contains('`') {
                    fence = Some((ch, run_len));
                }
            }
            (Some((open_ch, open_len)), Some((ch, run_len, rest)))
                if ch == open_ch
                    && run_len >= open_len
                    && rest.trim_matches([' ', '\t']).is_empty() =>
            {
                fence = None;
            }
            (None, None) if text.starts_with("## ") => found.push((start, text.trim_end())),
            _ => {}
        }
        start += line.len();
    }
    found
}

/// `note` with `section` replaced by `rendered`: the section as a new note would show it, heading
/// included, or empty when the section is now empty (it is then removed). `had_content` says
/// whether the section had content when the note was last written, so a missing heading can be
/// told apart from a section that was empty and therefore left out (it is then inserted where
/// a new note would show it). Every byte outside the section stays as it was.
pub(super) fn splice_section(
    note: &str,
    meeting_id: &str,
    section: NoteSection,
    rendered: &str,
    had_content: bool,
) -> Result<String, SpliceError> {
    if !names_meeting(note, meeting_id) {
        return Err(SpliceError::NotThisMeeting(meeting_id.to_string()));
    }
    let found = headings(note);
    let heading = section.heading();
    let at = |wanted: &str| -> Result<Option<usize>, SpliceError> {
        let mut hits = found.iter().filter(|(_, text)| *text == wanted);
        match (hits.next(), hits.next()) {
            (Some(_), Some(_)) => Err(SpliceError::Duplicated(
                NoteSection::ORDER
                    .iter()
                    .map(|s| s.heading())
                    .chain(LATER_HEADINGS)
                    .find(|h| *h == wanted)
                    .unwrap_or("##"),
            )),
            (hit, _) => Ok(hit.map(|(offset, _)| *offset)),
        }
    };
    let crlf = note.contains("\r\n");
    let rendered = if crlf {
        rendered.replace('\n', "\r\n")
    } else {
        rendered.to_string()
    };

    if let Some(start) = at(heading)? {
        let end = found
            .iter()
            .map(|(offset, _)| *offset)
            .find(|offset| *offset > start)
            .unwrap_or(note.len());
        let mut out = String::with_capacity(note.len() + rendered.len());
        out.push_str(&note[..start]);
        out.push_str(&rendered);
        out.push_str(&note[end..]);
        return Ok(out);
    }
    if had_content {
        return Err(SpliceError::Missing(heading));
    }
    if rendered.is_empty() {
        return Ok(note.to_string());
    }
    // Insert before the first later section the note has, else at the end.
    let later = NoteSection::ORDER
        .iter()
        .skip_while(|s| **s != section)
        .skip(1)
        .map(|s| s.heading())
        .chain(LATER_HEADINGS);
    for next in later {
        if let Some(offset) = at(next)? {
            let mut out = String::with_capacity(note.len() + rendered.len());
            out.push_str(&note[..offset]);
            out.push_str(&rendered);
            out.push_str(&note[offset..]);
            return Ok(out);
        }
    }
    let mut out = note.to_string();
    let newline = if crlf { "\r\n" } else { "\n" };
    if !out.is_empty() && !out.ends_with(newline) {
        out.push_str(newline);
    }
    if !out.ends_with(&format!("{newline}{newline}")) {
        out.push_str(newline);
    }
    out.push_str(&rendered);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTE: &str = "# Sync\n\n_Date: 2026-12-22 10:00 CET · ID: 20261222-100000-abcdef_\n\n\
## Executive Summary\n\nWe met.\n\n\
## Key Decisions\n\n- Ship it\n\n\
## Action Items & Findings\n\n- [ ] Send the draft\n\n\
## Bookmarks\n\n- `[01:00]` Marked key moment\n\n\
## Transcript\n\nAna: hello\n";
    const ID: &str = "20261222-100000-abcdef";

    #[test]
    fn replacing_a_section_keeps_every_other_byte_including_the_users_edits() {
        let edited = NOTE
            .replace("We met.\n", "We met.\n\nMy own remark, with a #hash.\n")
            .replace(
                "## Bookmarks",
                "## My notes\n\n```\n## Key Decisions\n```\n\n## Bookmarks",
            );
        let fresh = "## Key Decisions\n\n- Ship it on Friday\n- Keep the format\n\n";
        let out = splice_section(&edited, ID, NoteSection::Decisions, fresh, true).unwrap();
        let start = edited.find("## Key Decisions").unwrap();
        let end = edited.find("## Action Items").unwrap();
        assert_eq!(&out[..start], &edited[..start]);
        assert_eq!(&out[start..start + fresh.len()], fresh);
        assert_eq!(&out[start + fresh.len()..], &edited[end..]);
        // The heading inside the fenced block is not a section.
        let actions = "## Action Items & Findings\n\n- [ ] Send the draft · saved as task 3\n\n";
        let out = splice_section(&edited, ID, NoteSection::Actions, actions, true).unwrap();
        assert!(out.contains("## My notes\n\n```\n## Key Decisions\n```\n"));
        assert!(out.contains("saved as task 3"));
        assert!(out.contains("My own remark"));
    }

    #[test]
    fn an_empty_section_is_removed_and_a_new_one_goes_where_a_fresh_note_has_it() {
        let out = splice_section(NOTE, ID, NoteSection::Decisions, "", true).unwrap();
        assert_eq!(out, NOTE.replace("## Key Decisions\n\n- Ship it\n\n", ""));
        let questions = "## Open Questions\n\n- Who reviews?\n\n";
        let out = splice_section(NOTE, ID, NoteSection::Questions, questions, false).unwrap();
        assert_eq!(
            out,
            NOTE.replace("## Bookmarks", &format!("{questions}## Bookmarks"))
        );
        let topics = "## Discussion Topics\n\n### Plan\n\n- Fine\n\n";
        let out = splice_section(NOTE, ID, NoteSection::Topics, topics, false).unwrap();
        assert!(out.contains(&format!("- Ship it\n\n{topics}## Action Items")));
        // Nothing to add and nothing there: unchanged.
        assert_eq!(
            splice_section(NOTE, ID, NoteSection::Topics, "", false).unwrap(),
            NOTE
        );
    }

    #[test]
    fn an_unclear_note_is_refused() {
        let twice = NOTE.replace("## Bookmarks", "## Key Decisions\n\n- Mine\n\n## Bookmarks");
        assert_eq!(
            splice_section(&twice, ID, NoteSection::Decisions, "", true),
            Err(SpliceError::Duplicated("## Key Decisions"))
        );
        let renamed = NOTE.replace("## Key Decisions", "## Decisions we made");
        assert_eq!(
            splice_section(
                &renamed,
                ID,
                NoteSection::Decisions,
                "## Key Decisions\n\n",
                true
            ),
            Err(SpliceError::Missing("## Key Decisions"))
        );
        let other = NOTE.replace(ID, "20261222-100000-ffffff");
        assert_eq!(
            splice_section(&other, ID, NoteSection::Summary, "", true),
            Err(SpliceError::NotThisMeeting(ID.into()))
        );
        // An anchor that appears twice makes the insertion point unclear too.
        let twice_later = NOTE.replace("## Transcript", "## Bookmarks\n\n## Transcript");
        assert_eq!(
            splice_section(
                &twice_later,
                ID,
                NoteSection::Questions,
                "## Open Questions\n\n- ?\n\n",
                false
            ),
            Err(SpliceError::Duplicated("## Bookmarks"))
        );
    }

    #[test]
    fn a_note_saved_with_windows_line_endings_keeps_them() {
        let crlf = NOTE.replace('\n', "\r\n");
        let out = splice_section(
            &crlf,
            ID,
            NoteSection::Summary,
            "## Executive Summary\n\nNew.\n\n",
            true,
        )
        .unwrap();
        assert_eq!(out, crlf.replace("We met.", "New."));
        assert!(!out.replace("\r\n", "").contains('\n'));
    }

    #[test]
    fn a_section_at_the_end_of_a_note_without_later_sections_is_appended_after_a_blank_line() {
        let short = "# Sync\n\n_Date: 2026-12-22 10:00 CET · ID: 20261222-100000-abcdef_\n\n## Executive Summary\n\nWe met.";
        let out = splice_section(
            short,
            ID,
            NoteSection::Questions,
            "## Open Questions\n\n- ?\n\n",
            false,
        )
        .unwrap();
        assert_eq!(out, format!("{short}\n\n## Open Questions\n\n- ?\n\n"));
    }

    #[test]
    fn inline_code_spans_and_nested_four_backtick_fences_follow_commonmark() {
        let note = concat!(
            "# Sync\n\n",
            "_Date: 2026-12-22 10:00 CET · ID: 20261222-100000-abcdef_\n\n",
            "## Executive Summary\n\n",
            "Inline ```code``` span does not open a fence.\n\n",
            "````markdown\n",
            "```text\n",
            "## Key Decisions\n",
            "```\n",
            "````\n\n",
            "## Key Decisions\n\n",
            "- Real decision\n\n",
            "## Transcript\n\n",
            "Hello\n"
        );
        let fresh = "## Key Decisions\n\n- Updated decision\n\n";
        let out = splice_section(note, ID, NoteSection::Decisions, fresh, true).unwrap();
        assert!(out.contains("````markdown\n```text\n## Key Decisions\n```\n````"));
        assert!(out.contains("- Updated decision"));
        assert!(!out.contains("- Real decision"));
    }
}
