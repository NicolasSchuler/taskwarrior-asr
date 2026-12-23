//! Review's key bar and `?` overlay. Both list only the keys that act on the selected card right
//! now: no priority for a finding, no project switch for a change to an existing task, no undo
//! before the first change.

use super::super::help::{HelpGroup, HelpOverlay};
use super::super::hints::{ESSENTIAL, KeyHint, LeavingReview, render_key_hints};
use super::ReviewViewState;
use super::card::CardView;
use super::form::CardField;

/// The narrowest bar that holds `[Enter] save · [Esc] discard · [?]`.
const HELP_KEPT_FROM: usize = 36;

/// What the selected card lets the keys do.
#[derive(Debug, Clone, Copy, Default)]
struct CardKeys<'a> {
    skipped: bool,
    fields: bool,
    priority: bool,
    kind_switch: bool,
    merge: Option<&'a str>,
}

impl<'a> CardKeys<'a> {
    fn of(card: Option<&CardView<'a>>) -> Self {
        let Some(card) = card else {
            return Self::default();
        };
        let kind = card.item.kind;
        let live = !card.skipped;
        Self {
            skipped: card.skipped,
            fields: live && !CardField::offered(kind).is_empty(),
            priority: live && kind.accepts_schedule(),
            kind_switch: live && kind.creates_task(),
            merge: card.merge_key.filter(|_| live),
        }
    }
}

/// Whether the Review batch can currently be saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CommitState {
    /// At least one active item and the whole batch validates.
    Ready,
    /// Every item is skipped; bring one back with Space or leave.
    AllSkipped,
    /// At least one active item cannot be planned yet.
    Invalid,
}

/// The key bar beneath the cards: Enter (when the items can be saved) and Esc always, `?`
/// whenever it fits beside them (from [`HELP_KEPT_FROM`] columns), then the most important keys
/// that apply to the selected card. The keys for the transcript, the commands and the editor are
/// under `?`.
pub(super) fn review_key_bar(
    cards: &[CardView<'_>],
    state: &ReviewViewState,
    commit_state: CommitState,
    width: usize,
    color: bool,
) -> String {
    let multi = cards.len() > 1;
    let active = cards.iter().filter(|card| !card.skipped).count();
    let keys = CardKeys::of(cards.get(state.selected));
    let mut hints = Vec::new();
    if commit_state == CommitState::Ready {
        let commit = if multi && active < cards.len() {
            format!("[Enter] save {active} of {}", cards.len())
        } else {
            "[Enter] save".to_string()
        };
        hints.push(KeyHint::new(commit, ESSENTIAL).or_short("[Enter] save"));
    }
    if multi {
        hints.push(KeyHint::new("[↑/↓] select", 5));
    }
    if multi || keys.skipped {
        let priority = if commit_state == CommitState::AllSkipped && keys.skipped {
            ESSENTIAL
        } else {
            2
        };
        hints.push(KeyHint::new(
            if keys.skipped {
                "[Space] bring back"
            } else {
                "[Space] skip"
            },
            priority,
        ));
    }
    if keys.fields {
        hints.push(KeyHint::new("[e] edit", 1));
    }
    if let Some(label) = keys.merge {
        // The card names the task right above, so its number can go before `[Space] skip` does.
        let short = match label.split_whitespace().next() {
            Some("add") => "[a] merge",
            Some("update") => "[a] update",
            _ => "[a] separate",
        };
        hints.push(KeyHint::new(format!("[a] {label}"), 1).or_short(short));
    }
    if state.spelling_offered {
        hints.push(KeyHint::new("[m] remember spelling", 1).or_short("[m] remember"));
    }
    if state.can_undo {
        hints.push(KeyHint::new("[u] undo", 3));
    }
    if keys.priority {
        hints.push(KeyHint::new("[p] priority", 6));
    }
    if keys.kind_switch {
        hints.push(KeyHint::new("[t] type", 8));
    }
    // An item that cannot be saved may need a value only the editor reaches.
    if commit_state == CommitState::Invalid {
        hints.push(KeyHint::new("[E] editor", ESSENTIAL));
    }
    if state.allow_rerecord {
        hints.push(KeyHint::new("[r] record again", 7));
    }
    // `?` lists every other key, so it outranks the card's own keys wherever it fits.
    let help = if width >= HELP_KEPT_FROM {
        ESSENTIAL
    } else {
        1
    };
    hints.push(KeyHint::new(
        format!("[Esc] {}", state.leaving.verb()),
        ESSENTIAL,
    ));
    hints.push(KeyHint::more(help));
    render_key_hints(&hints, width, color)
}

/// The `?` overlay for Review: every key it takes right now, for the selected card of `cards`, in
/// words short enough that a small window holds them in two columns.
pub fn render_review_help(
    overlay: &mut HelpOverlay,
    state: &ReviewViewState,
    cards: &[CardView<'_>],
    size: (usize, usize),
    color: bool,
) -> Vec<String> {
    let multi = cards.len() > 1;
    let keys = CardKeys::of(cards.get(state.selected));
    let mut save = vec![(
        "Enter",
        if multi {
            "Save the items not skipped"
        } else {
            "Save the item"
        },
    )];
    if state.allow_rerecord {
        save.push(("r", "Record again"));
    }
    let (ask, at_once) = match state.leaving {
        LeavingReview::Discards => ("Discard (y confirms)", "Discard at once"),
        LeavingReview::KeepsInInbox => ("Leave, keep it (y confirms)", "Leave at once"),
        LeavingReview::KeepsNote => ("Save no tasks (y confirms)", "Leave at once"),
    };
    save.push(("Esc or q", ask));
    save.push(("Ctrl+C", at_once));

    let mut moving = Vec::new();
    if multi {
        moving.push(("↑/↓ or k/j", "Select an item"));
        moving.push(("g/G", "First or last item"));
        moving.push(("Space", "Skip, or bring back"));
    } else if keys.skipped {
        moving.push(("Space", "Bring back"));
    }

    let mut change = Vec::new();
    if keys.fields {
        change.push(("e or Tab", "Edit its fields here"));
    }
    let merge_help;
    if let Some(label) = keys.merge {
        // The label is what the next press does: `add to #12`, then `update #12 instead`.
        let (first, rest) = label.split_at(label.chars().next().map_or(0, char::len_utf8));
        merge_help = format!("{}{rest}", first.to_uppercase());
        change.push(("a", merge_help.as_str()));
    }
    if keys.priority {
        change.push(("p", "Priority: H, M, L, none"));
    }
    if keys.kind_switch {
        change.push(("t", "Task or finding"));
    }
    change.push(("u", "Undo the last change"));
    if state.spelling_offered {
        change.push(("m", "Remember the spelling"));
    }
    change.push(("E", "Open all in your editor"));

    let mut show = Vec::new();
    if state.transcript_cut {
        show.push(("v", "The whole transcript"));
    }
    show.push(("c", "The task commands"));

    let groups = [
        HelpGroup::new("Save or leave", save),
        HelpGroup::new("Move and skip", moving),
        HelpGroup::new(
            if multi {
                "Change the selected item"
            } else {
                "Change the item"
            },
            change,
        ),
        HelpGroup::new("Show or hide", show),
    ];
    overlay.render("Review", &groups, size, color)
}
