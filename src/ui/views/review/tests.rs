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
        let single = render_review_help(&state, &views[..1], width, false).join("\n");
        let multi = render_review_help(&state, &views, width, false);
        for line in &multi {
            assert!(display_width(line) <= width, "{width}: {line:?}");
        }
        let multi = multi.join("\n");
        assert!(multi.contains("Skip the"), "{multi}");
        assert!(
            !single.contains("Skip") && !single.contains("Select"),
            "{single}"
        );
        assert!(!multi.contains("record again"), "{multi}");
    }
    state.allow_rerecord = true;
    let rerecord = render_review_help(&state, &views[..1], 80, false).join("\n");
    assert!(rerecord.contains("record again"), "{rerecord}");
}

/// `?` lists every other key, so the bar keeps it wherever it fits beside commit and cancel;
/// at 30 columns only those two remain.
#[test]
fn the_key_bar_keeps_help_wherever_it_fits() {
    let items = [todo("one"), todo("two")];
    let views: Vec<CardView<'_>> = items.iter().map(CardView::new).collect();
    let state = ReviewViewState::new(false, false);
    assert_eq!(
        keys::review_key_bar(&views, &state, true, 30, false),
        "  Enter commit · Esc cancel"
    );
    assert_eq!(
        keys::review_key_bar(&views, &state, true, 36, false),
        "  Enter commit · ? help · Esc cancel"
    );
    for width in [50, 80, 120] {
        let bar = keys::review_key_bar(&views, &state, true, width, false);
        assert!(display_width(&bar) <= width, "{width}: {bar:?}");
        assert!(bar.contains("[?] help"), "{width}: {bar:?}");
    }
}
