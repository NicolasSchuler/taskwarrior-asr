//! The JSON shapes of the replies taskvoice asks for, sent as `response_format` when
//! `llm.response_format` is on. Each schema describes what its prompt asks for, without the
//! validator's finer rules (dates, allowed targets), which still check every reply; it must
//! admit every reply the prompt asks for, or it would force the model away from a valid one.

use serde_json::{Value, json};

use super::prompt::DELETE_REQUEST;
use crate::config::ResponseFormat;
use crate::domain::ItemKind;

/// Which reply a chat request expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReplyShape {
    /// `{"items": [...]}` from structuring a capture.
    Capture,
    /// The meeting analysis: title, summary, decisions, topics, questions and items.
    Meeting,
    /// One segment's summary in the map pass of a long meeting.
    MeetingSegment,
    /// `{"ok": true}` from `taskvoice doctor`'s probe.
    DoctorProbe,
}

impl ReplyShape {
    fn name(self) -> &'static str {
        match self {
            Self::Capture => "taskvoice_capture",
            Self::Meeting => "taskvoice_meeting",
            Self::MeetingSegment => "taskvoice_meeting_segment",
            Self::DoctorProbe => "taskvoice_probe",
        }
    }

    fn schema(self) -> Value {
        let strings = json!({ "type": "array", "items": { "type": "string" } });
        let topics = json!({
            "type": "array",
            "items": {
                "type": "object",
                "properties": { "topic": { "type": "string" }, "bullets": strings },
                "required": ["topic", "bullets"],
            },
        });
        let items = json!({ "type": "array", "items": item_schema() });
        match self {
            Self::Capture => json!({
                "type": "object",
                "properties": { "items": items },
                "required": ["items"],
            }),
            Self::Meeting => json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "summary": { "type": "string" },
                    "key_decisions": strings,
                    "discussion_topics": topics,
                    "open_questions": strings,
                    "items": items,
                    "speakers": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "at": { "type": "string" },
                                "label": { "type": "string" },
                                "name": { "type": "string" },
                            },
                            "required": ["at", "label", "name"],
                        },
                    },
                },
                "required": ["title", "summary", "items"],
            }),
            Self::MeetingSegment => json!({
                "type": "object",
                "properties": {
                    "segment_summary": { "type": "string" },
                    "key_decisions": strings,
                    "discussion_topics": topics,
                    "open_questions": strings,
                    "candidate_actions": strings,
                },
                "required": ["segment_summary"],
            }),
            Self::DoctorProbe => json!({
                "type": "object",
                "properties": { "ok": { "type": "boolean" } },
                "required": ["ok"],
            }),
        }
    }

    /// The `response_format` field for `format`, or `None` when it is off.
    pub(super) fn response_format(self, format: ResponseFormat) -> Option<Value> {
        match format {
            ResponseFormat::Off => None,
            ResponseFormat::JsonObject => Some(json!({ "type": "json_object" })),
            ResponseFormat::JsonSchema => Some(json!({
                "type": "json_schema",
                "json_schema": { "name": self.name(), "schema": self.schema() },
            })),
        }
    }
}

/// Each kind's prompt name, followed by its serialized name where that differs (`done`,
/// `complete`): the names a reply may use without relying on the validator's looser aliases. Last
/// the request to delete, which the validator leaves out.
fn kind_names() -> Vec<&'static str> {
    ItemKind::ALL
        .into_iter()
        .flat_map(|kind| {
            let prompt = kind.prompt_name();
            std::iter::once(prompt).chain((kind.as_str() != prompt).then_some(kind.as_str()))
        })
        .chain([DELETE_REQUEST])
        .collect()
}

/// One proposed item, as the structuring and meeting prompts describe it.
fn item_schema() -> Value {
    let text_or_null = json!({ "type": ["string", "null"] });
    json!({
        "type": "object",
        "properties": {
            "kind": {
                "type": "string",
                "enum": kind_names(),
            },
            "description": { "type": "string" },
            "target": text_or_null,
            "project": text_or_null,
            "due": text_or_null,
            "wait": text_or_null,
            "priority": { "enum": ["H", "M", "L", null] },
            "tags": { "type": "array", "items": { "type": "string" } },
        },
        "required": ["kind", "description"],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::StructuredItem;

    /// Every item kind the prompts name, and every field, is allowed by the schema: a reply the
    /// validator accepts must never be outside it.
    #[test]
    fn the_item_schema_admits_every_kind_and_field_a_valid_reply_uses() {
        let schema = item_schema();
        let kinds: Vec<&str> = schema["properties"]["kind"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|kind| kind.as_str().unwrap())
            .collect();
        for kind in [
            "todo", "finding", "done", "update", "annotate", "start", "stop",
        ] {
            assert!(kinds.contains(&kind), "{kind}");
            let item: StructuredItem =
                serde_json::from_value(json!({ "kind": kind, "description": "x" })).unwrap();
            let back = serde_json::to_value(&item).unwrap();
            let named = back["kind"].as_str().unwrap();
            assert!(kinds.contains(&named), "{named}");
            for field in back.as_object().unwrap().keys() {
                assert!(
                    schema["properties"].get(field).is_some(),
                    "`{field}` is missing from the item schema"
                );
            }
        }
        let every_field: StructuredItem = serde_json::from_value(json!({
            "kind": "update", "description": "d", "target": "1", "project": "p",
            "due": "2026-01-01", "wait": "2026-01-01", "priority": "H", "tags": ["t"],
        }))
        .unwrap();
        for field in serde_json::to_value(&every_field)
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
        {
            assert!(schema["properties"].get(field).is_some(), "{field}");
        }
    }

    /// The kind names sent to the model are built from `ItemKind`; for today's kinds they are
    /// exactly the list the schema spelled out by hand before.
    #[test]
    fn the_kind_enum_lists_every_kind_and_the_delete_request() {
        assert_eq!(
            item_schema()["properties"]["kind"]["enum"],
            json!([
                "todo", "finding", "done", "complete", "update", "annotate", "start", "stop",
                "delete"
            ])
        );
    }

    #[test]
    fn off_sends_nothing_and_each_format_has_its_wire_form() {
        assert_eq!(
            ReplyShape::Capture.response_format(ResponseFormat::Off),
            None
        );
        assert_eq!(
            ReplyShape::Capture.response_format(ResponseFormat::JsonObject),
            Some(json!({ "type": "json_object" }))
        );
        let schema = ReplyShape::Meeting
            .response_format(ResponseFormat::JsonSchema)
            .unwrap();
        assert_eq!(schema["type"], "json_schema");
        assert_eq!(schema["json_schema"]["name"], "taskvoice_meeting");
        assert_eq!(
            schema["json_schema"]["schema"]["required"],
            json!(["title", "summary", "items"])
        );
    }
}
