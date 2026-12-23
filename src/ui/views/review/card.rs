//! One Review card: its kind badge, target, title, the detail and metadata rows, the changes made
//! in Review (`old → new`), the similar-task hint, and the `task` commands it would run.

use chrono::{DateTime, Local};

use super::super::stepper::Paint;
use super::super::text::{Run, flow};
use crate::domain::{CommitOptions, ItemKind, Operation, Priority, StructuredItem, TwTask};
use crate::taskwarrior::{format_due_pill, preview_operation};
use crate::ui::{sanitize_display_text, style};

/// Where a card's text starts, after the pointer and the kind badge; its rows wrap back to here.
pub(super) const CARD_INDENT: usize = 13;

/// The existing task a Review card acts on (`Complete`, `Update`, `Annotate`, `Start`, `Stop`), as
/// it is now: the card names it, and an edit shows its values as `old → new`. Keeps Review
/// human-readable without mutating the item's pinned UUID (`target`) or its note/rename text
/// (`description`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewTargetInfo {
    pub id: Option<u64>,
    pub description: String,
    pub project: Option<String>,
    pub due: Option<String>,
    pub wait: Option<String>,
    pub priority: Option<Priority>,
}

impl ReviewTargetInfo {
    pub fn of(task: &TwTask) -> Self {
        Self {
            id: task.id.filter(|&id| id > 0),
            description: task.description.clone(),
            project: task.project.clone(),
            due: task.due_iso(),
            wait: task.wait_iso(),
            priority: task.priority.as_deref().and_then(Priority::parse_loose),
        }
    }

    /// The task's values of the fields that `update` changes, in the form the pills compare
    /// against. A field the task has no value for yet counts as unchanged: it shows the new value
    /// alone.
    fn before(&self, update: &StructuredItem) -> StructuredItem {
        StructuredItem {
            project: update
                .project
                .as_ref()
                .map(|_| self.project.clone().unwrap_or_default()),
            due: update
                .due
                .as_ref()
                .map(|new| self.due.as_ref().unwrap_or(new).clone()),
            wait: update
                .wait
                .as_ref()
                .map(|new| self.wait.as_ref().unwrap_or(new).clone()),
            priority: update.priority.map(|new| self.priority.unwrap_or(new)),
            ..update.clone()
        }
    }
}

/// One Review card as the view draws it: the proposed item, whether it is skipped, the existing
/// task it acts on, whether its target is unusable (not open in the workspace: it must be
/// skipped or edited), and the "similar to …" hint. Built for each frame from the card that the
/// application keeps (`application::review::ReviewCard`).
#[derive(Debug, Clone, Copy)]
pub struct CardView<'a> {
    pub item: &'a StructuredItem,
    pub skipped: bool,
    pub target: Option<&'a ReviewTargetInfo>,
    pub unresolved: bool,
    pub hint: Option<&'a str>,
    /// The item as proposed, in the same canonical form as `item` and of the same kind; fields
    /// that differ show `old → new`. `None` when nothing is compared (another kind, say).
    pub original: Option<&'a StructuredItem>,
    /// What the `a` key does to this card (`add to #12`), when it looks like an open task.
    pub merge_key: Option<&'a str>,
    /// Shown on the card once it was merged into the open task it looks like.
    pub merge_note: Option<&'a str>,
}

impl<'a> CardView<'a> {
    /// A card for `item` with nothing looked up, compared or skipped.
    #[cfg(test)]
    pub fn new(item: &'a StructuredItem) -> Self {
        Self {
            item,
            skipped: false,
            target: None,
            unresolved: false,
            hint: None,
            original: None,
            merge_key: None,
            merge_note: None,
        }
    }
}

/// The badge of a kind, padded to one width: `+ TASK   `. Only its mark is coloured, so the word
/// stays readable on any background.
pub(super) fn badge(kind: ItemKind, color: bool) -> String {
    let (paint, mark): (Paint, &str) = match kind {
        ItemKind::Todo => (style::green, "+"),
        ItemKind::Finding => (style::amber, "◆"),
        ItemKind::Complete => (style::cyan, "✓"),
        ItemKind::Update | ItemKind::Annotate => (style::cyan, "✎"),
        ItemKind::Start => (style::green, "▶"),
        ItemKind::Stop => (style::amber, "■"),
    };
    let label = format!("{:<7}", kind_label(kind));
    format!("{} {}", paint(color, mark), style::muted(color, &label))
}

/// The label of a kind in words, as the badges and plain Review write it.
pub fn kind_label(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Todo => "TASK",
        ItemKind::Finding => "FINDING",
        ItemKind::Complete => "DONE",
        ItemKind::Update => "EDIT",
        ItemKind::Annotate => "NOTE",
        ItemKind::Start => "START",
        ItemKind::Stop => "STOP",
    }
}

/// `#12` for a target with a working ID, else the first 8 characters of the UUID in brackets;
/// empty for a new task.
pub(super) fn target_label(item: &StructuredItem, info: Option<&ReviewTargetInfo>) -> String {
    let raw = item
        .target
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    if let Some(id) = info.and_then(|info| info.id) {
        return format!("#{id}");
    }
    let Some(raw) = raw else {
        return String::new();
    };
    let safe = sanitize_display_text(raw);
    if info.is_none() && safe.chars().all(|c| c.is_ascii_digit()) {
        format!("#{safe}")
    } else {
        format!("[{}]", safe.chars().take(8).collect::<String>())
    }
}

/// The card's title and the detail beneath it: a new task's text, or for a change, the target
/// task's description with the note or new description as the detail.
pub(super) fn title_and_detail(
    item: &StructuredItem,
    info: Option<&ReviewTargetInfo>,
) -> (String, Option<String>) {
    let text = sanitize_display_text(item.description.trim());
    if let Some(info) = info {
        let existing = sanitize_display_text(info.description.trim());
        let title = if existing.is_empty() {
            text.clone()
        } else {
            existing
        };
        let detail = match item.kind {
            ItemKind::Complete | ItemKind::Annotate => {
                (!text.is_empty()).then(|| format!("note: {text}"))
            }
            ItemKind::Update => {
                (!text.is_empty() && text != title).then(|| format!("rename: {text}"))
            }
            ItemKind::Todo | ItemKind::Finding | ItemKind::Start | ItemKind::Stop => None,
        };
        return (title, detail);
    }
    let title = if text.is_empty() {
        match item.kind {
            ItemKind::Complete => "(mark task complete)".to_string(),
            ItemKind::Start => "(start active timer)".to_string(),
            ItemKind::Stop => "(stop active timer)".to_string(),
            ItemKind::Update => "(update task metadata)".to_string(),
            ItemKind::Todo | ItemKind::Finding | ItemKind::Annotate => text,
        }
    } else {
        text
    };
    (title, None)
}

/// What one card shows, apart from the title row.
pub(super) struct CardBody<'a> {
    pub card: &'a CardView<'a>,
    /// The item in its planned (canonical) form when the batch can be planned.
    pub item: &'a StructuredItem,
    pub operation: Option<&'a Operation>,
    pub opts: &'a CommitOptions,
    pub show_commands: bool,
}

/// The rows of a card that is not skipped, beneath its title: the note or new description, what
/// changed in Review, the metadata pills, the similar-task hint or merge note, and the commands.
pub(super) fn body_rows(
    body: &CardBody<'_>,
    detail: Option<String>,
    now: DateTime<Local>,
    width: usize,
    color: bool,
) -> Vec<String> {
    let CardBody {
        card,
        item,
        operation,
        opts,
        show_commands,
    } = *body;
    let pad = " ".repeat(CARD_INDENT);
    let marked = |mark: &str, mark_paint: Paint, text: &str, paint: Paint| {
        let lead = format!("{pad}{}", mark_paint(color, mark));
        flow(
            &lead,
            &[Run::words(text, paint).gap(0)],
            CARD_INDENT + 2,
            width,
            color,
        )
    };
    let mut rows = Vec::new();
    if let Some(detail) = detail {
        rows.extend(marked("↳ ", style::dim, &detail, style::muted));
    }
    if let Some(original) = card.original
        && original.description.trim() != item.description.trim()
        && !original.description.trim().is_empty()
    {
        let what = match item.kind {
            ItemKind::Complete | ItemKind::Annotate => "note",
            ItemKind::Update => "new title",
            ItemKind::Todo | ItemKind::Finding | ItemKind::Start | ItemKind::Stop => "",
        };
        let old = sanitize_display_text(original.description.trim());
        let was = match (what, item.description.trim().is_empty()) {
            ("", _) => format!("was “{old}”"),
            (what, true) => format!("{what} removed (was “{old}”)"),
            (what, false) => format!("{what} was “{old}”"),
        };
        rows.extend(marked("↳ ", style::dim, &was, style::muted));
    }
    let mut pills = metadata_pills(item, card.target, card.original, opts, now);
    // The header names the default project already.
    let default = opts.default_project.as_deref().map(sanitize_display_text);
    if let Some(default) = default {
        let header = format!("proj:{default}");
        pills.retain(|(text, _)| *text != header);
    }
    if !pills.is_empty() {
        let runs: Vec<Run<'_>> = pills
            .iter()
            .map(|(text, paint)| Run::pill(text, *paint))
            .collect();
        rows.extend(flow(&pad, &runs, CARD_INDENT, width, color));
    }
    if let Some(note) = card.merge_note {
        rows.extend(marked(
            "↳ ",
            style::cyan,
            &sanitize_display_text(note),
            style::muted,
        ));
    } else if let Some(hint) = card.hint {
        rows.extend(marked(
            "↳ ",
            style::amber,
            &sanitize_display_text(hint),
            style::muted,
        ));
    }
    if show_commands && let Some(operation) = operation {
        for cmd in preview_operation(operation) {
            rows.extend(marked(
                "$ ",
                style::dim,
                &sanitize_display_text(&cmd),
                style::muted,
            ));
        }
    }
    rows
}

/// How a card names a task without a project.
const NO_PROJECT: &str = "no project";

/// The project a card shows (`proj:paper`, or [`NO_PROJECT`]): an item's own, or for a new task
/// the default one. `None` when the kind has no project or an update leaves it alone.
fn shown_project(item: &StructuredItem, opts: &CommitOptions) -> Option<String> {
    if !item.kind.accepts_project() {
        return None;
    }
    let project = item.project.as_deref().or(item
        .kind
        .creates_task()
        .then_some(opts.default_project.as_deref())
        .flatten())?;
    Some(match project {
        "" => NO_PROJECT.to_string(),
        name => format!("proj:{}", sanitize_display_text(name)),
    })
}

/// A date pill's text without the distance (`Fri Dec 25`), for the old side of a change.
fn date_only(raw: &str, now: DateTime<Local>) -> String {
    let pill = format_due_pill(raw, now);
    let date = pill.split(" · ").next().unwrap_or(&pill);
    sanitize_display_text(date)
}

/// The text of a date pill: the new value, after the old one when it changed.
fn date_text(
    current: Option<&str>,
    before: Option<Option<&str>>,
    now: DateTime<Local>,
) -> Option<String> {
    let shown = |raw: &str| match raw {
        "" => "(clear)".to_string(),
        raw => sanitize_display_text(&format_due_pill(raw, now)),
    };
    match before {
        Some(old) if old != current => {
            let old = old.map_or("none".to_string(), |old| match old {
                "" => "(clear)".to_string(),
                old => date_only(old, now),
            });
            let new = current.map_or("none".to_string(), shown);
            Some(format!("{old} → {new}"))
        }
        _ => current.map(shown),
    }
}

/// The metadata pills of `item`: project, due, wait, priority and tags, each only for kinds that
/// use it. Against `original`, a changed value reads `old → new` and a removed tag `−#tag`. An
/// edit is read against the task it changes (`target`), whoever wrote it: the model or the user.
pub(super) fn metadata_pills(
    item: &StructuredItem,
    target: Option<&ReviewTargetInfo>,
    original: Option<&StructuredItem>,
    opts: &CommitOptions,
    now: DateTime<Local>,
) -> Vec<(String, Paint)> {
    let before = target
        .filter(|_| item.kind == ItemKind::Update)
        .map(|task| task.before(item));
    let original = before.as_ref().or(original);
    let mut pills = Vec::new();
    let project = shown_project(item, opts);
    let old_project = original.map(|original| shown_project(original, opts));
    match (old_project, project) {
        (Some(old), new) if old != new => {
            let old = old.unwrap_or_else(|| NO_PROJECT.into());
            let new = new.unwrap_or_else(|| NO_PROJECT.into());
            pills.push((format!("{old} → {new}"), style::muted as Paint));
        }
        (_, Some(project)) => pills.push((project, style::muted)),
        (_, None) => {}
    }

    if item.kind.accepts_schedule() {
        let before = |pick: fn(&StructuredItem) -> Option<&str>| original.map(pick);
        if let Some(text) = date_text(item.due.as_deref(), before(|i| i.due.as_deref()), now) {
            pills.push((format!("due:{text}"), style::muted));
        }
        if let Some(text) = date_text(item.wait.as_deref(), before(|i| i.wait.as_deref()), now) {
            pills.push((format!("wait:{text}"), style::muted));
        }
        let old_priority = original.map(|original| original.priority);
        match (old_priority, item.priority) {
            (Some(old), new) if old != new => {
                let name = |p: Option<Priority>| p.map_or("none", |p| p.as_str());
                pills.push((format!("P:{} → {}", name(old), name(new)), style::muted));
            }
            (_, Some(prio)) => {
                let paint: Paint = match prio {
                    Priority::H => style::red,
                    Priority::M | Priority::L => style::muted,
                };
                pills.push((format!("P:{}", prio.as_str()), paint));
            }
            (_, None) => {}
        }
    }

    // A finding always gets the finding tag, and its FINDING badge already says so.
    let mut all_tags = Vec::new();
    if item.kind == ItemKind::Finding {
        all_tags.push(opts.finding_tag.clone());
    }
    if item.kind.creates_task() {
        if let Some(extra) = opts.extra_tag.as_deref()
            && !all_tags.iter().any(|t| t == extra)
        {
            all_tags.push(extra.to_string());
        }
        for t in &opts.default_tags {
            if !all_tags.contains(t) {
                all_tags.push(t.clone());
            }
        }
    }
    if item.kind.accepts_tags() {
        for t in &item.tags {
            if !all_tags.contains(t) {
                all_tags.push(t.clone());
            }
        }
    }
    let shown_by_badge = (item.kind == ItemKind::Finding).then_some(opts.finding_tag.as_str());
    for tag in all_tags
        .iter()
        .filter(|tag| Some(tag.as_str()) != shown_by_badge)
    {
        pills.push((format!("#{}", sanitize_display_text(tag)), style::muted));
    }
    if let Some(original) = original.filter(|_| item.kind.accepts_tags()) {
        for tag in original.tags.iter().filter(|tag| !item.tags.contains(tag)) {
            pills.push((format!("−#{}", sanitize_display_text(tag)), style::muted));
        }
    }
    pills
}
