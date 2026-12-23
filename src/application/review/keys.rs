//! What a key does in Review (outside the open form, which takes its keys first).

use crate::ui::input::{DiscardKey, discard_key};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::time::Duration;

/// What a key does in Review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReviewKey {
    Commit,
    SelectPrevious,
    SelectNext,
    /// `g` or Home.
    SelectFirst,
    /// `G` or End.
    SelectLast,
    /// Space: skip the selected card, or bring it back.
    ToggleSkip,
    /// `e` or Tab: open the selected card's fields in place.
    EditFields,
    /// `a`: merge a new item into the open task it looks like, or keep it separate.
    Merge,
    ToggleType,
    CyclePriority,
    /// `u`: undo the last change made in Review.
    Undo,
    /// `m`: remember the spelling the last edit corrected.
    RememberSpelling,
    /// `v`: show the whole transcript.
    ShowTranscript,
    /// `c`: show or hide the `task` commands.
    ToggleCommands,
    /// `d`, which showed the commands before they moved to `c` (`d` is done elsewhere).
    CommandsMoved,
    /// `E`: open every item in the editor.
    Edit,
    ReRecord,
    /// `?`: show every key in an overlay until the next key press.
    Help,
    /// Esc / q: open the "Discard this capture? \[y\] yes · \[Esc\] keep reviewing" question.
    AskDiscard,
    /// `n`, or a separate Esc / q press, while the question is open: close it and do nothing
    /// else.
    KeepReviewing,
    /// Discard the capture: Ctrl-C, or `y` while the question is open.
    Discard,
    Nothing,
}

/// Decide what `key` does in Review with `item_count` items. Navigation also follows
/// auto-repeat; every other key acts on a press only. Discarding always asks first; while the
/// question is open only its answers act (see [`discard_key`]).
pub(crate) fn review_key(
    key: &KeyEvent,
    item_count: usize,
    allow_rerecord: bool,
    discard_question_open: bool,
    since_previous_cancel_key: Option<Duration>,
) -> ReviewKey {
    match discard_key(key, discard_question_open, true, since_previous_cancel_key) {
        DiscardKey::Discard => return ReviewKey::Discard,
        DiscardKey::Ask => return ReviewKey::AskDiscard,
        DiscardKey::Keep => return ReviewKey::KeepReviewing,
        DiscardKey::Ignore => return ReviewKey::Nothing,
        DiscardKey::Other => {}
    }
    if key.modifiers.intersects(
        KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META,
    ) {
        return ReviewKey::Nothing;
    }
    let press = key.kind == KeyEventKind::Press;
    let nav = matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat);
    let multi = item_count > 1;
    match key.code {
        KeyCode::Enter if press => ReviewKey::Commit,
        KeyCode::Up | KeyCode::Char('k') if nav && multi => ReviewKey::SelectPrevious,
        KeyCode::Down | KeyCode::Char('j') if nav && multi => ReviewKey::SelectNext,
        KeyCode::Char('g') | KeyCode::Home if press && multi => ReviewKey::SelectFirst,
        KeyCode::Char('G') | KeyCode::End if press && multi => ReviewKey::SelectLast,
        KeyCode::Char(' ') if press && multi => ReviewKey::ToggleSkip,
        KeyCode::Tab | KeyCode::Char('e') if press => ReviewKey::EditFields,
        KeyCode::Char('a' | 'A') if press => ReviewKey::Merge,
        KeyCode::Char('t' | 'T') if press => ReviewKey::ToggleType,
        KeyCode::Char('p' | 'P') if press => ReviewKey::CyclePriority,
        KeyCode::Char('u' | 'U') if press => ReviewKey::Undo,
        KeyCode::Char('m' | 'M') if press => ReviewKey::RememberSpelling,
        KeyCode::Char('v' | 'V') if press => ReviewKey::ShowTranscript,
        KeyCode::Char('c' | 'C') if press => ReviewKey::ToggleCommands,
        KeyCode::Char('d' | 'D') if press => ReviewKey::CommandsMoved,
        KeyCode::Char('E') if press => ReviewKey::Edit,
        KeyCode::Char('r' | 'R') if press && allow_rerecord => ReviewKey::ReRecord,
        KeyCode::Char('?') if press => ReviewKey::Help,
        _ => ReviewKey::Nothing,
    }
}

/// Whether `key` is Ctrl-C, which discards from anywhere in Review (the form and overlays too).
pub(super) fn is_ctrl_c(key: &KeyEvent) -> bool {
    key.kind != KeyEventKind::Release
        && key.code == KeyCode::Char('c')
        && key.modifiers.contains(KeyModifiers::CONTROL)
}
