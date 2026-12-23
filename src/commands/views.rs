//! Today and Triage own one terminal (the alternate screen) and share the same keys, selection
//! and mutation safeguards. Navigation can repeat, while mutations and confirmations require a
//! fresh key press on a selection the user can see.
//!
//! Every change is recorded in undo history as its own batch. The screen keeps the IDs of the
//! batches it made, so `u` reverts exactly the last of them
//! ([`TaskwarriorClient::undo_batch`]), with the usual conflict checks, even when another
//! terminal, the hotkey worker or an agent recorded changes in between: those stay for
//! `taskvoice undo`. The selection follows the task the user was reading by its UUID through
//! every reload, and the screen draws only when something on it changed.

use std::{
    collections::HashSet,
    io::{self, Write},
    path::Path,
    time::Duration,
};

use chrono::{DateTime, Datelike, Days, Local, NaiveDate, Utc};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::{load_today_tasks, today_order};
use crate::domain::{
    CommitOptions, DirectChange, ItemKind, PatchField, Priority, StructuredItem, TaskPatch,
    TaskUpdate, TwTask,
};
use crate::history::{RecordedChange, UndoBatch};
use crate::recovery::inbox_hint;
use crate::shutdown::termination_requested;
use crate::taskwarrior::{TaskwarriorClient, TaskwarriorError, short_id};
use crate::tty;
use crate::ui::input::drain_pending_key_events;
use crate::ui::line_edit::{LineEdit, LineEditKey};
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{
    Footer, HelpGroup, HelpOverlay, PromptLine, RenderEnv, StatusMessage, TodayView, TriageView,
    arrange_today, fit_width, render_today_selection, render_triage_selection,
};
use crate::ui::{TerminalGuard, UiContext, count_noun, sanitize_display_text, style, warning_row};

/// A change the `today` or `triage` view applies to the selected task.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ViewAction {
    Complete,
    /// Start the task, or stop it when it is already active.
    ToggleActive,
    Annotate(String),
    /// Give the task a new title.
    Rename(String),
    /// Hide the task until this date (`wait:` at the default wait time). An active task is
    /// stopped in the same change, so its clock does not run while it is hidden.
    Snooze {
        until: NaiveDate,
    },
    /// Move the priority on in the order H, M, L, none.
    CyclePriority,
    Delete,
}

impl ViewAction {
    /// Whether the change settles what Triage asks about a task, so the next card follows. A
    /// note, a new title or another priority only describes it better.
    fn decides(&self) -> bool {
        match self {
            Self::Complete | Self::ToggleActive | Self::Snooze { .. } | Self::Delete => true,
            Self::Annotate(_) | Self::Rename(_) | Self::CyclePriority => false,
        }
    }
}

/// What a recorded change did, for the session summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Effect {
    Done,
    Started,
    Stopped,
    Noted,
    Renamed,
    Deferred,
    Reprioritized,
    Deleted,
}

impl Effect {
    /// How a task is again once the change is taken back, for the status line.
    fn undone(self) -> &'static str {
        match self {
            Self::Done => "open again",
            Self::Started => "stopped again",
            Self::Stopped => "started again",
            Self::Noted => "note removed",
            Self::Renamed => "old title",
            Self::Deferred => "no longer waits",
            Self::Reprioritized => "old priority",
            Self::Deleted => "back in the list",
        }
    }
}

/// The priority after `current` in the order H, M, L, none.
fn next_priority(current: Option<&str>) -> Option<Priority> {
    match current.and_then(Priority::parse_loose) {
        None => Some(Priority::H),
        Some(Priority::H) => Some(Priority::M),
        Some(Priority::M) => Some(Priority::L),
        Some(Priority::L) => None,
    }
}

/// How an action reaches Taskwarrior: one direct change, or several items recorded as one
/// batch (stopping a task as it is deferred, or stopping the other active tasks as one starts).
#[derive(Debug)]
enum WritePlan {
    Direct(DirectChange),
    Batch(Vec<StructuredItem>),
}

fn target_item(kind: ItemKind, uuid: &str) -> StructuredItem {
    StructuredItem {
        kind,
        description: String::new(),
        target: Some(uuid.to_owned()),
        project: None,
        due: None,
        wait: None,
        priority: None,
        tags: Vec::new(),
    }
}

impl ViewAction {
    /// The label after the view's name in undo history (`today done`).
    fn label(&self, task: &TwTask) -> &'static str {
        match self {
            Self::Complete => "done",
            Self::ToggleActive if task.is_active() => "stop",
            Self::ToggleActive => "start",
            Self::Annotate(_) => "annotate",
            Self::Rename(_) => "rename",
            Self::Snooze { .. } => "snooze",
            Self::CyclePriority => "priority",
            Self::Delete => "delete",
        }
    }

    fn effect(&self, task: &TwTask) -> Effect {
        match self {
            Self::Complete => Effect::Done,
            Self::ToggleActive if task.is_active() => Effect::Stopped,
            Self::ToggleActive => Effect::Started,
            Self::Annotate(_) => Effect::Noted,
            Self::Rename(_) => Effect::Renamed,
            Self::Snooze { .. } => Effect::Deferred,
            Self::CyclePriority => Effect::Reprioritized,
            Self::Delete => Effect::Deleted,
        }
    }

    /// The write for this action on `task`. `others_active` are the other active tasks to stop
    /// as it starts (single-active mode only).
    fn plan(&self, task: &TwTask, others_active: &[String]) -> WritePlan {
        let update = |patch: TaskPatch, note: Option<String>| {
            WritePlan::Direct(DirectChange::Update(TaskUpdate { patch, note }))
        };
        match self {
            Self::Complete => WritePlan::Direct(DirectChange::Complete),
            Self::ToggleActive if task.is_active() => WritePlan::Direct(DirectChange::Stop),
            Self::ToggleActive if others_active.is_empty() => {
                WritePlan::Direct(DirectChange::Start)
            }
            Self::ToggleActive => {
                let mut items: Vec<_> = others_active
                    .iter()
                    .map(|uuid| target_item(ItemKind::Stop, uuid))
                    .collect();
                items.push(target_item(ItemKind::Start, &task.uuid));
                WritePlan::Batch(items)
            }
            Self::Annotate(note) => update(TaskPatch::default(), Some(note.clone())),
            Self::Rename(title) => update(
                TaskPatch {
                    description: Some(title.clone()),
                    ..TaskPatch::default()
                },
                None,
            ),
            Self::Snooze { until } => {
                let wait = until.format("%Y-%m-%d").to_string();
                if task.is_active() {
                    WritePlan::Batch(vec![
                        target_item(ItemKind::Stop, &task.uuid),
                        StructuredItem {
                            wait: Some(wait),
                            ..target_item(ItemKind::Update, &task.uuid)
                        },
                    ])
                } else {
                    WritePlan::Direct(DirectChange::Snooze { wait })
                }
            }
            Self::CyclePriority => update(
                TaskPatch {
                    priority: match next_priority(task.priority.as_deref()) {
                        Some(priority) => PatchField::Set(priority),
                        None => PatchField::Clear,
                    },
                    ..TaskPatch::default()
                },
                None,
            ),
            Self::Delete => WritePlan::Direct(DirectChange::Delete),
        }
    }

    /// What happened to `task`: a glyph and a phrase for the status line ("⏸", "Waits until Wed
    /// Dec 30: Send draft"). The fact comes first and the title last, so what is new is read
    /// first. `stopped_others` counts the active tasks stopped as it started.
    fn report(&self, task: &TwTask, stopped_others: usize, now: DateTime<Local>) -> Report {
        let day = |date: NaiveDate| {
            let same_year = date.year() == now.year();
            date.format(if same_year {
                "%a %b %-d"
            } else {
                "%a %b %-d %Y"
            })
            .to_string()
        };
        let mut title = task.description.as_str();
        let mut late = false;
        let (glyph, fact) = match self {
            Self::Complete => ("✓", "Done".to_owned()),
            Self::Annotate(_) => ("✎", "Note added".to_owned()),
            Self::Rename(new) => {
                title = new;
                ("✎", "New title".to_owned())
            }
            Self::Snooze { until } => {
                let waits = if task.is_active() {
                    "Stopped, waits"
                } else {
                    "Waits"
                };
                let mut fact = format!("{waits} until {}", day(*until));
                let missed = task
                    .due_iso()
                    .and_then(|due| due.get(..10)?.parse::<NaiveDate>().ok())
                    .filter(|due| due < until);
                if let Some(due) = missed {
                    late = true;
                    fact.push_str(&format!(", after its due date ({})", day(due)));
                }
                ("⏸", fact)
            }
            Self::CyclePriority => match next_priority(task.priority.as_deref()) {
                Some(Priority::H) => ("▲", "Priority H".to_owned()),
                Some(priority) => ("▼", format!("Priority {}", priority.as_str())),
                None => ("▼", "No priority".to_owned()),
            },
            Self::ToggleActive if task.is_active() => ("■", "Stopped".to_owned()),
            Self::ToggleActive if stopped_others > 0 => {
                let others = count_noun(stopped_others, "other task", "other tasks");
                ("▶", format!("Started, {others} stopped"))
            }
            Self::ToggleActive => ("▶", "Started".to_owned()),
            Self::Delete => ("✗", "Deleted".to_owned()),
        };
        Report {
            glyph,
            phrase: format!("{fact}: {}", short_title(title)),
            late,
        }
    }
}

/// A title in a status message, long enough to recognise the task by.
fn short_title(title: &str) -> String {
    const COLUMNS: usize = 60;
    fit_width(&sanitize_display_text(title), COLUMNS)
}

/// What a change did, in words for the status line.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Report {
    glyph: &'static str,
    phrase: String,
    /// The task waits until after its due date: the status line is a warning.
    late: bool,
}

/// The status line after a `today` / `triage` action: `report` as information, or as a warning
/// carrying what Taskwarrior warned about for the changed task.
fn action_status(batch: &UndoBatch, report: &Report) -> StatusMessage {
    let warnings: Vec<&str> = batch
        .items
        .iter()
        .filter_map(|item| item.warning.as_deref())
        .collect();
    let phrase = &report.phrase;
    if !warnings.is_empty() {
        StatusMessage::warning(format!("{phrase} ({})", warnings.join("; ")))
    } else if report.late {
        StatusMessage::warning(phrase)
    } else {
        StatusMessage::information(format!("{} {phrase}", report.glyph))
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum View {
    Today {
        all: bool,
        waiting: usize,
        /// Captures in the inbox, which the screen mentions as it opens.
        inbox: usize,
    },
    Triage,
}

impl View {
    fn name(self) -> &'static str {
        match self {
            Self::Today { .. } => "today",
            Self::Triage => "triage",
        }
    }

    fn is_triage(self) -> bool {
        matches!(self, Self::Triage)
    }
}

/// What a key press asks for.
#[derive(Debug, PartialEq, Eq)]
enum Input {
    Quit,
    Previous,
    Next,
    First,
    Last,
    /// Triage: leave the task as it is and show the next one (on the last card: finish).
    Keep,
    /// Today: show or hide the selected task's notes and details.
    Details,
    Note,
    Edit,
    Help,
    Undo,
    ConfirmDelete,
    Change(ViewAction),
    /// A capital letter that is no key here (only `W` and `G` are): it does nothing,
    /// but the screen says so once, since Caps Lock would otherwise silence every key.
    CapitalLetter,
    Ignore,
}

const NOT_PLAIN: KeyModifiers = KeyModifiers::CONTROL
    .union(KeyModifiers::ALT)
    .union(KeyModifiers::SUPER)
    .union(KeyModifiers::META);

fn is_ctrl_c(key: &KeyEvent) -> bool {
    key.kind == KeyEventKind::Press
        && key.code == KeyCode::Char('c')
        && key.modifiers.contains(KeyModifiers::CONTROL)
}

/// The keys of both screens: `↑/↓` or `k/j` move, `g`/`G` or Home/End go to the first and
/// last task, Enter is the main action (details in
/// Today, keep in Triage, where `n` keeps too), `Esc`/`q` leave, `?` help, `u` undo, `d` done,
/// `a` note, `e` edit, `p` priority, `s` start/stop, `w`/`W` wait 7 or 30 days and `x` delete
/// (after a question). Only movement repeats; everything else needs a fresh press, and a
/// change also a selection the user can see (`can_act`).
fn interpret_key(view: View, key: KeyEvent, can_act: bool) -> Input {
    if is_ctrl_c(&key) {
        return Input::Quit;
    }
    if key.kind == KeyEventKind::Release || key.modifiers.intersects(NOT_PLAIN) {
        return Input::Ignore;
    }
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => return Input::Previous,
        KeyCode::Down | KeyCode::Char('j') => return Input::Next,
        KeyCode::Home | KeyCode::Char('g') => return Input::First,
        KeyCode::End | KeyCode::Char('G') => return Input::Last,
        _ if key.kind != KeyEventKind::Press => return Input::Ignore,
        KeyCode::Esc | KeyCode::Char('q') => return Input::Quit,
        KeyCode::Char('?') => return Input::Help,
        KeyCode::Enter if view.is_triage() => return Input::Keep,
        KeyCode::Char('n') if view.is_triage() => return Input::Keep,
        KeyCode::Enter => return Input::Details,
        // `G` is taken above.
        KeyCode::Char(c) if c.is_ascii_uppercase() && c != 'W' => return Input::CapitalLetter,
        _ if !can_act => return Input::Ignore,
        _ => {}
    }
    let snooze = |days| {
        Local::now()
            .date_naive()
            .checked_add_days(Days::new(days))
            .map_or(Input::Ignore, |until| {
                Input::Change(ViewAction::Snooze { until })
            })
    };
    match key.code {
        KeyCode::Char('u') => Input::Undo,
        KeyCode::Char('d') => Input::Change(ViewAction::Complete),
        KeyCode::Char('s') => Input::Change(ViewAction::ToggleActive),
        KeyCode::Char('p') => Input::Change(ViewAction::CyclePriority),
        KeyCode::Char('a') => Input::Note,
        KeyCode::Char('e') => Input::Edit,
        KeyCode::Char('x') => Input::ConfirmDelete,
        KeyCode::Char('w') => snooze(7),
        KeyCode::Char('W') => snooze(30),
        _ => Input::Ignore,
    }
}

/// The status line after a capital letter, which acts on nothing (letters must not act with Caps
/// Lock on, where every key arrives in capitals).
const CAPITAL_LETTER_NOTICE: &str = "That key does nothing: is Caps Lock on?";

/// What the screen is waiting for besides its normal keys.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    Browse,
    /// `x` was pressed on this task: `y` deletes it, any other key keeps it.
    ConfirmDelete {
        uuid: String,
    },
    /// A line being typed for this task: Enter saves it, Esc cancels the prompt (not the
    /// screen).
    Prompt {
        kind: PromptKind,
        uuid: String,
        draft: LineEdit,
    },
    /// The `?` overlay, until a key closes it.
    Help(HelpOverlay),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptKind {
    Note,
    Title,
}

/// The longest note or title typing reaches, in characters.
const PROMPT_LIMIT: usize = 500;

/// A prompt's line, holding `text` to start with.
fn prompt_draft(text: &str) -> LineEdit {
    LineEdit::with_limit(text, PROMPT_LIMIT)
}

/// What a key typed into a prompt did.
#[derive(Debug, PartialEq, Eq)]
enum PromptKey {
    Typing,
    Save(String),
    Cancel,
}

/// Apply one key to a prompt's `draft`, which [`LineEdit`] edits (typing, Backspace, ←/→,
/// Home/End, Ctrl+U before the cursor, Ctrl+W the last word): a fresh Enter saves, Esc or Ctrl+C
/// cancels, and Tab or ↑/↓ do nothing.
fn edit_prompt(draft: &mut LineEdit, key: &KeyEvent) -> PromptKey {
    if key.kind != KeyEventKind::Release
        && key.code == KeyCode::Char('c')
        && key.modifiers.contains(KeyModifiers::CONTROL)
    {
        return PromptKey::Cancel;
    }
    match draft.handle(key) {
        LineEditKey::Submit if key.kind == KeyEventKind::Press => {
            PromptKey::Save(draft.text().trim().to_owned())
        }
        LineEditKey::Cancel => PromptKey::Cancel,
        _ => PromptKey::Typing,
    }
}

/// A change this screen recorded that `u` can still take back.
#[derive(Debug, Clone)]
struct Undoable {
    batch_id: String,
    uuid: String,
    effect: Effect,
    title: String,
}

/// What the screen did, for the summary printed when it closes.
#[derive(Default)]
pub(super) struct Session {
    pub modified: bool,
    warnings: Vec<String>,
    /// What was done to which task (its UUID), without the changes taken back.
    changes: Vec<(Effect, String)>,
    /// Triage: open tasks passed over without a change.
    kept: HashSet<String>,
    /// Changes of this screen still in undo history when it closed.
    undoable: usize,
}

impl Session {
    /// How many tasks `effect` happened to: a task whose priority was changed twice counts once.
    fn count(&self, effect: Effect) -> usize {
        let tasks: HashSet<&str> = self
            .changes
            .iter()
            .filter(|(done, _)| *done == effect)
            .map(|(_, uuid)| uuid.as_str())
            .collect();
        tasks.len()
    }

    fn has_changed(&self, uuid: &str) -> bool {
        self.changes.iter().any(|(_, changed)| changed == uuid)
    }

    /// `entry` was undone: neither its effect nor its task counts as changed by it any more.
    fn took_back(&mut self, entry: &Undoable) {
        let made = self
            .changes
            .iter()
            .rposition(|(effect, uuid)| *effect == entry.effect && *uuid == entry.uuid);
        if let Some(made) = made {
            self.changes.remove(made);
        }
    }

    pub fn finish(self, view: View, ui: UiContext) -> io::Result<()> {
        for warning in &self.warnings {
            writeln!(io::stderr().lock(), "{}", warning_row(warning, ui.color))?;
        }
        let counted = |effects: &[(Effect, &str)]| -> Vec<String> {
            effects
                .iter()
                .filter(|(effect, _)| self.count(*effect) > 0)
                .map(|(effect, noun)| format!("{} {noun}", self.count(*effect)))
                .collect()
        };
        let nothing_done = self.kept.is_empty() && self.changes.is_empty();
        let summary = match view {
            _ if nothing_done => None,
            View::Triage => {
                let mut parts = counted(&[
                    (Effect::Done, "done"),
                    (Effect::Deferred, "waiting"),
                    (Effect::Reprioritized, "with a new priority"),
                    (Effect::Deleted, "deleted"),
                    (Effect::Started, "started"),
                    (Effect::Stopped, "stopped"),
                    (Effect::Noted, "noted"),
                    (Effect::Renamed, "renamed"),
                ]);
                if !self.kept.is_empty() {
                    parts.push(format!("{} kept", self.kept.len()));
                }
                Some(format!("Triage: {}", parts.join(" · ")))
            }
            View::Today { .. } => {
                let parts = counted(&[
                    (Effect::Done, "done"),
                    (Effect::Started, "started"),
                    (Effect::Stopped, "stopped"),
                    (Effect::Deferred, "waiting"),
                    (Effect::Reprioritized, "with a new priority"),
                    (Effect::Noted, "noted"),
                    (Effect::Renamed, "renamed"),
                    (Effect::Deleted, "deleted"),
                ]);
                Some(format!("Today: {}", parts.join(" · ")))
            }
        };
        if let Some(summary) = summary {
            writeln!(
                io::stdout().lock(),
                "{} {summary}",
                style::green(ui.stdout_color, "✓"),
            )?;
        }
        if self.undoable > 0 {
            writeln!(
                io::stdout().lock(),
                "{}",
                style::muted(
                    ui.stdout_color,
                    "  undo: taskvoice undo (reverts the most recent change)"
                )
            )?;
        }
        Ok(())
    }
}

/// Where the actions taken in `today` / `triage` are written: the project the view is limited
/// to (`None` for all projects), the Taskwarrior client, the state folder for undo history, the
/// commit options, and whether starting a task stops the other active ones
/// (`behavior.single_active`).
pub(super) struct ViewWrites<'a> {
    pub(super) scope: Option<&'a str>,
    pub(super) tw: &'a TaskwarriorClient,
    pub(super) state_dir: &'a Path,
    pub(super) opts: &'a CommitOptions,
    pub(super) single_active: bool,
}

/// The longest the screens wait for a key before checking for a termination signal, a resize
/// that sent no event, and the next minute. Nothing is drawn on these wake-ups unless something
/// visible changed.
const IDLE_WAKE: Duration = Duration::from_millis(250);

/// Where the selection goes when the list changes: to the task `uuid` itself, or, once it has
/// left the list, to the nearest task after it in the order the list had before (`before`),
/// then the nearest before it. Never to whatever moved into its row.
fn follow_selection(tasks: &[TwTask], uuid: &str, before: &[String]) -> usize {
    let index_of = |id: &str| tasks.iter().position(|t| t.uuid.eq_ignore_ascii_case(id));
    if let Some(at) = index_of(uuid) {
        return at;
    }
    let Some(was) = before.iter().position(|id| id.eq_ignore_ascii_case(uuid)) else {
        return 0;
    };
    before[was + 1..]
        .iter()
        .chain(before[..was].iter().rev())
        .find_map(|id| index_of(id))
        .unwrap_or(0)
}

/// `#7`, or the start of the UUID for a task without a working ID.
fn task_label(task: &TwTask) -> String {
    task.id
        .filter(|id| *id > 0)
        .map_or_else(|| short_id(&task.uuid).to_owned(), |id| format!("#{id}"))
}

fn is_open(task: &TwTask) -> bool {
    matches!(task.status.as_str(), "pending" | "waiting")
}

pub(super) fn interact(
    tasks: Vec<TwTask>,
    view: View,
    writes: ViewWrites<'_>,
    ui: UiContext,
) -> anyhow::Result<Session> {
    let mut renderer = InlineRenderer::full_screen(ui);
    let mut guard = TerminalGuard::enter_full_screen(ui)?;
    let result = Screen::new(tasks, view, writes, ui).run(&mut renderer);
    let clear = renderer.clear();
    guard.restore();
    let session = result?;
    clear?;
    Ok(session)
}

/// What [`Screen::write`] returns: the recorded batch, and what was read right after the write
/// (Today's whole list, the changed task) so that nothing has to be read again.
struct Written {
    batch: Result<UndoBatch, TaskwarriorError>,
    list: Option<Vec<TwTask>>,
    task: Option<TwTask>,
}

/// The state of an open Today or Triage screen.
struct Screen<'a> {
    view: View,
    writes: ViewWrites<'a>,
    ui: UiContext,
    label: &'a str,
    tasks: Vec<TwTask>,
    /// Today: the selected row. Triage: the card shown (`tasks.len()` after the last one).
    selected: usize,
    status: Option<StatusMessage>,
    mode: Mode,
    /// Today: the selected task shows its notes and details.
    details: bool,
    /// This screen's changes that `u` can take back, the latest last.
    undo: Vec<Undoable>,
    session: Session,
}

impl<'a> Screen<'a> {
    /// The screen on its first task: Today's `tasks` go in the order of its groups.
    fn new(mut tasks: Vec<TwTask>, view: View, writes: ViewWrites<'a>, ui: UiContext) -> Self {
        if !view.is_triage() {
            arrange_today(&mut tasks, Local::now());
        }
        let inbox = match view {
            View::Today { inbox, .. } => inbox_hint(inbox),
            View::Triage => None,
        };
        Self {
            view,
            label: writes.scope.unwrap_or("all projects"),
            writes,
            ui,
            tasks,
            selected: 0,
            status: inbox.map(|hint| StatusMessage::information(format!("◆ {hint}"))),
            mode: Mode::Browse,
            details: false,
            undo: Vec::new(),
            session: Session::default(),
        }
    }
}

impl Screen<'_> {
    fn run(mut self, renderer: &mut InlineRenderer) -> anyhow::Result<Session> {
        // Draw only when something on screen changed: a key, a resize, or the minute turning
        // over (due dates say "in 3h"). While idle the loop only wakes to notice a termination
        // signal.
        let mut dirty = true;
        let mut drawn = None;
        while !termination_requested() {
            let (cols, rows) = self.ui.current_size();
            let minute = Local::now().timestamp().div_euclid(60);
            if dirty || drawn != Some((cols, rows, minute)) {
                self.draw(renderer, cols, rows)?;
                dirty = false;
                drawn = Some((cols, rows, minute));
            }
            if !tty::poll_event(IDLE_WAKE)? {
                continue;
            }
            dirty = true;
            let Event::Key(key) = tty::read_event()? else {
                continue;
            };
            if !self.on_key(key, renderer.can_act())? {
                break;
            }
        }
        self.session.undoable = self.undo.len();
        Ok(self.session)
    }

    fn draw(&mut self, renderer: &mut InlineRenderer, cols: usize, rows: usize) -> io::Result<()> {
        let (title, groups) = self.help();
        if let Mode::Help(overlay) = &mut self.mode {
            return renderer.render(&overlay.render(title, &groups, (cols, rows), self.ui.color));
        }
        let env = RenderEnv::new(self.ui, cols);
        let label;
        let footer = match &self.mode {
            Mode::Prompt { kind, uuid, draft } => {
                let name = self.position(uuid).map(|at| task_label(&self.tasks[at]));
                let name = name.unwrap_or_default();
                label = match kind {
                    PromptKind::Note => format!("Note for {name}"),
                    PromptKind::Title => format!("New title for {name}"),
                };
                Footer::Prompt(PromptLine {
                    label: &label,
                    edit: draft,
                })
            }
            Mode::ConfirmDelete { .. } => Footer::ConfirmDelete,
            _ => Footer::Keys,
        };
        let frame = match self.view {
            View::Today { waiting, all, .. } => render_today_selection(
                &TodayView {
                    tasks: &self.tasks,
                    waiting_count: waiting,
                    scope: self.label,
                    selected: self.selected,
                    show_project: all,
                    status: self.status.as_ref(),
                    rows,
                    details: self.details,
                    footer,
                },
                env,
            ),
            View::Triage => render_triage_selection(
                &TriageView {
                    tasks: &self.tasks,
                    index: self.selected,
                    scope: self.label,
                    status: self.status.as_ref(),
                    footer,
                },
                env,
            ),
        };
        renderer.render_selection(&frame)
    }

    /// The `?` overlay's title and groups: every key this screen takes, in words short enough to
    /// fit a small terminal.
    fn help(&self) -> (&'static str, [HelpGroup<'static>; 3]) {
        let triage = self.view.is_triage();
        let moves = if triage {
            vec![
                ("Enter, n", "Keep it, show the next"),
                ("↓ or j", "Next task"),
                ("↑ or k", "Previous task"),
                ("g/G", "First or last task"),
            ]
        } else {
            vec![
                ("↑/↓ k/j", "Select a task"),
                ("g/G", "First or last task"),
                ("Enter", "Show or hide details"),
            ]
        };
        let start = if self.writes.single_active {
            "Start (stops the others) or stop"
        } else {
            "Start or stop"
        };
        let change = vec![
            ("d", "Done"),
            ("s", start),
            ("w", "Wait 7 days (stops it)"),
            ("W", "Wait 30 days"),
            ("p", "Priority: H, M, L, none"),
            ("a", "Add a note"),
            ("e", "Edit the title"),
            ("x", "Delete (y confirms)"),
        ];
        let leave = vec![("u", "Undo the last change"), ("Esc, q", "Leave")];
        let groups = [
            HelpGroup::new("Move", moves),
            HelpGroup::new("Change the task", change),
            HelpGroup::new("Undo or leave", leave),
        ];
        (if triage { "Triage" } else { "Today" }, groups)
    }

    fn position(&self, uuid: &str) -> Option<usize> {
        self.tasks.iter().position(|t| t.uuid == uuid)
    }

    fn uuids(&self) -> Vec<String> {
        self.tasks.iter().map(|t| t.uuid.clone()).collect()
    }

    /// Handle one key; `false` once the screen should close.
    fn on_key(&mut self, key: KeyEvent, can_act: bool) -> anyhow::Result<bool> {
        match std::mem::replace(&mut self.mode, Mode::Browse) {
            Mode::Browse => {}
            Mode::Help(mut overlay) => {
                // Ctrl+C still leaves.
                if overlay.key(&key) {
                    self.mode = Mode::Help(overlay);
                }
                return Ok(!is_ctrl_c(&key));
            }
            Mode::ConfirmDelete { uuid } => {
                if key.kind != KeyEventKind::Press {
                    self.mode = Mode::ConfirmDelete { uuid };
                    return Ok(true);
                }
                if is_ctrl_c(&key) {
                    return Ok(false);
                }
                let confirmed =
                    key.code == KeyCode::Char('y') && !key.modifiers.intersects(NOT_PLAIN);
                match self.position(&uuid) {
                    Some(at) if confirmed && can_act => {
                        self.selected = at;
                        self.apply(&ViewAction::Delete)?;
                    }
                    _ => {
                        self.status = Some(StatusMessage::information("Kept: nothing deleted."));
                    }
                }
                return Ok(true);
            }
            Mode::Prompt {
                kind,
                uuid,
                mut draft,
            } => {
                match edit_prompt(&mut draft, &key) {
                    PromptKey::Typing => self.mode = Mode::Prompt { kind, uuid, draft },
                    PromptKey::Cancel => {
                        self.status = Some(StatusMessage::information(match kind {
                            PromptKind::Note => "No note added.",
                            PromptKind::Title => "Title unchanged.",
                        }));
                    }
                    PromptKey::Save(text) if !can_act => {
                        // The task is out of sight (the window shrank): keep the line.
                        let _ = text;
                        self.mode = Mode::Prompt { kind, uuid, draft };
                    }
                    PromptKey::Save(text) => self.save_prompt(kind, &uuid, text)?,
                }
                return Ok(true);
            }
        }

        let input = interpret_key(self.view, key, can_act);
        let at_end = self.view.is_triage() && self.selected >= self.tasks.len();
        match input {
            Input::Quit => return Ok(false),
            Input::Ignore => {}
            Input::CapitalLetter => {
                self.status = Some(StatusMessage::information(CAPITAL_LETTER_NOTICE));
            }
            Input::Help => self.mode = Mode::Help(HelpOverlay::default()),
            Input::Previous => {
                self.status = None;
                if self.view.is_triage() {
                    self.selected = self.selected.saturating_sub(1);
                } else if !self.tasks.is_empty() {
                    self.selected = self.selected.checked_sub(1).unwrap_or(self.tasks.len() - 1);
                }
            }
            Input::Next if self.view.is_triage() => self.keep(),
            Input::Next => {
                self.status = None;
                if !self.tasks.is_empty() {
                    self.selected = (self.selected + 1) % self.tasks.len();
                }
            }
            Input::First => {
                self.status = None;
                self.selected = 0;
            }
            // In Triage this passes over cards without keeping them: they were not shown.
            Input::Last => {
                self.status = None;
                self.selected = self.tasks.len().saturating_sub(1);
            }
            Input::Keep if at_end => return Ok(false),
            Input::Keep => self.keep(),
            Input::Details => {
                self.status = None;
                self.details = !self.details;
            }
            Input::Undo => self.undo_last()?,
            Input::Note | Input::Edit | Input::ConfirmDelete | Input::Change(_) => {
                self.start_change(input)?;
            }
        }
        Ok(true)
    }

    /// Triage: leave the card's task as it is and show the next card.
    fn keep(&mut self) {
        self.status = None;
        let Some(task) = self.tasks.get(self.selected) else {
            return;
        };
        if is_open(task) && !self.session.has_changed(&task.uuid) {
            self.session.kept.insert(task.uuid.clone());
        }
        self.selected += 1;
    }

    /// A key that changes the selected task: apply it, or open the prompt or question it needs.
    fn start_change(&mut self, input: Input) -> anyhow::Result<()> {
        let Some(task) = self.tasks.get(self.selected) else {
            return Ok(());
        };
        if !is_open(task) {
            self.status = Some(StatusMessage::information(format!(
                "{} is {} already.",
                task_label(task),
                sanitize_display_text(&task.status)
            )));
            return Ok(());
        }
        let uuid = task.uuid.clone();
        match input {
            Input::Note => {
                self.mode = Mode::Prompt {
                    kind: PromptKind::Note,
                    uuid,
                    draft: prompt_draft(""),
                };
            }
            Input::Edit => {
                self.mode = Mode::Prompt {
                    kind: PromptKind::Title,
                    uuid,
                    draft: prompt_draft(&task.description),
                };
            }
            Input::ConfirmDelete => {
                self.status = None;
                self.mode = Mode::ConfirmDelete { uuid };
            }
            Input::Change(action) => self.apply(&action)?,
            _ => {}
        }
        Ok(())
    }

    fn save_prompt(&mut self, kind: PromptKind, uuid: &str, text: String) -> anyhow::Result<()> {
        let Some(at) = self.position(uuid) else {
            return Ok(());
        };
        self.selected = at;
        if text.is_empty() || (kind == PromptKind::Title && text == self.tasks[at].description) {
            self.status = Some(StatusMessage::information(match kind {
                PromptKind::Note => "Nothing typed: no note added.",
                PromptKind::Title => "Title unchanged.",
            }));
            return Ok(());
        }
        self.apply(&match kind {
            PromptKind::Note => ViewAction::Annotate(text),
            PromptKind::Title => ViewAction::Rename(text),
        })
    }

    /// Apply `action` to the selected task, record it, and say what happened.
    fn apply(&mut self, action: &ViewAction) -> anyhow::Result<()> {
        if termination_requested() {
            return Ok(());
        }
        let Some(task) = self.tasks.get(self.selected).cloned() else {
            return Ok(());
        };
        let others = if self.writes.single_active
            && *action == ViewAction::ToggleActive
            && !task.is_active()
        {
            self.other_active_tasks(&task)?
        } else {
            Vec::new()
        };
        let before = self.uuids();
        let source = format!("{} {}", self.view.name(), action.label(&task));
        let Written {
            batch,
            list,
            task: after,
        } = self.write(&task, action.plan(&task, &others), &source);
        match batch {
            Ok(batch) => {
                let report = action.report(&task, others.len(), Local::now());
                let effect = action.effect(&task);
                let session = &mut self.session;
                session.modified = true;
                session.changes.push((effect, task.uuid.clone()));
                session.kept.remove(&task.uuid);
                let mut status = action_status(&batch, &report);
                if batch.items.iter().any(|item| item.warning.is_some()) {
                    session.warnings.push(status.text.clone());
                }
                if batch.undo_available() {
                    self.undo.push(Undoable {
                        batch_id: batch.batch_id.clone(),
                        uuid: task.uuid.clone(),
                        effect,
                        title: short_title(&task.description),
                    });
                    status = status.with_undo();
                }
                self.status = Some(status);
                match self.view {
                    View::Today { .. } => self.refresh(list, &task.uuid, &before)?,
                    View::Triage => {
                        let after = match after {
                            Some(after) => Some(after),
                            None => self.writes.tw.fetch_task(&task.uuid).ok().flatten(),
                        };
                        if let (Some(after), Some(at)) = (after, self.position(&task.uuid)) {
                            self.tasks[at] = after;
                        }
                        // A change to the card leaves it to be decided; the others decide it.
                        if action.decides() {
                            self.selected += 1;
                        }
                    }
                }
            }
            Err(
                err @ (TaskwarriorError::MutationUnknown { .. }
                | TaskwarriorError::UnknownWrite { .. }),
            ) => {
                // A stale selection could repeat an already applied operation.
                return Err(err.into());
            }
            Err(err) => {
                self.status = Some(StatusMessage::error(err.to_string()));
                // Show the list as it is now: the task may have changed elsewhere.
                if !self.view.is_triage() {
                    self.refresh(None, &task.uuid, &before)?;
                }
            }
        }
        drain_pending_key_events(self.ui);
        Ok(())
    }

    /// Write `plan` for `task` and record it under `source`. Today reads the changed task back
    /// together with its whole list in one `task export`; a batch (several items) is read back
    /// by the recording itself, and the list is read again afterwards.
    fn write(&self, task: &TwTask, plan: WritePlan, source: &str) -> Written {
        let ViewWrites {
            scope,
            tw,
            state_dir,
            opts,
            ..
        } = self.writes;
        let mut list = None;
        let mut after = None;
        let batch = match plan {
            WritePlan::Direct(change) => {
                let record = RecordedChange {
                    opts,
                    state_dir,
                    source,
                    scope,
                };
                let today = !self.view.is_triage();
                tw.apply_recorded_change_reading(&task.uuid, &change, record, &mut |uuid| {
                    let combined = today
                        .then(|| tw.export_open_tasks_and(scope, uuid))
                        .and_then(Result::ok);
                    let read = match combined {
                        Some((open, target)) => {
                            list = Some(open);
                            target
                        }
                        None => tw.read_back(uuid)?,
                    };
                    after.clone_from(&read);
                    Ok(read)
                })
            }
            WritePlan::Batch(items) => {
                tw.commit_batch_scoped(&items, opts, state_dir, Some(source), scope)
            }
        };
        Written {
            batch,
            list,
            task: after,
        }
    }

    /// The other active tasks to stop as `task` starts in single-active mode: those in Today's
    /// list, or in Triage (whose cards are never active) those of its scope.
    fn other_active_tasks(&self, task: &TwTask) -> anyhow::Result<Vec<String>> {
        let others = |tasks: &[TwTask]| -> Vec<String> {
            tasks
                .iter()
                .filter(|t| t.is_active() && t.uuid != task.uuid)
                .map(|t| t.uuid.clone())
                .collect()
        };
        Ok(match self.view {
            View::Today { .. } => others(&self.tasks),
            View::Triage => others(&self.writes.tw.export_open_tasks(self.writes.scope)?),
        })
    }

    /// Today: take the list as `reloaded` (the scope's open tasks), or read it again, and keep
    /// the selection on `uuid` (see [`follow_selection`]).
    fn refresh(
        &mut self,
        reloaded: Option<Vec<TwTask>>,
        uuid: &str,
        before: &[String],
    ) -> anyhow::Result<()> {
        let View::Today { waiting, .. } = &mut self.view else {
            return Ok(());
        };
        let (mut tasks, count) = match reloaded {
            Some(open) => today_order(open, Utc::now()),
            None => load_today_tasks(self.writes.tw, self.writes.scope)?,
        };
        *waiting = count;
        arrange_today(&mut tasks, Local::now());
        self.selected = follow_selection(&tasks, uuid, before);
        self.tasks = tasks;
        Ok(())
    }

    /// Take back the last change this screen made that is still in undo history, and only that
    /// one, whatever was recorded since.
    fn undo_last(&mut self) -> anyhow::Result<()> {
        let Some(entry) = self.undo.last().cloned() else {
            self.status = Some(StatusMessage::information(
                "Nothing to undo from this screen.",
            ));
            return Ok(());
        };
        let tw = self.writes.tw;
        let before = self.uuids();
        let undone = format!("Undone, {}: {}", entry.effect.undone(), entry.title);
        self.status = Some(
            match tw.undo_batch(self.writes.state_dir, &entry.batch_id) {
                Ok(Some(report)) => {
                    self.undo.pop();
                    self.session.took_back(&entry);
                    match report
                        .history_warnings
                        .first()
                        .or_else(|| report.warnings.first())
                    {
                        Some(warning) => StatusMessage::warning(format!("{undone} ({warning})")),
                        None => StatusMessage::information(format!("↶ {undone}")),
                    }
                }
                Ok(None) => {
                    self.undo.pop();
                    StatusMessage::information(format!("Already undone elsewhere: {}", entry.title))
                }
                Err(TaskwarriorError::UndoIncomplete { reason, .. }) => {
                    StatusMessage::error(format!("Not undone: {reason}"))
                }
                Err(err) => StatusMessage::error(format!("Not undone: {err}")),
            },
        );
        match self.view {
            View::Today { .. } => self.refresh(None, &entry.uuid, &before)?,
            View::Triage => {
                if let Some(at) = self.position(&entry.uuid) {
                    if let Ok(Some(task)) = tw.fetch_task(&entry.uuid) {
                        self.tasks[at] = task;
                    }
                    self.selected = at;
                }
            }
        }
        drain_pending_key_events(self.ui);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::peek_last_undo_batch;
    use crate::ui::views::Severity;
    use chrono::Duration as ChronoDuration;
    use std::fs;

    const TODAY: View = View::Today {
        all: false,
        waiting: 0,
        inbox: 0,
    };

    fn press(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// The same keys in both screens; Enter is each screen's main action, and Triage keeps
    /// a task with `n` too. Keys that changed meaning since 0.1.1 are asserted here as well.
    #[test]
    fn both_screens_take_the_same_keys() {
        let in_a_week = Local::now().date_naive() + ChronoDuration::days(7);
        let in_a_month = Local::now().date_naive() + ChronoDuration::days(30);
        for view in [TODAY, View::Triage] {
            let k = |event| interpret_key(view, event, true);
            assert_eq!(k(press('k')), Input::Previous, "{view:?}");
            assert_eq!(k(key(KeyCode::Up)), Input::Previous);
            assert_eq!(k(press('j')), Input::Next);
            assert_eq!(k(key(KeyCode::Down)), Input::Next);
            assert_eq!(k(press('q')), Input::Quit);
            assert_eq!(k(key(KeyCode::Esc)), Input::Quit);
            assert_eq!(k(press('?')), Input::Help);
            assert_eq!(k(press('u')), Input::Undo);
            assert_eq!(k(press('d')), Input::Change(ViewAction::Complete));
            assert_eq!(k(press('s')), Input::Change(ViewAction::ToggleActive));
            assert_eq!(k(press('p')), Input::Change(ViewAction::CyclePriority));
            assert_eq!(k(press('a')), Input::Note);
            assert_eq!(k(press('e')), Input::Edit);
            assert_eq!(k(press('x')), Input::ConfirmDelete);
            let wait = |until| Input::Change(ViewAction::Snooze { until });
            assert_eq!(k(press('w')), wait(in_a_week));
            assert_eq!(k(press('W')), wait(in_a_month));
            for c in [press('g'), key(KeyCode::Home)] {
                assert_eq!(k(c), Input::First, "{view:?}");
            }
            for c in [press('G'), key(KeyCode::End)] {
                assert_eq!(k(c), Input::Last, "{view:?}");
            }
            // `K` kept a Triage task in 0.1.1; no other capital letter does anything now, and
            // the screen says why (Caps Lock), also on a selection out of sight.
            for c in ['K', 'J', 'Q', 'D', 'X', 'P', 'S', 'A', 'U'] {
                assert_eq!(k(press(c)), Input::CapitalLetter, "{view:?} {c}");
                let shifted = KeyEvent::new(KeyCode::Char(c), KeyModifiers::SHIFT);
                assert_eq!(k(shifted), Input::CapitalLetter, "{view:?} {c}");
                assert_eq!(interpret_key(view, press(c), false), Input::CapitalLetter);
            }
        }
        assert_eq!(
            interpret_key(TODAY, key(KeyCode::Enter), true),
            Input::Details
        );
        assert_eq!(interpret_key(TODAY, press('n'), true), Input::Ignore);
        for keep in [key(KeyCode::Enter), press('n')] {
            assert_eq!(interpret_key(View::Triage, keep, true), Input::Keep);
        }
    }

    #[test]
    fn hidden_selections_repeats_and_modifiers_never_change_a_task() {
        for view in [TODAY, View::Triage] {
            for c in ['d', 'w', 'W', 'x', 'a', 'e', 's', 'p', 'u'] {
                let event = press(c);
                assert_eq!(interpret_key(view, event, false), Input::Ignore, "{c}");
                let repeat = KeyEvent {
                    kind: KeyEventKind::Repeat,
                    ..event
                };
                assert_eq!(interpret_key(view, repeat, true), Input::Ignore, "{c}");
                for modifier in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
                    let chord = KeyEvent::new(KeyCode::Char(c), modifier);
                    assert_eq!(interpret_key(view, chord, true), Input::Ignore, "{c}");
                }
            }
            // Moving repeats and works on a hidden selection; leaving needs a fresh press.
            let held = KeyEvent {
                kind: KeyEventKind::Repeat,
                ..press('j')
            };
            assert_eq!(interpret_key(view, held, false), Input::Next);
            let held_q = KeyEvent {
                kind: KeyEventKind::Repeat,
                ..press('q')
            };
            assert_eq!(interpret_key(view, held_q, true), Input::Ignore);
            assert_eq!(interpret_key(view, press('q'), false), Input::Quit);
            let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
            assert_eq!(interpret_key(view, ctrl_c, false), Input::Quit);
        }
    }

    #[test]
    fn the_prompt_edits_one_line_and_esc_cancels_only_the_prompt() {
        // The draft is a `LineEdit`; `text()` is what has been typed.
        let mut draft = prompt_draft("");
        for c in "Checked with Ana e\u{301}".chars() {
            assert_eq!(edit_prompt(&mut draft, &press(c)), PromptKey::Typing);
        }
        // Backspace removes the whole last character, accent included.
        edit_prompt(&mut draft, &key(KeyCode::Backspace));
        assert_eq!(draft.text(), "Checked with Ana ");
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        edit_prompt(&mut draft, &ctrl('w'));
        assert_eq!(draft.text(), "Checked with ");
        assert_eq!(
            edit_prompt(&mut draft, &key(KeyCode::Enter)),
            PromptKey::Save("Checked with".into())
        );
        edit_prompt(&mut draft, &ctrl('u'));
        assert_eq!(draft.text(), "");
        // Control characters and modified keys are not typed; the line has a limit.
        edit_prompt(
            &mut draft,
            &KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT),
        );
        edit_prompt(&mut draft, &press('\u{7}'));
        assert_eq!(draft.text(), "");
        for _ in 0..PROMPT_LIMIT + 5 {
            edit_prompt(&mut draft, &press('a'));
        }
        assert_eq!(draft.text().chars().count(), PROMPT_LIMIT);
        assert_eq!(
            edit_prompt(&mut draft, &key(KeyCode::Esc)),
            PromptKey::Cancel
        );
        assert_eq!(edit_prompt(&mut draft, &ctrl('c')), PromptKey::Cancel);
        // A held Enter does not save.
        let held = KeyEvent {
            kind: KeyEventKind::Repeat,
            ..key(KeyCode::Enter)
        };
        assert_eq!(edit_prompt(&mut draft, &held), PromptKey::Typing);

        // In the screen, Esc leaves the prompt and the screen stays open.
        let tw = TaskwarriorClient::default();
        let tmp = tempfile::TempDir::new().unwrap();
        let opts = CommitOptions::default();
        let mut screen = screen(
            TODAY,
            writes(&tw, tmp.path(), &opts),
            vec![task("u1", "Alpha")],
        );
        assert!(screen.on_key(press('a'), true).unwrap());
        assert!(matches!(screen.mode, Mode::Prompt { .. }));
        assert!(screen.on_key(press('q'), true).unwrap(), "q is typed");
        assert!(screen.on_key(key(KeyCode::Esc), true).unwrap());
        assert_eq!(screen.mode, Mode::Browse);
        assert_eq!(
            screen.status,
            Some(StatusMessage::information("No note added."))
        );
        assert_eq!(tw.call_count(), 0);
    }

    #[test]
    fn a_capital_letter_says_caps_lock_may_be_on_and_changes_nothing() {
        let tw = TaskwarriorClient::default();
        let tmp = tempfile::TempDir::new().unwrap();
        let opts = CommitOptions::default();
        for view in [TODAY, View::Triage] {
            let mut screen = screen(
                view,
                writes(&tw, tmp.path(), &opts),
                vec![task("u1", "Alpha"), task("u2", "Beta")],
            );
            for c in ['D', 'X', 'Q', 'J'] {
                assert!(
                    screen.on_key(press(c), true).unwrap(),
                    "{c} left the screen"
                );
                assert_eq!(screen.mode, Mode::Browse);
                assert_eq!(screen.selected, 0);
                assert_eq!(
                    screen.status,
                    Some(StatusMessage::information(CAPITAL_LETTER_NOTICE))
                );
            }
            // The next real key replaces the line.
            assert!(screen.on_key(press('j'), true).unwrap());
            assert_eq!(screen.status, None);
        }
        assert_eq!(tw.call_count(), 0);
        // One status line, also on a narrow terminal's row.
        assert!(CAPITAL_LETTER_NOTICE.chars().count() <= 50);
    }

    /// The prompt is the Review form's line editor: the cursor moves, typing goes where it is,
    /// and the keys that move between Review's fields do nothing here.
    #[test]
    fn the_prompt_edits_at_the_cursor() {
        let mut draft = prompt_draft("Send draft");
        assert_eq!(
            edit_prompt(&mut draft, &key(KeyCode::Home)),
            PromptKey::Typing
        );
        for _ in "Send ".chars() {
            edit_prompt(&mut draft, &key(KeyCode::Right));
        }
        for c in "the ".chars() {
            edit_prompt(&mut draft, &press(c));
        }
        assert_eq!(draft.text(), "Send the draft");
        for code in [KeyCode::Tab, KeyCode::BackTab, KeyCode::Up, KeyCode::Down] {
            assert_eq!(edit_prompt(&mut draft, &key(code)), PromptKey::Typing);
        }
        assert_eq!(
            edit_prompt(&mut draft, &key(KeyCode::Enter)),
            PromptKey::Save("Send the draft".into())
        );
        // A title longer than what typing reaches is kept whole, so saving it unchanged
        // changes nothing.
        let long = "word ".repeat(PROMPT_LIMIT / 4);
        let mut title = prompt_draft(&long);
        assert_eq!(
            edit_prompt(&mut title, &key(KeyCode::Enter)),
            PromptKey::Save(long.trim().to_owned())
        );
    }

    #[test]
    fn the_selection_follows_its_task_and_never_the_row() {
        let tasks = |ids: &[&str]| -> Vec<TwTask> { ids.iter().map(|id| task(id, id)).collect() };
        let before = ["a", "b", "c", "d"].map(String::from);
        // `c` started and moved to the top: the selection goes with it.
        assert_eq!(
            follow_selection(&tasks(&["c", "a", "b", "d"]), "c", &before),
            0
        );
        // A new task above does not move the selection off its task.
        assert_eq!(
            follow_selection(&tasks(&["n", "a", "b", "c", "d"]), "b", &before),
            2
        );
        // `b` was completed: the next task it had, even after the list was reordered.
        assert_eq!(follow_selection(&tasks(&["d", "c", "a"]), "b", &before), 1);
        // The last task was completed: the one before it.
        assert_eq!(follow_selection(&tasks(&["a", "b", "c"]), "d", &before), 2);
        assert_eq!(follow_selection(&[], "a", &before), 0);
        assert_eq!(follow_selection(&tasks(&["x"]), "zz", &before), 0);
    }

    /// Every message starts with what is new about the task, such as the date it now waits for,
    /// and ends with its title.
    #[test]
    fn a_message_starts_with_the_fact_and_ends_with_the_title() {
        use chrono::TimeZone;
        let plain = task("u", "Send draft");
        let now = Local
            .with_ymd_and_hms(2026, 12, 23, 10, 0, 0)
            .single()
            .unwrap();
        let wait = |task: &TwTask, days| {
            let until = NaiveDate::from_ymd_opt(2026, 12, 23).unwrap() + ChronoDuration::days(days);
            ViewAction::Snooze { until }.report(task, 0, now)
        };
        assert_eq!(wait(&plain, 7).glyph, "⏸");
        assert_eq!(wait(&plain, 7).phrase, "Waits until Wed Dec 30: Send draft");
        assert_eq!(
            wait(&plain, 30).phrase,
            "Waits until Fri Jan 22 2027: Send draft"
        );
        let started = TwTask {
            start: Some("20261222T080000Z".into()),
            ..plain.clone()
        };
        let report = wait(&started, 7);
        assert_eq!(report.phrase, "Stopped, waits until Wed Dec 30: Send draft");
        assert!(!report.late);
        // The new date is after the due date, which may have passed already; on the day itself it
        // is not.
        let due = |due: &str| TwTask {
            due: Some(due.into()),
            ..plain.clone()
        };
        for (date, day) in [
            ("20261225T120000Z", "Fri Dec 25"),
            ("20261215T120000Z", "Tue Dec 15"),
        ] {
            let late = wait(&due(date), 7);
            assert!(late.late, "{date}");
            assert_eq!(
                late.phrase,
                format!("Waits until Wed Dec 30, after its due date ({day}): Send draft")
            );
        }
        for on_time in ["20261230T120000Z", "20270115T120000Z"] {
            assert!(!wait(&due(on_time), 7).late, "{on_time}");
        }

        let phrase = |action: ViewAction, task: &TwTask, others| {
            let report = action.report(task, others, now);
            format!("{} {}", report.glyph, report.phrase)
        };
        let high = TwTask {
            priority: Some("H".into()),
            ..plain.clone()
        };
        let low = TwTask {
            priority: Some("L".into()),
            ..plain.clone()
        };
        for (action, task, others, expected) in [
            (ViewAction::Complete, &plain, 0, "✓ Done: Send draft"),
            (ViewAction::Delete, &plain, 0, "✗ Deleted: Send draft"),
            (ViewAction::ToggleActive, &plain, 0, "▶ Started: Send draft"),
            (
                ViewAction::ToggleActive,
                &plain,
                2,
                "▶ Started, 2 other tasks stopped: Send draft",
            ),
            (
                ViewAction::ToggleActive,
                &started,
                0,
                "■ Stopped: Send draft",
            ),
            (
                ViewAction::Annotate("Ask Ana".into()),
                &plain,
                0,
                "✎ Note added: Send draft",
            ),
            (
                ViewAction::Rename("Send the draft".into()),
                &plain,
                0,
                "✎ New title: Send the draft",
            ),
            (
                ViewAction::CyclePriority,
                &plain,
                0,
                "▲ Priority H: Send draft",
            ),
            (
                ViewAction::CyclePriority,
                &high,
                0,
                "▼ Priority M: Send draft",
            ),
            (
                ViewAction::CyclePriority,
                &low,
                0,
                "▼ No priority: Send draft",
            ),
        ] {
            assert_eq!(phrase(action, task, others), expected);
        }
        // A long title is cut, never the fact before it.
        let long = task("u", &"東京 draft ".repeat(40));
        let report = wait(&long, 7);
        assert!(report.phrase.starts_with("Waits until Wed Dec 30: 東京"));
        assert!(report.phrase.ends_with('…'), "{}", report.phrase);
    }

    #[test]
    fn a_view_action_with_task_warnings_is_reported_as_a_warning() {
        use crate::domain::CommittedKind;
        use crate::history::CommittedItem;
        let item = |warning: Option<&str>| CommittedItem {
            kind: CommittedKind::Snooze,
            id: Some(3),
            uuid: None,
            description: "Write intro".into(),
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
            annotation: None,
            warning: warning.map(str::to_string),
            prior_state: None,
            undo: None,
        };
        let batch = |items| UndoBatch {
            batch_id: "b".into(),
            timestamp: Utc::now(),
            source: None,
            project: None,
            finding_tag: "finding".into(),
            items,
        };
        let report = Report {
            glyph: "⏸",
            phrase: "Waits until Wed Dec 30: Write intro".into(),
            late: false,
        };
        let clean = action_status(&batch(vec![item(None)]), &report);
        assert_eq!(
            clean,
            StatusMessage::information("⏸ Waits until Wed Dec 30: Write intro")
        );
        let warned = action_status(&batch(vec![item(Some("annotation failed"))]), &report);
        assert_eq!(warned.severity, Severity::Warning);
        assert_eq!(
            warned.text,
            "Waits until Wed Dec 30: Write intro (annotation failed)"
        );
    }

    fn task(uuid: &str, description: &str) -> TwTask {
        serde_json::from_value(serde_json::json!({
            "uuid": uuid, "description": description, "status": "pending"
        }))
        .unwrap()
    }

    fn writes<'a>(
        tw: &'a TaskwarriorClient,
        state: &'a Path,
        opts: &'a CommitOptions,
    ) -> ViewWrites<'a> {
        ViewWrites {
            scope: opts.default_project.as_deref(),
            tw,
            state_dir: state,
            opts,
            single_active: false,
        }
    }

    fn screen<'a>(view: View, writes: ViewWrites<'a>, tasks: Vec<TwTask>) -> Screen<'a> {
        Screen::new(tasks, view, writes, UiContext::plain_for_tests(80))
    }

    /// Fresh Taskwarrior store under `tmp`, without hooks: `(client, state_dir)`.
    fn isolated_store(tmp: &tempfile::TempDir) -> (TaskwarriorClient, std::path::PathBuf) {
        let taskrc = tmp.path().join("taskrc");
        let data = tmp.path().join("data");
        let hooks = tmp.path().join("hooks");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&hooks).unwrap();
        fs::write(
            &taskrc,
            format!(
                "data.location={}\nhooks.location={}\n",
                data.display(),
                hooks.display()
            ),
        )
        .unwrap();
        let tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);
        (tw, tmp.path().join("state"))
    }

    fn opts() -> CommitOptions {
        CommitOptions {
            default_project: Some("views".into()),
            ..Default::default()
        }
    }

    /// Add a task without recording it in undo history: its UUID.
    fn add(tw: &TaskwarriorClient, description: &str, priority: Option<Priority>) -> String {
        let item = StructuredItem {
            kind: ItemKind::Todo,
            description: description.into(),
            target: None,
            project: None,
            due: None,
            wait: None,
            priority,
            tags: vec!["keep".into()],
        };
        tw.commit_item(&item, &opts()).unwrap().uuid.unwrap()
    }

    fn get(tw: &TaskwarriorClient, uuid: &str) -> TwTask {
        tw.fetch_task(uuid).unwrap().unwrap()
    }

    fn newest_batch(state: &Path) -> UndoBatch {
        peek_last_undo_batch(state).unwrap().unwrap().batch
    }

    fn today_screen<'a>(tw: &'a TaskwarriorClient, w: ViewWrites<'a>) -> Screen<'a> {
        let (tasks, waiting) = load_today_tasks(tw, Some("views")).unwrap();
        screen(
            View::Today {
                all: false,
                waiting,
                inbox: 0,
            },
            w,
            tasks,
        )
    }

    fn select(screen: &mut Screen<'_>, uuid: &str) {
        screen.selected = screen.position(uuid).unwrap();
    }

    /// `u` reverts the change this screen made, found by its batch, even
    /// when another terminal recorded a change since; that change stays for `taskvoice undo`.
    #[test]
    fn undo_in_a_screen_reverts_its_own_change_and_never_a_later_one_from_elsewhere() {
        if !crate::taskwarrior::task_available_for_tests(
            "undo_in_a_screen_reverts_its_own_change_and_never_a_later_one_from_elsewhere",
        ) {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let (tw, state) = isolated_store(&tmp);
        let opts = opts();
        let alpha = add(&tw, "Alpha", Some(Priority::H));
        let bravo = add(&tw, "Bravo", None);
        let mut today = today_screen(&tw, writes(&tw, &state, &opts));
        select(&mut today, &alpha);
        today.apply(&ViewAction::Complete).unwrap();
        assert_eq!(
            today.status,
            Some(StatusMessage::information("✓ Done: Alpha").with_undo())
        );
        assert_eq!(today.tasks[today.selected].uuid, bravo);

        // Another terminal completes Bravo, recorded in the same history.
        let elsewhere = tw
            .apply_recorded_change_scoped(
                &bravo,
                &DirectChange::Complete,
                &opts,
                &state,
                "done",
                None,
            )
            .unwrap();
        assert_eq!(newest_batch(&state).batch_id, elsewhere.batch_id);

        today.undo_last().unwrap();
        assert_eq!(
            today.status,
            Some(StatusMessage::information("↶ Undone, open again: Alpha"))
        );
        assert_eq!(get(&tw, &alpha).status, "pending");
        assert_eq!(
            get(&tw, &bravo).status,
            "completed",
            "the other change stays"
        );
        assert_eq!(
            today.tasks[today.selected].uuid, alpha,
            "selection on Alpha again"
        );
        assert_eq!(newest_batch(&state).batch_id, elsewhere.batch_id);
        assert_eq!(today.session.count(Effect::Done), 0);

        today.undo_last().unwrap();
        assert_eq!(
            today.status,
            Some(StatusMessage::information(
                "Nothing to undo from this screen."
            ))
        );
        // `taskvoice undo` still takes back the other terminal's change.
        let undone = tw.undo_last_batch(&state).unwrap().unwrap();
        assert_eq!(undone.batch.batch_id, elsewhere.batch_id);
        assert_eq!(get(&tw, &bravo).status, "pending");
        assert!(peek_last_undo_batch(&state).unwrap().is_none());
    }

    /// A change made elsewhere to the same field after the screen's own is never overwritten:
    /// undo stops with the conflict, and the change stays in history for `taskvoice undo`.
    #[test]
    fn undo_in_a_screen_refuses_to_overwrite_a_later_change_to_the_task() {
        if !crate::taskwarrior::task_available_for_tests(
            "undo_in_a_screen_refuses_to_overwrite_a_later_change_to_the_task",
        ) {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let (tw, state) = isolated_store(&tmp);
        let opts = opts();
        let alpha = add(&tw, "Alpha", None);
        let mut today = today_screen(&tw, writes(&tw, &state, &opts));
        today.apply(&ViewAction::CyclePriority).unwrap();
        assert_eq!(get(&tw, &alpha).priority.as_deref(), Some("H"));
        let ours = newest_batch(&state).batch_id;
        let changed = std::process::Command::new("task")
            .args(tw_rc(&tmp))
            .args([&alpha, "modify", "priority:L"])
            .output()
            .unwrap();
        assert!(changed.status.success(), "{changed:?}");

        today.undo_last().unwrap();
        let status = today.status.clone().unwrap();
        assert_eq!(status.severity, Severity::Error, "{status:?}");
        assert!(status.text.starts_with("Not undone:"), "{status:?}");
        assert_eq!(get(&tw, &alpha).priority.as_deref(), Some("L"));
        assert_eq!(newest_batch(&state).batch_id, ours);
    }

    fn tw_rc(tmp: &tempfile::TempDir) -> [String; 3] {
        [
            format!("rc:{}", tmp.path().join("taskrc").display()),
            "rc.confirmation=no".into(),
            "rc.verbose=nothing".into(),
        ]
    }

    /// `plain` (priority L) to act on, and `other`, started through a recorded change: the
    /// batch that each undo must leave as the newest.
    fn plain_and_a_started_other(
        tw: &TaskwarriorClient,
        state: &Path,
        opts: &CommitOptions,
    ) -> (String, String, UndoBatch) {
        let plain = add(tw, "Plain target", Some(Priority::L));
        let other = add(tw, "Other target", None);
        let earlier = tw
            .apply_recorded_change_scoped(&other, &DirectChange::Start, opts, state, "start", None)
            .unwrap();
        (plain, other, earlier)
    }

    /// Each action in `view` is one recorded batch named after the screen, and `u` puts the task
    /// back as it was. Today reads the change and its list back with one `task export`: three
    /// `task` calls per action (read, write, read back), where 0.1.1 needed four; Triage needs
    /// three.
    fn assert_every_action_is_recorded_and_undone_exactly(view: View) {
        if !crate::taskwarrior::task_available_for_tests(
            "every_screen_action_is_recorded_and_undone_exactly",
        ) {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let (tw, state) = isolated_store(&tmp);
        let opts = opts();
        let (plain, other, earlier) = plain_and_a_started_other(&tw, &state, &opts);
        let in_a_week = Local::now().date_naive() + ChronoDuration::days(7);
        let original = get(&tw, &plain);
        let run = |action: ViewAction, label: &str, calls: usize| {
            let mut screen = match view {
                View::Today { .. } => today_screen(&tw, writes(&tw, &state, &opts)),
                View::Triage => screen(view, writes(&tw, &state, &opts), vec![get(&tw, &plain)]),
            };
            select(&mut screen, &plain);
            tw.reset_call_count();
            screen.apply(&action).unwrap();
            assert_eq!(tw.call_count(), calls, "{view:?} {label}: task calls");
            let status = screen.status.clone().unwrap();
            assert!(status.undo, "{label}: {status:?}");
            let batch = newest_batch(&state);
            assert_eq!(
                batch.source.as_deref(),
                Some(&*format!("{} {label}", view.name()))
            );
            let changed = get(&tw, &plain);
            screen.undo_last().unwrap();
            assert!(status.undo && screen.undo.is_empty(), "{label}");
            assert_eq!(newest_batch(&state).batch_id, earlier.batch_id, "{label}");
            (changed, get(&tw, &plain), screen)
        };
        let same = |a: &TwTask, b: &TwTask| {
            assert_eq!(
                (
                    &a.status,
                    &a.description,
                    &a.priority,
                    &a.wait,
                    &a.start,
                    &a.tags
                ),
                (
                    &b.status,
                    &b.description,
                    &b.priority,
                    &b.wait,
                    &b.start,
                    &b.tags
                )
            );
            assert_eq!(a.annotations.len(), b.annotations.len());
        };

        let (changed, restored, _) = run(ViewAction::Complete, "done", 3);
        assert_eq!(changed.status, "completed");
        assert!(changed.annotations.is_empty(), "no closing note");
        same(&restored, &original);

        let (changed, restored, _) = run(ViewAction::ToggleActive, "start", 3);
        assert!(changed.is_active());
        same(&restored, &original);
        // With single_active off, starting leaves the other active task running.
        assert!(get(&tw, &other).is_active());

        let (changed, restored, _) = run(
            ViewAction::Annotate("Checked with Ana".into()),
            "annotate",
            3,
        );
        assert_eq!(
            changed.annotations.last().unwrap().description,
            "Checked with Ana"
        );
        same(&restored, &original);

        let (changed, restored, _) = run(ViewAction::Rename("Renamed target".into()), "rename", 3);
        assert_eq!(changed.description, "Renamed target");
        same(&restored, &original);

        // L -> none; then from none the next press raises to H.
        let (changed, restored, _) = run(ViewAction::CyclePriority, "priority", 3);
        assert_eq!(changed.priority, None);
        same(&restored, &original);

        let (changed, restored, _) = run(ViewAction::Snooze { until: in_a_week }, "snooze", 3);
        assert!(changed.is_waiting_now());
        same(&restored, &original);

        let (changed, restored, _) = run(ViewAction::Delete, "delete", 3);
        assert_eq!(changed.status, "deleted");
        same(&restored, &original);
    }

    #[test]
    fn every_today_action_is_recorded_and_undone_exactly() {
        assert_every_action_is_recorded_and_undone_exactly(TODAY);
    }

    #[test]
    fn every_triage_action_is_recorded_and_undone_exactly() {
        assert_every_action_is_recorded_and_undone_exactly(View::Triage);
    }

    /// Deferring an active task stops it in the same batch; undo starts it again.
    #[test]
    fn deferring_an_active_task_stops_it_in_the_same_batch_and_undo_starts_it_again() {
        if !crate::taskwarrior::task_available_for_tests(
            "deferring_an_active_task_stops_it_in_the_same_batch_and_undo_starts_it_again",
        ) {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let (tw, state) = isolated_store(&tmp);
        let opts = opts();
        let (plain, _, earlier) = plain_and_a_started_other(&tw, &state, &opts);
        let in_a_week = Local::now().date_naive() + ChronoDuration::days(7);
        tw.start_task(&plain).unwrap();
        let started = get(&tw, &plain);
        let mut today = today_screen(&tw, writes(&tw, &state, &opts));
        select(&mut today, &plain);
        today
            .apply(&ViewAction::Snooze { until: in_a_week })
            .unwrap();
        let changed = get(&tw, &plain);
        assert!(!changed.is_active() && changed.is_waiting_now());
        assert_eq!(newest_batch(&state).items.len(), 2);
        let status = &today.status.as_ref().unwrap().text;
        assert!(status.contains("Stopped, waits until "), "{status}");
        today.undo_last().unwrap();
        let restored = get(&tw, &plain);
        assert_eq!((restored.start, restored.wait), (started.start, None));
        assert_eq!(newest_batch(&state).batch_id, earlier.batch_id);
    }

    /// With `behavior.single_active`, starting a task stops the other active tasks of
    /// the list in the same change, and undo restarts them.
    #[test]
    fn single_active_mode_stops_the_other_active_tasks_in_the_same_change() {
        if !crate::taskwarrior::task_available_for_tests(
            "single_active_mode_stops_the_other_active_tasks_in_the_same_change",
        ) {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let (tw, state) = isolated_store(&tmp);
        let opts = opts();
        let first = add(&tw, "First", None);
        let second = add(&tw, "Second", None);
        let third = add(&tw, "Third", None);
        tw.start_task(&first).unwrap();
        tw.start_task(&second).unwrap();
        let started_first = get(&tw, &first).start;
        let mut today = today_screen(
            &tw,
            ViewWrites {
                single_active: true,
                ..writes(&tw, &state, &opts)
            },
        );
        select(&mut today, &third);
        today.apply(&ViewAction::ToggleActive).unwrap();
        assert!(get(&tw, &third).is_active());
        assert!(!get(&tw, &first).is_active() && !get(&tw, &second).is_active());
        assert_eq!(newest_batch(&state).items.len(), 3);
        assert_eq!(
            today.status.as_ref().unwrap().text,
            "▶ Started, 2 other tasks stopped: Third"
        );
        assert_eq!(
            today.tasks[today.selected].uuid, third,
            "the selection follows Third"
        );

        today.undo_last().unwrap();
        assert!(!get(&tw, &third).is_active());
        assert_eq!(get(&tw, &first).start, started_first);
        assert!(get(&tw, &second).is_active());
    }

    /// Today goes through its tasks in the order of its groups. After `d`, `w` or `x` the task
    /// that took the place of the one that left is selected, also in the next group, and after
    /// the last task the one before it. The message says what happened and `u` takes it back.
    #[test]
    fn after_a_task_leaves_today_the_next_one_in_its_place_is_selected() {
        if !crate::taskwarrior::task_available_for_tests(
            "after_a_task_leaves_today_the_next_one_in_its_place_is_selected",
        ) {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let (tw, state) = isolated_store(&tmp);
        let opts = opts();
        let undated = add(&tw, "Undated", Some(Priority::H));
        let dated = |description: &str, due: i64| {
            let uuid = add(&tw, description, None);
            let due = Local::now().date_naive() + ChronoDuration::days(due);
            let set = std::process::Command::new("task")
                .args(tw_rc(&tmp))
                .args([&uuid, "modify", &format!("due:{due}")])
                .output()
                .unwrap();
            assert!(set.status.success(), "{set:?}");
            uuid
        };
        let far = dated("Far", 40);
        let soon = dated("Soon", 3);
        let sooner = dated("Sooner", 2);
        let missed = dated("Missed", -2);
        let mut today = today_screen(&tw, writes(&tw, &state, &opts));
        assert_eq!(
            today.uuids(),
            [&missed, &sooner, &soon, &far, &undated].map(String::clone)
        );

        let wait = ViewAction::Snooze {
            until: Local::now().date_naive() + ChronoDuration::days(7),
        };
        for (leaving, action, message, next) in [
            (&sooner, ViewAction::Complete, "✓ Done: Sooner", &soon),
            (&soon, wait.clone(), ": Soon", &far),
            (&undated, ViewAction::Delete, "✗ Deleted: Undated", &far),
            (&missed, wait, ": Missed", &far),
        ] {
            select(&mut today, leaving);
            today.apply(&action).unwrap();
            let status = today.status.clone().unwrap();
            assert!(status.text.ends_with(message), "{status:?}");
            assert!(status.undo, "{status:?}");
            assert_eq!(&today.tasks[today.selected].uuid, next, "{message}");
        }
        assert!(
            today
                .status
                .as_ref()
                .unwrap()
                .text
                .starts_with("Waits until"),
            "the date comes first: {:?}",
            today.status
        );
        // Taken back, the task is in its place again and selected.
        today.undo_last().unwrap();
        assert_eq!(today.uuids(), [&missed, &far].map(String::clone));
        assert_eq!(today.selected, 0);
        // A started task moves to the top and stays selected.
        select(&mut today, &far);
        today.apply(&ViewAction::ToggleActive).unwrap();
        assert_eq!(today.uuids(), [&far, &missed].map(String::clone));
        assert_eq!(today.selected, 0);
    }

    /// `x` asks once: only `y` deletes, any other key (Esc and q included) keeps the task and
    /// the screen open. A closed Triage card takes no further changes.
    #[test]
    fn delete_asks_once_and_any_other_key_keeps_the_task() {
        if !crate::taskwarrior::task_available_for_tests(
            "delete_asks_once_and_any_other_key_keeps_the_task",
        ) {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let (tw, state) = isolated_store(&tmp);
        let opts = opts();
        let alpha = add(&tw, "Alpha", None);
        let bravo = add(&tw, "Bravo", None);
        let mut triage = screen(
            View::Triage,
            writes(&tw, &state, &opts),
            vec![get(&tw, &alpha), get(&tw, &bravo)],
        );
        for keeps in [key(KeyCode::Esc), press('q'), press('d'), press('Y')] {
            assert!(triage.on_key(press('x'), true).unwrap());
            // The question takes the place of the key hints; no old message stays above it.
            assert!(matches!(triage.mode, Mode::ConfirmDelete { .. }));
            assert_eq!(triage.status, None);
            assert!(
                triage.on_key(keeps, true).unwrap(),
                "{keeps:?} closed the screen"
            );
            assert_eq!(triage.mode, Mode::Browse);
            assert_eq!(get(&tw, &alpha).status, "pending", "{keeps:?}");
        }
        // A `y` while the task is out of sight keeps it too.
        triage.on_key(press('x'), true).unwrap();
        triage.on_key(press('y'), false).unwrap();
        assert_eq!(get(&tw, &alpha).status, "pending");

        triage.on_key(press('x'), true).unwrap();
        triage.on_key(press('y'), true).unwrap();
        assert_eq!(get(&tw, &alpha).status, "deleted");
        assert_eq!(triage.selected, 1, "on to the next card");
        // Back on the deleted card, nothing more can be done to it.
        triage.on_key(press('k'), true).unwrap();
        triage.on_key(press('d'), true).unwrap();
        assert_eq!(get(&tw, &alpha).status, "deleted");
        assert!(
            triage
                .status
                .as_ref()
                .unwrap()
                .text
                .ends_with("is deleted already.")
        );
        // `n` keeps Bravo, the end card finishes with Enter.
        triage.on_key(press('j'), true).unwrap();
        triage.on_key(press('n'), true).unwrap();
        assert_eq!(triage.selected, 2);
        assert!(!triage.on_key(key(KeyCode::Enter), true).unwrap());
        assert_eq!(triage.session.kept.len(), 1);
        assert_eq!(triage.session.count(Effect::Deleted), 1);
    }
}
