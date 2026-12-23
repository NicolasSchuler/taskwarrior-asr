//! Review on a terminal: the cards, the keys that change them, the fields opened in place with
//! `e` or Tab, undo with `u`, and the round trip through the editor with `E`.

use super::super::editor::{DraftEntry, EditorOutcome, KeptDraft, edit_items_in_editor};
use super::super::workspace::{pin_resolvable_targets, pin_review_targets};
use super::cards::{CardExtras, ReviewCard, after_editor, canonical};
use super::fields::{apply_field, field_hint, field_input};
use super::keys::{ReviewKey, is_ctrl_c, review_key};
use super::owners::{others_skipped_notice, skip_others};
use super::summary::{ClipboardFate, Saving, TranscriptFate};
use super::{ReviewDecision, ReviewRequest, effective_review_commit_opts, left_out_lines};
use crate::capture_commit::CaptureReview;
use crate::config::display_path;
use crate::domain::{CommitOptions, ItemKind, Priority, StructuredItem};
use crate::planning::plan_batch;
use crate::shutdown::termination_requested;
use crate::spellings;
use crate::text::spelling::{Correction, corrections};
use crate::tty;
use crate::ui::input::{LastCancelKey, drain_pending_key_events, is_discard_key};
use crate::ui::line_edit::{LineEdit, LineEditKey};
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{
    CaptureInput, CardField, FormView, HelpOverlay, LEFT_OUT_ROWS, RenderEnv, ReviewViewState,
    render_review_help, render_review_selection, render_transcript_overlay,
    review_transcript_is_cut, review_visible_cards,
};
use crate::ui::{TerminalGuard, sanitize_display_text, usable_size};
use crossterm::event::{Event, KeyEvent, KeyEventKind};
use std::time::{Duration, Instant};

/// How many changes `u` can take back.
const UNDO_DEPTH: usize = 100;

/// Everything a change in Review can alter, as it was before the change.
#[derive(Debug, Clone)]
struct Snapshot {
    cards: Vec<ReviewCard>,
    selected: usize,
    transcript: Option<String>,
    transcript_edited: bool,
}

/// One Review on a terminal.
struct Session<'a> {
    request: ReviewRequest<'a>,
    cards: Vec<ReviewCard>,
    view: ReviewViewState,
    /// The `?` overlay while it is open.
    help: Option<HelpOverlay>,
    /// A one-line message in the status row, and whether it is information rather than a
    /// warning.
    notice: Option<(String, bool)>,
    undo: Vec<Snapshot>,
    transcript: Option<String>,
    /// The transcript was changed in the editor, so it goes with every new task as written.
    transcript_edited: bool,
    /// The options before skips and projects are taken into account.
    base_opts: CommitOptions,
    /// The selected card's item while its fields are open; saved to the card with Enter.
    draft: Option<StructuredItem>,
    /// A spelling the last edit corrected, which `m` remembers.
    spelling: Option<Correction>,
    /// An editor draft with a mistake in it, which the next `E` opens again.
    kept_draft: Option<KeptDraft>,
}

pub(super) fn run(
    renderer: &mut InlineRenderer,
    guard: &mut TerminalGuard,
    mut items: Vec<StructuredItem>,
    request: ReviewRequest<'_>,
) -> anyhow::Result<ReviewDecision> {
    let ui = request.ui;
    // Pin resolvable targets up front without aborting Review, so a saved batch containing one
    // closed or moved target can still be opened, skipped or edited.
    let unresolved = pin_resolvable_targets(&mut items, request.open_tasks);

    // Prevent queued keystrokes pressed during ASR/LLM from accidentally committing Review.
    drain_pending_key_events(ui);

    let mut session = Session::new(items, &unresolved, request);
    let mut size = ui.current_size();
    let mut last_cancel_key = LastCancelKey::default();

    loop {
        if termination_requested() {
            return Ok(ReviewDecision::Cancel);
        }
        session.draw(renderer, size)?;

        while !tty::poll_event(Duration::from_millis(50))? {
            if termination_requested() {
                return Ok(ReviewDecision::Cancel);
            }
        }
        let key = match tty::read_event()? {
            Event::Key(key) => key,
            Event::Resize(new_cols, new_rows) => {
                size = usable_size(new_cols, new_rows);
                continue;
            }
            _ => continue,
        };
        if is_ctrl_c(&key) {
            return Ok(ReviewDecision::Cancel);
        }
        // The key press that closes an overlay does nothing else.
        if let Some(help) = &mut session.help {
            if !help.key(&key) {
                session.help = None;
            }
            continue;
        }
        if session.view.transcript_open {
            session.view.transcript_open = key.kind != KeyEventKind::Press;
            continue;
        }
        if session.view.form.is_some() {
            session.form_key(&key);
            continue;
        }
        let since_previous = last_cancel_key.since_previous(is_discard_key(&key), Instant::now());
        let visible = renderer.selection_visible();
        let selected_skipped = session
            .cards
            .get(session.view.selected)
            .is_some_and(|card| card.skipped);
        let action = review_key(
            &key,
            session.cards.len(),
            selected_skipped,
            session.request.allow_rerecord,
            session.view.confirm_discard,
            since_previous,
        );
        match action {
            ReviewKey::Commit if !visible || !renderer.can_act() || termination_requested() => {}
            ReviewKey::Commit => {
                if let Some(decision) = session.commit() {
                    return Ok(decision);
                }
            }
            ReviewKey::Edit => {
                renderer.clear()?;
                guard.restore();
                session.edit_in_editor();
                *guard = TerminalGuard::enter(ui)?;
                drain_pending_key_events(ui);
                // The terminal may have been resized while the editor had it.
                size = ui.current_size();
            }
            ReviewKey::ReRecord if visible => return Ok(ReviewDecision::ReRecord),
            ReviewKey::Discard => return Ok(ReviewDecision::Cancel),
            ReviewKey::AskDiscard => session.view.confirm_discard = true,
            ReviewKey::KeepReviewing => session.view.confirm_discard = false,
            ReviewKey::Help => session.help = Some(HelpOverlay::default()),
            // Keys that act on a card wait until the cards are on screen.
            _ if !visible => {}
            other => session.card_key(other),
        }
    }
}

impl<'a> Session<'a> {
    fn new(items: Vec<StructuredItem>, unresolved: &[usize], request: ReviewRequest<'a>) -> Self {
        let mut cards = ReviewCard::deal(
            items,
            unresolved,
            request.open_tasks,
            request.recent_findings,
        );
        let others = skip_others(&mut cards, request.extras.my_name);
        let mut view =
            ReviewViewState::new(request.cfg.ui.show_raw_commands, request.allow_rerecord);
        view.input = match (request.audio_stages, request.extras.from_file) {
            (false, _) => CaptureInput::Text,
            (true, false) => CaptureInput::Microphone,
            (true, true) => CaptureInput::File,
        };
        view.clipboard = request.extras.clipboard.map(ToString::to_string);
        view.proposed_from = request.extras.proposed_from.map(ToString::to_string);
        view.leaving = request.extras.leaving;
        view.left_out = left_out_lines(request.extras.left_out);
        let notice = (!unresolved.is_empty()).then(|| {
            (
                "Some of these tasks are no longer open: skip them with Space or change them \
                 with E before saving."
                    .to_string(),
                false,
            )
        });
        let notice = notice.or_else(|| {
            (others && request.combined_warning.is_none()).then(|| {
                (
                    others_skipped_notice(request.extras.my_name, "Space brings one back."),
                    true,
                )
            })
        });
        Self {
            transcript: request.transcript_preview.map(ToString::to_string),
            base_opts: request.commit_opts.clone(),
            request,
            cards,
            view,
            help: None,
            notice,
            undo: Vec::new(),
            transcript_edited: false,
            draft: None,
            spelling: None,
            kept_draft: None,
        }
    }

    /// The options a commit of the cards as they stand would use: no transcript after a skip,
    /// or when the items go to different projects.
    fn effective_opts(&self) -> CommitOptions {
        effective_review_commit_opts(
            &self.base_opts,
            self.cards.iter().map(|card| &card.item),
            self.cards.iter().any(|card| card.skipped),
            self.request.open_tasks,
            self.transcript_edited,
        )
    }

    /// The items a commit would save, with the open form's draft in place of its card's item.
    fn active_items(&self) -> Vec<StructuredItem> {
        self.cards
            .iter()
            .enumerate()
            .filter(|(_, card)| !card.skipped)
            .map(|(at, card)| self.shown_item(at, card).clone())
            .collect()
    }

    fn shown_item<'s>(&'s self, at: usize, card: &'s ReviewCard) -> &'s StructuredItem {
        match &self.draft {
            Some(draft) if at == self.view.selected => draft,
            _ => &card.item,
        }
    }

    /// What a commit would save, for the line above the keys.
    fn saving(&self, opts: &CommitOptions) -> Option<Saving> {
        let plan = plan_batch(&self.active_items(), opts).ok()?;
        let transcript = TranscriptFate::of(
            &plan,
            &self.base_opts,
            self.transcript.as_deref(),
            self.cards.iter().any(|card| card.skipped) && !self.transcript_edited,
        );
        Some(Saving {
            kept: plan.items().len(),
            transcript,
            clipboard: ClipboardFate::of(&plan, self.request.extras.clipboard),
        })
    }

    fn draw(&mut self, renderer: &mut InlineRenderer, size: (usize, usize)) -> anyhow::Result<()> {
        let ui = self.request.ui;
        let (cols, rows) = size;
        let left_out_rows = self.view.left_out.len().min(LEFT_OUT_ROWS);
        self.view.max_visible_cards = Some(review_visible_cards(rows - left_out_rows.min(rows)));
        let opts = self.effective_opts();
        self.view.can_undo = !self.undo.is_empty();
        self.view.spelling_offered = self.spelling.is_some();
        self.view.transcript_cut = review_transcript_is_cut(self.transcript.as_deref(), cols);
        self.view.summary = self.saving(&opts).and_then(Saving::line);
        self.view.header = self
            .request
            .extras
            .header
            .map(|header| header(RenderEnv::new(ui, cols)));
        let (banner, informational) = match &self.notice {
            Some((text, info)) => (Some(text.as_str()), *info),
            None => (self.request.combined_warning, false),
        };
        self.view.informational = informational;
        // The fix goes under the fallback warning, not under a notice that replaced it.
        self.view.warning_hint = self
            .notice
            .is_none()
            .then(|| self.request.fallback_advice())
            .flatten();

        let extras: Vec<CardExtras> = self
            .cards
            .iter()
            .map(|card| CardExtras::of(card, &opts))
            .collect();
        let card_views: Vec<_> = self
            .cards
            .iter()
            .zip(&extras)
            .enumerate()
            .map(|(at, (card, extra))| {
                let mut view = extra.view(card);
                view.item = self.shown_item(at, card);
                view
            })
            .collect();
        if let Some(mut help) = self.help.clone() {
            let lines = render_review_help(&mut help, &self.view, &card_views, size, ui.color);
            self.help = Some(help);
            renderer.render(&lines)?;
            return Ok(());
        }
        if self.view.transcript_open
            && let Some(transcript) = self.transcript.as_deref()
        {
            renderer.render(&render_transcript_overlay(transcript, cols, ui.color))?;
            return Ok(());
        }
        let repo_badge = self.request.ctx.badge_label();
        let frame = render_review_selection(
            self.transcript.as_deref(),
            &card_views,
            &opts,
            repo_badge.as_deref(),
            &self.view,
            banner,
            RenderEnv::new(ui, cols),
        );
        renderer.render_selection(&frame)?;
        Ok(())
    }

    fn warn(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), false));
    }

    fn inform(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), true));
    }

    /// Remember the cards as they are, so `u` can bring them back after the next change.
    fn remember(&mut self) {
        if self.undo.len() == UNDO_DEPTH {
            self.undo.remove(0);
        }
        self.undo.push(Snapshot {
            cards: self.cards.clone(),
            selected: self.view.selected,
            transcript: self.transcript.clone(),
            transcript_edited: self.transcript_edited,
        });
    }

    fn undo(&mut self) {
        let Some(snapshot) = self.undo.pop() else {
            self.inform("Nothing to undo yet.");
            return;
        };
        self.cards = snapshot.cards;
        self.view.selected = snapshot.selected;
        self.view.clamp_selection(self.cards.len());
        self.transcript = snapshot.transcript;
        self.transcript_edited = snapshot.transcript_edited;
        self.base_opts.raw_transcript = self.attached_transcript();
        self.spelling = None;
        self.inform("Undid the last change.");
    }

    /// The transcript a commit attaches before skips and projects are considered.
    fn attached_transcript(&self) -> Option<String> {
        let cfg = self.request.cfg;
        if self.transcript_edited {
            cfg.behavior
                .annotate_transcript
                .then(|| self.transcript.clone())
                .flatten()
        } else {
            self.request.commit_opts.raw_transcript.clone()
        }
    }

    /// Enter: the items that are not skipped, checked as the commit will check them, or `None`
    /// with the reason in the status row.
    fn commit(&mut self) -> Option<ReviewDecision> {
        let mut selected: Vec<StructuredItem> = self
            .cards
            .iter()
            .filter(|card| !card.skipped)
            .map(|card| card.item.clone())
            .collect();
        if selected.is_empty() {
            self.warn("All items are skipped: bring one back with Space, or press Esc to leave.");
            return None;
        }
        if let Err(error) = pin_review_targets(&mut selected, self.request.open_tasks) {
            self.warn(format!("Edit or skip the invalid item. {error}"));
            return None;
        }
        match plan_batch(&selected, &self.effective_opts()) {
            Ok(plan) => Some(ReviewDecision::Commit {
                items: plan.items,
                transcript: plan.options.raw_transcript,
                review: CaptureReview::Confirmed,
            }),
            Err(error) => {
                self.warn(format!("Edit or skip the invalid item. {error}"));
                None
            }
        }
    }

    /// A key that acts on the selected card or on what Review shows.
    fn card_key(&mut self, key: ReviewKey) {
        let count = self.cards.len();
        match key {
            ReviewKey::SelectPrevious => {
                self.view.select_prev(count);
                self.notice = None;
            }
            ReviewKey::SelectNext => {
                self.view.select_next(count);
                self.notice = None;
            }
            ReviewKey::SelectFirst => {
                self.view.select_first();
                self.notice = None;
            }
            ReviewKey::SelectLast => {
                self.view.select_last(count);
                self.notice = None;
            }
            ReviewKey::ToggleSkip => {
                self.remember();
                if let Some(card) = self.cards.get_mut(self.view.selected) {
                    card.skipped = !card.skipped;
                }
                self.notice = None;
            }
            ReviewKey::EditFields => self.open_form(),
            ReviewKey::Merge => self.merge(),
            ReviewKey::ToggleType => self.toggle_type(),
            ReviewKey::CyclePriority => self.cycle_priority(),
            ReviewKey::Undo => self.undo(),
            ReviewKey::RememberSpelling => self.remember_spelling(),
            ReviewKey::ShowTranscript => {
                if self
                    .transcript
                    .as_deref()
                    .is_some_and(|text| !text.trim().is_empty())
                {
                    self.view.transcript_open = true;
                } else {
                    self.inform("There is no transcript to show.");
                }
            }
            ReviewKey::ToggleCommands => {
                self.view.show_raw_commands = !self.view.show_raw_commands;
            }
            ReviewKey::Commit
            | ReviewKey::Edit
            | ReviewKey::ReRecord
            | ReviewKey::Help
            | ReviewKey::AskDiscard
            | ReviewKey::KeepReviewing
            | ReviewKey::Discard
            | ReviewKey::Nothing => {}
        }
    }

    /// The selected card when it can be changed, or `None` with the reason in the status row.
    fn changeable(&mut self) -> Option<usize> {
        let at = self.view.selected;
        if self.cards.get(at)?.skipped {
            self.inform("This item is skipped: press Space to bring it back first.");
            return None;
        }
        Some(at)
    }

    fn toggle_type(&mut self) {
        let Some(at) = self.changeable() else {
            return;
        };
        let next = match self.cards[at].item.kind {
            ItemKind::Todo => ItemKind::Finding,
            ItemKind::Finding => ItemKind::Todo,
            ItemKind::Complete
            | ItemKind::Update
            | ItemKind::Annotate
            | ItemKind::Start
            | ItemKind::Stop => {
                self.inform(
                    "Only a new task or finding switches type; press E to change this item.",
                );
                return;
            }
        };
        self.remember();
        self.cards[at].item.kind = next;
        self.inform(match next {
            ItemKind::Finding => "Now a finding, not a task.",
            _ => "Now a task, not a finding.",
        });
    }

    fn cycle_priority(&mut self) {
        let Some(at) = self.changeable() else {
            return;
        };
        let kind = self.cards[at].item.kind;
        if !kind.accepts_schedule() {
            self.inform(format!("{} has no priority.", kind_phrase(kind)));
            return;
        }
        self.remember();
        let item = &mut self.cards[at].item;
        item.priority = match item.priority {
            None => Some(Priority::H),
            Some(Priority::H) => Some(Priority::M),
            Some(Priority::M) => Some(Priority::L),
            Some(Priority::L) => None,
        };
        let now = item.priority.map_or("none", Priority::word);
        self.inform(format!("Priority: {now}."));
    }

    fn merge(&mut self) {
        let Some(at) = self.changeable() else {
            return;
        };
        if self.cards[at].merge_key().is_none() {
            self.inform("a adds a new item to the open task it looks like; none matches this one.");
            return;
        }
        self.remember();
        self.cards[at].cycle_merge();
        self.notice = None;
    }

    fn remember_spelling(&mut self) {
        let Some(correction) = self.spelling.take() else {
            self.inform("Nothing to remember: m keeps a name or term you corrected in an edit.");
            return;
        };
        let project = self.request.ctx.project.as_deref();
        match spellings::remember(
            self.request.state_dir,
            &correction.spelling,
            Some(&correction.heard),
            project,
        ) {
            Ok(stored) => {
                let scope = stored
                    .project
                    .as_deref()
                    .map_or("every project".to_string(), sanitize_display_text);
                let mut text = format!(
                    "Remembered “{}” for {scope}.",
                    sanitize_display_text(&stored.spelling)
                );
                if !self.request.cfg.behavior.remember_spellings {
                    text.push_str(" Captures use it once behavior.remember_spellings is on.");
                }
                self.inform(text);
            }
            Err(error) => self.warn(format!("Could not remember the spelling: {error}")),
        }
    }

    /// Offer to remember a name or term an edit corrected.
    fn offer_spelling(&mut self, before: &str, after: &str) {
        if let Some(found) = corrections(before, after).into_iter().next() {
            self.inform(format!(
                "Corrected “{}” to “{}”: press m to remember the spelling.",
                sanitize_display_text(&found.heard),
                sanitize_display_text(&found.spelling)
            ));
            self.spelling = Some(found);
        }
    }

    /// `e` or Tab: open the selected card's fields, the first one focused.
    fn open_form(&mut self) {
        let Some(at) = self.changeable() else {
            return;
        };
        let item = self.cards[at].item.clone();
        let fields = CardField::offered(item.kind);
        if fields.is_empty() {
            self.inform(format!(
                "{} has nothing to fill in; press E to change it.",
                kind_phrase(item.kind)
            ));
            return;
        }
        let opts = self.effective_opts();
        let first = fields[0];
        self.view.form = Some(FormView {
            editor: LineEdit::new(&field_input(
                first,
                &item,
                &self.request.cfg.behavior.default_due_time,
            )),
            hint: field_hint(first, item.kind, &opts),
            fields,
            focused: 0,
            error: None,
        });
        self.draft = Some(item);
        self.notice = None;
    }

    /// A key while the form is open: typing goes to the focused field; Tab and Shift-Tab (or the
    /// arrows) keep its value and move on, Enter saves the card, Esc leaves it as it was.
    fn form_key(&mut self, key: &KeyEvent) {
        let (Some(form), Some(draft)) = (self.view.form.as_mut(), self.draft.as_mut()) else {
            return;
        };
        let step = match form.editor.handle(key) {
            LineEditKey::Edited => {
                form.error = None;
                return;
            }
            LineEditKey::Moved | LineEditKey::Ignored => return,
            LineEditKey::Cancel => {
                self.view.form = None;
                self.draft = None;
                return;
            }
            LineEditKey::Next => Some(1),
            LineEditKey::Previous => Some(form.fields.len() - 1),
            LineEditKey::Submit => None,
        };
        let opts = effective_review_commit_opts(
            &self.base_opts,
            self.cards.iter().map(|card| &card.item),
            self.cards.iter().any(|card| card.skipped),
            self.request.open_tasks,
            self.transcript_edited,
        );
        let field = form.fields[form.focused];
        let result = if step.is_some() {
            // While stepping between fields (Tab/Shift-Tab), validate only this field's syntax
            // so clearing the sole modified field of an Update to fill another field works.
            super::fields::set_field_only(
                field,
                draft,
                form.editor.text(),
                &self.request.cfg.behavior.default_due_time,
            )
        } else {
            apply_field(field, draft, form.editor.text(), &opts)
        };
        if let Err(error) = result {
            form.error = Some(error);
            return;
        }
        form.error = None;
        if let Some(step) = step {
            form.focused = (form.focused + step) % form.fields.len();
            let next = form.fields[form.focused];
            form.editor = LineEdit::new(&field_input(
                next,
                draft,
                &self.request.cfg.behavior.default_due_time,
            ));
            form.hint = field_hint(next, draft.kind, &opts);
            return;
        }
        self.view.form = None;
        let Some(draft) = self.draft.take() else {
            return;
        };
        let at = self.view.selected;
        let before = self.cards[at].item.clone();
        if canonical(&before, &opts) == canonical(&draft, &opts) {
            return;
        }
        self.remember();
        self.cards[at].item = draft;
        self.notice = None;
        let after = self.cards[at].item.description.clone();
        self.offer_spelling(&before.description, &after);
    }

    /// `E`: every item, its skip mark and the transcript in the editor, or the draft that could
    /// not be used last time. Cards that come back unchanged keep what Review knew about them.
    fn edit_in_editor(&mut self) {
        let cfg = self.request.cfg;
        let entries: Vec<DraftEntry> = self
            .cards
            .iter()
            .map(|card| DraftEntry {
                item: &card.item,
                skipped: card.skipped,
                target: card.target.as_ref(),
            })
            .collect();
        match edit_items_in_editor(
            self.request.state_dir,
            &entries,
            self.transcript.as_deref(),
            cfg.behavior.annotate_transcript,
            &cfg.behavior.default_due_time,
            self.request.open_tasks,
            self.kept_draft.as_ref(),
        ) {
            Ok(EditorOutcome::Edited {
                draft: edited,
                replaces_changes,
            }) => {
                self.kept_draft = None;
                let opts = self.effective_opts();
                self.remember();
                let before_transcript = self.transcript.clone();
                if edited.transcript != self.transcript {
                    self.transcript_edited = true;
                }
                self.transcript = edited.transcript;
                self.base_opts.raw_transcript = self.attached_transcript();
                let mut items = edited.items;
                let unresolved = pin_resolvable_targets(&mut items, self.request.open_tasks);
                let returned = items.into_iter().zip(edited.skipped).collect();
                let before = std::mem::take(&mut self.cards);
                self.cards = after_editor(
                    &before,
                    returned,
                    &unresolved,
                    &opts,
                    (self.request.open_tasks, self.request.recent_findings),
                );
                self.view.clamp_selection(self.cards.len());
                self.notice = None;
                let descriptions = (before.len() == self.cards.len())
                    .then(|| before.iter().zip(&self.cards))
                    .into_iter()
                    .flatten()
                    .map(|(old, new)| (old.item.description.clone(), new.item.description.clone()))
                    .chain(before_transcript.zip(self.transcript.clone()))
                    .collect::<Vec<_>>();
                for (old, new) in descriptions {
                    self.offer_spelling(&old, &new);
                    if self.spelling.is_some() {
                        break;
                    }
                }
                if replaces_changes {
                    self.inform(
                        "Your draft replaced the changes on the cards: u brings them back.",
                    );
                }
            }
            Ok(EditorOutcome::Emptied) => {
                self.kept_draft = None;
                self.inform("The draft was empty, so nothing changed.");
            }
            Ok(EditorOutcome::Rejected { reason, kept }) => {
                self.warn(format!(
                    "Edit error: {reason}. Press E to open your draft again; it is kept at {}",
                    display_path(&kept.path)
                ));
                self.kept_draft = Some(kept);
            }
            Err(error) => self.warn(format!("Edit error: {error:#}")),
        }
    }
}

/// An item of `kind`, as the start of a sentence in the status line.
fn kind_phrase(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Todo => "A new task",
        ItemKind::Finding => "A finding",
        ItemKind::Complete => "Marking a task done",
        ItemKind::Update => "A change to a task",
        ItemKind::Annotate => "A note",
        ItemKind::Start => "Starting a task",
        ItemKind::Stop => "Stopping a task",
    }
}
