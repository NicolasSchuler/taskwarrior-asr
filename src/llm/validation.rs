//! Decode permissive model JSON and enforce field and target invariants.
//! Diagnostics may reach a terminal or persistent worker log. Never repeat model values.

use serde_json::Value;

use super::prompt::{AllowedTargets, DELETE_REQUEST};
use super::{LlmError, MeetingAnalysis, MeetingTopic, SpeakerName, parse_recording_time};
#[cfg(test)]
use crate::domain::TwTask;
use crate::domain::{
    DEFAULT_WAIT_TIME, ItemKind, LeftOut, LeftOutReason, Priority, StructuredItem, normalize_due,
    sanitize_project, sanitize_tag, validate_task_identifier,
};

/// What a reply proposes: the items that can be saved, and what had to be left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Validated {
    pub items: Vec<StructuredItem>,
    pub left_out: Vec<LeftOut>,
}

/// Which reply is checked, and so what one unusable item does to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Attempt {
    /// It fails the reply, so that the model can repair it.
    First,
    /// It is left out and the others are kept: there is no further request.
    Last,
}

/// One item as the model wrote it, before its values are validated. Built by
/// [`RawStructuredItem::from_json`], which accepts the harmless type variations small models
/// produce and names the item index and field of anything else.
#[derive(Debug)]
struct RawStructuredItem {
    kind: String,
    description: String,
    target: Option<String>,
    project: Option<String>,
    due: Option<String>,
    wait: Option<String>,
    priority: Option<String>,
    tags: Vec<String>,
}

impl RawStructuredItem {
    /// Read item `idx` of the model's `items` list. Accepted variations: `null` for a field
    /// with a default (empty description, no tags, ...), a JSON number as `target` (the prompt
    /// shows open-task ids as numbers), and a single string where the tag list is expected.
    /// Whether the values themselves are valid (kind, dates, priority, target in scope) is
    /// checked afterwards by `validate_item`.
    fn from_json(idx: usize, value: Value) -> Result<Self, LlmError> {
        let path = format!("item[{idx}]");
        let Value::Object(mut obj) = value else {
            return Err(schema_type_error(&path, "a JSON object", &value));
        };
        let kind = match obj.remove("kind") {
            Some(Value::String(kind)) => kind,
            None | Some(Value::Null) => {
                return Err(LlmError::InvalidSchema(format!("{path}.kind is missing")));
            }
            Some(other) => {
                return Err(schema_type_error(
                    &format!("{path}.kind"),
                    "a string",
                    &other,
                ));
            }
        };
        let target = match obj.remove("target") {
            None | Some(Value::Null) => None,
            Some(Value::String(target)) => Some(target),
            Some(Value::Number(n)) if n.is_u64() || n.is_i64() => Some(n.to_string()),
            Some(other) => {
                return Err(schema_type_error(
                    &format!("{path}.target"),
                    "a task id or UUID string, or null",
                    &other,
                ));
            }
        };
        let field = |name: &str| format!("{path}.{name}");
        Ok(Self {
            kind,
            description: optional_string(
                obj.remove("description"),
                &field("description"),
                "a string or null",
            )?
            .unwrap_or_default(),
            target,
            project: optional_string(obj.remove("project"), &field("project"), "a string or null")?,
            due: optional_string(obj.remove("due"), &field("due"), "a date string or null")?,
            wait: optional_string(obj.remove("wait"), &field("wait"), "a date string or null")?,
            priority: optional_string(
                obj.remove("priority"),
                &field("priority"),
                "\"H\", \"M\", \"L\" or null",
            )?,
            tags: string_list(obj.remove("tags"), &field("tags"))?,
        })
    }
}

fn json_value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

fn schema_type_error(path: &str, expected: &str, got: &Value) -> LlmError {
    LlmError::InvalidSchema(format!(
        "{path} must be {expected}, got {}",
        json_value_kind(got)
    ))
}

/// A string field where a missing field and `null` both mean "not set".
fn optional_string(
    value: Option<Value>,
    path: &str,
    expected: &str,
) -> Result<Option<String>, LlmError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(other) => Err(schema_type_error(path, expected, &other)),
    }
}

/// The elements of a list field: a missing field or `null` is empty, and a single non-list
/// value counts as a one-element list.
fn list_values(value: Option<Value>) -> Vec<Value> {
    match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(values)) => values,
        Some(single) => vec![single],
    }
}

/// A list of strings, read leniently as described in [`list_values`].
fn string_list(value: Option<Value>, path: &str) -> Result<Vec<String>, LlmError> {
    list_values(value)
        .into_iter()
        .enumerate()
        .map(|(i, v)| match v {
            Value::String(s) => Ok(s),
            other => Err(schema_type_error(
                &format!("{path}[{i}]"),
                "a string",
                &other,
            )),
        })
        .collect()
}

/// Parse a JSON text the model returned; `what` names it in the error.
fn parse_json_value(json_text: &str, what: &str) -> Result<Value, LlmError> {
    serde_json::from_str(json_text).map_err(|e| {
        LlmError::InvalidSchema(format!(
            "{what} JSON error at line {}, column {}",
            e.line(),
            e.column()
        ))
    })
}

/// Read a top-level JSON value as an object, naming `what` in the error.
fn json_object(value: Value, what: &str) -> Result<serde_json::Map<String, Value>, LlmError> {
    match value {
        Value::Object(obj) => Ok(obj),
        other => Err(schema_type_error(what, "a JSON object", &other)),
    }
}

/// Remove `<think>...</think>` reasoning blocks emitted by local reasoning models.
pub fn strip_think_blocks(raw: &str) -> String {
    let mut visible = String::new();
    let mut remaining = raw;
    while let Some((before, reasoning)) = remaining.split_once("<think>") {
        visible.push_str(before);
        let Some((_, rest)) = reasoning.split_once("</think>") else {
            return visible;
        };
        remaining = rest;
    }
    visible.push_str(remaining);
    visible
}

fn strip_code_fences(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest.find('\n').map(|idx| &rest[idx + 1..]).unwrap_or(rest);
        after_lang
            .trim_end()
            .strip_suffix("```")
            .unwrap_or(after_lang)
            .trim()
    } else {
        trimmed
    }
}

/// Strip Markdown code fences and locate the outermost balanced `{ ... }` or `[ ... ]` JSON value.
/// The unfenced response is tried as JSON before `<think>` blocks are stripped, so a valid reply
/// whose text contains a literal `<think>` is not corrupted.
pub fn extract_json_object(raw: &str) -> Option<String> {
    let unfenced_raw = strip_code_fences(raw);
    if serde_json::from_str::<serde_json::Value>(unfenced_raw)
        .is_ok_and(|v| v.is_object() || v.is_array())
    {
        return Some(unfenced_raw.to_string());
    }

    let without_think = strip_think_blocks(raw);
    let unfenced = strip_code_fences(&without_think);
    if serde_json::from_str::<serde_json::Value>(unfenced)
        .is_ok_and(|v| v.is_object() || v.is_array())
    {
        return Some(unfenced.to_string());
    }

    // Scan for balanced JSON objects/arrays respecting string escapes.
    let bytes = unfenced.as_bytes();
    let mut pos = 0usize;
    let mut candidates = Vec::new();
    while pos < bytes.len() {
        let Some(rel_start) = unfenced[pos..].find(['{', '[']) else {
            break;
        };
        let start = pos + rel_start;
        let open = bytes[start];
        let close = if open == b'{' { b'}' } else { b']' };

        let mut depth = 0usize;
        let mut in_string = false;
        let mut escape = false;
        let mut found_end = None;

        for (offset, &b) in bytes[start..].iter().enumerate() {
            if in_string {
                if escape {
                    escape = false;
                } else if b == b'\\' {
                    escape = true;
                } else if b == b'"' {
                    in_string = false;
                }
                continue;
            }
            if b == b'"' {
                in_string = true;
            } else if b == open {
                depth += 1;
            } else if b == close {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    found_end = Some(start + offset + 1);
                    break;
                }
            }
        }

        if let Some(end) = found_end {
            let slice = &unfenced[start..end];
            if serde_json::from_str::<serde_json::Value>(slice).is_ok() {
                candidates.push(slice.to_string());
            }
            pos = end;
        } else {
            // An unmatched `{` or `[` in prose must not abort scanning past a real JSON object.
            pos = start + 1;
        }
    }

    // Several JSON values in prose: prefer the last one containing `"items"`, then the last
    // JSON object (`{...}`) over incidental arrays like `[1]`, else the first candidate.
    candidates
        .iter()
        .rev()
        .find(|c| c.contains("\"items\""))
        .or_else(|| candidates.iter().rev().find(|c| c.starts_with('{')))
        .cloned()
        .or_else(|| candidates.into_iter().next())
}

/// Parse, clean, and strictly validate LLM JSON into `Vec<StructuredItem>`.
#[cfg(test)]
pub fn parse_and_validate_items(
    raw_output: &str,
    default_due_time: &str,
) -> Result<Vec<StructuredItem>, LlmError> {
    parse_and_validate_items_opt(raw_output, default_due_time, None, Attempt::First)
        .map(|valid| valid.items)
}

/// Parse, clean, and validate LLM JSON against the exact scoped `open_tasks` snapshot,
/// pinning every mutation target ID to its canonical UUID and rejecting targets outside scope.
#[cfg(test)]
pub fn parse_and_validate_items_in_snapshot(
    raw_output: &str,
    default_due_time: &str,
    open_tasks: &[TwTask],
) -> Result<Vec<StructuredItem>, LlmError> {
    parse_and_validate_items_opt(
        raw_output,
        default_due_time,
        Some(&AllowedTargets::from_tasks(open_tasks)),
        Attempt::First,
    )
    .map(|valid| valid.items)
}

/// The items of a capture's reply. No items is a valid reply: the words hold nothing to save.
/// A last reply of which no item can be read is an error, so its words are kept as a whole.
pub(super) fn parse_and_validate_items_opt(
    raw_output: &str,
    default_due_time: &str,
    open_tasks: Option<&AllowedTargets<'_>>,
    attempt: Attempt,
) -> Result<Validated, LlmError> {
    let json_text = extract_json_object(raw_output)
        .ok_or_else(|| LlmError::InvalidSchema("no JSON object found in model response".into()))?;

    let items = match parse_json_value(&json_text, "response")? {
        list @ Value::Array(_) => Some(list),
        Value::Object(mut obj) => match obj.remove("items") {
            Some(Value::Null) => {
                return Err(schema_type_error("items", "an array", &Value::Null));
            }
            Some(items) => Some(items),
            None => {
                return Err(LlmError::InvalidSchema(
                    "expected a JSON object with an `items` array".into(),
                ));
            }
        },
        other => return Err(schema_type_error("the response", "a JSON object", &other)),
    };
    let valid = validate_items(items, default_due_time, open_tasks, attempt)?;
    let unreadable = valid.items.is_empty()
        && !valid.left_out.is_empty()
        && valid
            .left_out
            .iter()
            .all(|left| left.reason == LeftOutReason::InvalidValue);
    if unreadable {
        return Err(LlmError::InvalidSchema(
            "none of the items could be used".into(),
        ));
    }
    Ok(valid)
}

/// Check a map-stage segment summary (read with the same leniency as the meeting payload) and
/// return its JSON text for the reduce prompt.
pub(super) fn validate_map_segment_reply(raw_output: &str) -> Result<String, LlmError> {
    let json_text = extract_json_object(raw_output).ok_or_else(|| {
        LlmError::InvalidSchema("no JSON object found in map segment reply".into())
    })?;
    let mut seg = json_object(
        parse_json_value(&json_text, "map segment")?,
        "the map segment reply",
    )?;
    let segment_summary = optional_string(
        seg.remove("segment_summary"),
        "segment_summary",
        "a string or null",
    )?
    .unwrap_or_default();
    let key_decisions = string_list(seg.remove("key_decisions"), "key_decisions")?;
    let discussion_topics = meeting_topics(seg.remove("discussion_topics"))?;
    let open_questions = string_list(seg.remove("open_questions"), "open_questions")?;
    let candidate_actions = string_list(seg.remove("candidate_actions"), "candidate_actions")?;
    let has_content = !segment_summary.trim().is_empty()
        || !key_decisions.is_empty()
        || !discussion_topics.is_empty()
        || !open_questions.is_empty()
        || !candidate_actions.is_empty();
    if !has_content {
        return Err(LlmError::InvalidSchema(
            "map segment summary contained no content".into(),
        ));
    }
    Ok(json_text)
}

#[derive(Debug)]
struct RawMeetingTopic {
    topic: String,
    bullets: Vec<String>,
}

/// The `discussion_topics` list: each entry an object whose `topic` may be `null` and whose
/// `bullets` are read like any other string list.
fn meeting_topics(value: Option<Value>) -> Result<Vec<RawMeetingTopic>, LlmError> {
    list_values(value)
        .into_iter()
        .enumerate()
        .map(|(i, topic)| {
            let path = format!("discussion_topics[{i}]");
            let Value::Object(mut obj) = topic else {
                return Err(schema_type_error(
                    &path,
                    "an object with `topic` and `bullets`",
                    &topic,
                ));
            };
            Ok(RawMeetingTopic {
                topic: optional_string(
                    obj.remove("topic"),
                    &format!("{path}.topic"),
                    "a string or null",
                )?
                .unwrap_or_default(),
                bullets: string_list(obj.remove("bullets"), &format!("{path}.bullets"))?,
            })
        })
        .collect()
}

#[derive(Debug)]
struct RawMeetingPayload {
    title: Option<String>,
    summary: Option<String>,
    key_decisions: Vec<String>,
    discussion_topics: Vec<RawMeetingTopic>,
    open_questions: Vec<String>,
    /// Checked one by one by `validate_items`.
    items: Option<Value>,
    speakers: Vec<SpeakerName>,
}

impl RawMeetingPayload {
    /// Read the meeting payload with the same leniency as structuring items: `null` for any
    /// field with a default and a single string where a list is expected.
    fn from_json(value: Value) -> Result<Self, LlmError> {
        let mut obj = json_object(value, "the meeting response")?;
        Ok(Self {
            title: optional_string(obj.remove("title"), "title", "a string or null")?,
            summary: optional_string(obj.remove("summary"), "summary", "a non-empty string")?,
            key_decisions: string_list(obj.remove("key_decisions"), "key_decisions")?,
            discussion_topics: meeting_topics(obj.remove("discussion_topics"))?,
            open_questions: string_list(obj.remove("open_questions"), "open_questions")?,
            items: obj.remove("items"),
            speakers: speaker_names(obj.remove("speakers")),
        })
    }
}

/// The `speakers` of a meeting reply: each `{"at": "02:00", "label": "Speaker 1", "name": ...}`
/// with all three set. Optional, so any other shape is left out rather than failing the reply;
/// the meeting checks the names against its attendees and labels.
fn speaker_names(value: Option<Value>) -> Vec<SpeakerName> {
    let Some(Value::Array(entries)) = value else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            let field = |name: &str| entry.get(name)?.as_str().map(str::trim);
            Some(SpeakerName {
                at_secs: parse_recording_time(field("at")?)?,
                label: field("label").filter(|s| !s.is_empty())?.to_string(),
                name: field("name").filter(|s| !s.is_empty())?.to_string(),
            })
        })
        .collect()
}

/// Parse, clean, and strictly validate LLM JSON for a full meeting summary & extracted items.
#[cfg(test)]
pub fn parse_and_validate_meeting_analysis(
    raw_output: &str,
    default_due_time: &str,
    title_hint: Option<&str>,
) -> Result<MeetingAnalysis, LlmError> {
    parse_and_validate_meeting_analysis_opt(
        raw_output,
        default_due_time,
        title_hint,
        None,
        Attempt::First,
    )
}

/// Parse, clean, and validate meeting LLM JSON while pinning mutation targets to `open_tasks` UUIDs.
#[cfg(test)]
pub fn parse_and_validate_meeting_analysis_in_snapshot(
    raw_output: &str,
    default_due_time: &str,
    title_hint: Option<&str>,
    open_tasks: &[TwTask],
) -> Result<MeetingAnalysis, LlmError> {
    parse_and_validate_meeting_analysis_opt(
        raw_output,
        default_due_time,
        title_hint,
        Some(&AllowedTargets::from_tasks(open_tasks)),
        Attempt::First,
    )
}

pub(super) fn parse_and_validate_meeting_analysis_opt(
    raw_output: &str,
    default_due_time: &str,
    title_hint: Option<&str>,
    open_tasks: Option<&AllowedTargets<'_>>,
    attempt: Attempt,
) -> Result<MeetingAnalysis, LlmError> {
    let json_text = extract_json_object(raw_output)
        .ok_or_else(|| LlmError::InvalidSchema("no JSON object found in model response".into()))?;

    let raw = RawMeetingPayload::from_json(parse_json_value(&json_text, "meeting")?)?;

    let summary = raw
        .summary
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| LlmError::InvalidSchema("`summary` must be a non-empty string".into()))?;

    let title = title_hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            raw.title
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "Meeting Notes".to_string());

    let clean_list = |xs: Vec<String>| -> Vec<String> {
        xs.into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    };

    let discussion_topics = raw
        .discussion_topics
        .into_iter()
        .filter_map(|t| {
            let topic = t.topic.trim().to_string();
            let bullets = clean_list(t.bullets);
            if topic.is_empty() && bullets.is_empty() {
                None
            } else {
                Some(MeetingTopic {
                    topic: if topic.is_empty() {
                        "Discussion".to_string()
                    } else {
                        topic
                    },
                    bullets,
                })
            }
        })
        .collect();

    let Validated {
        mut items,
        left_out,
    } = validate_items(raw.items, default_due_time, open_tasks, attempt)?;
    for item in &mut items {
        if let Some(own) = without_self_prefix(&item.description) {
            item.description = own.to_string();
        }
    }

    Ok(MeetingAnalysis {
        title,
        summary,
        key_decisions: clean_list(raw.key_decisions),
        discussion_topics,
        open_questions: clean_list(raw.open_questions),
        items,
        left_out,
        decision_times: Vec::new(),
        speakers: raw.speakers,
    })
}

/// The kinds the prompts teach, for messages: `todo, finding, done, update, annotate, start,
/// or stop`.
fn expected_kinds() -> String {
    let [first @ .., last] = ItemKind::ALL;
    let first: Vec<_> = first.iter().map(|kind| kind.prompt_name()).collect();
    format!("{}, or {}", first.join(", "), last.prompt_name())
}

/// `[Self] Rerun the baseline` without its prefix: models mark the user's own tasks that way,
/// though a task without a name is already theirs.
fn without_self_prefix(description: &str) -> Option<&str> {
    let (owner, rest) = description
        .trim_start()
        .strip_prefix('[')?
        .split_once(']')?;
    ["self", "me", "myself"]
        .contains(&owner.trim().to_ascii_lowercase().as_str())
        .then(|| rest.trim_start())
        .filter(|rest| !rest.is_empty())
}

/// Check each item of a reply's `items` list. A request to delete is always left out; any other
/// item that cannot be used fails the first attempt and is left out of the last one.
fn validate_items(
    items: Option<Value>,
    default_due_time: &str,
    open_tasks: Option<&AllowedTargets<'_>>,
    attempt: Attempt,
) -> Result<Validated, LlmError> {
    let mut valid = Validated::default();
    for (idx, value) in list_values(items).into_iter().enumerate() {
        let text = |field: &str| {
            value
                .get(field)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        let words = text("description");
        let left_out = |reason| LeftOut {
            words: words.clone(),
            reason,
        };
        if text("kind").eq_ignore_ascii_case(DELETE_REQUEST) {
            valid
                .left_out
                .push(left_out(LeftOutReason::DeleteUnsupported));
            continue;
        }
        let checked = RawStructuredItem::from_json(idx, value.clone())
            .map_err(|error| (LeftOutReason::InvalidValue, error))
            .and_then(|raw| validate_item(idx, raw, default_due_time, open_tasks));
        match checked {
            Ok(item) => valid.items.push(item),
            Err((reason, _)) if attempt == Attempt::Last => valid.left_out.push(left_out(reason)),
            Err((_, error)) => return Err(error),
        }
    }
    Ok(valid)
}

/// Check the values of item `idx`: the item in canonical form, or why it cannot be used, for
/// people and for the model that repairs it.
fn validate_item(
    idx: usize,
    raw: RawStructuredItem,
    default_due_time: &str,
    open_tasks: Option<&AllowedTargets<'_>>,
) -> Result<StructuredItem, (LeftOutReason, LlmError)> {
    let invalid = |why: String| (LeftOutReason::InvalidValue, LlmError::InvalidSchema(why));
    let no_open_task = |why: String| (LeftOutReason::NoOpenTask, LlmError::InvalidSchema(why));
    let Some(kind) = ItemKind::parse_loose(&raw.kind) else {
        return Err(invalid(format!(
            "item[{idx}].kind is invalid (expected {})",
            expected_kinds()
        )));
    };

    let description = raw.description.trim().to_string();
    if kind.requires_description() && description.is_empty() {
        return Err(invalid(format!("item[{idx}].description cannot be empty")));
    }

    // With a snapshot, pin the target to the UUID of the snapshot task it names, so an id
    // from another project or one renumbered since the snapshot cannot hit the wrong task.
    // Only targeting kinds report invalid targets as `NoOpenTask`.
    let raw_target = raw
        .target
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("null"));
    let target = if kind.targets_existing() {
        let raw_t = raw_target.ok_or_else(|| {
            no_open_task(format!(
                "item[{idx}].target is required for `{}`",
                kind.prompt_name()
            ))
        })?;
        let validated = validate_task_identifier(&raw_t).map_err(|_| {
            no_open_task(format!(
                "item[{idx}].target must be a positive task ID or UUID"
            ))
        })?;
        if let Some(tasks) = open_tasks {
            let uuid = tasks.resolve(&validated).ok_or_else(|| {
                no_open_task(format!("item[{idx}].target is not in workspace.open_tasks"))
            })?;
            Some(uuid.to_owned())
        } else {
            Some(validated)
        }
    } else {
        if let Some(t) = raw_target {
            validate_task_identifier(&t).map_err(|_| {
                invalid(format!(
                    "item[{idx}].target must be a positive task ID or UUID"
                ))
            })?;
        }
        None
    };

    // Preserve explicit `""` as global/no-project override, while `"null"` means inherit.
    let project =
        match raw.project {
            Some(p) if p.trim().eq_ignore_ascii_case("null") => None,
            Some(p) if p.trim().is_empty() => Some(String::new()),
            Some(p) => Some(sanitize_project(&p).ok_or_else(|| {
                invalid(format!("item[{idx}].project is not a usable project name"))
            })?),
            None => None,
        };

    let due = match raw
        .due
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty() && !d.eq_ignore_ascii_case("null"))
    {
        Some(d) => {
            let normalized = normalize_due(&d, default_due_time)
                .map_err(|_| invalid(format!("item[{idx}].due must be an ISO date or datetime")))?;
            Some(normalized)
        }
        None => None,
    };

    let wait = match raw
        .wait
        .map(|w| w.trim().to_string())
        .filter(|w| !w.is_empty() && !w.eq_ignore_ascii_case("null"))
    {
        Some(w) => {
            let normalized = normalize_due(&w, DEFAULT_WAIT_TIME).map_err(|_| {
                invalid(format!("item[{idx}].wait must be an ISO date or datetime"))
            })?;
            Some(normalized)
        }
        None => None,
    };

    let priority = match raw
        .priority
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty() && !p.eq_ignore_ascii_case("null"))
    {
        Some(p) => Some(Priority::parse_loose(&p).ok_or_else(|| {
            invalid(format!(
                "item[{idx}].priority is invalid (expected H, M, L, or null)"
            ))
        })?),
        None => None,
    };

    let mut tags = Vec::new();
    for t in raw.tags {
        if let Some(clean) = sanitize_tag(&t)
            && !tags.contains(&clean)
        {
            tags.push(clean);
        }
    }

    if kind == ItemKind::Update
        && description.is_empty()
        && project.is_none()
        && due.is_none()
        && wait.is_none()
        && priority.is_none()
        && tags.is_empty()
    {
        return Err(invalid(format!(
            "item[{idx}] update has no modified fields (description, project, due, wait, priority, or tags)"
        )));
    }

    Ok(StructuredItem {
        kind,
        description,
        target,
        project,
        due,
        wait,
        priority,
        tags,
    })
}
