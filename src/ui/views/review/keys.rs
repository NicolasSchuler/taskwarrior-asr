//! Review's key bar and `?` overlay. Both list only the keys that act on the selected card right
//! now: no priority for a finding, no project switch for a change to an existing task, no undo
//! before the first change.

use super::super::help::{HelpGroup, render_help};
use super::super::hints::{ESSENTIAL, KeyHint, LeavingReview, render_key_hints};
use super::ReviewViewState;
use super::card::CardView;
use super::form::CardField;

/// The narrowest bar that holds `Enter commit · ? help · Esc cancel`.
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

/// The key bar beneath the cards: Enter (when the batch can be committed) and Esc always, `?`
/// whenever it fits beside them (from [`HELP_KEPT_FROM`] columns), then by importance the keys
/// that apply to the selected card.
pub(super) fn review_key_bar(
    cards: &[CardView<'_>],
    state: &ReviewViewState,
    can_commit: bool,
    width: usize,
    color: bool,
) -> String {
    let multi = cards.len() > 1;
    let active = cards.iter().filter(|card| !card.skipped).count();
    let keys = CardKeys::of(cards.get(state.selected));
    let mut hints = Vec::new();
    if can_commit {
        let commit = if multi && active < cards.len() {
            format!("[Enter] commit ({active}/{})", cards.len())
        } else {
            "[Enter] commit".to_string()
        };
        hints.push(KeyHint::new(commit, ESSENTIAL).or_short("Enter commit"));
    }
    if multi {
        hints.push(KeyHint::new("[↑/↓] select", 5));
        hints.push(KeyHint::new(
            if keys.skipped {
                "[Space] unskip"
            } else {
                "[Space] skip"
            },
            2,
        ));
    }
    if keys.fields {
        hints.push(KeyHint::new("[Tab] edit", 1));
    }
    if let Some(label) = keys.merge {
        hints.push(KeyHint::new(format!("[a] {label}"), 1));
    }
    if state.spelling_offered {
        hints.push(KeyHint::new("[m] remember spelling", 1).or_short("[m] remember"));
    }
    if state.can_undo {
        hints.push(KeyHint::new("[u] undo", 3));
    }
    if keys.priority {
        hints.push(KeyHint::new("[p] prio", 6));
    }
    if keys.kind_switch {
        hints.push(KeyHint::new("[t] type", 8));
        hints.push(KeyHint::new("[g] global", 8));
    }
    hints.push(if can_commit {
        KeyHint::new("[e] editor", 4)
    } else {
        KeyHint::new("[e] editor", ESSENTIAL).or_short("e editor")
    });
    if state.transcript_cut {
        hints.push(KeyHint::new("[v] transcript", 9));
    }
    hints.push(if state.show_raw_commands {
        KeyHint::new("[c] hide cmds", 9).or_short("[c] cmds")
    } else {
        KeyHint::new("[c] cmds", 9)
    });
    if state.allow_rerecord {
        hints.push(KeyHint::new("[r] re-record", 7));
    }
    // `?` lists every other key, so it outranks the card's own keys wherever it fits.
    let help = if width >= HELP_KEPT_FROM {
        ESSENTIAL
    } else {
        1
    };
    hints.push(KeyHint::new("[?] help", help).or_short("? help"));
    hints.push(KeyHint::new("[Esc] cancel", ESSENTIAL).or_short("Esc cancel"));
    render_key_hints(&hints, width, color)
}

/// The `?` overlay for Review: every key it takes right now, for the selected card of `cards`.
pub fn render_review_help(
    state: &ReviewViewState,
    cards: &[CardView<'_>],
    width: usize,
    color: bool,
) -> Vec<String> {
    let multi = cards.len() > 1;
    let keys = CardKeys::of(cards.get(state.selected));
    let mut save = vec![("Enter", "Commit the items that are not skipped")];
    if state.allow_rerecord {
        save.push(("r", "Throw the recording away and record again"));
    }
    let (ask, at_once) = match state.leaving {
        LeavingReview::Discards => ("Ask whether to discard, then y discards", "Discard at once"),
        LeavingReview::KeepsInInbox => (
            "Ask whether to leave; it stays in the inbox",
            "Leave at once; it stays in the inbox",
        ),
        LeavingReview::KeepsSaved => (
            "Ask whether to leave; the capture stays saved",
            "Leave at once; the capture stays saved",
        ),
    };
    save.push(("Esc or q", ask));
    save.push(("Ctrl+C", at_once));

    let mut moving = Vec::new();
    if multi {
        moving.push(("↑/↓ or k/j", "Select an item"));
        moving.push(("Space or x", "Skip the selected item, or bring it back"));
    }

    let mut change = Vec::new();
    if keys.fields {
        change.push((
            "Tab",
            "Change its fields here: title, dates, priority, project and tags, as its kind allows",
        ));
    }
    let merge_help;
    if let Some(label) = keys.merge {
        merge_help = format!(
            "{} (instead of a new task, as a note, or keep it separate)",
            label
        );
        change.push(("a", merge_help.as_str()));
    }
    if keys.priority {
        change.push(("p", "Cycle the priority: high, medium, low, none"));
    }
    if keys.kind_switch {
        change.push(("t", "Switch between task and finding"));
        change.push(("g", "Switch between no project and the current one"));
    }
    change.push(("u", "Undo the last change made in Review"));
    if state.spelling_offered {
        change.push(("m", "Remember the corrected spelling for later captures"));
    }
    change.push(("e", "Edit every item and the transcript in your editor"));

    let mut show = Vec::new();
    if state.transcript_cut {
        show.push(("v", "Show the whole transcript"));
    }
    show.push(("c", "Show or hide the task commands that will run"));
    show.push(("?", "This list"));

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
        HelpGroup::new("Show", show),
    ];
    render_help("Review", &groups, width, color)
}
