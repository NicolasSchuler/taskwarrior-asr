//! Changing one field of a Review card from typed text: what the field starts with, what may be
//! typed, and how a value is checked. Dates go through the same parser as `add --due` (today,
//! tomorrow, friday, +3d, +2w, ISO dates); a value that does not parse is refused with the reason, and the
//! card is left as it was.

use crate::cli::resolve_cli_date;
use crate::domain::{
    CommitOptions, DEFAULT_WAIT_TIME, InputError, ItemKind, Priority, StructuredItem,
    sanitize_project, sanitize_tag,
};
use crate::planning::plan_batch;
use crate::ui::views::CardField;

/// What clears a field (or for a change to an existing task, clears the task's value).
pub(crate) const CLEAR: &str = "-";

/// The text a field starts with when it is opened: its value as one would type it.
pub(crate) fn field_input(
    field: CardField,
    item: &StructuredItem,
    default_due_time: &str,
) -> String {
    let date = |raw: Option<&str>, default_time: &str| match raw {
        None => String::new(),
        Some("") => CLEAR.to_string(),
        Some(raw) => typed_date(raw, default_time),
    };
    match field {
        CardField::Text => item.description.trim().to_string(),
        CardField::Due => date(item.due.as_deref(), default_due_time),
        CardField::Wait => date(item.wait.as_deref(), DEFAULT_WAIT_TIME),
        CardField::Priority => item
            .priority
            .map(|p| p.as_str().to_string())
            .unwrap_or_default(),
        CardField::Project => match item.project.as_deref() {
            None => String::new(),
            Some("") => CLEAR.to_string(),
            Some(name) => name.to_string(),
        },
        CardField::Tags => item.tags.join(" "),
    }
}

/// A stored date as one would type it: `2026-12-24` when its time is the default one, else
/// `2026-12-24T14:30` (seconds only when they are not zero).
fn typed_date(raw: &str, default_time: &str) -> String {
    let Some((date, time)) = raw.split_once('T') else {
        return raw.to_string();
    };
    if time.ends_with('Z') || time.contains('+') {
        return raw.to_string();
    }
    let default_time = crate::domain::parse_time_of_day(default_time)
        .map(|t| t.format("%H:%M:%S").to_string())
        .unwrap_or_default();
    if time == default_time {
        date.to_string()
    } else {
        format!("{date}T{}", time.strip_suffix(":00").unwrap_or(time))
    }
}

/// What may be typed in `field` of an item of `kind`, for the row beneath it.
pub(crate) fn field_hint(field: CardField, kind: ItemKind, opts: &CommitOptions) -> String {
    let update = kind == ItemKind::Update;
    let keep = format!("empty keeps the task's value · {CLEAR} clears it");
    match field {
        CardField::Text => match kind {
            ItemKind::Update => "The task's new title · empty keeps it".to_string(),
            ItemKind::Complete => "A closing note · empty adds none".to_string(),
            ItemKind::Annotate => "The note to add".to_string(),
            ItemKind::Todo | ItemKind::Finding | ItemKind::Start | ItemKind::Stop => String::new(),
        },
        CardField::Due | CardField::Wait => {
            let forms = "today, tomorrow, fri, +3d, +2w or 2026-12-24 (T14:30 for a time)";
            if update {
                format!("{forms} · {keep}")
            } else {
                format!("{forms} · empty for none")
            }
        }
        CardField::Priority if update => "H, M or L · empty keeps the task's".to_string(),
        CardField::Priority => "H, M or L · empty for none".to_string(),
        CardField::Project if update => format!("A project name · {keep}"),
        CardField::Project => match opts.default_project.as_deref() {
            Some(default) => {
                format!("A project name · empty for {default} (this repository) · {CLEAR} for none")
            }
            None => "A project name · empty for none".to_string(),
        },
        CardField::Tags if update => "Tags to add, separated by spaces".to_string(),
        CardField::Tags => "Separated by spaces · empty for none".to_string(),
    }
}

/// Set `field` of `item` from the typed `input`, checking only this field's syntax (so clearing
/// the sole modified field of an `Update` while stepping to another field is allowed).
pub(crate) fn set_field_only(
    field: CardField,
    item: &mut StructuredItem,
    input: &str,
    default_due_time: &str,
) -> Result<(), String> {
    let mut changed = item.clone();
    set_field(field, &mut changed, input.trim(), default_due_time)?;
    *item = changed;
    Ok(())
}

/// Check the whole `item` as a commit would check it (catching e.g. a no-op update or missing
/// description).
pub(crate) fn validate_item(item: &StructuredItem, opts: &CommitOptions) -> Result<(), String> {
    let mut alone = opts.clone();
    alone.raw_transcript = None;
    plan_batch(std::slice::from_ref(item), &alone)
        .map(|_| ())
        .map_err(|err| refusal(&err, item))
}

/// Set `field` of `item` from the typed `input`, or say why it cannot be; `item` is unchanged
/// then. The whole item is checked as a commit would check it.
pub(crate) fn apply_field(
    field: CardField,
    item: &mut StructuredItem,
    input: &str,
    opts: &CommitOptions,
) -> Result<(), String> {
    let mut changed = item.clone();
    set_field(field, &mut changed, input.trim(), &opts.default_due_time)?;
    validate_item(&changed, opts)?;
    *item = changed;
    Ok(())
}

fn set_field(
    field: CardField,
    item: &mut StructuredItem,
    input: &str,
    default_due_time: &str,
) -> Result<(), String> {
    let update = item.kind == ItemKind::Update;
    // Empty leaves an update's field alone; `-` clears it on the task.
    let unset = |cleared: bool| (update && cleared).then(String::new);
    match field {
        CardField::Text => item.description = input.to_string(),
        CardField::Due | CardField::Wait => {
            let default_time = if field == CardField::Due {
                default_due_time
            } else {
                DEFAULT_WAIT_TIME
            };
            let value = match input {
                "" => unset(false),
                CLEAR => unset(true),
                raw => Some(resolve_cli_date(raw, default_time).map_err(|err| format!("{err:#}"))?),
            };
            if field == CardField::Due {
                item.due = value;
            } else {
                item.wait = value;
            }
        }
        CardField::Priority => {
            item.priority = match input {
                "" => None,
                CLEAR if update => {
                    return Err(
                        "A change cannot remove a task's priority; leave it empty to keep it"
                            .to_string(),
                    );
                }
                CLEAR => None,
                raw => Some(
                    Priority::parse_loose(raw)
                        .ok_or_else(|| format!("`{raw}` is not a priority: use H, M or L"))?,
                ),
            };
        }
        CardField::Project => {
            item.project = match input {
                "" => None,
                CLEAR => Some(String::new()),
                raw => Some(
                    sanitize_project(raw)
                        .ok_or_else(|| format!("`{raw}` has nothing a project name can use"))?,
                ),
            };
        }
        CardField::Tags => {
            let mut tags = Vec::new();
            for raw in input
                .split(|c: char| c.is_whitespace() || c == ',')
                .filter(|raw| !raw.is_empty() && *raw != CLEAR)
            {
                let tag = sanitize_tag(raw)
                    .ok_or_else(|| format!("`{raw}` cannot be a tag (it is empty or reserved)"))?;
                if !tags.contains(&tag) {
                    tags.push(tag);
                }
            }
            item.tags = tags;
        }
    }
    Ok(())
}

/// Why a whole item was refused, in the words of the card.
fn refusal(err: &InputError, item: &StructuredItem) -> String {
    match err {
        InputError::EmptyDescription => match item.kind {
            ItemKind::Finding => "A finding needs text".to_string(),
            ItemKind::Annotate => "A note needs text".to_string(),
            ItemKind::Todo
            | ItemKind::Complete
            | ItemKind::Update
            | ItemKind::Start
            | ItemKind::Stop => "A task needs a title".to_string(),
        },
        InputError::NoOpUpdate { .. } if item.kind == ItemKind::Annotate => {
            "A note needs text".to_string()
        }
        InputError::NoOpUpdate { .. } => {
            "This change would change nothing: fill in a field, or skip the item".to_string()
        }
        InputError::InvalidText => "The text cannot contain a NUL character".to_string(),
        InputError::InvalidDue { .. }
        | InputError::InvalidIdentifier { .. }
        | InputError::InvalidFilter { .. } => err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn todo() -> StructuredItem {
        StructuredItem {
            kind: ItemKind::Todo,
            description: "Send the plots".into(),
            target: None,
            project: None,
            due: Some("2026-12-25T23:59:59".into()),
            wait: None,
            priority: Some(Priority::M),
            tags: vec!["paper".into()],
        }
    }

    fn update() -> StructuredItem {
        StructuredItem {
            kind: ItemKind::Update,
            description: String::new(),
            target: Some("8045d1d7-aaaa-4bbb-8ccc-dddddddddddd".into()),
            due: Some("2026-12-25T23:59:59".into()),
            ..todo()
        }
    }

    fn opts() -> CommitOptions {
        CommitOptions {
            default_project: Some("paper".into()),
            ..CommitOptions::default()
        }
    }

    #[test]
    fn fields_start_with_their_value_as_typed() {
        let mut item = todo();
        assert_eq!(field_input(CardField::Due, &item, "23:59:59"), "2026-12-25");
        item.due = Some("2026-12-25T14:30:00".into());
        assert_eq!(
            field_input(CardField::Due, &item, "23:59:59"),
            "2026-12-25T14:30"
        );
        item.wait = Some("2026-12-20T09:00:00".into());
        assert_eq!(
            field_input(CardField::Wait, &item, "23:59:59"),
            "2026-12-20"
        );
        assert_eq!(field_input(CardField::Priority, &item, "23:59:59"), "M");
        assert_eq!(field_input(CardField::Tags, &item, "23:59:59"), "paper");
        assert_eq!(field_input(CardField::Project, &item, "23:59:59"), "");
        item.project = Some(String::new());
        assert_eq!(field_input(CardField::Project, &item, "23:59:59"), "-");
    }

    #[test]
    fn dates_use_the_command_line_forms_and_refuse_anything_else() {
        let mut item = todo();
        apply_field(CardField::Due, &mut item, "tomorrow", &opts()).unwrap();
        let tomorrow = chrono::Local::now().date_naive() + chrono::Days::new(1);
        assert_eq!(
            item.due.as_deref(),
            Some(format!("{tomorrow}T23:59:59").as_str())
        );
        apply_field(CardField::Wait, &mut item, "+2d", &opts()).unwrap();
        assert!(item.wait.as_deref().unwrap().ends_with("T09:00:00"));
        let before = item.clone();
        let err = apply_field(CardField::Due, &mut item, "someday", &opts()).unwrap_err();
        assert!(err.contains("invalid date `someday`"), "{err}");
        assert!(err.contains("tomorrow"), "{err}");
        assert_eq!(item, before, "a refused value changes nothing");
        apply_field(CardField::Due, &mut item, "", &opts()).unwrap();
        assert_eq!(item.due, None);
    }

    #[test]
    fn an_update_keeps_on_empty_and_clears_on_a_dash() {
        let mut item = update();
        apply_field(CardField::Due, &mut item, "-", &opts()).unwrap();
        assert_eq!(item.due.as_deref(), Some(""));
        apply_field(CardField::Due, &mut item, "", &opts()).unwrap();
        assert_eq!(item.due, None);
        apply_field(CardField::Project, &mut item, "-", &opts()).unwrap();
        assert_eq!(item.project.as_deref(), Some(""));
        let err = apply_field(CardField::Priority, &mut item, "-", &opts()).unwrap_err();
        assert!(err.contains("cannot remove"), "{err}");
    }

    #[test]
    fn text_projects_priorities_and_tags_are_checked() {
        let mut item = todo();
        assert_eq!(
            apply_field(CardField::Text, &mut item, "  ", &opts()).unwrap_err(),
            "A task needs a title"
        );
        apply_field(
            CardField::Text,
            &mut item,
            " Send the final plots ",
            &opts(),
        )
        .unwrap();
        assert_eq!(item.description, "Send the final plots");
        apply_field(CardField::Project, &mut item, "My Paper", &opts()).unwrap();
        assert_eq!(item.project.as_deref(), Some("My-Paper"));
        assert!(apply_field(CardField::Project, &mut item, "!!", &opts()).is_err());
        apply_field(CardField::Project, &mut item, "-", &opts()).unwrap();
        assert_eq!(item.project.as_deref(), Some(""));
        apply_field(CardField::Priority, &mut item, "high", &opts()).unwrap();
        assert_eq!(item.priority, Some(Priority::H));
        assert!(apply_field(CardField::Priority, &mut item, "urgent", &opts()).is_err());
        apply_field(CardField::Tags, &mut item, "#gpu, eval gpu", &opts()).unwrap();
        assert_eq!(item.tags, ["gpu", "eval"]);
        let err = apply_field(CardField::Tags, &mut item, "gpu today", &opts()).unwrap_err();
        assert!(err.contains("`today`"), "{err}");
        assert_eq!(item.tags, ["gpu", "eval"]);
        let mut empty_update = update();
        empty_update.due = None;
        empty_update.priority = None;
        empty_update.tags.clear();
        let err = apply_field(CardField::Text, &mut empty_update, "", &opts()).unwrap_err();
        assert!(err.contains("would change nothing"), "{err}");
    }

    #[test]
    fn hints_name_what_empty_and_a_dash_do() {
        let opts = opts();
        assert!(field_hint(CardField::Project, ItemKind::Todo, &opts).contains("paper"));
        assert!(field_hint(CardField::Due, ItemKind::Update, &opts).contains("- clears"));
        assert!(field_hint(CardField::Due, ItemKind::Todo, &opts).contains("tomorrow"));
    }

    #[test]
    fn set_field_only_allows_clearing_sole_update_field_before_setting_another() {
        let mut item = update();
        item.priority = None;
        item.tags.clear();
        // Clearing the only populated field succeeds during in-place stepping;
        // final validation happens on Enter once the replacement field is set.
        set_field_only(CardField::Due, &mut item, "", "23:59:59").unwrap();
        assert_eq!(item.due, None);
        assert!(validate_item(&item, &opts()).is_err());
        set_field_only(CardField::Wait, &mut item, "+3d", "23:59:59").unwrap();
        assert!(validate_item(&item, &opts()).is_ok());
    }
}
