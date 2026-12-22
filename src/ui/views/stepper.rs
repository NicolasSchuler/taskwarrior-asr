//! The row of stages at the top of the capture and meeting screens (`✓ Rec ▸ ● Transcribe ▸ …`),
//! shrunk one step at a time until it fits the width.

use super::text::{display_width, fit_width};
use crate::ui::{sanitize_display_text, style};

/// A `style` function: paints text when colour is on.
pub type Paint = fn(bool, &str) -> String;

/// Where a workflow stands on one of its stages.
#[derive(Debug, Clone, Copy)]
pub enum StepState {
    /// Finished: drawn faint after a check mark, or as the bare check mark when space is short.
    Done,
    /// The stage running now, drawn in the given style with its label as it is (glyph
    /// included). It is the one stage that is always shown.
    Active(Paint),
    /// Still to come: drawn faint, and the first stages to go when space is short.
    Upcoming,
}

/// One stage of the stepper.
#[derive(Debug, Clone, Copy)]
pub struct Step<'a> {
    pub label: &'a str,
    pub state: StepState,
}

/// The badge after the stages that names where items land, such as `[repo: paper]`.
#[derive(Debug, Clone, Copy)]
pub struct StepBadge<'a> {
    /// What the name is, shown only while there is room (`repo`, `proj`).
    pub label: &'a str,
    /// The name itself; sanitized here.
    pub name: &'a str,
}

/// How much of the stepper is drawn. [`Fit::shrink`] gives up one piece at a time.
#[derive(Debug, Clone, Copy)]
struct Fit {
    badge_label: bool,
    done_labels: bool,
    done_kept: usize,
    upcoming_kept: usize,
    /// Columns the badge name may take, `None` for the whole name.
    name_columns: Option<usize>,
    badge: bool,
}

/// The stepper for `steps`, then `badge`, in at most `width` columns.
///
/// When the full row is too wide it shrinks in this order: the badge drops its label
/// (`[paper]`), finished stages become bare check marks, upcoming stages go from the last one
/// back, finished stages go from the first one on, the badge name is shortened and then dropped.
/// The active stage always stays.
pub fn fit_stepper(
    steps: &[Step<'_>],
    badge: Option<StepBadge<'_>>,
    width: usize,
    color: bool,
) -> String {
    let count = |wanted: fn(&StepState) -> bool| steps.iter().filter(|s| wanted(&s.state)).count();
    let mut fit = Fit {
        badge_label: true,
        done_labels: true,
        done_kept: count(|s| matches!(s, StepState::Done)),
        upcoming_kept: count(|s| matches!(s, StepState::Upcoming)),
        name_columns: None,
        badge: badge.is_some(),
    };
    let safe_name = badge.map(|b| sanitize_display_text(b.name));
    loop {
        let plain = draw(steps, badge, safe_name.as_deref(), fit, false);
        if display_width(&plain) <= width || !fit.shrink(steps, safe_name.as_deref(), width) {
            return draw(steps, badge, safe_name.as_deref(), fit, color);
        }
    }
}

impl Fit {
    /// Give up the next piece; false once only the active stage is left.
    fn shrink(&mut self, steps: &[Step<'_>], name: Option<&str>, width: usize) -> bool {
        if self.badge && self.badge_label {
            self.badge_label = false;
        } else if self.done_labels && self.done_kept > 0 {
            self.done_labels = false;
        } else if self.upcoming_kept > 0 {
            self.upcoming_kept -= 1;
        } else if self.done_kept > 0 {
            self.done_kept -= 1;
        } else if self.badge && self.name_columns.is_none() {
            // Whatever is left beside the active stage, the brackets and the gap.
            let stages = display_width(&draw(steps, None, None, *self, false));
            let room = width.saturating_sub(stages + 4);
            let whole = name.map_or(0, display_width);
            if room >= 4 && room < whole {
                self.name_columns = Some(room);
            } else {
                self.badge = false;
            }
        } else if self.badge {
            self.badge = false;
        } else {
            return false;
        }
        true
    }
}

fn draw(
    steps: &[Step<'_>],
    badge: Option<StepBadge<'_>>,
    safe_name: Option<&str>,
    fit: Fit,
    color: bool,
) -> String {
    let done_total = steps
        .iter()
        .filter(|s| matches!(s.state, StepState::Done))
        .count();
    let mut done_seen = 0;
    let mut upcoming_seen = 0;
    let mut parts = Vec::with_capacity(steps.len());
    for step in steps {
        match step.state {
            StepState::Done => {
                done_seen += 1;
                if done_seen <= done_total - fit.done_kept {
                    continue;
                }
                let text = if fit.done_labels {
                    format!("✓ {}", step.label)
                } else {
                    "✓".to_string()
                };
                parts.push(style::dim(color, &text));
            }
            StepState::Active(paint) => parts.push(paint(color, step.label)),
            StepState::Upcoming => {
                upcoming_seen += 1;
                if upcoming_seen <= fit.upcoming_kept {
                    parts.push(style::dim(color, step.label));
                }
            }
        }
    }
    let mut line = parts.join(&style::dim(color, " ▸ "));
    if let (Some(badge), Some(name), true) = (badge, safe_name, fit.badge) {
        let name = fit
            .name_columns
            .map_or_else(|| name.to_string(), |cols| fit_width(name, cols));
        let text = if fit.badge_label {
            format!("[{}: {name}]", badge.label)
        } else {
            format!("[{name}]")
        };
        line.push_str("  ");
        line.push_str(&style::purple(color, &text));
    }
    line
}
