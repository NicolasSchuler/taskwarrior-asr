//! The task lists: the `findings` table, the interactive `today` and `triage` views with their
//! status line, and the `digest` report.

use chrono::{DateTime, Datelike, Local, NaiveDateTime};

use super::RenderEnv;
use super::hints::{ESSENTIAL, KeyHint, render_key_hints};
use super::stepper::Paint;
use super::text::{
    Run, display_width, fit_width, flow, highlight_matches, plain, viewport_window, wrap_words,
};
use crate::domain::TwTask;
use crate::taskwarrior::{format_due_pill, short_id};
use crate::text::search::SearchQuery;
use crate::ui::line_edit::LineEdit;
use crate::ui::renderer::SelectionFrame;
use crate::ui::{count_noun, sanitize_display_text, style};

/// How many task rows the Today view shows in a terminal of `rows` rows: what its eight rows of
/// chrome leave (header, status, two blank lines, the two scroll markers, the key hints and the
/// row the cursor rests on). At least three.
pub fn today_viewport_rows(rows: usize) -> usize {
    rows.saturating_sub(8).max(3)
}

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
        return format!("No logged +{safe_ftag} entries found in {safe_scope}.");
    }

    let mut lines = Vec::new();
    lines.push(format!(
        "{} {} {}",
        style::amber(color, &format!("◆ Findings (+{safe_ftag})")),
        style::purple(color, &format!("[{safe_scope}]")),
        style::dim(
            color,
            &format!("· {}", count_noun(findings.len(), "entry", "entries"))
        )
    ));
    lines.push(String::new());

    for f in findings {
        let date = f
            .end_iso()
            .or_else(|| f.entry_iso())
            .map(|s| s.get(..10).unwrap_or(&s).to_string())
            .unwrap_or_else(|| "----------".to_string());
        let mut lead = format!("  {}  ", style::dim(color, &date));
        if show_project {
            let project = sanitize_display_text(f.project.as_deref().unwrap_or("-"));
            lead.push_str(&style::purple(color, &format!("{project:<14}  ")));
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
                    style::dim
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
    /// A question the next key answers (`Delete …? Press [y] …`).
    Confirmation,
}

/// The status line of the Today and Triage views.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusMessage {
    pub severity: Severity,
    pub text: String,
    /// The change it reports can be undone with `u`: the line ends in `· u undo`.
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

    pub fn confirmation(text: impl Into<String>) -> Self {
        Self::with(Severity::Confirmation, text)
    }

    /// The same message, ending in the `u undo` hint.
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

/// A status line without a width limit (see [`fit_status_line`]).
#[cfg(test)]
pub fn render_status_line(msg: &StatusMessage, color: bool) -> String {
    fit_status_line(msg, usize::MAX, color)
}

/// Render a status line fitted to `width` columns. Each severity has its own mark as well as
/// its own colour, so the meaning survives without colour: an information's own glyph (`✓`,
/// `▶`), `⚠` for warnings, `error:` for errors and `?` for a question waiting for its answer.
/// The sentence is cut with `…` where needed, while its mark and the `u undo` hint stay.
pub fn fit_status_line(msg: &StatusMessage, width: usize, color: bool) -> String {
    let text = sanitize_display_text(&msg.text);
    let (mark, paint, sentence): (String, Paint, &str) = match msg.severity {
        Severity::Information => match text.split_once(' ') {
            Some((glyph, rest)) if !glyph.chars().any(char::is_alphanumeric) => {
                (glyph.to_string(), style::green, rest)
            }
            _ => (String::new(), style::green, text.as_str()),
        },
        Severity::Warning => ("⚠".into(), style::amber, text.as_str()),
        Severity::Error => ("error:".into(), style::red, text.as_str()),
        Severity::Confirmation => ("?".into(), style::cyan, text.as_str()),
    };
    const UNDO: &str = " · u undo";
    let hint_width = if msg.undo { display_width(UNDO) } else { 0 };
    let mark_width = if mark.is_empty() {
        0
    } else {
        display_width(&mark) + 1
    };
    let room = width.saturating_sub(2 + mark_width + hint_width);
    let sentence = fit_width(sentence, room);
    // Only the mark is coloured; the sentence keeps the default foreground (see `style`).
    let sentence = match msg.severity {
        Severity::Confirmation => style::white_bold(color, &sentence),
        _ => style::muted(color, &sentence),
    };
    let mut line = String::from("  ");
    if !mark.is_empty() {
        line.push_str(&paint(color, &mark));
        line.push(' ');
    }
    line.push_str(&sentence);
    if msg.undo {
        // As in the key-hint bars: the key in the default foreground, the rest faint.
        line.push_str(&style::dim(color, " · "));
        line.push('u');
        line.push_str(&style::dim(color, " undo"));
    }
    line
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
    const KEYS: &str = "Enter save · Esc cancel";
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
        line.push_str(&style::dim(color, KEYS));
    }
    line
}

/// What the Today view lists: the ready tasks in their order, how many more are waiting, the
/// scope label, the selected row (none for the static list), whether rows name their project,
/// the status line, how many task rows fit, whether the selected task shows its details, and a
/// line being typed in place of the key hints.
#[derive(Debug, Clone, Copy, Default)]
pub struct TodayView<'a> {
    pub tasks: &'a [TwTask],
    pub waiting_count: usize,
    pub scope: &'a str,
    pub selected: Option<usize>,
    pub show_project: bool,
    pub status: Option<&'a StatusMessage>,
    pub viewport_rows: usize,
    pub details: bool,
    pub prompt: Option<PromptLine<'a>>,
}

/// The first row of Today and Triage: the view's name, `[scope]` and `meta`, fitted to `width` by
/// leaving out the meta, then the scope.
fn view_title(
    (name, paint): (&str, Paint),
    scope: &str,
    meta: &str,
    width: usize,
    color: bool,
) -> String {
    let scope = format!("[{scope}]");
    let fits = |parts: &[&str]| display_width(&parts.join(" ")) <= width;
    let mut row = paint(color, name);
    if fits(&[name, &scope]) || fits(&[name, &scope, meta]) {
        row.push(' ');
        row.push_str(&style::purple(color, &scope));
        if fits(&[name, &scope, meta]) {
            row.push(' ');
            row.push_str(&style::dim(color, meta));
        }
    }
    row
}

/// The `#7` (or `[1a2b3c4d]` without a working ID) a row starts with.
fn id_badge(task: &TwTask) -> String {
    task.id
        .filter(|id| *id > 0)
        .map(|id| format!("#{id}"))
        .unwrap_or_else(|| format!("[{}]", sanitize_display_text(short_id(&task.uuid))))
}

/// The pills after a task's title in Today: project (in an all-project list), due date,
/// priority, staleness and up to three tags.
fn today_pills(task: &TwTask, show_project: bool, now: DateTime<Local>) -> Vec<(String, Paint)> {
    let mut pills: Vec<(String, Paint)> = Vec::new();
    if show_project && let Some(p) = task.project.as_deref() {
        pills.push((format!("proj:{}", sanitize_display_text(p)), style::purple));
    }
    if let Some(due) = task.due_iso() {
        let pill = sanitize_display_text(&format_due_pill(&due, now));
        if task.is_overdue_at(now.into()) {
            pills.push((format!("overdue:{pill}"), style::red));
        } else {
            pills.push((format!("due:{pill}"), style::cyan));
        }
    }
    if let Some(prio) = task.priority.as_deref() {
        let paint: Paint = match prio {
            "H" => style::red,
            "M" => style::amber,
            _ => style::dim,
        };
        pills.push((format!("P:{}", sanitize_display_text(prio)), paint));
    }
    if let Some(stale) = task.untouched_days(now.into()).filter(|&d| d >= 14) {
        pills.push((format!("{stale}d stale"), style::amber));
    }
    for t in task.tags.iter().take(3) {
        pills.push((format!("#{}", sanitize_display_text(t)), style::muted));
    }
    if let Some(link) = task.issue_links().first() {
        pills.push((
            format!("↗ {}", sanitize_display_text(link.label())),
            style::cyan,
        ));
    }
    pills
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
            runs.push(Run::words(url, style::dim).gap(2));
        }
        rows.extend(flow(
            &format!("{pad}{}", style::cyan(color, "↗ ")),
            &runs,
            indent,
            width,
            color,
        ));
    }
    rows
}

/// When something happened, from a local ISO time such as [`TwTask::start_iso`] gives: `today`
/// (or the time, `17:48`, with `time`), `Mon Dec 21` this year, `Dec 21 2025` before.
fn moment(iso: &str, now: DateTime<Local>, time: bool) -> String {
    let Ok(at) = NaiveDateTime::parse_from_str(iso, "%Y-%m-%dT%H:%M:%S") else {
        return sanitize_display_text(iso);
    };
    let today = now.date_naive();
    if at.date() == today {
        if time {
            at.format("%H:%M").to_string()
        } else {
            "today".into()
        }
    } else if at.year() == today.year() {
        at.format("%a %b %-d").to_string()
    } else {
        at.format("%b %-d %Y").to_string()
    }
}

/// The rows under the selected task when its details are open, indented by `indent`: every
/// note, then the tags the row had no room for, when it was added and since when it is active.
fn task_details(
    task: &TwTask,
    indent: usize,
    (width, now): (usize, DateTime<Local>),
    color: bool,
) -> Vec<String> {
    let pad = " ".repeat(indent);
    let mut rows = link_rows(task, &pad, width, color);
    for ann in &task.annotations {
        let note = sanitize_display_text(&ann.description);
        rows.extend(flow(
            &format!("{pad}{}", style::dim(color, "↳ ")),
            &[Run::words(&note, style::dim).gap(0)],
            indent + 2,
            width,
            color,
        ));
    }
    // The row shows up to three tags.
    let tags: Vec<String> = if task.tags.len() > 3 {
        task.tags
            .iter()
            .map(|t| format!("#{}", sanitize_display_text(t)))
            .collect()
    } else {
        Vec::new()
    };
    let mut facts: Vec<String> = Vec::new();
    if task.annotations.is_empty() {
        facts.push("no notes".into());
    }
    if let Some(entry) = task.entry_iso() {
        facts.push(format!("added {}", moment(&entry, now, false)));
    }
    if let Some(start) = task.start_iso().filter(|_| task.is_active()) {
        facts.push(format!("active since {}", moment(&start, now, true)));
    }
    let facts = facts.join(" · ");
    let mut runs: Vec<Run<'_>> = tags.iter().map(|t| Run::pill(t, style::muted)).collect();
    if !facts.is_empty() {
        runs.push(Run::words(&facts, style::dim).gap(2));
    }
    if let Some(first) = runs.first_mut() {
        first.gap = 0;
        rows.extend(flow(&pad, &runs, indent, width, color));
    }
    rows
}

/// The daily focus view for `taskvoice today` / `taskvoice focus`. With a selection it
/// shows at most `viewport_rows` tasks around it and a key-hint bar fitting `env.width` columns.
pub fn render_today_frame(view: &TodayView<'_>, env: RenderEnv) -> Vec<String> {
    render_today_selection(view, env).lines
}

/// The Today frame with explicit card boundaries for the interactive renderer.
///
/// The selected row is drawn in reverse video and an active task in bold with a green `▶`, so
/// the two never look alike; without colour the selection is marked with `>` instead of `▸`.
pub fn render_today_selection(view: &TodayView<'_>, env: RenderEnv) -> SelectionFrame {
    let TodayView {
        tasks,
        waiting_count,
        scope,
        selected,
        show_project,
        status: status_msg,
        viewport_rows,
        details,
        prompt,
    } = *view;
    let RenderEnv {
        now, width, color, ..
    } = env;
    // The interactive view wraps long rows under their own text; the printed list keeps one
    // row per task for scripts.
    let interactive = selected.is_some();
    let row_width = if interactive { width } else { usize::MAX };
    let mut lines = Vec::new();
    let safe_scope = sanitize_display_text(scope);
    let active_count = tasks.iter().filter(|t| t.is_active()).count();
    let mut meta = format!("· {} ready", tasks.len());
    if active_count > 0 {
        meta.push_str(&format!(" · {active_count} active"));
    }
    if waiting_count > 0 {
        meta.push_str(&format!(" · {waiting_count} waiting"));
    }
    lines.push(view_title(
        ("◆ taskvoice today", style::cyan),
        &safe_scope,
        &meta,
        row_width,
        color,
    ));

    let status = lines.len()..lines.len() + usize::from(status_msg.is_some());
    if let Some(msg) = status_msg {
        lines.push(fit_status_line(msg, row_width, color));
    }

    lines.push(String::new());

    let mut cards = Vec::new();
    let (win_start, win_end) = match selected {
        Some(sel) => viewport_window(tasks.len(), sel, Some(viewport_rows)),
        None => (0, tasks.len()),
    };
    if tasks.is_empty() {
        // A card of its own, so the screen still takes `u` once the last task is gone.
        let start = lines.len();
        lines.push(format!(
            "  {}",
            style::muted(color, "All clear — no ready tasks in this scope.")
        ));
        cards.push(start..lines.len());
    } else {
        if win_start > 0 {
            lines.push(format!(
                "  {}",
                style::dim(color, &format!("↑ {win_start} more above"))
            ));
        }

        for (idx, task) in tasks.iter().enumerate().take(win_end).skip(win_start) {
            let is_sel = selected == Some(idx);
            let active = task.is_active();
            let pointer = match (is_sel, color) {
                (true, true) => style::cyan(color, "▸"),
                (true, false) => ">".to_string(),
                (false, _) => " ".to_string(),
            };
            let active_mark = if active {
                style::green(color, "▶ ")
            } else {
                "  ".to_string()
            };
            let id_col = format!("{:<4}", id_badge(task));
            let id_styled = if active {
                style::green(color, &id_col)
            } else if task.is_overdue_at(now.into()) {
                style::red(color, &id_col)
            } else {
                style::cyan(color, &id_col)
            };

            let desc = sanitize_display_text(&task.description);
            let desc_paint: Paint = match (is_sel, active) {
                (true, true) => style::selected_bold,
                (true, false) => style::selected,
                (false, true) => style::white_bold,
                (false, false) => plain,
            };

            let pills = today_pills(task, show_project, now);
            let lead = format!("{pointer} {active_mark}{id_styled} ");
            let mut runs = vec![if interactive {
                Run::words(&desc, desc_paint).gap(0)
            } else {
                Run::pill(&desc, desc_paint).gap(0)
            }];
            runs.extend(pills.iter().map(|(text, paint)| Run::pill(text, *paint)));
            let start = lines.len();
            let indent = display_width(&lead);
            lines.extend(flow(&lead, &runs, indent, row_width, color));
            if is_sel && details {
                lines.extend(task_details(task, indent, (row_width, now), color));
            }
            cards.push(start..lines.len());
        }

        if win_end < tasks.len() {
            lines.push(format!(
                "  {}",
                style::dim(color, &format!("↓ {} more below", tasks.len() - win_end))
            ));
        }
    }

    lines.push(String::new());
    match prompt {
        Some(prompt) => lines.push(render_prompt_line(prompt, width, color)),
        None => {
            let hints = [
                KeyHint::new("[↑/↓] select", 1),
                KeyHint::new("[s] start/stop", 2).or_short("[s] start"),
                KeyHint::new("[d] done", ESSENTIAL).or_short("d done"),
                KeyHint::new("[w] wait +7d", 3).or_short("[w] wait"),
                KeyHint::new("[a] note", 4),
                KeyHint::new("[p] priority", 6),
                KeyHint::new("[e] edit", 7),
                KeyHint::new("[x] delete", 5).or_short("[x] del"),
                KeyHint::new("[?] help", ESSENTIAL).or_short("? help"),
                KeyHint::new("[q] quit", ESSENTIAL).or_short("q quit"),
            ];
            lines.push(render_key_hints(&hints, width, color));
        }
    }
    SelectionFrame {
        lines,
        cards,
        fields: Vec::new(),
        first: win_start,
        selected: selected.unwrap_or(0),
        total: tasks.len(),
        status,
        enabled: selected.is_some(),
    }
}

/// Where Triage's details start; the task's own rows wrap back to here.
const TRIAGE_INDENT: usize = 6;

/// What Triage shows: the stale tasks one card at a time, the card at `index` (`tasks.len()`
/// for the card after the last one), the scope label, the status line and a line being typed in
/// place of the key hints.
#[derive(Debug, Clone, Copy)]
pub struct TriageView<'a> {
    pub tasks: &'a [TwTask],
    pub index: usize,
    pub scope: &'a str,
    pub status: Option<&'a StatusMessage>,
    pub prompt: Option<PromptLine<'a>>,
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
        prompt,
    } = *view;
    let RenderEnv {
        now, width, color, ..
    } = env;
    let total = tasks.len();
    let mut lines = Vec::new();
    let safe_scope = sanitize_display_text(scope);
    let position = if index < total {
        format!("· {}/{total}", index + 1)
    } else {
        format!("· {total}/{total}")
    };
    lines.push(view_title(
        ("◆ taskvoice triage", style::amber),
        &safe_scope,
        &position,
        width,
        color,
    ));
    let status = lines.len()..lines.len() + usize::from(status_msg.is_some());
    if let Some(msg) = status_msg {
        lines.push(fit_status_line(msg, width, color));
    }
    lines.push(String::new());

    let start = lines.len();
    let Some(task) = tasks.get(index) else {
        lines.extend(flow(
            &format!("  {} ", style::green(color, "✓")),
            &[Run::words(
                "That was the last stale task. Press Enter or q to finish.",
                style::muted,
            )
            .gap(0)],
            4,
            width,
            color,
        ));
        let end = lines.len();
        lines.push(String::new());
        let hints = [
            KeyHint::new("[Enter] finish", ESSENTIAL).or_short("Enter finish"),
            KeyHint::new("[k] back", 1),
            KeyHint::new("[u] undo", 2),
            KeyHint::new("[?] help", 3),
        ];
        lines.push(render_key_hints(&hints, width, color));
        let last = total.saturating_sub(1);
        return SelectionFrame {
            lines,
            cards: std::iter::once(start..end).collect(),
            fields: Vec::new(),
            first: last,
            selected: last,
            total,
            status,
            enabled: true,
        };
    };
    let desc = sanitize_display_text(&task.description);
    lines.extend(flow(
        &format!("  {}  ", style::cyan(color, &id_badge(task))),
        &[Run::words(&desc, style::white_bold).gap(0)],
        TRIAGE_INDENT,
        width,
        color,
    ));

    let mut pills: Vec<(String, Paint)> = Vec::new();
    if !matches!(task.status.as_str(), "pending" | "waiting") {
        pills.push((sanitize_display_text(&task.status), style::green));
    }
    if task.is_active() {
        pills.push(("▶ active".into(), style::green));
    }
    if let Some(p) = task.project.as_deref() {
        pills.push((format!("proj:{}", sanitize_display_text(p)), style::purple));
    }
    if let Some(days) = task.untouched_days(now.into()) {
        pills.push((format!("untouched {days}d"), style::amber));
    }
    if let Some(due) = task.due_iso() {
        let pill = sanitize_display_text(&format_due_pill(&due, now));
        if task.is_overdue_at(now.into()) {
            pills.push((format!("overdue:{pill}"), style::red));
        } else {
            pills.push((format!("due:{pill}"), style::cyan));
        }
    }
    if let Some(wait) = task.wait_iso().filter(|_| task.is_waiting_at(now.into())) {
        let pill = sanitize_display_text(&format_due_pill(&wait, now));
        pills.push((format!("wait:{pill}"), style::dim));
    }
    if let Some(prio) = task.priority.as_deref() {
        pills.push((format!("P:{}", sanitize_display_text(prio)), style::muted));
    }
    for t in &task.tags {
        pills.push((format!("#{}", sanitize_display_text(t)), style::muted));
    }
    let pad = " ".repeat(TRIAGE_INDENT);
    if !pills.is_empty() {
        let runs: Vec<Run<'_>> = pills
            .iter()
            .map(|(text, paint)| Run::pill(text, *paint))
            .collect();
        lines.extend(flow(&pad, &runs, TRIAGE_INDENT, width, color));
    }

    lines.extend(link_rows(task, &pad, width, color));
    for ann in task.annotations.iter().rev().take(2).rev() {
        let note = sanitize_display_text(&ann.description);
        lines.extend(flow(
            &format!("{pad}{}", style::dim(color, "↳ ")),
            &[Run::words(&note, style::dim).gap(0)],
            TRIAGE_INDENT + 2,
            width,
            color,
        ));
    }

    let end = lines.len();
    lines.push(String::new());
    match prompt {
        Some(prompt) => lines.push(render_prompt_line(prompt, width, color)),
        None => {
            let hints = [
                KeyHint::new("[d] done", ESSENTIAL).or_short("d done"),
                KeyHint::new("[n] keep", ESSENTIAL).or_short("n keep"),
                KeyHint::new("[w] wait +7d", 2).or_short("[w] +7d"),
                KeyHint::new("[W] wait +30d", 5).or_short("[W] +30d"),
                KeyHint::new("[p] priority", 4).or_short("[p] prio"),
                KeyHint::new("[x] delete", 3).or_short("[x] del"),
                KeyHint::new("[?] help", 1),
                KeyHint::new("[q] quit", ESSENTIAL).or_short("q quit"),
            ];
            lines.push(render_key_hints(&hints, width, color));
        }
    }
    SelectionFrame {
        lines,
        cards: std::iter::once(start..end).collect(),
        fields: Vec::new(),
        first: index,
        selected: index,
        total,
        status,
        enabled: true,
    }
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
        "_Completed: {} · Findings (+{}): {} · Active: {} · Open ready: {} · Stale (≥14d): {}_",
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
                .map(|s| s.get(..10).unwrap_or(&s).to_string())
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
                .map(|s| s.get(..10).unwrap_or(&s).to_string())
                .unwrap_or_default();
            out.push(format!(
                "- `{date}` {}",
                sanitize_display_text(&t.description)
            ));
        }
    }

    out.join("\n")
}
