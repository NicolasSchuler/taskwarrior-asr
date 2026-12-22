//! Today and Triage own one terminal and share the same selection and mutation safeguards.
//! Navigation can repeat, while mutations and confirmations require a fresh key press.

use std::{
    io::{self, Write},
    path::Path,
    time::Duration,
};

use chrono::{DateTime, Days, Local, NaiveDate};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::load_today_tasks;
use crate::domain::{
    CommitOptions, DirectChange, ItemKind, PatchField, Priority, StructuredItem, TaskPatch,
    TaskUpdate, TwTask,
};
use crate::history::UndoBatch;
use crate::shutdown::termination_requested;
use crate::taskwarrior::{TaskwarriorClient, TaskwarriorError, format_dated_due_pill, short_id};
use crate::tty;
use crate::ui::input::{drain_pending_key_events, read_prompt_line};
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{
    RenderEnv, Severity, StatusMessage, TodayView, render_today_selection, render_triage_selection,
    today_viewport_rows,
};
use crate::ui::{TerminalGuard, UiContext, sanitize_display_text, style};

/// A change the `today` or `triage` view applies to the selected task. Every action is recorded
/// in undo history as its own batch, so `taskvoice undo` reverts the most recent one.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ViewAction {
    Complete,
    /// Start the task, or stop it when it is already active.
    ToggleActive,
    Annotate(String),
    /// Hide the task until this date (`wait:` at the default wait time).
    Snooze {
        until: NaiveDate,
    },
    /// Raise the task to priority H.
    Promote,
    Delete,
}

/// Apply `action` to `task` from the `view` named (`today` / `triage`) and record it in undo
/// history with the source `"<view> <action>"`.
fn apply_view_action(
    tw: &TaskwarriorClient,
    state_dir: &Path,
    opts: &CommitOptions,
    view: &str,
    task: &TwTask,
    action: &ViewAction,
    scope: Option<&str>,
) -> Result<UndoBatch, TaskwarriorError> {
    let commit = |item: StructuredItem, label: &str| {
        let source = format!("{view} {label}");
        tw.commit_batch_scoped(&[item], opts, state_dir, Some(&source), scope)
    };
    let change = |change: DirectChange, label: &str| {
        let source = format!("{view} {label}");
        tw.apply_recorded_change_scoped(&task.uuid, &change, opts, state_dir, &source, scope)
    };
    let target_item = |kind: ItemKind, description: &str| StructuredItem {
        kind,
        description: description.to_string(),
        target: Some(task.uuid.clone()),
        project: None,
        due: None,
        wait: None,
        priority: None,
        tags: Vec::new(),
    };
    match action {
        ViewAction::Complete => commit(StructuredItem::complete(task.uuid.clone(), None), "done"),
        ViewAction::ToggleActive if task.is_active() => {
            commit(target_item(ItemKind::Stop, ""), "stop")
        }
        ViewAction::ToggleActive => commit(target_item(ItemKind::Start, ""), "start"),
        ViewAction::Annotate(note) => commit(target_item(ItemKind::Annotate, note), "annotate"),
        ViewAction::Snooze { until } => change(
            DirectChange::Snooze {
                wait: until.format("%Y-%m-%d").to_string(),
            },
            "snooze",
        ),
        ViewAction::Promote => change(
            DirectChange::Update(TaskUpdate {
                patch: TaskPatch {
                    priority: PatchField::Set(Priority::H),
                    ..TaskPatch::default()
                },
                note: None,
            }),
            "promote",
        ),
        ViewAction::Delete => change(DirectChange::Delete, "delete"),
    }
}

/// The status line after a `today` / `triage` action: `done` as information, or as a warning
/// carrying the warnings Taskwarrior reported for the changed task.
fn action_status(batch: &UndoBatch, done: String) -> StatusMessage {
    let warnings: Vec<&str> = batch
        .items
        .iter()
        .filter_map(|item| item.warning.as_deref())
        .collect();
    if warnings.is_empty() {
        StatusMessage::information(done)
    } else {
        StatusMessage::warning(format!("{done} ({})", warnings.join("; ")))
    }
}

impl ViewAction {
    /// The status line after the action on `task`, with dates relative to `now`.
    fn message(&self, task: &TwTask, now: DateTime<Local>) -> String {
        let title = &task.description;
        match self {
            Self::Complete => format!("✓ completed {title}"),
            Self::Annotate(_) => format!("✎ annotated {title}"),
            Self::Snooze { until } => {
                let day = format_dated_due_pill(&until.format("%Y-%m-%d").to_string(), now);
                format!("⏸ deferred until {day}: {title}")
            }
            Self::Promote => "promoted to P:H".into(),
            Self::ToggleActive if task.is_active() => format!("■ stopped {title}"),
            Self::ToggleActive => format!("▶ started {title}"),
            Self::Delete => format!("✗ deleted {title}"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum View {
    Today { all: bool, waiting: usize },
    Triage,
}

#[derive(Debug, PartialEq, Eq)]
enum Input {
    Quit,
    Previous,
    Next,
    Keep,
    Note,
    ConfirmDelete,
    CancelDelete,
    Change(ViewAction),
    Ignore,
}

fn interpret_key(view: View, key: KeyEvent, can_act: bool, pending_delete: bool) -> Input {
    let press = key.kind == KeyEventKind::Press;
    if press
        && (matches!(key.code, KeyCode::Esc | KeyCode::Char('q'))
            && !key.modifiers.intersects(
                KeyModifiers::CONTROL
                    | KeyModifiers::ALT
                    | KeyModifiers::SUPER
                    | KeyModifiers::META,
            )
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL)))
    {
        return Input::Quit;
    }
    if !can_act
        || key.kind == KeyEventKind::Release
        || key.modifiers.intersects(
            KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META,
        )
    {
        return Input::Ignore;
    }
    if pending_delete {
        return match key.code {
            _ if !press => Input::Ignore,
            KeyCode::Char('y' | 'Y') => Input::Change(ViewAction::Delete),
            _ => Input::CancelDelete,
        };
    }

    match (view, key.code) {
        (View::Today { .. }, KeyCode::Up | KeyCode::Char('k')) => Input::Previous,
        (View::Today { .. }, KeyCode::Down | KeyCode::Char('j')) => Input::Next,
        _ if !press => Input::Ignore,
        (View::Today { .. }, KeyCode::Char('s' | 'S')) => Input::Change(ViewAction::ToggleActive),
        (View::Today { .. }, KeyCode::Char('a' | 'A')) => Input::Note,
        (View::Triage, KeyCode::Char('p' | 'P')) => Input::Change(ViewAction::Promote),
        (View::Triage, KeyCode::Char('k' | 'K') | KeyCode::Enter) => Input::Keep,
        (_, KeyCode::Char('d' | 'D')) => Input::Change(ViewAction::Complete),
        (_, KeyCode::Char('x' | 'X')) => Input::ConfirmDelete,
        (_, KeyCode::Char('w' | 'W')) => {
            let days = if matches!((view, key.code), (View::Triage, KeyCode::Char('W'))) {
                30
            } else {
                7
            };
            let Some(until) = Local::now().date_naive().checked_add_days(Days::new(days)) else {
                return Input::Ignore;
            };
            Input::Change(ViewAction::Snooze { until })
        }
        _ => Input::Ignore,
    }
}

/// Keep warnings after the last Triage card disappears. The journal's top
/// entry can still be an unrelated earlier action if the latest append failed.
#[derive(Default)]
pub(super) struct Session {
    pub modified: bool,
    offer_undo: bool,
    warnings: Vec<String>,
    done: usize,
    deferred: usize,
    promoted: usize,
    dropped: usize,
    kept: usize,
}

impl Session {
    fn record(&mut self, action: &ViewAction, batch: &UndoBatch, message: String) -> StatusMessage {
        self.modified = true;
        self.offer_undo = batch.undo_available();
        match action {
            ViewAction::Complete => self.done += 1,
            ViewAction::Snooze { .. } => self.deferred += 1,
            ViewAction::Promote => self.promoted += 1,
            ViewAction::Delete => self.dropped += 1,
            ViewAction::Annotate(_) | ViewAction::ToggleActive => {}
        }
        let status = action_status(batch, message);
        if status.severity == Severity::Warning {
            self.warnings.push(status.text.clone());
        }
        status
    }

    pub fn finish(self, view: View, ui: UiContext) -> io::Result<()> {
        for warning in self.warnings {
            writeln!(
                io::stderr().lock(),
                "{} {}",
                style::amber(ui.color, "⚠"),
                sanitize_display_text(&warning)
            )?;
        }
        if matches!(view, View::Triage) {
            writeln!(
                io::stdout().lock(),
                "{} Triage complete: {} done · {} deferred · {} promoted · {} dropped · {} kept",
                style::green(ui.stdout_color, "✓"),
                self.done,
                self.deferred,
                self.promoted,
                self.dropped,
                self.kept
            )?;
        }
        if self.offer_undo {
            writeln!(
                io::stdout().lock(),
                "{}",
                style::dim(
                    ui.stdout_color,
                    "  undo: taskvoice undo (reverts the most recent change)"
                )
            )?;
        }
        Ok(())
    }
}

fn prompt_note(
    renderer: &mut InlineRenderer,
    guard: &mut TerminalGuard,
    ui: UiContext,
    task: &TwTask,
) -> anyhow::Result<Option<ViewAction>> {
    renderer.clear()?;
    guard.restore();
    let label = task
        .id
        .map(|id| format!("#{id}"))
        .unwrap_or_else(|| short_id(&task.uuid).to_owned());
    write!(io::stderr().lock(), "Note for {label}: ")?;
    io::stderr().flush()?;
    let note = read_prompt_line()?;
    *guard = TerminalGuard::enter(ui)?;
    drain_pending_key_events(ui);
    let note = note.trim();
    Ok((!note.is_empty()).then(|| ViewAction::Annotate(note.to_owned())))
}

/// The longest the screens wait for a key before checking for a termination signal, a resize
/// that sent no event, and the next minute. Nothing is drawn on these wake-ups unless something
/// visible changed.
const IDLE_WAKE: Duration = Duration::from_millis(250);

/// Follow a task that moved after starting, stopping or changing urgency. For a
/// removed task keep the same row, clamped to the last remaining row.
fn refreshed_index(tasks: &[TwTask], uuid: &str, previous: usize) -> usize {
    tasks
        .iter()
        .position(|task| task.uuid == uuid)
        .unwrap_or_else(|| previous.min(tasks.len().saturating_sub(1)))
}

/// Where the actions taken in `today` / `triage` are written: the project the view is limited
/// to (`None` for all projects), the Taskwarrior client, the state folder for undo history, and
/// the commit options.
pub(super) struct ViewWrites<'a> {
    pub(super) scope: Option<&'a str>,
    pub(super) tw: &'a TaskwarriorClient,
    pub(super) state_dir: &'a Path,
    pub(super) opts: &'a CommitOptions,
}

pub(super) fn interact(
    tasks: Vec<TwTask>,
    view: View,
    writes: ViewWrites<'_>,
    ui: UiContext,
) -> anyhow::Result<Session> {
    let mut renderer = InlineRenderer::full_screen(ui);
    let mut guard = TerminalGuard::enter_full_screen(ui)?;
    let result = interact_loop(&mut renderer, &mut guard, tasks, view, writes, ui);
    let clear = renderer.clear();
    guard.restore();
    let session = result?;
    clear?;
    Ok(session)
}

fn interact_loop(
    renderer: &mut InlineRenderer,
    guard: &mut TerminalGuard,
    mut tasks: Vec<TwTask>,
    mut view: View,
    writes: ViewWrites<'_>,
    ui: UiContext,
) -> anyhow::Result<Session> {
    let ViewWrites {
        scope,
        tw,
        state_dir,
        opts,
    } = writes;
    let mut session = Session::default();
    let mut selected = 0;
    let mut status = None;
    let mut pending_delete = false;
    let label = scope.unwrap_or("all projects");

    // Draw only when something on screen changed: a key, a resize, or the minute turning over
    // (due dates say "in 3h"). While idle the loop only wakes to notice a termination signal.
    let mut dirty = true;
    let mut drawn = None;
    while !termination_requested() {
        let (cols, rows) = ui.current_size();
        let minute = Local::now().timestamp().div_euclid(60);
        if dirty || drawn != Some((cols, rows, minute)) {
            let frame = match view {
                View::Today { waiting, all } => render_today_selection(
                    &TodayView {
                        tasks: &tasks,
                        waiting_count: waiting,
                        scope: label,
                        selected: Some(selected),
                        show_project: all,
                        status: status.as_ref(),
                        viewport_rows: today_viewport_rows(rows),
                    },
                    RenderEnv::new(ui, cols),
                ),
                View::Triage if selected == tasks.len() => break,
                View::Triage => render_triage_selection(
                    &tasks[selected],
                    selected,
                    tasks.len(),
                    label,
                    status.as_ref(),
                    RenderEnv::new(ui, cols),
                ),
            };
            renderer.render_selection(&frame)?;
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
        let input = interpret_key(view, key, renderer.can_act(), pending_delete);
        if input == Input::Quit {
            break;
        }
        let Some(task) = tasks.get(selected) else {
            continue;
        };
        let action = match input {
            Input::Previous | Input::Next => {
                selected = if input == Input::Previous {
                    selected.checked_sub(1).unwrap_or(tasks.len() - 1)
                } else {
                    (selected + 1) % tasks.len()
                };
                status = None;
                continue;
            }
            Input::Keep => {
                session.kept += 1;
                status = None;
                selected += 1;
                continue;
            }
            Input::ConfirmDelete => {
                let id = task
                    .id
                    .map(|n| format!("#{n}"))
                    .unwrap_or_else(|| short_id(&task.uuid).to_string());
                status = Some(StatusMessage::confirmation(format!(
                    "Press [y] to delete {id} or any other key to cancel"
                )));
                pending_delete = true;
                continue;
            }
            Input::CancelDelete => {
                status = Some(StatusMessage::information("Delete cancelled."));
                pending_delete = false;
                continue;
            }
            Input::Note => {
                let Some(note) = prompt_note(renderer, guard, ui, task)? else {
                    continue;
                };
                note
            }
            Input::Change(action) => action,
            Input::Ignore | Input::Quit => continue,
        };
        pending_delete = false;
        if termination_requested() {
            break;
        }
        let source = match view {
            View::Today { .. } => "today",
            View::Triage => "triage",
        };
        match apply_view_action(tw, state_dir, opts, source, task, &action, scope) {
            Ok(batch) => {
                status = Some(session.record(&action, &batch, action.message(task, Local::now())));
                match &mut view {
                    View::Today { waiting, .. } => {
                        let (refreshed, count) = load_today_tasks(tw, scope)?;
                        selected = refreshed_index(&refreshed, &task.uuid, selected);
                        tasks = refreshed;
                        *waiting = count;
                    }
                    View::Triage => selected += 1,
                }
            }
            Err(
                err @ (TaskwarriorError::MutationUnknown { .. }
                | TaskwarriorError::UnknownWrite { .. }),
            ) => {
                // A stale selection could repeat an already applied operation.
                return Err(err.into());
            }
            Err(err) => status = Some(StatusMessage::error(err.to_string())),
        }
        drain_pending_key_events(ui);
    }
    Ok(session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::peek_last_undo_batch;
    use chrono::{Duration as ChronoDuration, Utc};
    use std::fs;

    #[test]
    fn invisible_selection_and_repeat_keys_cannot_mutate() {
        let today = View::Today {
            all: false,
            waiting: 0,
        };
        for view in [today, View::Triage] {
            for key in ['d', 'w', 'x', 'y', 'a', 's', 'p'] {
                let mut event = KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE);
                assert_eq!(interpret_key(view, event, false, key == 'y'), Input::Ignore);
                event.kind = KeyEventKind::Repeat;
                assert_eq!(interpret_key(view, event, true, key == 'y'), Input::Ignore);
            }
            let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
            assert_eq!(
                interpret_key(view, key('d'), true, false),
                Input::Change(ViewAction::Complete)
            );
            assert_eq!(interpret_key(view, key('y'), true, false), Input::Ignore);
            assert_eq!(
                interpret_key(view, key('y'), true, true),
                Input::Change(ViewAction::Delete)
            );
            assert_eq!(
                interpret_key(view, key('d'), true, true),
                Input::CancelDelete
            );
            assert_eq!(interpret_key(view, key('q'), false, false), Input::Quit);
        }
    }

    /// A deferral reads like the other actions: a glyph, then the day it ends as the date pills
    /// show it.
    #[test]
    fn a_deferral_names_the_day_it_ends_after_a_glyph() {
        use chrono::TimeZone;
        let task: TwTask = serde_json::from_value(serde_json::json!({
            "uuid": "u", "description": "Send draft", "status": "pending"
        }))
        .unwrap();
        let now = Local
            .with_ymd_and_hms(2026, 12, 22, 10, 0, 0)
            .single()
            .unwrap();
        let in_a_week = NaiveDate::from_ymd_opt(2026, 12, 29).unwrap();
        assert_eq!(
            ViewAction::Snooze { until: in_a_week }.message(&task, now),
            "⏸ deferred until Tue Dec 29 · in 7d: Send draft"
        );
        let tomorrow = NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();
        assert_eq!(
            ViewAction::Snooze { until: tomorrow }.message(&task, now),
            "⏸ deferred until Wed Dec 23 · tomorrow: Send draft"
        );
    }

    #[test]
    fn refresh_tracks_task_identity_when_active_tasks_move_up() {
        let task = |uuid| {
            serde_json::from_value(serde_json::json!({
                "uuid": uuid, "description": "title", "status": "pending"
            }))
            .unwrap()
        };
        let reordered = [task("second"), task("first")];
        assert_eq!(refreshed_index(&reordered, "second", 1), 0);
        assert_eq!(refreshed_index(&reordered[..1], "first", 1), 0);
        assert_eq!(refreshed_index(&[], "second", 1), 0);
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
        let clean = action_status(&batch(vec![item(None)]), "deferred".into());
        assert_eq!(clean, StatusMessage::information("deferred"));
        let warned = action_status(
            &batch(vec![item(Some("annotation failed"))]),
            "deferred".into(),
        );
        assert_eq!(warned.severity, Severity::Warning);
        assert_eq!(warned.text, "deferred (annotation failed)");
        let mut session = Session {
            offer_undo: true,
            ..Session::default()
        };
        session.record(
            &ViewAction::Complete,
            &batch(vec![item(Some("history unavailable"))]),
            "done".into(),
        );
        assert!(!session.offer_undo);
        assert_eq!(session.warnings, ["done (history unavailable)"]);
    }

    /// Fresh Taskwarrior store under `tmp`: `(client, state_dir)`.
    fn isolated_store(tmp: &tempfile::TempDir) -> (TaskwarriorClient, std::path::PathBuf) {
        let taskrc = tmp.path().join("taskrc");
        let data = tmp.path().join("data");
        fs::create_dir_all(&data).unwrap();
        fs::write(&taskrc, format!("data.location={}\n", data.display())).unwrap();
        let tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);
        (tw, tmp.path().join("state"))
    }

    fn new_todo(
        description: &str,
        priority: Option<Priority>,
        wait: Option<&str>,
    ) -> StructuredItem {
        StructuredItem {
            kind: ItemKind::Todo,
            description: description.into(),
            target: None,
            project: None,
            due: None,
            wait: wait.map(ToString::to_string),
            priority,
            tags: vec!["keep".into()],
        }
    }

    /// An isolated store whose newest undo batch is `earlier_batch_id`.
    struct ViewHarness<'a> {
        tw: &'a TaskwarriorClient,
        state: &'a Path,
        opts: &'a CommitOptions,
        earlier_batch_id: &'a str,
    }

    /// Apply `action` from `view`, check that it is the batch `undo` would act on, undo it, and
    /// check that the earlier batch is on top again. Returns the task as it was right after the
    /// action and after the undo.
    fn act_then_undo(
        h: &ViewHarness<'_>,
        view: &str,
        uuid: &str,
        action: &ViewAction,
        expected_label: &str,
    ) -> (TwTask, TwTask) {
        let (tw, state, opts, earlier_batch_id) = (h.tw, h.state, h.opts, h.earlier_batch_id);
        let before = tw.fetch_task(uuid).unwrap().unwrap();
        let batch = apply_view_action(
            tw,
            state,
            opts,
            view,
            &before,
            action,
            opts.default_project.as_deref(),
        )
        .unwrap();
        assert_eq!(batch.items.len(), 1);
        assert_eq!(batch.items[0].warning, None, "{action:?}");

        let peeked = peek_last_undo_batch(state).unwrap().unwrap().batch;
        assert_eq!(
            peeked.batch_id, batch.batch_id,
            "{action:?} was not recorded"
        );
        assert_eq!(
            peeked.source.as_deref(),
            Some(format!("{view} {expected_label}").as_str())
        );
        assert_eq!(peeked.items[0].uuid.as_deref(), Some(uuid));
        assert_eq!(peeked.items[0].description, before.description);

        let changed = tw.fetch_task(uuid).unwrap().unwrap();
        let undone = tw.undo_last_batch(state).unwrap().unwrap();
        assert_eq!(undone.batch.batch_id, batch.batch_id);
        let restored = tw.fetch_task(uuid).unwrap().unwrap();
        let top = peek_last_undo_batch(state).unwrap().unwrap().batch;
        assert_eq!(
            top.batch_id, earlier_batch_id,
            "undo touched the earlier batch"
        );
        (changed, restored)
    }

    #[test]
    fn today_and_triage_actions_are_recorded_and_undo_reverts_exactly_them() {
        if !crate::taskwarrior::task_available_for_tests(
            "today_and_triage_actions_are_recorded_and_undo_reverts_exactly_them",
        ) {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let (tw, state) = isolated_store(&tmp);
        let opts = CommitOptions {
            default_project: Some("views".into()),
            ..Default::default()
        };
        // Targets are created without recording, so the only history is the earlier capture.
        let plain = tw
            .commit_item(&new_todo("Plain target", Some(Priority::L), None), &opts)
            .unwrap()
            .uuid
            .unwrap();
        let waited = tw
            .commit_item(&new_todo("Waited target", None, Some("2020-01-02")), &opts)
            .unwrap()
            .uuid
            .unwrap();
        let earlier = tw
            .commit_batch_with_source(
                &[new_todo("Earlier capture", None, None)],
                &opts,
                &state,
                Some("record"),
            )
            .unwrap();
        let earlier_uuid = earlier.items[0].uuid.clone().unwrap();
        let harness = ViewHarness {
            tw: &tw,
            state: &state,
            opts: &opts,
            earlier_batch_id: &earlier.batch_id,
        };
        let run = |view: &str, uuid: &str, action: ViewAction, label: &str| {
            act_then_undo(&harness, view, uuid, &action, label)
        };
        let before_plain = tw.fetch_task(&plain).unwrap().unwrap();
        let before_waited = tw.fetch_task(&waited).unwrap().unwrap();
        assert!(before_waited.wait.is_some());

        // The title displayed for a selection is never a closing annotation.
        for view in ["today", "triage"] {
            let (changed, restored) = run(view, &plain, ViewAction::Complete, "done");
            assert_eq!(changed.status, "completed");
            assert!(changed.annotations.is_empty(), "{view}: {changed:?}");
            assert!(restored.annotations.is_empty());
        }

        // today: start, then stop (on an active task), annotate, snooze, delete.
        let (changed, restored) = run("today", &plain, ViewAction::ToggleActive, "start");
        assert!(changed.is_active());
        assert!(!restored.is_active());

        tw.start_task(&plain).unwrap();
        let (changed, restored) = run("today", &plain, ViewAction::ToggleActive, "stop");
        assert!(!changed.is_active());
        assert!(restored.is_active());
        tw.stop_task(&plain).unwrap();

        let note = "Checked with Ana";
        let (changed, restored) = run(
            "today",
            &plain,
            ViewAction::Annotate(note.into()),
            "annotate",
        );
        assert!(changed.annotations.iter().any(|a| a.description == note));
        assert!(restored.annotations.iter().all(|a| a.description != note));

        let until = Local::now().date_naive() + ChronoDuration::days(7);
        let (changed, restored) = run("today", &plain, ViewAction::Snooze { until }, "snooze");
        assert!(changed.is_waiting_now());
        assert_eq!(restored.wait, None);

        tw.start_task(&plain).unwrap();
        let active_before_delete = tw.fetch_task(&plain).unwrap().unwrap();
        let (changed, restored) = run("today", &plain, ViewAction::Delete, "delete");
        assert_eq!(changed.status, "deleted");
        assert_eq!(restored.status, "pending");
        assert_eq!(restored.start, active_before_delete.start);
        tw.stop_task(&plain).unwrap();

        // triage: promote, snooze over an existing wait, delete.
        let (changed, restored) = run("triage", &plain, ViewAction::Promote, "promote");
        assert_eq!(changed.priority.as_deref(), Some("H"));
        assert_eq!(restored.priority, before_plain.priority);
        assert_eq!(restored.tags, before_plain.tags);
        assert_eq!(restored.description, before_plain.description);

        let until = Local::now().date_naive() + ChronoDuration::days(30);
        let (changed, restored) = run("triage", &waited, ViewAction::Snooze { until }, "snooze");
        assert_ne!(changed.wait, before_waited.wait);
        assert_eq!(restored.wait, before_waited.wait);

        let (changed, restored) = run("triage", &waited, ViewAction::Delete, "delete");
        assert_eq!(changed.status, "deleted");
        assert_eq!(restored.status, "pending");
        assert_eq!(restored.wait, before_waited.wait);

        // The earlier capture was never touched.
        let earlier_task = tw.fetch_task(&earlier_uuid).unwrap().unwrap();
        assert_eq!(earlier_task.status, "pending");
    }

    #[test]
    fn control_modifiers_do_not_trigger_mutations_in_today_or_triage() {
        for view in [
            View::Today {
                all: false,
                waiting: 0,
            },
            View::Triage,
        ] {
            for ch in ['d', 'w', 'x', 's', 'a', 'p', 'k', 'j', 'q'] {
                let ctrl = KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);
                assert_eq!(
                    interpret_key(view, ctrl, true, false),
                    Input::Ignore,
                    "Ctrl+{ch} must not act in {view:?}"
                );
            }
            let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
            assert_eq!(interpret_key(view, ctrl_c, true, false), Input::Quit);
        }
    }
}
