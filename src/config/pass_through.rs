//! Pass-through fields: `[asr.extra_fields]` and `[llm.extra_body]` carry server options taskvoice
//! has no setting for, sent as they are. They come only from the user's own config file (a
//! repository's `.taskvoice.toml` has no server tables and no environment variable sets them).
//! Their values may hold anything, including keys, so they are never shown: `config get` lists the
//! field names only, and warnings and errors name the field, never its value.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use super::Config;

/// One table of pass-through fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PassThrough {
    /// `asr.extra_fields`: form fields of every transcription request.
    AsrForm,
    /// `llm.extra_body`: top-level fields of every chat request.
    LlmBody,
}

impl PassThrough {
    const ALL: [Self; 2] = [Self::AsrForm, Self::LlmBody];

    /// The dotted setting holding the table.
    pub(crate) fn setting(self) -> &'static str {
        match self {
            Self::AsrForm => "asr.extra_fields",
            Self::LlmBody => "llm.extra_body",
        }
    }

    /// Fields taskvoice always sets itself, or whose change would break reading the reply.
    fn reserved(self) -> &'static [&'static str] {
        match self {
            Self::AsrForm => &["file", "model", "stream"],
            Self::LlmBody => &["model", "messages", "stream"],
        }
    }

    /// The table `setting` names, with the field when it names one (`asr.extra_fields.x`).
    pub(crate) fn parse(setting: &str) -> Option<(Self, Option<&str>)> {
        Self::ALL.into_iter().find_map(|table| {
            let rest = setting.strip_prefix(table.setting())?;
            if rest.is_empty() {
                return Some((table, None));
            }
            Some((table, Some(rest.strip_prefix('.')?)))
        })
    }

    pub(crate) fn fields(self, cfg: &Config) -> &BTreeMap<String, Value> {
        match self {
            Self::AsrForm => &cfg.asr.extra_fields,
            Self::LlmBody => &cfg.llm.extra_body,
        }
    }

    pub(crate) fn fields_mut(self, cfg: &mut Config) -> &mut BTreeMap<String, Value> {
        match self {
            Self::AsrForm => &mut cfg.asr.extra_fields,
            Self::LlmBody => &mut cfg.llm.extra_body,
        }
    }

    /// Why `field = value` is not sent, if it is not.
    pub(crate) fn problem(self, field: &str, value: &Value) -> Option<&'static str> {
        if !is_valid_field_name(field) {
            return Some("a field name must not be empty or hold quotes or control characters");
        }
        if self.reserved().contains(&field) {
            return Some("taskvoice sets this field itself");
        }
        let sendable = match (self, value) {
            (Self::LlmBody, _) => true,
            (Self::AsrForm, Value::Array(items)) => items.iter().all(is_form_scalar),
            (Self::AsrForm, other) => is_form_scalar(other),
        };
        (!sendable).then_some("a form field takes text, a number, true/false or a list of them")
    }

    /// The fields that are sent, in name order.
    fn sendable(self, fields: &BTreeMap<String, Value>) -> impl Iterator<Item = (&str, &Value)> {
        fields
            .iter()
            .filter(move |(field, value)| self.problem(field, value).is_none())
            .map(|(field, value)| (field.as_str(), value))
    }

    /// The field names for `config get`, never the values.
    pub(crate) fn describe(self, cfg: &Config) -> Option<String> {
        let fields = self.fields(cfg);
        (!fields.is_empty()).then(|| {
            let names: Vec<&str> = fields.keys().map(|field| shown_name(field)).collect();
            format!("{} (values hidden)", names.join(", "))
        })
    }
}

/// A warning for every pass-through field that is not sent, naming the field and the reason.
pub(crate) fn pass_through_warnings(cfg: &Config) -> Vec<String> {
    let mut warnings = Vec::new();
    for table in PassThrough::ALL {
        for (field, value) in table.fields(cfg) {
            if let Some(problem) = table.problem(field, value) {
                warnings.push(format!(
                    "`{}.{}` is not sent: {problem}",
                    table.setting(),
                    shown_name(field)
                ));
            }
        }
    }
    warnings
}

/// The form fields of `[asr.extra_fields]` to add to a transcription request that already holds
/// the fields named in `sent`: a list becomes one field per item, so `"languages[]" = ["en",
/// "de"]` sends `languages[]` twice.
pub(crate) fn extra_form_fields<'a>(
    fields: &'a BTreeMap<String, Value>,
    sent: &'a [&str],
) -> impl Iterator<Item = (&'a str, String)> {
    PassThrough::AsrForm
        .sendable(fields)
        .filter(|(field, _)| !sent.contains(field))
        .flat_map(|(field, value)| match value {
            Value::Array(items) => items.iter().map(|item| (field, form_text(item))).collect(),
            other => vec![(field, form_text(other))],
        })
}

/// Add the fields of `[llm.extra_body]` to a chat request `body`; a field taskvoice set wins.
pub(crate) fn merge_extra_body(
    body: &mut serde_json::Map<String, Value>,
    fields: &BTreeMap<String, Value>,
) {
    for (field, value) in PassThrough::LlmBody.sendable(fields) {
        body.entry(field).or_insert_with(|| value.clone());
    }
}

/// A value typed after `taskvoice config set asr.extra_fields.NAME`: TOML (`0.2`, `true`,
/// `["en", "de"]`, `"42"`, `{ a = 1 }`) when it reads as a single TOML value, otherwise the text
/// as typed, so `config set asr.extra_fields.timestamp_granularities[] word` stays simple.
pub(crate) fn parse_field_value(raw: &str) -> Value {
    #[derive(Deserialize)]
    struct Wrapper {
        v: Value,
    }
    let text = raw.trim();
    match text.parse::<toml_edit::Value>() {
        Ok(toml_edit::Value::Datetime(_)) | Err(_) => Value::String(text.to_string()),
        Ok(parsed) => toml::from_str::<Wrapper>(&format!("v = {parsed}"))
            .map(|wrapper| wrapper.v)
            .unwrap_or_else(|_| Value::String(text.to_string())),
    }
}

fn is_valid_field_name(field: &str) -> bool {
    !field.is_empty() && !field.chars().any(|c| c == '"' || c.is_control())
}

fn is_form_scalar(value: &Value) -> bool {
    matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_))
}

fn form_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// A field name as shown: a long, digit-heavy or key-like one may be a key pasted in the wrong
/// place.
pub(super) fn shown_name(field: &str) -> &str {
    let digits = field.chars().filter(char::is_ascii_digit).count();
    if field.chars().count() > 40
        || digits >= 6
        || !is_valid_field_name(field)
        || crate::text::secrets::holds_secret(field)
    {
        "(a name that looks like a key)"
    } else {
        field
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fields(pairs: Value) -> BTreeMap<String, Value> {
        serde_json::from_value(pairs).unwrap()
    }

    #[test]
    fn form_fields_repeat_lists_and_never_replace_what_taskvoice_sends() {
        let extra = fields(json!({
            "languages[]": ["en", "de"],
            "context_bias": ["Taskwarrior", "taskvoice"],
            "temperature": 0.2,
            "diarize": false,
            "prompt": "from the table",
            "model": "other",
            "nested": {"a": 1},
        }));
        let sent: Vec<(&str, String)> = extra_form_fields(&extra, &["prompt"]).collect();
        assert_eq!(
            sent,
            [
                ("context_bias", "Taskwarrior".to_string()),
                ("context_bias", "taskvoice".to_string()),
                ("diarize", "false".to_string()),
                ("languages[]", "en".to_string()),
                ("languages[]", "de".to_string()),
                ("temperature", "0.2".to_string()),
            ]
        );
    }

    #[test]
    fn body_fields_are_added_but_never_replace_what_taskvoice_sets() {
        let mut body = json!({"model": "m", "temperature": 0.1})
            .as_object()
            .cloned()
            .unwrap();
        let extra = fields(json!({
            "temperature": 0.9,
            "top_p": 0.5,
            "messages": [],
            "stream": true,
            "provider": {"order": ["a"]},
        }));
        merge_extra_body(&mut body, &extra);
        assert_eq!(
            Value::Object(body),
            json!({"model": "m", "temperature": 0.1, "top_p": 0.5, "provider": {"order": ["a"]}})
        );
    }

    #[test]
    fn typed_values_read_as_toml_and_fall_back_to_text() {
        assert_eq!(parse_field_value("0.2"), json!(0.2));
        assert_eq!(parse_field_value(" true "), json!(true));
        assert_eq!(parse_field_value(r#"["en", "de"]"#), json!(["en", "de"]));
        assert_eq!(parse_field_value(r#""42""#), json!("42"));
        assert_eq!(parse_field_value("{ a = 1 }"), json!({"a": 1}));
        assert_eq!(parse_field_value("word"), json!("word"));
        assert_eq!(parse_field_value("1979-05-27"), json!("1979-05-27"));
        assert_eq!(parse_field_value("1\nx = 2"), json!("1\nx = 2"));
    }

    #[test]
    fn warnings_and_listings_name_fields_but_never_values() {
        let mut cfg = Config::default();
        cfg.asr.extra_fields = fields(json!({
            "model": "secret-model-value",
            "nested": {"k": "secret-nested-value"},
            "sk0123456789abcdef": "x",
        }));
        cfg.llm.extra_body = fields(json!({"stream": "secret-stream-value", "top_p": 0.5}));
        let warnings = pass_through_warnings(&cfg).join("\n");
        assert!(warnings.contains("`asr.extra_fields.model` is not sent"));
        assert!(warnings.contains("`asr.extra_fields.nested` is not sent"));
        assert!(warnings.contains("`llm.extra_body.stream` is not sent"));
        let listed = format!(
            "{:?} {:?}",
            PassThrough::AsrForm.describe(&cfg),
            PassThrough::LlmBody.describe(&cfg)
        );
        for shown in [&warnings, &listed] {
            assert!(!shown.contains("secret"), "{shown}");
            assert!(!shown.contains("sk0123456789abcdef"), "{shown}");
        }
        assert!(listed.contains("stream, top_p (values hidden)"), "{listed}");
    }

    #[test]
    fn settings_name_a_table_or_one_of_its_fields() {
        assert_eq!(
            PassThrough::parse("asr.extra_fields"),
            Some((PassThrough::AsrForm, None))
        );
        assert_eq!(
            PassThrough::parse("llm.extra_body.top_p"),
            Some((PassThrough::LlmBody, Some("top_p")))
        );
        assert_eq!(PassThrough::parse("llm.extra_bodyx"), None);
        assert_eq!(PassThrough::parse("llm.model"), None);
    }
}
