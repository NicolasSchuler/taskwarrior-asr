//! The fields of the selected Review card, opened in place with Tab: one row per field the
//! item's kind uses, the focused one holding a [`LineEdit`], with what may be typed beneath it.

use std::ops::Range;

use chrono::{DateTime, Local};

use super::super::hints::{ESSENTIAL, KeyHint, render_key_hints};
use super::super::text::{Run, display_width, flow};
use crate::domain::{CommitOptions, ItemKind, StructuredItem};
use crate::taskwarrior::format_due_pill;
use crate::ui::line_edit::LineEdit;
use crate::ui::{sanitize_display_text, style};

/// A field of a Review card that can be changed in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardField {
    /// The new task's text, an update's new description, or a note.
    Text,
    Due,
    Wait,
    Priority,
    Project,
    Tags,
}

impl CardField {
    pub const ALL: [Self; 6] = [
        Self::Text,
        Self::Due,
        Self::Wait,
        Self::Priority,
        Self::Project,
        Self::Tags,
    ];

    /// Whether an item of `kind` uses this field (the kind predicates in `domain` decide).
    pub fn applies(self, kind: ItemKind) -> bool {
        match self {
            Self::Text => kind.uses_description(),
            Self::Due | Self::Wait | Self::Priority => kind.accepts_schedule(),
            Self::Project => kind.accepts_project(),
            Self::Tags => kind.accepts_tags(),
        }
    }

    /// The fields an item of `kind` offers, in display order.
    pub fn offered(kind: ItemKind) -> Vec<Self> {
        Self::ALL
            .into_iter()
            .filter(|field| field.applies(kind))
            .collect()
    }

    /// The field's name on the card.
    pub fn label(self, kind: ItemKind) -> &'static str {
        match self {
            Self::Text => match kind {
                ItemKind::Update => "new title",
                ItemKind::Complete | ItemKind::Annotate => "note",
                ItemKind::Todo | ItemKind::Finding | ItemKind::Start | ItemKind::Stop => "title",
            },
            Self::Due => "due",
            Self::Wait => "wait",
            Self::Priority => "priority",
            Self::Project => "project",
            Self::Tags => "tags",
        }
    }

    /// The field's value as the card shows it, for a field that is not being typed in.
    fn shown(self, item: &StructuredItem, opts: &CommitOptions, now: DateTime<Local>) -> String {
        let update = item.kind == ItemKind::Update;
        let unset = if update { "unchanged" } else { "none" };
        let date = |raw: Option<&str>| match raw {
            None => unset.to_string(),
            Some("") => "cleared".to_string(),
            Some(raw) => format_due_pill(raw, now),
        };
        let text = match self {
            Self::Text => match item.description.trim() {
                "" if update => "unchanged".to_string(),
                "" => "none".to_string(),
                text => text.to_string(),
            },
            Self::Due => date(item.due.as_deref()),
            Self::Wait => date(item.wait.as_deref()),
            Self::Priority => item
                .priority
                .map_or(unset.to_string(), |p| p.as_str().to_string()),
            Self::Project => match item.project.as_deref() {
                None if update => "unchanged".to_string(),
                None => opts
                    .default_project
                    .as_deref()
                    .map_or("none".to_string(), |p| format!("{p} (this repository)")),
                Some("") if update => "cleared".to_string(),
                Some("") => "none".to_string(),
                Some(name) => name.to_string(),
            },
            Self::Tags if item.tags.is_empty() => "none".to_string(),
            Self::Tags => item
                .tags
                .iter()
                .map(|tag| format!("#{tag}"))
                .collect::<Vec<_>>()
                .join(" "),
        };
        sanitize_display_text(&text)
    }
}

/// The open form of one card: its fields, the focused one, what is typed there, what may be typed
/// (`hint`) and why the last value was refused (`error`).
#[derive(Debug, Clone)]
pub struct FormView {
    pub fields: Vec<CardField>,
    pub focused: usize,
    pub editor: LineEdit,
    pub hint: String,
    pub error: Option<String>,
}

/// Where the form's rows start, after the pointer.
const FORM_INDENT: usize = 4;

/// The form's rows beneath the card's title: each field's label and value (`old → new` when it
/// changed), the focused field as an editor with its error and hint beneath it. Also the
/// rows of each field, up to the focused one.
pub(super) fn form_rows(
    form: &FormView,
    item: &StructuredItem,
    original: Option<&StructuredItem>,
    opts: &CommitOptions,
    now: DateTime<Local>,
    width: usize,
    color: bool,
) -> (Vec<String>, Vec<Range<usize>>) {
    let column = form
        .fields
        .iter()
        .map(|field| display_width(field.label(item.kind)))
        .max()
        .unwrap_or(0);
    let indent = FORM_INDENT + column + 2;
    let mut rows = Vec::new();
    let mut fields = Vec::new();
    for (at, field) in form.fields.iter().enumerate() {
        let start = rows.len();
        let label = field.label(item.kind);
        let pointer = if at == form.focused {
            style::cyan(color, "▸")
        } else {
            " ".to_string()
        };
        let lead = format!(
            "  {pointer} {}{}",
            style::muted(color, label),
            " ".repeat(column - display_width(label) + 2)
        );
        if at == form.focused {
            let room = width.saturating_sub(indent).max(4);
            rows.push(format!("{lead}{}", form.editor.render(room, color)));
            if let Some(error) = &form.error {
                // The error says what may be typed, so the hint gives way to it.
                let lead = format!("{}{} ", " ".repeat(indent), style::amber(color, "✗"));
                let error = sanitize_display_text(error);
                let runs = [Run::words(&error, style::muted).gap(0)];
                rows.extend(flow(&lead, &runs, indent + 2, width, color));
            } else if !form.hint.is_empty() {
                let hint = sanitize_display_text(&form.hint);
                let runs = [Run::words(&hint, style::muted).gap(0)];
                rows.extend(flow(&" ".repeat(indent), &runs, indent, width, color));
            }
            fields.push(start..rows.len());
            continue;
        }
        let now_shown = field.shown(item, opts, now);
        let value = match original.map(|original| field.shown(original, opts, now)) {
            Some(before) if before != now_shown => format!("{before} → {now_shown}"),
            _ => now_shown,
        };
        let runs = [Run::words(&value, style::muted).gap(0)];
        rows.extend(flow(&lead, &runs, indent, width, color));
        if at < form.focused {
            fields.push(start..rows.len());
        }
    }
    (rows, fields)
}

/// The key bar while a field is open.
pub(super) fn form_key_bar(width: usize, color: bool) -> String {
    let hints = [
        KeyHint::new("[Enter] apply", ESSENTIAL),
        KeyHint::new("[Tab/↓] next field", 1).or_short("[Tab] next"),
        KeyHint::new("[⇧Tab/↑] previous", 3),
        KeyHint::new("[Ctrl+U] clear", 2),
        KeyHint::new("[Esc] back", ESSENTIAL),
    ];
    render_key_hints(&hints, width, color)
}
