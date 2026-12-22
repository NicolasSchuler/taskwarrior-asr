//! Translate wire-format items once into the operations seen by Review and the executor.
use crate::domain::{
    CommitOptions, Creation, DEFAULT_WAIT_TIME, DirectChange, InputError as Error, ItemKind,
    Operation, PatchField, StructuredItem, TaskPatch, TaskUpdate, clean_task_text, normalize_due,
    sanitize_project, sanitize_tag, validate_task_identifier,
};

#[derive(Debug, Clone)]
pub struct BatchPlan {
    pub(crate) items: Vec<StructuredItem>,
    pub(crate) operations: Vec<Operation>,
    pub(crate) options: CommitOptions,
}

impl BatchPlan {
    /// Normalized values for Review and a possible retry. Preserve inheritance for
    /// retry overrides. Fully resolved assignments are stored in the operations.
    pub fn items(&self) -> &[StructuredItem] {
        &self.items
    }
    pub fn options(&self) -> &CommitOptions {
        &self.options
    }
    pub fn operations(&self) -> &[Operation] {
        &self.operations
    }
}

/// Resolve only the selected items. A mixed capture must not copy speech from one
/// project into another project's task rows or Markdown mirror.
pub fn plan_batch(items: &[StructuredItem], opts: &CommitOptions) -> Result<BatchPlan, Error> {
    let mut options = opts.clone();
    options.default_project =
        normalize_project(opts.default_project.as_deref())?.filter(|project| !project.is_empty());
    options.default_tags = clean_tags(&opts.default_tags);
    options.finding_tag = sanitize_tag(&opts.finding_tag).unwrap_or_else(|| "finding".into());
    options.extra_tag = opts.extra_tag.as_deref().and_then(sanitize_tag);

    let mut items = items.to_vec();
    let mut first_scope = None;
    for item in &mut items {
        item.description = normalize_text(&item.description)?;
        if item.kind.accepts_project() {
            item.project = normalize_project(item.project.as_deref())?;
        }
        if item.kind.creates_task() {
            if item.description.is_empty() {
                return Err(Error::EmptyDescription);
            }
            item.target = None;
            item.tags = clean_tags(&item.tags);
            let project = resolve_item_project(item, &options);
            if first_scope.get_or_insert_with(|| project.clone()) != &project {
                options.raw_transcript = None;
            }
        } else {
            item.target = Some(validate_task_identifier(
                item.target.as_deref().unwrap_or_default(),
            )?);
            let mutation_scope = if item.kind == ItemKind::Update && item.project.is_some() {
                let next_project = resolve_item_project(item, &options);
                // Reassigning an existing task crosses scopes if the target project differs
                // from the active default project.
                if next_project != options.default_project {
                    options.raw_transcript = None;
                }
                next_project
            } else {
                options.default_project.clone()
            };
            if first_scope.get_or_insert_with(|| mutation_scope.clone()) != &mutation_scope {
                options.raw_transcript = None;
            }
        }
        if item.kind == ItemKind::Todo {
            item.due = creation_date(item.due.as_deref(), &options.default_due_time)?;
            item.wait = creation_date(item.wait.as_deref(), DEFAULT_WAIT_TIME)?;
        }
    }
    let operations = items
        .iter_mut()
        .map(|item| plan_one(item, &options))
        .collect::<Result<_, _>>()?;
    Ok(BatchPlan {
        items,
        options,
        operations,
    })
}

fn normalize_project(raw: Option<&str>) -> Result<Option<String>, Error> {
    raw.map(|value| {
        if value.trim().is_empty() {
            Ok(String::new())
        } else {
            sanitize_project(value).ok_or_else(|| Error::InvalidFilter {
                field: "project",
                raw: value.into(),
            })
        }
    })
    .transpose()
}

fn creation_date(raw: Option<&str>, default: &str) -> Result<Option<String>, Error> {
    raw.filter(|s| !s.trim().is_empty())
        .map(|s| normalize_due(s, default))
        .transpose()
}

fn clean_tags(raw: &[String]) -> Vec<String> {
    let mut tags = Vec::new();
    for tag in raw.iter().filter_map(|s| sanitize_tag(s)) {
        if !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    tags
}

pub fn resolve_item_project(item: &StructuredItem, opts: &CommitOptions) -> Option<String> {
    item.project
        .as_deref()
        .or(opts.default_project.as_deref())
        .and_then(sanitize_project)
}

fn plan_one(item: &mut StructuredItem, opts: &CommitOptions) -> Result<Operation, Error> {
    let target = item.target.clone().unwrap_or_default();
    match item.kind {
        ItemKind::Todo | ItemKind::Finding => {
            let finding = item.kind == ItemKind::Finding;
            let tags = finding
                .then_some(&opts.finding_tag)
                .into_iter()
                .chain(&opts.default_tags)
                .chain(&opts.extra_tag)
                .chain(&item.tags)
                .cloned()
                .collect::<Vec<_>>();
            let mut annotations = Vec::new();
            if let Some(raw) = &opts.raw_transcript
                && let Some(text) = format_transcript_annotation(raw, &item.description)
            {
                annotations.push(text);
            }
            if let Some(source) = nonempty(opts.source_annotation.as_deref()) {
                annotations.push(source);
            }
            if finding && let Some(reference) = nonempty(opts.git_ref.as_deref()) {
                annotations.push(format!("git: {reference}"));
            }
            if finding {
                annotations.extend(opts.code_refs.iter().cloned());
            }
            let mut annotations = annotations
                .iter()
                .map(|text| normalize_text(text))
                .collect::<Result<Vec<_>, _>>()?;
            annotations.retain(|text| !text.is_empty());
            let task = Creation {
                description: item.description.clone(),
                project: resolve_item_project(item, opts),
                tags: clean_tags(&tags),
                annotations,
            };
            if finding {
                Ok(Operation::Log(task))
            } else {
                Ok(Operation::Create {
                    task,
                    due: item.due.clone(),
                    wait: item.wait.clone(),
                    priority: item.priority,
                })
            }
        }
        ItemKind::Complete => Ok(Operation::Complete {
            target,
            note: nonempty(Some(&item.description)),
        }),
        ItemKind::Annotate if item.description.is_empty() => Err(Error::NoOpUpdate { id: target }),
        ItemKind::Annotate => Ok(Operation::Annotate {
            target,
            note: item.description.clone(),
        }),
        ItemKind::Start => Ok(Operation::Start { target }),
        ItemKind::Stop => Ok(Operation::Stop { target }),
        ItemKind::Update => {
            // The wire format's empty string ("clear the project") becomes `PatchField::Clear`
            // here, the one place an item turns into a patch.
            let update = TaskUpdate {
                patch: TaskPatch {
                    description: nonempty(Some(&item.description)),
                    project: PatchField::from_input(item.project.clone()),
                    due: PatchField::from_input(item.due.clone()),
                    wait: PatchField::from_input(item.wait.clone()),
                    priority: item.priority.map_or(PatchField::Unchanged, PatchField::Set),
                    add_tags: item.tags.clone(),
                    remove_tags: Vec::new(),
                },
                note: None,
            };
            let op = plan_update(target, &update, &opts.default_due_time)?;
            if let Operation::Update { patch, .. } = &op {
                item.due = patch.due.as_input();
                item.wait = patch.wait.as_input();
                item.tags = patch.add_tags.clone();
            }
            Ok(op)
        }
    }
}

/// The single place where free text bound for Taskwarrior is checked and cleaned: NUL is
/// rejected, then line breaks, tabs, escape sequences and other control characters are
/// normalized by [`clean_task_text`] (Taskwarrior would store them and then export invalid
/// JSON), and the result is trimmed.
fn normalize_text(text: &str) -> Result<String, Error> {
    if text.contains('\0') {
        return Err(Error::InvalidText);
    }
    Ok(clean_task_text(text).trim().to_owned())
}

fn nonempty(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// A requested project change, checked: a name is sanitized, and one with nothing usable left
/// is an error.
fn project_patch(requested: &PatchField<String>) -> Result<PatchField<String>, Error> {
    Ok(match requested {
        PatchField::Unchanged => PatchField::Unchanged,
        PatchField::Clear => PatchField::Clear,
        PatchField::Set(raw) => {
            PatchField::Set(sanitize_project(raw).ok_or_else(|| Error::InvalidFilter {
                field: "project",
                raw: raw.clone(),
            })?)
        }
    })
}

/// A requested due or wait change, checked: a date gets `default` as its time of day.
fn date_patch(requested: &PatchField<String>, default: &str) -> Result<PatchField<String>, Error> {
    Ok(match requested {
        PatchField::Unchanged => PatchField::Unchanged,
        PatchField::Clear => PatchField::Clear,
        PatchField::Set(raw) => PatchField::Set(normalize_due(raw, default)?),
    })
}

fn patch_tags(raw: &[String], field: &'static str) -> Result<Vec<String>, Error> {
    let mut tags = Vec::new();
    for tag in raw {
        let clean = sanitize_tag(tag).ok_or_else(|| Error::InvalidFilter {
            field,
            raw: tag.clone(),
        })?;
        if !tags.contains(&clean) {
            tags.push(clean);
        }
    }
    Ok(tags)
}

pub(crate) fn plan_update(
    target: String,
    update: &TaskUpdate,
    default: &str,
) -> Result<Operation, Error> {
    let requested = &update.patch;
    let description = requested
        .description
        .as_deref()
        .map(normalize_text)
        .transpose()?;
    let note = update.note.as_deref().map(normalize_text).transpose()?;
    let patch = TaskPatch {
        description: nonempty(description.as_deref()),
        project: project_patch(&requested.project)?,
        due: date_patch(&requested.due, default)?,
        wait: date_patch(&requested.wait, DEFAULT_WAIT_TIME)?,
        priority: requested.priority.clone(),
        add_tags: patch_tags(&requested.add_tags, "add_tags")?,
        remove_tags: patch_tags(&requested.remove_tags, "remove_tags")?,
    };
    if let Some(tag) = patch
        .add_tags
        .iter()
        .find(|tag| patch.remove_tags.contains(tag))
    {
        return Err(Error::InvalidFilter {
            field: "tag both added and removed",
            raw: tag.clone(),
        });
    }
    let note = nonempty(note.as_deref());
    // An annotation with no accompanying field change is itself the primary write.
    if patch.is_empty() {
        return match note {
            Some(note) => Ok(Operation::Annotate { target, note }),
            None => Err(Error::NoOpUpdate { id: target }),
        };
    }
    Ok(Operation::Update {
        target,
        patch,
        note,
    })
}

pub(crate) fn plan_direct(
    target: &str,
    change: &DirectChange,
    opts: &CommitOptions,
) -> Result<Operation, Error> {
    let target = validate_task_identifier(target)?;
    match change {
        DirectChange::Update(update) => plan_update(target, update, &opts.default_due_time),
        DirectChange::Snooze { wait } => Ok(Operation::Snooze {
            target,
            wait: normalize_due(wait, DEFAULT_WAIT_TIME)?,
        }),
        DirectChange::Delete => Ok(Operation::Delete { target }),
        DirectChange::Complete => Ok(Operation::Complete { target, note: None }),
        DirectChange::Start => Ok(Operation::Start { target }),
        DirectChange::Stop => Ok(Operation::Stop { target }),
    }
}
/// Format a raw transcript into a single-line Taskwarrior annotation (`transcript: ...`).
/// Returns `None` if the transcript is empty or already matches the task description verbatim
/// (case-insensitively), avoiding redundant duplicate annotations.
pub fn format_transcript_annotation(raw_transcript: &str, description: &str) -> Option<String> {
    let cleaned = raw_transcript
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        return None;
    }
    let clean_desc = description.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.eq_ignore_ascii_case(&clean_desc) {
        return None;
    }
    Some(format!("transcript: {cleaned}"))
}

/// Build the primary command for one item. Batch callers apply transcript policy
/// before formatting individual items.
#[cfg(test)]
pub(crate) fn build_item_args(
    item: &StructuredItem,
    opts: &CommitOptions,
) -> Result<crate::taskwarrior::BuiltItemCommand, Error> {
    use crate::taskwarrior::operation_command;
    let plan = plan_batch(std::slice::from_ref(item), opts)?;
    Ok(operation_command(&plan.operations()[0]))
}
