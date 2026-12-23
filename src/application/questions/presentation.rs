//! How a `taskvoice ask` answer appears in a terminal while it arrives.

use std::sync::Arc;

use chrono::Local;

use crate::qa::citations::{QaSource, SentSources, mark_line};
use crate::qa::{AnswerEvent, QaAnswer, Retrieval};
use crate::taskwarrior::format_due_pill;
use crate::ui::views::{RenderEnv, Run, flow, plain, render_answer_header, render_answer_line};
use crate::ui::{sanitize_display_text, style};

/// Turns a streamed answer into terminal lines as each line completes, styled like
/// [`crate::ui::views::render_markdown_answer`] styles a whole answer: a line is shown only once
/// it is complete, so Markdown and terminal sequences split between pieces are handled the same
/// way (sanitized, never passed through). Blank lines at the start and end are left out, as the
/// whole answer is trimmed.
pub(crate) struct AnswerLines {
    scope: String,
    color: bool,
    partial: String,
    blank_lines: usize,
    started: bool,
    /// What was sent with the question: references to anything else are marked `(unverified)`
    /// on each line, as in the whole answer.
    sent: Option<Arc<SentSources>>,
}

impl AnswerLines {
    pub(crate) fn new(scope: &str, color: bool) -> Self {
        Self {
            scope: scope.to_string(),
            color,
            partial: String::new(),
            blank_lines: 0,
            started: false,
            sent: None,
        }
    }

    /// The lines an event of a streamed answer completes, ready to print.
    pub(crate) fn event(&mut self, event: AnswerEvent) -> Vec<String> {
        match event {
            AnswerEvent::Sent(sent) => {
                self.sent = Some(sent);
                Vec::new()
            }
            AnswerEvent::Text(text) => self.push(&text),
        }
    }

    /// Whether a line was shown yet.
    pub(crate) fn started(&self) -> bool {
        self.started
    }

    /// The lines `piece` completes, ready to print (with the header before the first one).
    pub(crate) fn push(&mut self, piece: &str) -> Vec<String> {
        self.partial.push_str(piece);
        let mut out = Vec::new();
        while let Some(end) = self.partial.find('\n') {
            let line: String = self.partial.drain(..=end).collect();
            self.line(&line[..end], &mut out);
        }
        out
    }

    /// The last line, once the answer is complete or was stopped.
    pub(crate) fn finish(&mut self) -> Vec<String> {
        let line = std::mem::take(&mut self.partial);
        let mut out = Vec::new();
        self.line(&line, &mut out);
        out
    }

    fn line(&mut self, raw: &str, out: &mut Vec<String>) {
        if raw.trim().is_empty() {
            if self.started {
                self.blank_lines += 1;
            }
            return;
        }
        if !self.started {
            self.started = true;
            if self.color {
                out.push(render_answer_header(&self.scope));
                out.push(String::new());
            }
        }
        out.extend(std::iter::repeat_n(String::new(), self.blank_lines));
        self.blank_lines = 0;
        match &self.sent {
            Some(sent) => out.push(render_answer_line(&mark_line(raw, sent), self.color)),
            None => out.push(render_answer_line(raw, self.color)),
        }
    }
}

/// What follows an answer: the tasks and findings it cites (one line each, or with `full` their
/// whole record: every annotation, the project, the dates and the UUID to open it with), a
/// warning naming references that match nothing sent, and how much was searched. Long rows wrap
/// beneath their own text at `env.width`.
pub(crate) fn render_sources(answer: &QaAnswer, full: bool, env: RenderEnv) -> Vec<String> {
    let RenderEnv {
        width: columns,
        color,
        ..
    } = env;
    let row =
        |lead: &str, runs: &[Run<'_>], indent: usize| flow(lead, runs, indent, columns, color);
    let mut out = Vec::new();
    if !answer.sources.is_empty() {
        out.push(String::new());
        out.push(style::cyan(color, "Sources"));
        let width = answer
            .sources
            .iter()
            .map(|source| source.reference.chars().count())
            .max()
            .unwrap_or(0);
        let indent = " ".repeat(width + 4);
        for source in &answer.sources {
            let reference = style::green(color, &format!("{:<width$}", source.reference));
            let lead = format!("  {reference}  ");
            let description = sanitize_display_text(&source.description);
            let description = Run::words(&description, plain).gap(0);
            let facts = facts(source, full);
            if full {
                out.extend(row(&lead, &[description], indent.len()));
                let facts = Run::words(&facts, style::muted).gap(0);
                out.extend(row(&indent, &[facts], indent.len()));
                for note in &source.annotations {
                    let note = sanitize_display_text(note);
                    let note = Run::words(&note, plain).gap(0);
                    out.extend(row(&format!("{indent}› "), &[note], indent.len() + 2));
                }
            } else {
                let facts = Run::pill(&facts, style::muted);
                out.extend(row(&lead, &[description, facts], indent.len()));
            }
        }
        if full {
            out.push(style::muted(
                color,
                "Open one in Taskwarrior with `task UUID info`.",
            ));
        }
    }
    if !answer.unverified_references.is_empty() {
        let listed: Vec<String> = answer
            .unverified_references
            .iter()
            .map(|reference| sanitize_display_text(reference))
            .collect();
        out.push(String::new());
        let text = format!(
            "{} {} not among the tasks sent with the question: check those parts of the answer.",
            listed.join(", "),
            if listed.len() == 1 { "is" } else { "are" },
        );
        let lead = format!("{} ", style::amber(color, "⚠"));
        out.extend(row(&lead, &[Run::words(&text, plain).gap(0)], 2));
    }
    out.push(String::new());
    let searched = format!(
        "Searched {} of {} open tasks, {} of {} completed in the last 30 days and {} of {} findings in {}{}.",
        answer.todo_count,
        answer.total_todos,
        answer.completed_count,
        answer.total_completed,
        answer.finding_count,
        answer.total_findings,
        sanitize_display_text(&answer.scope),
        match answer.retrieval {
            Retrieval::Embeddings => ", keyword matches and the closest in meaning first",
            Retrieval::Everything | Retrieval::Keywords => "",
        },
    );
    out.extend(row("", &[Run::words(&searched, style::muted).gap(0)], 2));
    out
}

/// A source's kind and dates; `full` adds its project and UUID.
fn facts(source: &QaSource, full: bool) -> String {
    let day = |date: &Option<String>| {
        date.as_deref()
            .map(|d| d.get(..10).unwrap_or(d).to_string())
    };
    let mut parts = vec![match source.kind {
        "todo" => "open".to_string(),
        kind => match day(&source.date) {
            Some(date) => format!("{kind} {date}"),
            None => kind.to_string(),
        },
    }];
    if let Some(due) = &source.due {
        let due = format_due_pill(due, Local::now());
        parts.push(format!("due:{}", sanitize_display_text(&due)));
    }
    if full {
        if let Some(project) = &source.project {
            parts.push(format!("project {}", sanitize_display_text(project)));
        }
        parts.push(format!("uuid {}", sanitize_display_text(&source.uuid)));
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::views::render_markdown_answer;

    fn streamed(pieces: &[&str], color: bool) -> String {
        let mut lines = AnswerLines::new("paper", color);
        let mut out: Vec<String> = pieces.iter().flat_map(|piece| lines.push(piece)).collect();
        out.extend(lines.finish());
        out.join("\n")
    }

    /// Shown line by line, the answer looks exactly as it does printed whole.
    #[test]
    fn streamed_lines_match_the_whole_answer_whatever_the_split() {
        let answer = "\n\n## Due\n- **Send** draft `#3`\n\nNothing else.\n\n";
        for color in [true, false] {
            let whole = render_markdown_answer(answer.trim(), "paper", color);
            for cut in 0..answer.len() {
                assert_eq!(
                    streamed(&[&answer[..cut], &answer[cut..]], color),
                    whole,
                    "cut at {cut}, color {color}"
                );
            }
        }
    }

    /// A terminal sequence split between two pieces is removed, not completed on screen.
    #[test]
    fn an_escape_sequence_split_between_pieces_never_reaches_the_terminal() {
        let shown = streamed(
            &["- one \u{1b}]0;evil", "\u{7} two \u{1b}[3", "1m red\n"],
            true,
        );
        assert!(!shown.contains("evil"), "{shown:?}");
        assert!(
            !shown.contains('\u{7}') && !shown.contains("[31m"),
            "{shown:?}"
        );
        assert!(shown.contains("one") && shown.contains("two"), "{shown:?}");
        let plain = streamed(&["\u{1b}[", "2J\u{1b}", "[H wiped?"], false);
        assert_eq!(plain, " wiped?");
    }

    fn answer_with_sources() -> QaAnswer {
        QaAnswer {
            question: "why?".into(),
            scope: "paper".into(),
            answer_markdown: String::new(),
            todo_count: 3,
            total_todos: 40,
            finding_count: 1,
            total_findings: 9,
            completed_count: 0,
            total_completed: 2,
            usage: None,
            sources: vec![QaSource {
                reference: "1a2b3c4d".into(),
                uuid: "1a2b3c4d-1111-4111-8111-000000000001".into(),
                kind: "finding",
                description: "Kept v1 \u{1b}[31mtokenizer".into(),
                project: Some("paper".into()),
                due: None,
                date: Some("2026-12-06T10:00:00".into()),
                annotations: vec!["git: main@abc1234".into()],
            }],
            unverified_references: vec!["#99".into()],
            retrieval: Retrieval::Keywords,
            retrieval_note: None,
        }
    }

    #[test]
    fn sources_show_one_line_each_or_the_whole_record() {
        let answer = answer_with_sources();
        let compact = render_sources(&answer, false, RenderEnv::plain(200)).join("\n");
        assert!(
            compact.contains("  1a2b3c4d  Kept v1 tokenizer  finding 2026-12-06"),
            "{compact}"
        );
        assert!(!compact.contains("git: main"), "{compact}");
        assert!(
            compact.contains("⚠ #99 is not among the tasks sent"),
            "{compact}"
        );
        assert!(compact.ends_with(
            "Searched 3 of 40 open tasks, 0 of 2 completed in the last 30 days and 1 of 9 findings in paper."
        ));
        assert!(!compact.contains('\u{1b}'));

        let full = render_sources(&answer, true, RenderEnv::plain(200)).join("\n");
        assert!(full.contains("  1a2b3c4d  Kept v1 tokenizer\n"), "{full}");
        assert!(full.contains(
            "finding 2026-12-06 · project paper · uuid 1a2b3c4d-1111-4111-8111-000000000001"
        ));
        assert!(full.contains("            › git: main@abc1234"), "{full}");
        assert!(full.contains("task UUID info"), "{full}");
    }

    /// `*word*` is shown in italics without its stars; arithmetic, globs, words joined
    /// by stars and underscores stay as written.
    #[test]
    fn single_emphasis_is_rendered_and_lookalikes_are_left_alone() {
        let italic = |text: &str| format!("\u{1b}[3m{text}\u{1b}[0m");
        assert_eq!(
            render_answer_line("Logged in the *paper* repo.", true),
            format!("Logged in the {} repo.", italic("paper"))
        );
        assert_eq!(
            render_answer_line("- *Kept v1*, not **v2**", true),
            format!(
                "  \u{1b}[32m•\u{1b}[0m {}, not \u{1b}[1;39mv2\u{1b}[0m",
                italic("Kept v1")
            )
        );
        for literal in [
            "2 * 3 * 4 = 24",
            "Match *.rs and *.toml",
            "a*b*c",
            "snake_case_name and _private_ stay",
            "Unclosed *star",
        ] {
            let shown = render_answer_line(literal, true);
            assert!(!shown.contains("\u{1b}[3m"), "{literal}: {shown:?}");
            assert_eq!(crate::text::strip_ansi(&shown), literal);
        }
        // Stars inside a code span are code.
        let code = render_answer_line("`*code*` * spaced*", true);
        assert!(!code.contains("\u{1b}[3m"), "{code:?}");
        assert_eq!(crate::text::strip_ansi(&code), "*code* * spaced*");
        // Without colour the Markdown is printed as written.
        assert_eq!(
            render_answer_line("the *paper* repo", false),
            "the *paper* repo"
        );
    }

    #[test]
    fn nothing_is_shown_before_the_first_line_with_text() {
        let mut lines = AnswerLines::new("paper", true);
        assert!(lines.push("\n  \n").is_empty());
        assert!(!lines.started());
        assert!(lines.push("Hal").is_empty());
        assert_eq!(lines.push("lo\n").len(), 3);
        assert!(lines.started());
    }
}
