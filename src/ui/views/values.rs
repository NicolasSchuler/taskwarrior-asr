//! How a value reads in a pill: dates, projects, and a value that changes (`old → new`). Review's
//! cards and the receipts share it, so an edit looks the same before and after it is saved.

use chrono::{DateTime, Local};

use crate::taskwarrior::format_due_pill;
use crate::ui::sanitize_display_text;

/// How a task without a project is named.
const NO_PROJECT: &str = "no project";

/// How a missing date or priority is named beside the one it changes from or to.
const NONE: &str = "none";

/// `new`, after the old value in `before` when that differs. `without` names a value that is not
/// there. `None` when there is nothing to show.
pub(super) fn change_text(
    new: Option<String>,
    before: Option<Option<String>>,
    without: &str,
) -> Option<String> {
    let named = |value: Option<String>| value.unwrap_or_else(|| without.to_string());
    match before.map(named) {
        Some(old) if new.as_ref().map_or(without, String::as_str) != old => {
            Some(format!("{old} → {}", named(new)))
        }
        _ => new,
    }
}

/// A project pill's text (`proj:paper`), after the old project in `before` when it changed.
pub(super) fn project_text(new: Option<&str>, before: Option<Option<&str>>) -> Option<String> {
    let shown = |project: &str| match project {
        "" => NO_PROJECT.to_string(),
        name => format!("proj:{}", sanitize_display_text(name)),
    };
    change_text(new.map(shown), before.map(|old| old.map(shown)), NO_PROJECT)
}

/// A priority's name, after the old one in `before` when it changed.
pub(super) fn priority_text(new: Option<&str>, before: Option<Option<&str>>) -> Option<String> {
    let shown = |raw: &str| match raw {
        "" => NONE.to_string(),
        raw => sanitize_display_text(raw),
    };
    change_text(new.map(shown), before.map(|old| old.map(shown)), NONE)
}

/// The text of a date pill (`Fri Dec 25 · in 2d`), after the old date in `before` when it
/// changed. The old one goes without its distance from `now`.
pub(super) fn date_text(
    new: Option<&str>,
    before: Option<Option<&str>>,
    now: DateTime<Local>,
) -> Option<String> {
    let shown = |raw: &str| match raw {
        "" => NONE.to_string(),
        raw => sanitize_display_text(&format_due_pill(raw, now)),
    };
    let text = change_text(new.map(shown), before.map(|old| old.map(shown)), NONE)?;
    let Some((old, new)) = text.split_once(" → ") else {
        return Some(text);
    };
    let date = old.split(" · ").next().unwrap_or(old);
    Some(format!("{date} → {new}"))
}
