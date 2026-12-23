use super::super::HelpOverlay;
use super::*;
use crate::domain::{ItemKind, StructuredItem};
use crate::ui::views::display_width;

fn todo(description: &str) -> StructuredItem {
    StructuredItem {
        kind: ItemKind::Todo,
        description: description.into(),
        target: None,
        project: None,
        due: None,
        wait: None,
        priority: None,
        tags: vec![],
    }
}

#[test]
fn help_lists_only_the_keys_review_takes_and_fits_every_width() {
    let items = [todo("one"), todo("two"), todo("three")];
    let views: Vec<CardView<'_>> = items.iter().map(CardView::new).collect();
    let mut state = ReviewViewState::new(false, false);
    for width in [30, 50, 80, 120] {
        let help = |views| {
            render_review_help(
                &mut HelpOverlay::default(),
                &state,
                views,
                (width, 60),
                false,
            )
        };
        let single = help(&views[..1]).join("\n");
        let multi = help(&views);
        for line in &multi {
            assert!(display_width(line) <= width, "{width}: {line:?}");
        }
        let multi = multi.join("\n");
        assert!(multi.contains("Skip,"), "{multi}");
        assert!(
            !single.contains("Skip") && !single.contains("Select"),
            "{single}"
        );
        assert!(!multi.contains("Record again"), "{multi}");
    }
    state.allow_rerecord = true;
    let mut overlay = HelpOverlay::default();
    let rerecord =
        render_review_help(&mut overlay, &state, &views[..1], (80, 60), false).join("\n");
    assert!(rerecord.contains("Record again"), "{rerecord}");
}

/// Review with several cards lists its keys without scrolling in a window of 80 by 12.
#[test]
fn help_for_several_cards_fits_half_a_terminal_window() {
    let items = [todo("one"), todo("two")];
    let views: Vec<CardView<'_>> = items.iter().map(CardView::new).collect();
    let state = ReviewViewState::new(false, false);
    let mut overlay = HelpOverlay::default();
    let lines = render_review_help(&mut overlay, &state, &views, (80, 12), false);
    assert!(lines.len() <= 11, "{lines:#?}");
    assert!(lines.last().unwrap().contains("any key"), "{lines:#?}");
}

/// `?` lists every other key, so the bar keeps it wherever it fits beside save and discard;
/// at 30 columns only those two remain.
#[test]
fn the_key_bar_keeps_help_wherever_it_fits() {
    let items = [todo("one"), todo("two")];
    let views: Vec<CardView<'_>> = items.iter().map(CardView::new).collect();
    let state = ReviewViewState::new(false, false);
    assert_eq!(
        keys::review_key_bar(&views, &state, keys::CommitState::Ready, 30, false),
        "  [Enter] save · [Esc] discard"
    );
    assert_eq!(
        keys::review_key_bar(&views, &state, keys::CommitState::Ready, 36, false),
        "  [Enter] save · [Esc] discard · [?]"
    );
    for width in [50, 80, 120] {
        let bar = keys::review_key_bar(&views, &state, keys::CommitState::Ready, width, false);
        assert!(display_width(&bar) <= width, "{width}: {bar:?}");
        assert!(bar.contains("[?] more"), "{width}: {bar:?}");
    }
}

/// When every card starts skipped (including a single meeting task for someone else), Review
/// suppresses `[Enter] save` and shows `[Space] bring back` instead.
#[test]
fn all_skipped_review_hides_save_and_offers_bring_back() {
    let single = [todo("[Ana] Check the split")];
    let mut views: Vec<CardView<'_>> = single.iter().map(CardView::new).collect();
    views[0].skipped = true;
    let state = ReviewViewState::new(false, false);

    let bar = keys::review_key_bar(&views, &state, keys::CommitState::AllSkipped, 80, false);
    assert!(!bar.contains("[Enter]"), "{bar:?}");
    assert!(bar.contains("[Space] bring back"), "{bar:?}");

    let frame = render_review_selection(
        None,
        &views,
        &crate::domain::CommitOptions::default(),
        None,
        &state,
        None,
        RenderEnv::plain(80),
    );
    let text = frame.lines.join("\n");
    assert!(!text.contains("Enter saves 0"), "{text}");
    assert!(!text.contains("invalid ones"), "{text}");
    assert!(text.contains("[Space] bring back"), "{text}");

    let mut overlay = HelpOverlay::default();
    let help = render_review_help(&mut overlay, &state, &views, (80, 24), false).join("\n");
    assert!(help.contains("Bring back"), "{help}");
}
