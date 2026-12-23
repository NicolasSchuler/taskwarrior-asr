//! The task lists: the `findings` table, the interactive `today` and `triage` views with their
//! status line, and the `digest` report. Today's groups and columns are in [`today`].

mod today;

use chrono::{DateTime, Datelike, Local, NaiveDateTime, NaiveTime};

use super::RenderEnv;
use super::hints::{ESSENTIAL, HINT_INDENT, KeyHint, first_fitting, fit_notice, render_key_hints};
use super::stepper::Paint;
use super::text::{Run, display_width, fit_width, flow, highlight_matches, plain, wrap_words};
use crate::domain::TwTask;
use crate::taskwarrior::short_id;
use crate::text::search::SearchQuery;
use crate::ui::line_edit::LineEdit;
use crate::ui::renderer::SelectionFrame;
use crate::ui::{count_noun, sanitize_display_text, style};

#[cfg(test)]
pub(super) use today::TodayGroup;
pub use today::{TodayView, arrange_today, render_today_list, render_today_selection};

/// Table for `taskvoice findings` (alias `notes`), newest first as given, with annotations under
/// each finding for `-v`. With a `query`, its matches in descriptions and (with `verbose`)
/// annotations are shown bold and underlined. Longer rows wrap under their own text at
/// `env.width` (see [`RenderEnv::stdout`]).
pub fn render_findings_table(
    findings: &[TwTask],
    scope: &str,
    finding_tag: &str,
    show_project: bool,
    verbose: bool,
    query: Option<&SearchQuery>,
    env: RenderEnv,
) -> String {
    let color = env.color;
    let safe_scope = sanitize_display_text(scope);
    let safe_ftag = sanitize_display_text(finding_tag);
    if findings.is_empty() {
        return env.hanging(
            "",
            &format!(
                "No findings in {safe_scope}. Say or type what you learned, or log one with `taskvoice note \"…\"`."
            ),
        );
    }

    let mut lines = Vec::new();
    lines.push(format!(
        "{} {} {}",
        style::amber(color, &format!("◆ Findings (+{safe_ftag})")),
        style::purple(color, &format!("[{safe_scope}]")),
        style::muted(
            color,
            &format!("· {}", count_noun(findings.len(), "entry", "entries"))
        )
    ));
    lines.push(String::new());

    for f in findings {
        let date = f
            .end_iso()
            .or_else(|| f.entry_iso())
            .map(|s| sanitize_display_text(s.get(..10).unwrap_or(&s)))
            .unwrap_or_else(|| "----------".to_string());
        let mut lead = format!("  {}  ", style::muted(color, &date));
        if show_project {
            let project = sanitize_display_text(f.project.as_deref().unwrap_or("-"));
            let pad = 14usize.saturating_sub(display_width(&project));
            lead.push_str(&format!(
                "{}{}  ",
                style::purple(color, &project),
                " ".repeat(pad)
            ));
        }
        let mut indent = display_width(&lead);
        if env.width < indent + 24 {
            // Too narrow for a column beside the date.
            lines.push(lead.trim_end().to_string());
            indent = 4;
            lead = " ".repeat(indent);
        }
        let description = sanitize_display_text(&f.description);
        for row in rows_within(&description, env.width.saturating_sub(indent)) {
            let row = highlight_matches(color, &row, query, plain);
            lines.push(format!("{lead}{row}"));
            lead = " ".repeat(indent);
        }
        let tags: Vec<String> = f
            .tags
            .iter()
            .filter(|t| t.as_str() != finding_tag)
            .map(|t| format!("#{}", sanitize_display_text(t)))
            .collect();
        if let Some(last) = lines.pop() {
            let tags: Vec<_> = tags.iter().map(|t| Run::pill(t, style::muted)).collect();
            let rows = flow(&format!("{last}  "), &tags, indent, env.width, color);
            lines.extend(rows.iter().map(|row| row.trim_end().to_string()));
        }

        if verbose && !f.annotations.is_empty() {
            for ann in &f.annotations {
                let note = sanitize_display_text(&ann.description);
                let base = if note.starts_with("git:") {
                    style::cyan
                } else {
                    style::muted
                };
                let rows = rows_within(&note, env.width.saturating_sub(6));
                for (n, row) in rows.iter().enumerate() {
                    let text = format!("{}{row}", if n == 0 { "    ↳ " } else { "      " });
                    lines.push(highlight_matches(color, &text, query, base));
                }
            }
        }
    }

    lines.join("\n")
}

/// `text` as it is when it fits `room` columns, else in rows broken between words.
fn rows_within(text: &str, room: usize) -> Vec<String> {
    if display_width(text) <= room {
        vec![text.to_string()]
    } else {
        wrap_words(text, room)
    }
}

/// How serious a status message in the Today and Triage views is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Information,
    Warning,
    Error,
}

/// The status line of the Today and Triage views.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusMessage {
    pub severity: Severity,
    pub text: String,
    /// The change it reports can be undone with `u`: the message ends in `· [u] undo`.
    pub undo: bool,
}

impl StatusMessage {
    pub fn information(text: impl Into<String>) -> Self {
        Self::with(Severity::Information, text)
    }

    pub fn warning(text: impl Into<String>) -> Self {
        Self::with(Severity::Warning, text)
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self::with(Severity::Error, text)
    }

    /// The same message, ending in the `[u] undo` hint.
    pub fn with_undo(self) -> Self {
        Self { undo: true, ..self }
    }

    fn with(severity: Severity, text: impl Into<String>) -> Self {
        Self {
            severity,
            text: text.into(),
            undo: false,
        }
    }
}

/// A status message on one row (see [`status_rows`]).
#[cfg(test)]
pub fn render_status_line(msg: &StatusMessage, color: bool) -> String {
    status_rows(msg, usize::MAX, color).join("\n")
}

/// The rows of a status message at `width` columns, wrapped beneath its own text. Each severity
/// has its own mark as well as its own colour, so the meaning survives without colour: an
/// information's own glyph (`✓`, `▶`), `⚠` for warnings and `error:` for errors.
pub(super) fn status_rows(msg: &StatusMessage, width: usize, color: bool) -> Vec<String> {
    let text = sanitize_display_text(&msg.text);
    let (mark, paint, sentence): (&str, Paint, &str) = match msg.severity {
        Severity::Information => match text.split_once(' ') {
            Some((glyph, rest)) if !glyph.chars().any(char::is_alphanumeric) => {
                (glyph, style::green, rest)
            }
            _ => ("", style::green, text.as_str()),
        },
        Severity::Warning => ("⚠", style::amber, text.as_str()),
        Severity::Error => ("error:", style::red, text.as_str()),
    };
    // Only the mark is coloured; the sentence keeps the default foreground (see `style`).
    let lead = if mark.is_empty() {
        HINT_INDENT.to_string()
    } else {
        format!("{HINT_INDENT}{} ", paint(color, mark))
    };
    let indent = display_width(&lead);
    let runs = [Run::words(sentence, style::muted).gap(0)];
    let mut rows = flow(&lead, &runs, indent, width, color);
    if msg.undo {
        let undo = key_hint(color, "[u] undo");
        append_piece(&mut rows, &undo, &separator(color), indent, width);
    }
    rows
}

/// ` · ` between two pieces of a row.
fn separator(color: bool) -> String {
    style::dim(color, " · ")
}

/// Put `piece` behind `gap` on the last of `rows`, or on a new row indented by `indent` where it
/// does not fit.
fn append_piece(rows: &mut Vec<String>, piece: &str, gap: &str, indent: usize, width: usize) {
    let added = display_width(gap) + display_width(piece);
    match rows.last_mut() {
        Some(last) if display_width(last) + added <= width => {
            last.push_str(gap);
            last.push_str(piece);
        }
        _ => rows.push(format!("{}{piece}", " ".repeat(indent))),
    }
}

/// `[key] what it does` inside other text, drawn as in the key-hint bars.
fn key_hint(color: bool, hint: &str) -> String {
    match hint.split_once(' ') {
        Some((key, what)) => format!(
            "{} {}",
            style::white_bold(color, key),
            style::muted(color, what)
        ),
        None => style::muted(color, hint),
    }
}

/// What the bottom of Today and Triage shows.
#[derive(Debug, Clone, Copy, Default)]
pub enum Footer<'a> {
    /// The key hints.
    #[default]
    Keys,
    /// A line being typed for the selected task.
    Prompt(PromptLine<'a>),
    /// The question whether to delete the selected task.
    ConfirmDelete,
}

/// The rows at the bottom of Today and Triage: `keys`, or what replaces them for `task`, the
/// selected one. Only a question can take two rows.
fn footer_rows(
    footer: Footer<'_>,
    task: Option<&TwTask>,
    keys: String,
    width: usize,
    color: bool,
) -> Vec<String> {
    match (footer, task) {
        (Footer::Prompt(prompt), _) => vec![render_prompt_line(prompt, width, color)],
        (Footer::ConfirmDelete, Some(task)) => delete_question(task, width, color),
        (Footer::Keys, _) | (Footer::ConfirmDelete, None) => vec![keys],
    }
}

/// The question after `x`, which names the task. Its answers follow on the same row, or on one of
/// their own where they would leave little of the title.
fn delete_question(task: &TwTask, width: usize, color: bool) -> Vec<String> {
    const ANSWERS: [&str; 2] = ["[y] yes · [Esc] keep it", "[y] yes · [Esc] no"];
    const ENOUGH_TITLE: usize = 24;
    let name = format!(
        "{} {}",
        id_badge(task),
        sanitize_display_text(&task.description)
    );
    let question = |room: usize| format!("⚠ Delete {}?", fit_width(&name, room));
    let room = width.saturating_sub(HINT_INDENT.len() + display_width(&question(0)));
    let beside = room.saturating_sub(1 + display_width(ANSWERS[0]));
    if beside >= display_width(&name).min(ENOUGH_TITLE) {
        let whole = format!("{} {}", question(beside), ANSWERS[0]);
        return vec![fit_notice(&[&whole], width, color)];
    }
    let answers = first_fitting(&ANSWERS, width);
    vec![
        fit_notice(&[&question(room)], width, color),
        format!("{HINT_INDENT}{}", style::white_bold(color, answers)),
    ]
}

/// A line being typed in place of the key hints: a note for the selected task (`label` "Note for
/// #3") or its new title. `edit` holds what has been typed so far and the cursor.
#[derive(Debug, Clone, Copy)]
pub struct PromptLine<'a> {
    pub label: &'a str,
    pub edit: &'a LineEdit,
}

/// The prompt row: the label, the typed text fitted around its cursor ([`LineEdit::render`],
/// whose text holds no control characters), and the keys while there is room for them.
fn render_prompt_line(prompt: PromptLine<'_>, width: usize, color: bool) -> String {
    const KEYS: &str = "[Enter] save · [Esc] discard";
    let label = format!("✎ {}:", sanitize_display_text(prompt.label));
    let label = fit_width(&label, width.saturating_sub(4).max(1) / 2);
    // The indent and the space after the label; the field includes its cursor.
    let room = width.saturating_sub(display_width(&label) + 3);
    // The text, its cursor at the end, two spaces and the keys.
    let keys_fit = display_width(prompt.edit.text()) + 3 + display_width(KEYS) <= room;
    let mut line = format!(
        "  {} {}",
        style::cyan(color, &label),
        prompt.edit.render(room, color)
    );
    if keys_fit {
        line.push_str("  ");
        let keys: Vec<String> = KEYS.split(" · ").map(|key| key_hint(color, key)).collect();
        line.push_str(&keys.join(&separator(color)));
    }
    line
}

/// The first row of Today, Triage and an answer: a coloured `◆`, the view's name, `[scope]` and `facts`
/// (`· 8 open · 1 waiting`). A row too wide for `width` gives up the facts, the last one first,
/// and then shortens the scope.
pub(super) fn view_title(
    (name, icon): (&str, Paint),
    scope: &str,
    facts: &[String],
    width: usize,
    color: bool,
) -> String {
    let scope = sanitize_display_text(scope);
    // The icon, the name and the gap and brackets around the scope.
    let used = 2 + display_width(name) + 4;
    let room = width.saturating_sub(used + display_width(&scope));
    let shown = (0..=facts.len()).rev().find_map(|count| {
        let shown: String = facts[..count].iter().map(|f| format!(" · {f}")).collect();
        (display_width(&shown) <= room).then_some(shown)
    });
    let scope = fit_width(&scope, width.saturating_sub(used).max(1));
    format!(
        "{} {}  {}",
        icon(color, "◆"),
        style::white_bold(color, name),
        style::muted(color, &format!("[{scope}]{}", shown.unwrap_or_default()))
    )
}

/// The `#7` (or `[1a2b3c4d]` without a working ID) a row starts with.
fn id_badge(task: &TwTask) -> String {
    task.id
        .filter(|id| *id > 0)
        .map(|id| format!("#{id}"))
        .unwrap_or_else(|| format!("[{}]", sanitize_display_text(short_id(&task.uuid))))
}

/// One row per issue the task is linked to (bugwarrior's links): `↗ GitHub acme/repo#4` and the
/// address, wrapping beneath itself, indented by `pad`.
fn link_rows(task: &TwTask, pad: &str, width: usize, color: bool) -> Vec<String> {
    let indent = display_width(pad) + 2;
    let mut rows = Vec::new();
    for link in task.issue_links() {
        let name = match &link.id {
            Some(id) => format!("{} {}", link.tracker, sanitize_display_text(id)),
            None => link.tracker.clone(),
        };
        let url = link.url.as_deref().map(sanitize_display_text);
        let mut runs = vec![Run::words(&name, style::muted).gap(0)];
        if let Some(url) = &url {
            runs.push(Run::words(url, style::muted).gap(2));
        }
        rows.extend(flow(
            &format!("{pad}{}", style::muted(color, "↗ ")),
            &runs,
            indent,
            width,
            color,
        ));
    }
    rows
}

/// When something happened, from a local ISO time such as [`TwTask::start_iso`] gives: `today`
/// (or the time, `17:48`, with `time`), else the day.
fn moment(iso: &str, now: DateTime<Local>, time: bool) -> String {
    match NaiveDateTime::parse_from_str(iso, "%Y-%m-%dT%H:%M:%S") {
        Ok(at) if at.date() != now.date_naive() => day(at, now),
        Ok(at) if time => at.format("%H:%M").to_string(),
        Ok(_) => "today".into(),
        Err(_) => sanitize_display_text(iso),
    }
}

/// `Mon Dec 21`, or `Dec 21 2027` in another year.
fn day(at: NaiveDateTime, now: DateTime<Local>) -> String {
    let same_year = at.year() == now.year();
    at.format(if same_year { "%a %b %-d" } else { "%b %-d %Y" })
        .to_string()
}

/// The day and time of a due or wait date, without the time where it stands for the whole day.
fn exact_date(iso: &str, now: DateTime<Local>) -> String {
    match NaiveDateTime::parse_from_str(iso, "%Y-%m-%dT%H:%M:%S") {
        Ok(at) if Some(at.time()) == NaiveTime::from_hms_opt(23, 59, 59) => day(at, now),
        Ok(at) => format!("{} {}", day(at, now), at.format("%H:%M")),
        Err(_) => sanitize_display_text(iso),
    }
}

/// What is known about a task besides its title, each fact in its colour: state, due date, age,
/// project (unless it is the view's `scope`), priority and the date it waits for.
fn task_facts(task: &TwTask, scope: &str, now: DateTime<Local>) -> Vec<(String, Paint)> {
    let mut facts: Vec<(String, Paint)> = Vec::new();
    if !matches!(task.status.as_str(), "pending" | "waiting") {
        facts.push((sanitize_display_text(&task.status), style::muted));
    }
    if let Some(start) = task.start_iso() {
        let since = moment(&start, now, true);
        facts.push((format!("active since {since}"), style::green));
    }
    if let Some(due) = task.due_iso() {
        let date = exact_date(&due, now);
        facts.push(if task.is_overdue_at(now.into()) {
            (format!("overdue since {date}"), style::red)
        } else {
            (format!("due {date}"), style::muted)
        });
    }
    let untouched = task.untouched_days(now.into());
    if let Some(days) = untouched.filter(|&days| days > 0 && !task.is_active()) {
        let days = usize::try_from(days).unwrap_or(usize::MAX);
        let days = count_noun(days, "day", "days");
        facts.push((format!("untouched {days}"), style::muted));
    }
    match task.project.as_deref() {
        Some(project) if project == scope => {}
        Some(project) => {
            let project = sanitize_display_text(project);
            facts.push((format!("project {project}"), style::muted));
        }
        None => facts.push(("no project".into(), style::muted)),
    }
    if let Some(priority) = task.priority.as_deref() {
        let priority = sanitize_display_text(priority);
        facts.push((format!("priority {priority}"), style::muted));
    }
    if let Some(wait) = task.wait_iso().filter(|_| task.is_waiting_at(now.into())) {
        let date = exact_date(&wait, now);
        facts.push((format!("waits until {date}"), style::muted));
    }
    facts
}

fn tag_labels(task: &TwTask) -> Vec<String> {
    let label = |tag: &String| format!("#{}", sanitize_display_text(tag));
    task.tags.iter().map(label).collect()
}

/// `facts` separated by dots and then `tags`, in rows indented by `indent`. A fact stays on one
/// row, so a date is never torn apart.
fn fact_rows(
    facts: &[(String, Paint)],
    tags: &[String],
    indent: usize,
    width: usize,
    color: bool,
) -> Vec<String> {
    let room = width.saturating_sub(indent);
    let mut rows = Vec::new();
    for (fact, paint) in facts {
        let fact = paint(color, &fit_width(fact, room));
        append_piece(&mut rows, &fact, &separator(color), indent, width);
    }
    for tag in tags {
        let tag = style::muted(color, &fit_width(tag, room));
        append_piece(&mut rows, &tag, "  ", indent, width);
    }
    rows
}

/// One note of a task, wrapped beneath its arrow.
fn note_rows(note: &str, indent: usize, width: usize, color: bool) -> Vec<String> {
    let note = sanitize_display_text(note);
    flow(
        &format!("{}{}", " ".repeat(indent), style::dim(color, "↳ ")),
        &[Run::words(&note, style::muted).gap(0)],
        indent + 2,
        width,
        color,
    )
}

/// What Triage shows: the tasks nobody touched for a while, one card at a time, the card at
/// `index` (`tasks.len()` for the card after the last one), the scope label, the status line and
/// what the bottom of the screen shows.
#[derive(Debug, Clone, Copy)]
pub struct TriageView<'a> {
    pub tasks: &'a [TwTask],
    pub index: usize,
    pub scope: &'a str,
    pub status: Option<&'a StatusMessage>,
    pub footer: Footer<'a>,
}

/// The one-task-at-a-time view for `taskvoice triage`, with a key-hint bar fitting `env.width`
/// columns.
#[cfg(test)]
pub fn render_triage_frame(view: &TriageView<'_>, env: RenderEnv) -> Vec<String> {
    render_triage_selection(view, env).lines
}

/// The Triage frame with explicit card boundaries for the interactive renderer.
pub fn render_triage_selection(view: &TriageView<'_>, env: RenderEnv) -> SelectionFrame {
    let TriageView {
        tasks,
        index,
        scope,
        status: status_msg,
        footer,
    } = *view;
    let RenderEnv {
        now, width, color, ..
    } = env;
    let total = tasks.len();
    let selected = index.min(total.saturating_sub(1));
    let count: Vec<String> = (total > 0)
        .then(|| format!("{} of {total}", selected + 1))
        .into_iter()
        .collect();
    let mut lines = vec![view_title(
        ("Triage", style::amber),
        scope,
        &count,
        width,
        color,
    )];
    let status_lines = status_msg.map_or_else(Vec::new, |msg| status_rows(msg, width, color));
    let mut status = lines.len()..lines.len() + status_lines.len();
    lines.extend(status_lines);
    lines.push(String::new());

    let start = lines.len();
    let task = tasks.get(index);
    if let Some(task) = task {
        let title = sanitize_display_text(&task.description);
        let id = id_badge(task);
        // Everything about the task starts below its title.
        let indent = 2 + display_width(&id) + 2;
        lines.extend(flow(
            &format!("  {}  ", style::muted(color, &id)),
            &[Run::words(&title, style::white_bold).gap(0)],
            indent,
            width,
            color,
        ));
        let (facts, tags) = (task_facts(task, scope, now), tag_labels(task));
        lines.extend(fact_rows(&facts, &tags, indent, width, color));
        lines.extend(link_rows(task, &" ".repeat(indent), width, color));
        for note in task.annotations.iter().rev().take(2).rev() {
            lines.extend(note_rows(&note.description, indent, width, color));
        }
    } else {
        lines.extend(flow(
            &format!("  {} ", style::green(color, "✓")),
            &[Run::words("That was the last task.", style::muted).gap(0)],
            4,
            width,
            color,
        ));
    }
    let card = start..lines.len();
    lines.push(String::new());
    let bottom = footer_rows(footer, task, triage_keys(task, width, color), width, color);
    if bottom.len() > 1 {
        // A small window keeps the status rows and the last one: here the question and its answers.
        status = lines.len()..lines.len() + 1;
    }
    lines.extend(bottom);
    SelectionFrame {
        lines,
        cards: vec![card],
        fields: Vec::new(),
        first: selected,
        selected,
        total,
        unseen_note: String::new(),
        status,
        enabled: true,
    }
}

/// Triage's key hints for `task`, or for the card after the last one.
fn triage_keys(task: Option<&TwTask>, width: usize, color: bool) -> String {
    let help = if width >= 27 { ESSENTIAL } else { 1 };
    let hints = match task {
        Some(_) => vec![
            KeyHint::new("[n] keep", ESSENTIAL),
            KeyHint::new("[d] done", 1),
            KeyHint::new("[w] wait 7 days", 2).or_short("[w] wait"),
            KeyHint::new("[p] priority", 4),
            KeyHint::new("[x] delete", 3),
            KeyHint::new("[q] quit", ESSENTIAL),
            KeyHint::more(help),
        ],
        None => vec![
            KeyHint::new("[Enter] quit", ESSENTIAL),
            KeyHint::new("[k] back", 1),
            KeyHint::new("[u] undo", 2),
            KeyHint::more(3),
        ],
    };
    render_key_hints(&hints, width, color)
}

/// What the `taskvoice digest` report covers: the tasks completed and the findings logged in
/// the last `since_days` days, the open-task counts, and the LLM `summary` when there is one.
#[derive(Debug, Clone, Copy)]
pub struct DigestReport<'a> {
    pub completed: &'a [TwTask],
    pub findings: &'a [TwTask],
    pub active_count: usize,
    pub ready_count: usize,
    pub stale_count: usize,
    pub scope: &'a str,
    pub since_days: u64,
    pub finding_tag: &'a str,
    pub summary: Option<&'a str>,
}

/// Render the `taskvoice digest` report in Markdown.
pub fn render_digest_markdown(report: &DigestReport<'_>) -> String {
    let DigestReport {
        completed,
        findings,
        active_count,
        ready_count,
        stale_count,
        scope,
        since_days,
        finding_tag,
        summary,
    } = *report;
    let safe_scope = sanitize_display_text(scope);
    let mut out = Vec::new();
    out.push(format!("# Digest — {safe_scope} (last {since_days}d)"));
    out.push(String::new());
    out.push(format!(
        "_Completed: {} · Findings (+{}): {} · Active: {} · Open: {} · Untouched for 14 days or more: {}_",
        completed.len(),
        sanitize_display_text(finding_tag),
        findings.len(),
        active_count,
        ready_count,
        stale_count
    ));
    out.push(String::new());

    if let Some(sum) = summary.filter(|s| !s.trim().is_empty()) {
        out.push("## Summary".to_string());
        out.push(String::new());
        let safe_sum = sum
            .trim()
            .lines()
            .map(sanitize_display_text)
            .collect::<Vec<_>>()
            .join("\n");
        out.push(safe_sum);
        out.push(String::new());
    }

    out.push(format!(
        "## Findings (+{})",
        sanitize_display_text(finding_tag)
    ));
    out.push(String::new());
    if findings.is_empty() {
        out.push("_No findings logged in this window._".to_string());
    } else {
        for f in findings {
            let date = f
                .end_iso()
                .or_else(|| f.entry_iso())
                .map(|s| sanitize_display_text(s.get(..10).unwrap_or(&s)))
                .unwrap_or_default();
            let git_ann = f
                .annotations
                .iter()
                .find(|a| a.description.starts_with("git:"))
                .map(|a| format!(" (`{}`)", sanitize_display_text(&a.description)))
                .unwrap_or_default();
            out.push(format!(
                "- `{date}` {}{git_ann}",
                sanitize_display_text(&f.description)
            ));
        }
    }
    out.push(String::new());

    out.push("## Completed Tasks".to_string());
    out.push(String::new());
    if completed.is_empty() {
        out.push("_No tasks completed in this window._".to_string());
    } else {
        for t in completed {
            let date = t
                .end_iso()
                .map(|s| sanitize_display_text(s.get(..10).unwrap_or(&s)))
                .unwrap_or_default();
            out.push(format!(
                "- `{date}` {}",
                sanitize_display_text(&t.description)
            ));
        }
    }

    out.join("\n")
}
