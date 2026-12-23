//! The Today list in its two forms: the interactive view, which groups the tasks by when they are
//! due and gives each one row with aligned columns, and the printed list, which keeps one row per
//! task in the order it is given.

use std::ops::Range;

use chrono::{DateTime, Local, NaiveTime};

use super::{
    ESSENTIAL, Footer, KeyHint, Paint, Run, StatusMessage, fact_rows, flow, footer_rows, id_badge,
    link_rows, moment, note_rows, render_key_hints, status_rows, tag_labels, task_facts,
    view_title,
};
use crate::domain::{TwTask, parse_tw_utc};
use crate::taskwarrior::format_due_pill;
use crate::ui::renderer::SelectionFrame;
use crate::ui::views::{RenderEnv, display_width, fit_width, plain, wrap_prose};
use crate::ui::{sanitize_display_text, style};

/// The groups of the Today view, in the order it shows them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::ui::views) enum TodayGroup {
    Active,
    /// Due before now, also earlier today.
    Overdue,
    /// Due later today.
    Today,
    /// Due tomorrow or on one of the six days after it.
    NextSevenDays,
    Later,
    NoDate,
}

impl TodayGroup {
    pub(in crate::ui::views) fn of(task: &TwTask, now: DateTime<Local>) -> Self {
        if task.is_active() {
            return Self::Active;
        }
        let Some(due) = due_at(task) else {
            return Self::NoDate;
        };
        if task.is_overdue_at(now.into()) {
            return Self::Overdue;
        }
        match (due.date_naive() - now.date_naive()).num_days() {
            ..=0 => Self::Today,
            1..=7 => Self::NextSevenDays,
            _ => Self::Later,
        }
    }

    fn heading(self, color: bool) -> String {
        let (name, paint): (&str, Paint) = match self {
            Self::Active => ("Active", style::green),
            Self::Overdue => ("Overdue", style::red),
            Self::Today => ("Today", style::white_bold),
            Self::NextSevenDays => ("Next 7 days", style::white_bold),
            Self::Later => ("Later", style::white_bold),
            Self::NoDate => ("No date", style::white_bold),
        };
        format!("  {}", paint(color, name))
    }
}

fn due_at(task: &TwTask) -> Option<DateTime<Local>> {
    let due = parse_tw_utc(task.due.as_deref()?)?;
    Some(due.with_timezone(&Local))
}

/// Put `tasks` in the order the Today view shows them: group by group, in a group by due date and
/// then by urgency. Tasks that are equal in all of this keep their order. The groups follow the
/// due dates, so the order stays right while time passes and a task becomes overdue.
pub fn arrange_today(tasks: &mut [TwTask], now: DateTime<Local>) {
    let urgency = |task: &TwTask| task.urgency.unwrap_or_default();
    tasks.sort_by(|a, b| urgency(b).total_cmp(&urgency(a)));
    tasks.sort_by_cached_key(|task| {
        let due = due_at(task);
        (TodayGroup::of(task, now), due.is_none(), due)
    });
}

/// What the interactive Today view shows: the ready tasks in the order of [`arrange_today`], how
/// many more are waiting, the scope label, the selected task, whether the list spans projects, the
/// status line, the rows of the terminal, whether the selected task shows its details, and what
/// the bottom of the screen shows.
#[derive(Debug, Clone, Copy, Default)]
pub struct TodayView<'a> {
    pub tasks: &'a [TwTask],
    pub waiting_count: usize,
    pub scope: &'a str,
    pub selected: usize,
    pub show_project: bool,
    pub status: Option<&'a StatusMessage>,
    pub rows: usize,
    pub details: bool,
    pub footer: Footer<'a>,
}

/// Below this many columns the rows leave out what only helps (how long an undated task has been
/// untouched, for how long an active one has been running) and write dates shorter, so the title
/// keeps some room.
const COMPACT_COLUMNS: usize = 72;

/// The widest title column: in a wide window the dates stay close to the titles they belong to.
const MAX_TITLE_COLUMNS: usize = 60;

/// The fewest columns a title gets before the row gives up its project, then its priority.
const MIN_TITLE_COLUMNS: usize = 8;

/// The pointer and the space around it, before the task's number.
const POINTER_COLUMNS: usize = 3;

/// One task as the pieces of its row.
struct Cells {
    id: String,
    title: String,
    /// How long an active task has been running (`▶ 1h 20m`).
    running: String,
    project: String,
    /// The due date, or how long a task without one has been untouched.
    date: String,
    dated: bool,
    overdue: bool,
    priority: String,
}

impl Cells {
    fn new(task: &TwTask, show_project: bool, now: DateTime<Local>, compact: bool) -> Self {
        let due = due_at(task);
        let untouched = || {
            task.untouched_days(now.into())
                .filter(|&days| days >= 14 && !compact && !task.is_active())
                .map_or_else(String::new, |days| format!("untouched {days} days"))
        };
        Self {
            id: id_badge(task),
            title: sanitize_display_text(&task.description),
            running: running_time(task, now).map_or_else(String::new, |time| {
                if compact {
                    "▶".into()
                } else {
                    format!("▶ {time}")
                }
            }),
            project: if show_project {
                sanitize_display_text(task.project.as_deref().unwrap_or_default())
            } else {
                String::new()
            },
            date: due.map_or_else(untouched, |due| day_text(due, now, compact)),
            dated: due.is_some(),
            overdue: task.is_overdue_at(now.into()),
            priority: fit_width(
                &sanitize_display_text(task.priority.as_deref().unwrap_or_default()),
                6,
            ),
        }
    }
}

/// The columns of the list. They come from every task, not only the visible ones, so nothing
/// moves sideways while the list scrolls.
struct Columns {
    id: usize,
    title: usize,
    project: usize,
    date: usize,
    /// Maximum width allowed for the date column (0 drops dates on ultra-narrow screens).
    date_room: usize,
    priority: usize,
    /// Before the priority.
    gap: usize,
}

impl Columns {
    fn of(cells: &[Cells], width: usize) -> Self {
        let widest = |text: fn(&Cells) -> &str| {
            let widths = cells.iter().map(|cells| display_width(text(cells)));
            widths.max().unwrap_or(0)
        };
        let mut priority = widest(|cells| &cells.priority);
        // "untouched 25 days" may run on below the priorities, where its own row has none.
        let mut date = widest(|cells| {
            if cells.dated || !cells.priority.is_empty() {
                &cells.date
            } else {
                ""
            }
        });
        let mut any_date = widest(|cells| &cells.date);
        let mut gap = match date {
            0 => 0,
            _ if width < COMPACT_COLUMNS => 2,
            _ => 3,
        };
        let mut project = widest(|cells| &cells.project).min(width / 6);
        let id = widest(|cells| &cells.id);
        let room = |project: usize, date: usize, any_date: usize, gap: usize, priority: usize| {
            let right = (date + after(gap, priority)).max(any_date);
            width.saturating_sub(POINTER_COLUMNS + id + 2 + after(2, project) + after(2, right))
        };
        if room(project, date, any_date, gap, priority) < MIN_TITLE_COLUMNS {
            project = 0;
        }
        if room(project, date, any_date, gap, priority) < MIN_TITLE_COLUMNS {
            priority = 0;
            gap = 0;
        }
        // Only shrink or drop dates when keeping them intact would leave no column for the title
        // and overflow `width`.
        let base_room = width.saturating_sub(POINTER_COLUMNS + id + 2);
        let mut date_room = any_date;
        if any_date > 0 && base_room < 1 + after(2, any_date) {
            let max_date = base_room.saturating_sub(3);
            if max_date < 4 {
                date = 0;
                any_date = 0;
                date_room = 0;
            } else {
                date = date.min(max_date);
                any_date = any_date.min(max_date);
                date_room = max_date;
            }
        }
        let avail_title = room(project, date, any_date, gap, priority).clamp(1, MAX_TITLE_COLUMNS);
        let title = cells
            .iter()
            .map(|cells| display_width(&cells.title) + after(2, display_width(&cells.running)))
            .max()
            .unwrap_or(0)
            .min(avail_title);
        Self {
            id,
            title,
            project,
            date,
            date_room,
            priority,
            gap,
        }
    }
}

/// The columns something `width` wide takes after a `gap`: none when it is empty.
fn after(gap: usize, width: usize) -> usize {
    if width == 0 { 0 } else { gap + width }
}

/// `text`, already painted or not, followed by spaces up to `width` columns.
fn padded(text: &str, width: usize) -> String {
    let fill = width.saturating_sub(display_width(text));
    format!("{text}{}", " ".repeat(fill))
}

/// A task's row, and whether its title had to be cut.
fn task_row(cells: &Cells, columns: &Columns, selected: bool, color: bool) -> (String, bool) {
    let pointer = match (selected, color) {
        (true, true) => style::white_bold(color, "▸"),
        (true, false) => ">".to_string(),
        (false, _) => " ".to_string(),
    };
    let active = !cells.running.is_empty();
    let title_paint: Paint = match (selected, active) {
        (true, true) => style::selected_bold,
        (true, false) => style::selected,
        (false, true) => style::white_bold,
        (false, false) => plain,
    };
    // Fit the running badge only when room remains for at least one character of the title.
    let shown_running = if !active {
        ""
    } else if columns.title > after(2, display_width(&cells.running)) {
        cells.running.as_str()
    } else if columns.title > after(2, display_width("▶")) {
        "▶"
    } else {
        ""
    };
    let running = after(2, display_width(shown_running));
    let title = fit_width(&cells.title, columns.title.saturating_sub(running).max(1));
    let cut = title != cells.title;
    let mut cell = title_paint(color, &title);
    if !shown_running.is_empty() {
        cell.push_str("  ");
        cell.push_str(&style::green(color, shown_running));
    }
    let has_priority = columns.priority > 0 && !cells.priority.is_empty();
    let shown_date = if columns.date_room > 0 && !cells.date.is_empty() {
        fit_width(&cells.date, columns.date_room)
    } else {
        String::new()
    };
    let has_date = !shown_date.is_empty();
    let has_project = columns.project > 0 && !cells.project.is_empty();
    let has_after_title = has_project || has_date || has_priority;
    let title_cell = if has_after_title {
        padded(&cell, columns.title)
    } else {
        cell
    };
    let mut row = format!(
        "{pointer}  {}  {title_cell}",
        style::muted(color, &padded(&cells.id, columns.id)),
    );
    if columns.project > 0 && (has_project || has_date || has_priority) {
        let project = fit_width(&cells.project, columns.project);
        let fill = columns.project.saturating_sub(display_width(&project));
        row.push_str("  ");
        if !project.is_empty() {
            row.push_str(&style::muted(color, &project));
        }
        if has_date || has_priority {
            row.push_str(&" ".repeat(fill));
        }
    }
    if has_date || has_priority {
        let paint: Paint = if cells.overdue {
            style::red
        } else {
            style::muted
        };
        let fill = columns.date.saturating_sub(display_width(&shown_date));
        row.push_str("  ");
        if !shown_date.is_empty() {
            row.push_str(&paint(color, &shown_date));
        }
        if has_priority {
            row.push_str(&" ".repeat(fill + columns.gap));
            row.push_str(&style::muted(color, &cells.priority));
        }
    }
    (row, cut)
}

/// How long an active task has been running at `now`: `12m`, `1h 05m` or `3d 4h`.
fn running_time(task: &TwTask, now: DateTime<Local>) -> Option<String> {
    let start = parse_tw_utc(task.start.as_deref()?)?;
    let minutes = (now.with_timezone(&chrono::Utc) - start)
        .num_minutes()
        .max(0);
    Some(match minutes {
        0..60 => format!("{minutes}m"),
        60..1_440 => format!("{}h {:02}m", minutes / 60, minutes % 60),
        _ => format!("{}d {}h", minutes / 1_440, minutes % 1_440 / 60),
    })
}

/// A due date as the date column shows it: the word or weekday people would use for a day close
/// to `now`, else its date. The time is part of it only for today; the details have it always.
fn day_text(due: DateTime<Local>, now: DateTime<Local>, compact: bool) -> String {
    let days = (due.date_naive() - now.date_naive()).num_days();
    match days {
        0 if whole_day(due.time()) => "today".into(),
        0 if compact => due.format("%H:%M").to_string(),
        0 => due.format("today %H:%M").to_string(),
        1 => "tomorrow".into(),
        -1 => "yesterday".into(),
        2..=6 => due.format(if compact { "%a" } else { "%A" }).to_string(),
        ..=-365 | 365.. => due
            .format(if compact { "%b %Y" } else { "%b %-d %Y" })
            .to_string(),
        ..0 if compact => format!("{}d ago", -days),
        ..0 => format!("{} days ago", -days),
        _ => due
            .format(if compact { "%b %-d" } else { "%a %b %-d" })
            .to_string(),
    }
}

/// Whether a due time stands for its whole day: the first or the last second of it.
fn whole_day(time: NaiveTime) -> bool {
    time == NaiveTime::MIN || Some(time) == NaiveTime::from_hms_opt(23, 59, 59)
}

/// The tasks to show around `selected` in `room` rows, which also hold a scroll marker at each end
/// with more tasks beyond it. Each task takes one row, the selected one `selected_rows`; the first
/// task shown and every one that starts a group also bring a heading, so a heading never stands
/// alone at the end.
fn visible_tasks(
    groups: &[TodayGroup],
    selected: usize,
    selected_rows: usize,
    room: usize,
) -> Range<usize> {
    let mut window = selected..selected + 1;
    for markers in 0..=2 {
        window = tasks_around(
            groups,
            selected,
            selected_rows,
            room.saturating_sub(markers),
        );
        let needed = usize::from(window.start > 0) + usize::from(window.end < groups.len());
        if needed <= markers {
            break;
        }
    }
    window
}

fn tasks_around(
    groups: &[TodayGroup],
    selected: usize,
    selected_rows: usize,
    room: usize,
) -> Range<usize> {
    let mut window = selected..selected + 1;
    let mut used = 1 + selected_rows;
    let heading = |upper: usize| usize::from(groups[upper] != groups[upper + 1]);
    loop {
        let before = window.clone();
        if window.start > 0 {
            let rows = 1 + heading(window.start - 1);
            if used + rows <= room {
                window.start -= 1;
                used += rows;
            }
        }
        if window.end < groups.len() {
            let rows = 1 + heading(window.end - 1);
            if used + rows <= room {
                window.end += 1;
                used += rows;
            }
        }
        if window == before {
            return window;
        }
    }
}

/// The rows under the selected task when its details are open, indented by `indent`: the whole
/// title when its row had to `cut` it, what is known about the task, its issue links and every
/// note.
fn task_details(
    task: &TwTask,
    (indent, cut): (usize, bool),
    scope: &str,
    env: RenderEnv,
) -> Vec<String> {
    let RenderEnv {
        now, width, color, ..
    } = env;
    let pad = " ".repeat(indent);
    let mut rows = Vec::new();
    if cut {
        let title = sanitize_display_text(&task.description);
        let runs = [Run::words(&title, style::white_bold).gap(0)];
        rows.extend(flow(&pad, &runs, indent, width, color));
    }
    let mut facts = task_facts(task, scope, now);
    if let Some(entry) = task.entry_iso() {
        facts.push((
            format!("added {}", moment(&entry, now, false)),
            style::muted,
        ));
    }
    rows.extend(fact_rows(&facts, &tag_labels(task), indent, width, color));
    rows.extend(link_rows(task, &pad, width, color));
    for note in &task.annotations {
        rows.extend(note_rows(&note.description, indent, width, color));
    }
    if rows.is_empty() {
        rows.push(format!("{pad}{}", style::muted(color, "no details")));
    }
    rows
}

/// The interactive Today view, with explicit card boundaries for the renderer.
///
/// The selected title is drawn in reverse video and an active one in bold beside a green `▶`, so
/// the two never look alike; without colour the selection is marked with `>` instead of `▸`.
pub fn render_today_selection(view: &TodayView<'_>, env: RenderEnv) -> SelectionFrame {
    let TodayView {
        tasks,
        waiting_count,
        scope,
        selected,
        show_project,
        status: status_msg,
        rows,
        details,
        footer,
    } = *view;
    let RenderEnv {
        now, width, color, ..
    } = env;
    let mut facts = vec![format!("{} open", tasks.len())];
    if waiting_count > 0 {
        facts.push(format!("{waiting_count} waiting"));
    }
    let mut lines = vec![view_title(
        ("Today", style::cyan),
        scope,
        &facts,
        width,
        color,
    )];
    let status_lines = status_msg.map_or_else(Vec::new, |msg| status_rows(msg, width, color));
    let mut status = lines.len()..lines.len() + status_lines.len();
    lines.extend(status_lines);
    lines.push(String::new());

    let task = tasks.get(selected);
    let bottom = footer_rows(footer, task, today_keys(task, width, color), width, color);
    let mut cards = Vec::new();
    let mut first = 0;
    if let Some(task) = task {
        let cells: Vec<Cells> = tasks
            .iter()
            .map(|task| Cells::new(task, show_project, now, width < COMPACT_COLUMNS))
            .collect();
        let columns = Columns::of(&cells, width);
        let (selected_row, cut) = task_row(&cells[selected], &columns, true, color);
        let mut selected_rows = vec![selected_row];
        // What the rows drawn so far, a blank line, the bottom and the cursor's row leave.
        let room = rows.saturating_sub(lines.len() + 1 + bottom.len() + 1);
        if details {
            let indent = POINTER_COLUMNS + columns.id + 2;
            selected_rows.extend(task_details(task, (indent, cut), scope, env));
        }
        let groups: Vec<TodayGroup> = tasks.iter().map(|t| TodayGroup::of(t, now)).collect();
        let window = visible_tasks(&groups, selected, selected_rows.len(), room);
        if window.start > 0 {
            let above = format!("↑ {} more above", window.start);
            lines.push(format!("  {}", style::muted(color, &above)));
        }
        first = window.start;
        for at in window.clone() {
            let start = lines.len();
            if at == window.start || groups[at] != groups[at - 1] {
                lines.push(groups[at].heading(color));
            }
            if at == selected {
                lines.append(&mut selected_rows);
            } else {
                lines.push(task_row(&cells[at], &columns, false, color).0);
            }
            cards.push(start..lines.len());
        }
        if window.end < tasks.len() {
            let below = format!("↓ {} more below", tasks.len() - window.end);
            lines.push(format!("  {}", style::muted(color, &below)));
        }
    } else {
        // A card of its own, so the screen still takes `u` once the last task is gone.
        let start = lines.len();
        lines.extend(nothing_open(scope, show_project, width));
        cards.push(start..lines.len());
    }

    lines.push(String::new());
    if bottom.len() > 1 {
        // A small window keeps the status rows and the last one: here the question and its answers.
        status = lines.len()..lines.len() + 1;
    }
    lines.extend(bottom);
    SelectionFrame {
        lines,
        cards,
        fields: Vec::new(),
        first,
        selected,
        total: tasks.len(),
        unseen_note: String::new(),
        status,
        enabled: true,
    }
}

/// Today's key hints. The other keys, such as a note or another title, are under `?`.
fn today_keys(task: Option<&TwTask>, width: usize, color: bool) -> String {
    let help = if width >= 27 { ESSENTIAL } else { 1 };
    let hints = match task {
        Some(task) => vec![
            KeyHint::new("[Enter] details", 3),
            KeyHint::new(
                if task.is_active() {
                    "[s] stop"
                } else {
                    "[s] start"
                },
                1,
            ),
            KeyHint::new("[d] done", ESSENTIAL),
            KeyHint::new("[w] wait 7 days", 2).or_short("[w] wait"),
            KeyHint::new("[q] quit", ESSENTIAL),
            KeyHint::more(help),
        ],
        None => vec![
            KeyHint::new("[u] undo", 1),
            KeyHint::new("[q] quit", ESSENTIAL),
            KeyHint::more(help),
        ],
    };
    render_key_hints(&hints, width, color)
}

/// What Today says without an open task: that there is none in `scope`, and what to do next.
fn nothing_open(scope: &str, all_projects: bool, width: usize) -> Vec<String> {
    let (first, next) = if all_projects {
        (
            "No open tasks in any project.".to_string(),
            "Add one with `taskvoice add \"Send draft\"`.",
        )
    } else {
        (
            format!("No open tasks in {}.", sanitize_display_text(scope)),
            "Add one with `taskvoice add \"Send draft\"`, or see every project with \
             `taskvoice today --all`.",
        )
    };
    [first.as_str(), next]
        .iter()
        .flat_map(|text| {
            format!("  {}", wrap_prose(text, width, 2))
                .lines()
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The pills after a task's title in the printed list: project (in an all-project list), due
/// date, priority, staleness, up to three tags and the first issue link.
fn printed_pills(task: &TwTask, show_project: bool, now: DateTime<Local>) -> Vec<(String, Paint)> {
    let mut pills: Vec<(String, Paint)> = Vec::new();
    if show_project && let Some(p) = task.project.as_deref() {
        pills.push((format!("proj:{}", sanitize_display_text(p)), style::muted));
    }
    if let Some(due) = task.due_iso() {
        let pill = sanitize_display_text(&format_due_pill(&due, now));
        if task.is_overdue_at(now.into()) {
            pills.push((format!("overdue:{pill}"), style::red));
        } else {
            pills.push((format!("due:{pill}"), style::muted));
        }
    }
    if let Some(prio) = task.priority.as_deref() {
        pills.push((format!("P:{}", sanitize_display_text(prio)), style::muted));
    }
    if let Some(stale) = task.untouched_days(now.into()).filter(|&d| d >= 14) {
        pills.push((format!("untouched {stale} days"), style::muted));
    }
    for tag in tag_labels(task).into_iter().take(3) {
        pills.push((tag, style::muted));
    }
    if let Some(link) = task.issue_links().first() {
        pills.push((
            format!("↗ {}", sanitize_display_text(link.label())),
            style::muted,
        ));
    }
    pills
}

/// The printed list of `taskvoice today`, for scripts and redirected output: `tasks` in the order
/// they are given, one row each however long it is, `waiting` counted in the title.
pub fn render_today_list(
    tasks: &[TwTask],
    waiting: usize,
    scope: &str,
    show_project: bool,
    env: RenderEnv,
) -> Vec<String> {
    let RenderEnv {
        now, width, color, ..
    } = env;
    let active = tasks.iter().filter(|t| t.is_active()).count();
    let mut meta = format!("· {} open", tasks.len());
    for (count, what) in [(active, "active"), (waiting, "waiting")] {
        if count > 0 {
            meta.push_str(&format!(" · {count} {what}"));
        }
    }
    let mut lines = vec![
        format!(
            "{} {} {}",
            style::cyan(color, "◆ taskvoice today"),
            style::muted(color, &format!("[{}]", sanitize_display_text(scope))),
            style::muted(color, &meta)
        ),
        String::new(),
    ];
    if tasks.is_empty() {
        lines.extend(nothing_open(scope, show_project, width));
    }
    for task in tasks {
        let active = task.is_active();
        let mark = if active {
            style::green(color, "▶ ")
        } else {
            "  ".to_string()
        };
        let id = style::muted(color, &format!("{:<4}", id_badge(task)));
        let title = sanitize_display_text(&task.description);
        let title_paint: Paint = if active { style::white_bold } else { plain };
        let pills = printed_pills(task, show_project, now);
        let mut runs = vec![Run::pill(&title, title_paint).gap(0)];
        runs.extend(pills.iter().map(|(text, paint)| Run::pill(text, *paint)));
        lines.extend(flow(&format!("  {mark}{id} "), &runs, 0, usize::MAX, color));
    }
    lines
}
