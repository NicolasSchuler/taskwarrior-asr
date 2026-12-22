//! The task lists: the `findings` table, the interactive `today` and `triage` views with their
//! status line, and the `digest` report.

use super::RenderEnv;
use super::hints::{ESSENTIAL, KeyHint, render_key_hints};
use super::stepper::Paint;
use super::text::{Run, display_width, flow, highlight_matches, plain, viewport_window};
use crate::domain::TwTask;
use crate::taskwarrior::{format_due_pill, short_id};
use crate::text::search::SearchQuery;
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
/// annotations are shown bold and underlined.
pub fn render_findings_table(
    findings: &[TwTask],
    scope: &str,
    finding_tag: &str,
    show_project: bool,
    verbose: bool,
    query: Option<&SearchQuery>,
    color: bool,
) -> String {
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
        let proj_col = if show_project {
            let p = sanitize_display_text(f.project.as_deref().unwrap_or("-"));
            format!("  {}", style::purple(color, &format!("{p:<14}")))
        } else {
            String::new()
        };
        let extra_tags: Vec<String> = f
            .tags
            .iter()
            .filter(|t| t.as_str() != finding_tag)
            .map(|t| style::muted(color, &format!("#{}", sanitize_display_text(t))))
            .collect();
        let tags_str = if extra_tags.is_empty() {
            String::new()
        } else {
            format!("  {}", extra_tags.join("  "))
        };
        lines.push(format!(
            "  {}{proj_col}  {}{tags_str}",
            style::dim(color, &date),
            highlight_matches(color, &sanitize_display_text(&f.description), query, plain)
        ));

        if verbose && !f.annotations.is_empty() {
            for ann in &f.annotations {
                let text = format!("    ↳ {}", sanitize_display_text(&ann.description));
                let base = if text.starts_with("    ↳ git:") {
                    style::cyan
                } else {
                    style::dim
                };
                lines.push(highlight_matches(color, &text, query, base));
            }
        }
    }

    lines.join("\n")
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

    fn with(severity: Severity, text: impl Into<String>) -> Self {
        Self {
            severity,
            text: text.into(),
        }
    }
}

/// Render a status line. Each severity has its own prefix as well as its own colour, so the
/// meaning survives without colour: information as is, `⚠` for warnings, `error:` for errors
/// and `?` for a question waiting for its answer.
pub fn render_status_line(msg: &StatusMessage, color: bool) -> String {
    let text = sanitize_display_text(&msg.text);
    // Only the mark is coloured; the sentence keeps the default foreground (see `style`).
    let (mark, text) = match msg.severity {
        Severity::Information => match text.split_once(' ') {
            Some((glyph, rest)) if !glyph.chars().any(char::is_alphanumeric) => {
                (style::green(color, glyph), style::muted(color, rest))
            }
            _ => (String::new(), style::muted(color, &text)),
        },
        Severity::Warning => (style::amber(color, "⚠"), style::muted(color, &text)),
        Severity::Error => (style::red(color, "error:"), style::muted(color, &text)),
        Severity::Confirmation => (style::cyan(color, "?"), style::white_bold(color, &text)),
    };
    if mark.is_empty() {
        format!("  {text}")
    } else {
        format!("  {mark} {text}")
    }
}

/// What the Today view lists: the ready tasks in their order, how many more are waiting, the
/// scope label, the selected row (none for the static list), whether rows name their project,
/// the status line, and how many task rows fit.
#[derive(Debug, Clone, Copy)]
pub struct TodayView<'a> {
    pub tasks: &'a [TwTask],
    pub waiting_count: usize,
    pub scope: &'a str,
    pub selected: Option<usize>,
    pub show_project: bool,
    pub status: Option<&'a StatusMessage>,
    pub viewport_rows: usize,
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

/// The daily focus view for `taskvoice today` / `taskvoice focus`. With a selection it
/// shows at most `viewport_rows` tasks around it and a key-hint bar fitting `env.width` columns.
pub fn render_today_frame(view: &TodayView<'_>, env: RenderEnv) -> Vec<String> {
    render_today_selection(view, env).lines
}

/// The Today frame with explicit card boundaries for the interactive renderer.
pub fn render_today_selection(view: &TodayView<'_>, env: RenderEnv) -> SelectionFrame {
    let TodayView {
        tasks,
        waiting_count,
        scope,
        selected,
        show_project,
        status: status_msg,
        viewport_rows,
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

    let status = status_msg.map(|_| lines.len());
    if let Some(msg) = status_msg {
        lines.push(render_status_line(msg, color));
    }

    lines.push(String::new());

    let mut cards = Vec::new();
    let (win_start, win_end) = match selected {
        Some(sel) => viewport_window(tasks.len(), sel, Some(viewport_rows)),
        None => (0, tasks.len()),
    };
    if tasks.is_empty() {
        lines.push(format!(
            "  {}",
            style::muted(color, "All clear — no ready tasks in this scope.")
        ));
    } else {
        if win_start > 0 {
            lines.push(format!(
                "  {}",
                style::dim(color, &format!("↑ {win_start} more above"))
            ));
        }

        for (idx, task) in tasks.iter().enumerate().take(win_end).skip(win_start) {
            let is_sel = selected == Some(idx);
            let pointer = if is_sel {
                style::cyan(color, "▸")
            } else {
                " ".to_string()
            };
            let active_mark = if task.is_active() {
                style::green(color, "▶ ")
            } else {
                "  ".to_string()
            };
            let id_col = task
                .id
                .map(|id| format!("#{id:<3}"))
                .unwrap_or_else(|| format!("[{}]", sanitize_display_text(short_id(&task.uuid))));
            let id_styled = if task.is_active() {
                style::green(color, &id_col)
            } else if task.is_overdue_at(now.into()) {
                style::red(color, &id_col)
            } else {
                style::cyan(color, &id_col)
            };

            let desc = sanitize_display_text(&task.description);
            let desc_paint: Paint = if is_sel || task.is_active() {
                style::white_bold
            } else {
                plain
            };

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

            let lead = format!("{pointer} {active_mark}{id_styled} ");
            let mut runs = vec![if interactive {
                Run::words(&desc, desc_paint).gap(0)
            } else {
                Run::pill(&desc, desc_paint).gap(0)
            }];
            runs.extend(pills.iter().map(|(text, paint)| Run::pill(text, *paint)));
            let start = lines.len();
            lines.extend(flow(&lead, &runs, display_width(&lead), row_width, color));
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
    let hints = [
        KeyHint::new("[↑/↓] select", 1),
        KeyHint::new("[s] start/stop", 2),
        KeyHint::new("[d] done", ESSENTIAL).or_short("d done"),
        KeyHint::new("[w] wait +7d", 3).or_short("[w] wait"),
        KeyHint::new("[a] note", 4),
        KeyHint::new("[x] del", 5),
        KeyHint::new("[q] quit", ESSENTIAL).or_short("q quit"),
    ];
    lines.push(render_key_hints(&hints, width, color));
    SelectionFrame {
        lines,
        cards,
        first: win_start,
        selected: selected.unwrap_or(0),
        total: tasks.len(),
        status,
        enabled: selected.is_some(),
    }
}

/// Where Triage's details start; the task's own rows wrap back to here.
const TRIAGE_INDENT: usize = 6;

/// The one-task-at-a-time view for `taskvoice triage` (task `index` of `total`), with a
/// key-hint bar fitting `env.width` columns.
#[cfg(test)]
pub fn render_triage_frame(
    task: &TwTask,
    index: usize,
    total: usize,
    scope: &str,
    status_msg: Option<&StatusMessage>,
    env: RenderEnv,
) -> Vec<String> {
    render_triage_selection(task, index, total, scope, status_msg, env).lines
}

/// The Triage frame with explicit card boundaries for the interactive renderer.
pub fn render_triage_selection(
    task: &TwTask,
    index: usize,
    total: usize,
    scope: &str,
    status_msg: Option<&StatusMessage>,
    env: RenderEnv,
) -> SelectionFrame {
    let RenderEnv {
        now, width, color, ..
    } = env;
    let mut lines = Vec::new();
    let safe_scope = sanitize_display_text(scope);
    lines.push(view_title(
        ("◆ taskvoice triage", style::amber),
        &safe_scope,
        &format!("· {}/{total}", index + 1),
        width,
        color,
    ));
    let status = status_msg.map(|_| lines.len());
    if let Some(msg) = status_msg {
        lines.push(render_status_line(msg, color));
    }
    lines.push(String::new());

    let start = lines.len();
    let id_badge = task
        .id
        .map(|id| format!("#{id}"))
        .unwrap_or_else(|| format!("[{}]", sanitize_display_text(short_id(&task.uuid))));
    let desc = sanitize_display_text(&task.description);
    lines.extend(flow(
        &format!("  {}  ", style::cyan(color, &id_badge)),
        &[Run::words(&desc, style::white_bold).gap(0)],
        TRIAGE_INDENT,
        width,
        color,
    ));

    let mut pills: Vec<(String, Paint)> = Vec::new();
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

    for ann in task.annotations.iter().take(2) {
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
    let hints = [
        KeyHint::new("[d] done", ESSENTIAL).or_short("d done"),
        KeyHint::new("[w] wait +7d", 1).or_short("[w] +7d"),
        KeyHint::new("[W] wait +30d", 4).or_short("[W] +30d"),
        KeyHint::new("[p] promote P:H", 3).or_short("[p] P:H"),
        KeyHint::new("[k] keep", ESSENTIAL).or_short("k keep"),
        KeyHint::new("[x] drop", 2),
        KeyHint::new("[q] quit", ESSENTIAL).or_short("q quit"),
    ];
    lines.push(render_key_hints(&hints, width, color));
    SelectionFrame {
        lines,
        cards: std::iter::once(start..end).collect(),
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
