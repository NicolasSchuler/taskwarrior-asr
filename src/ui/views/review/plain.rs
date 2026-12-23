//! Review items as lines of plain text, for `--plain` Review and `--dry-run`: the same labels,
//! targets and date pills as the cards, without colour, glyphs or layout.

use chrono::{DateTime, Local};

use super::card::{ReviewTargetInfo, kind_label, metadata_pills, target_label, title_and_detail};
use crate::domain::{CommitOptions, StructuredItem};

/// One item as a line of text: `TASK  Send the plots  proj:paper  due:Fri Dec 25 · in 3d  P:H`,
/// or for a change to an existing task `DONE  #5 Prepare figures  note: ran it again`. Fields that
/// changed in Review read `old → new` against `original`, and an edit's against the task.
pub fn plain_item_line(
    item: &StructuredItem,
    target: Option<&ReviewTargetInfo>,
    original: Option<&StructuredItem>,
    opts: &CommitOptions,
    now: DateTime<Local>,
) -> String {
    let (title, detail) = title_and_detail(item, target);
    let label = target_label(item, target);
    let mut parts = vec![kind_label(item.kind).to_string()];
    parts.push(match label.as_str() {
        "" => title,
        label => format!("{label} {title}"),
    });
    parts.extend(detail);
    parts.extend(
        metadata_pills(item, target, original, opts, now)
            .into_iter()
            .map(|(text, _)| text),
    );
    parts.join("  ")
}
