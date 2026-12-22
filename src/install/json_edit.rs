//! Add one server entry to a coding agent's JSON settings file, editing it as text so that its
//! comments, key order and formatting stay as they are. The files may be JSONC (JSON with
//! `//` and `/* */` comments and trailing commas), as VS Code's and Zed's settings are.

use serde_json::Value;

/// What adding an entry found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum JsonInsert {
    /// The file's new text, with the entry added.
    Inserted(String),
    /// An entry that runs taskvoice is there already, under this name. Nothing to change.
    AlreadyPresent(String),
    /// A different server already uses the name. Nothing is changed.
    NameTaken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Open,
    Close,
    OpenArray,
    CloseArray,
    Colon,
    Comma,
    Str,
    Scalar,
}

#[derive(Debug, Clone, Copy)]
struct Token {
    kind: Kind,
    start: usize,
    end: usize,
}

/// Split `text` into JSON tokens with their byte ranges, skipping whitespace and comments.
fn tokenize(text: &str) -> Result<Vec<Token>, String> {
    let bytes = text.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        let kind = match bytes[i] {
            b' ' | b'\t' | b'\n' | b'\r' => {
                i += 1;
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let close = text[i + 2..]
                    .find("*/")
                    .ok_or("a `/*` comment is not closed")?;
                i += 2 + close + 2;
                continue;
            }
            b'/' => return Err("unexpected `/`".into()),
            b'{' => Kind::Open,
            b'}' => Kind::Close,
            b'[' => Kind::OpenArray,
            b']' => Kind::CloseArray,
            b':' => Kind::Colon,
            b',' => Kind::Comma,
            b'"' => {
                i += 1;
                loop {
                    match bytes.get(i) {
                        None => return Err("a string is not closed".into()),
                        Some(b'\\') => i += 2,
                        Some(b'"') => break,
                        Some(_) => i += 1,
                    }
                }
                Kind::Str
            }
            _ => {
                while i < bytes.len() && !b" \t\r\n,:{}[]/\"".contains(&bytes[i]) {
                    i += 1;
                }
                if i == start {
                    return Err("unexpected character".into());
                }
                tokens.push(Token {
                    kind: Kind::Scalar,
                    start,
                    end: i,
                });
                continue;
            }
        };
        i += 1;
        tokens.push(Token {
            kind,
            start,
            end: i,
        });
    }
    Ok(tokens)
}

/// One `"key": value` member of an object, by token index.
struct Member {
    key: String,
    key_token: usize,
    /// First and last token of the value.
    value: (usize, usize),
}

/// The index of the last token of the value starting at `pos`.
fn value_end(tokens: &[Token], pos: usize) -> Result<usize, String> {
    let token = tokens.get(pos).ok_or("the file ends too early")?;
    match token.kind {
        Kind::Str | Kind::Scalar => Ok(pos),
        Kind::Open | Kind::OpenArray => {
            let mut depth = 0usize;
            for (i, t) in tokens.iter().enumerate().skip(pos) {
                match t.kind {
                    Kind::Open | Kind::OpenArray => depth += 1,
                    Kind::Close | Kind::CloseArray => {
                        depth -= 1;
                        if depth == 0 {
                            return Ok(i);
                        }
                    }
                    _ => {}
                }
            }
            Err("a bracket is not closed".into())
        }
        _ => Err("expected a value".into()),
    }
}

/// The members of the object opened at token `open`, and the index of its closing brace.
fn members(text: &str, tokens: &[Token], open: usize) -> Result<(Vec<Member>, usize), String> {
    let mut found = Vec::new();
    let mut i = open + 1;
    loop {
        let token = tokens.get(i).ok_or("an object is not closed")?;
        match token.kind {
            Kind::Close => return Ok((found, i)),
            Kind::Comma => i += 1,
            Kind::Str => {
                let key: String = serde_json::from_str(&text[token.start..token.end])
                    .map_err(|_| "a key is not a valid string")?;
                if tokens.get(i + 1).map(|t| t.kind) != Some(Kind::Colon) {
                    return Err("expected `:` after a key".into());
                }
                let end = value_end(tokens, i + 2)?;
                found.push(Member {
                    key,
                    key_token: i,
                    value: (i + 2, end),
                });
                i = end + 1;
            }
            _ => return Err("expected a key".into()),
        }
    }
}

/// `text` as strict JSON: comments dropped and trailing commas removed.
fn strict(text: &str, tokens: &[Token]) -> String {
    let mut out = String::with_capacity(text.len());
    for (i, token) in tokens.iter().enumerate() {
        let next = tokens.get(i + 1).map(|t| t.kind);
        if token.kind == Kind::Comma && matches!(next, Some(Kind::Close | Kind::CloseArray)) {
            continue;
        }
        out.push_str(&text[token.start..token.end]);
        out.push(' ');
    }
    out
}

/// Parse JSON that may carry comments and trailing commas.
pub(crate) fn parse_jsonc(text: &str) -> Result<Value, String> {
    let tokens = tokenize(text)?;
    serde_json::from_str(&strict(text, &tokens)).map_err(|err| err.to_string())
}

/// The whitespace at the start of the line that holds byte `at`.
fn line_indent(text: &str, at: usize) -> &str {
    let line_start = text[..at].rfind('\n').map_or(0, |n| n + 1);
    let line = &text[line_start..];
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

/// `"name": value`, pretty-printed, every line after the first indented by `indent`.
fn render_member(name: &str, value: &Value, indent: &str) -> String {
    let pretty = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    let body = pretty.replace('\n', &format!("\n{indent}"));
    format!("{}: {body}", Value::String(name.to_string()))
}

/// Insert `member` (already rendered, without indentation) as the last member of the object
/// whose braces are tokens `open` and `close`, with `unit` as one level of indentation.
fn insert_member(
    text: &str,
    tokens: &[Token],
    (open, close): (usize, usize),
    has_members: bool,
    render: impl Fn(&str) -> String,
    unit: &str,
) -> String {
    let close_at = tokens[close].start;
    if has_members {
        let last = &tokens[close - 1];
        let indent = line_indent(text, tokens[open + 1].start).to_string();
        let indent = if indent.is_empty() {
            format!("{}{unit}", line_indent(text, close_at))
        } else {
            indent
        };
        let (comma_at, prefix) = if last.kind == Kind::Comma {
            (last.end, "")
        } else {
            (last.end, ",")
        };
        // Keep any trailing `//` comment on the last member's line attached to that member.
        let after = &text[comma_at..];
        let trimmed = after.trim_start_matches([' ', '\t']);
        let insert_at = if trimmed.starts_with("//") {
            comma_at + after.find(['\n', '\r']).unwrap_or(after.len())
        } else {
            comma_at
        };
        format!(
            "{}{prefix}{}\n{indent}{}{}",
            &text[..comma_at],
            &text[comma_at..insert_at],
            render(&indent),
            &text[insert_at..]
        )
    } else {
        let open_end = tokens[open].end;
        let close_indent = line_indent(text, close_at).to_string();
        let indent = format!("{close_indent}{unit}");
        let between = &text[open_end..close_at];
        if between.trim().is_empty() {
            format!(
                "{}\n{indent}{}\n{close_indent}{}",
                &text[..open_end],
                render(&indent),
                &text[close_at..]
            )
        } else {
            // Only comments: they stay behind the entry, which needs no comma as the only member.
            format!(
                "{}\n{indent}{}{}",
                &text[..open_end],
                render(&indent),
                &text[open_end..]
            )
        }
    }
}

/// Add `name: entry` to the object under the top-level key `container` of `text` (creating the
/// key when it is missing, and the whole file when `text` is blank). `is_taskvoice` tells
/// whether an existing entry already runs taskvoice. The result is checked to parse and to hold
/// the entry before it is returned.
pub(crate) fn insert_server(
    text: &str,
    container: &str,
    name: &str,
    entry: &Value,
    is_taskvoice: impl Fn(&str, &Value) -> bool,
) -> Result<JsonInsert, String> {
    if text.trim().is_empty() {
        let file = serde_json::json!({ container: { name: entry } });
        let mut out = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
        out.push('\n');
        return Ok(JsonInsert::Inserted(out));
    }
    let tokens = tokenize(text)?;
    if tokens.first().map(|t| t.kind) != Some(Kind::Open) {
        return Err("the file does not hold a JSON object".into());
    }
    let parsed: Value =
        serde_json::from_str(&strict(text, &tokens)).map_err(|err| err.to_string())?;
    let (top, top_close) = members(text, &tokens, 0)?;
    if top_close + 1 != tokens.len() {
        return Err("unexpected text after the JSON object".into());
    }
    let unit = top
        .first()
        .map(|m| line_indent(text, tokens[m.key_token].start).to_string())
        .filter(|indent| !indent.is_empty())
        .unwrap_or_else(|| "  ".to_string());

    let updated = match top.iter().find(|m| m.key == container) {
        Some(existing) => {
            let open = existing.value.0;
            if tokens[open].kind != Kind::Open {
                return Err(format!("`{container}` is not an object"));
            }
            if let Some(servers) = parsed.get(container).and_then(Value::as_object) {
                if let Some(current) = servers.get(name) {
                    return Ok(if is_taskvoice(name, current) {
                        JsonInsert::AlreadyPresent(name.to_string())
                    } else {
                        JsonInsert::NameTaken
                    });
                }
                if let Some((other, _)) = servers.iter().find(|(n, v)| is_taskvoice(n, v)) {
                    return Ok(JsonInsert::AlreadyPresent(other.clone()));
                }
            }
            let (inner, close) = members(text, &tokens, open)?;
            insert_member(
                text,
                &tokens,
                (open, close),
                !inner.is_empty(),
                |indent| render_member(name, entry, indent),
                &unit,
            )
        }
        None => {
            let servers = serde_json::json!({ name: entry });
            insert_member(
                text,
                &tokens,
                (0, top_close),
                !top.is_empty(),
                |indent| render_member(container, &servers, indent),
                &unit,
            )
        }
    };
    let check = parse_jsonc(&updated)?;
    if check.get(container).and_then(|s| s.get(name)) != Some(entry) {
        return Err("the edited file did not hold the new entry".into());
    }
    Ok(JsonInsert::Inserted(updated))
}

/// `value`, pretty-printed, every line after the first indented by `indent`.
fn render_value(value: &Value, indent: &str) -> String {
    let pretty = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    pretty.replace('\n', &format!("\n{indent}"))
}

/// Add the matcher group `group` to the hooks of `event` in `text` (`{"hooks": {event: [...]}}`,
/// Claude Code's settings and Codex's `hooks.json`), creating the keys that are missing and the
/// whole file when `text` is blank. `is_ours` tells whether an existing hook handler already does
/// what `group` does; then nothing changes. Edited as text, like [`insert_server`].
pub(crate) fn insert_hook(
    text: &str,
    event: &str,
    group: &Value,
    is_ours: impl Fn(&Value) -> bool,
) -> Result<JsonInsert, String> {
    if text.trim().is_empty() {
        let file = serde_json::json!({ "hooks": { event: [group] } });
        let mut out = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
        out.push('\n');
        return Ok(JsonInsert::Inserted(out));
    }
    let tokens = tokenize(text)?;
    if tokens.first().map(|t| t.kind) != Some(Kind::Open) {
        return Err("the file does not hold a JSON object".into());
    }
    let parsed: Value =
        serde_json::from_str(&strict(text, &tokens)).map_err(|err| err.to_string())?;
    let present = parsed
        .get("hooks")
        .and_then(|hooks| hooks.get(event))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|group| group.get("hooks").and_then(Value::as_array))
        .flatten()
        .any(&is_ours);
    if present {
        return Ok(JsonInsert::AlreadyPresent(event.to_string()));
    }
    let (top, top_close) = members(text, &tokens, 0)?;
    if top_close + 1 != tokens.len() {
        return Err("unexpected text after the JSON object".into());
    }
    let unit = top
        .first()
        .map(|m| line_indent(text, tokens[m.key_token].start).to_string())
        .filter(|indent| !indent.is_empty())
        .unwrap_or_else(|| "  ".to_string());
    let updated = match top.iter().find(|m| m.key == "hooks") {
        None => insert_member(
            text,
            &tokens,
            (0, top_close),
            !top.is_empty(),
            |indent| render_member("hooks", &serde_json::json!({ event: [group] }), indent),
            &unit,
        ),
        Some(hooks) => {
            let open = hooks.value.0;
            if tokens[open].kind != Kind::Open {
                return Err("`hooks` is not an object".into());
            }
            let (events, close) = members(text, &tokens, open)?;
            match events.iter().find(|m| m.key == event) {
                None => insert_member(
                    text,
                    &tokens,
                    (open, close),
                    !events.is_empty(),
                    |indent| render_member(event, &serde_json::json!([group]), indent),
                    &unit,
                ),
                Some(groups) => {
                    let (open, close) = groups.value;
                    if tokens[open].kind != Kind::OpenArray {
                        return Err(format!("`hooks.{event}` is not a list"));
                    }
                    insert_member(
                        text,
                        &tokens,
                        (open, close),
                        close > open + 1,
                        |indent| render_value(group, indent),
                        &unit,
                    )
                }
            }
        }
    };
    let check = parse_jsonc(&updated)?;
    let holds = check
        .get("hooks")
        .and_then(|hooks| hooks.get(event))
        .and_then(Value::as_array)
        .is_some_and(|groups| groups.last() == Some(group));
    if !holds {
        return Err("the edited file did not hold the new hook".into());
    }
    Ok(JsonInsert::Inserted(updated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry() -> Value {
        json!({"command": "/bin/taskvoice", "args": ["mcp"]})
    }

    fn ours(_: &str, v: &Value) -> bool {
        v.get("command").and_then(Value::as_str) == Some("/bin/taskvoice")
    }

    fn inserted(text: &str) -> String {
        match insert_server(text, "mcpServers", "taskvoice", &entry(), ours).unwrap() {
            JsonInsert::Inserted(out) => out,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_missing_file_gets_just_the_entry() {
        assert_eq!(
            inserted(""),
            "{\n  \"mcpServers\": {\n    \"taskvoice\": {\n      \"args\": [\n        \"mcp\"\n      ],\n      \"command\": \"/bin/taskvoice\"\n    }\n  }\n}\n"
        );
    }

    #[test]
    fn other_settings_comments_and_order_stay_as_they_are() {
        let text = "{\n    // my servers\n    \"zeta\": 1,\n    \"mcpServers\": {\n        \"other\": {\"command\": \"x\"} /* keep */\n    },\n    \"alpha\": [1, 2,],\n}\n";
        let out = inserted(text);
        assert!(out.starts_with("{\n    // my servers\n    \"zeta\": 1,\n    \"mcpServers\": {\n        \"other\": {\"command\": \"x\"},\n        \"taskvoice\": {\n"), "{out}");
        assert!(
            out.contains("/* keep */\n    },\n    \"alpha\": [1, 2,],\n}\n"),
            "{out}"
        );
        let parsed = parse_jsonc(&out).unwrap();
        assert_eq!(parsed["mcpServers"]["taskvoice"], entry());
        assert_eq!(parsed["mcpServers"]["other"]["command"], "x");
    }

    #[test]
    fn a_missing_container_is_added_last_and_an_empty_one_is_filled() {
        let out = inserted("{\"theme\": \"dark\"}");
        assert_eq!(
            parse_jsonc(&out).unwrap(),
            json!({"theme": "dark", "mcpServers": {"taskvoice": entry()}})
        );
        assert!(
            out.starts_with("{\"theme\": \"dark\",\n  \"mcpServers\": {"),
            "{out}"
        );

        let out = inserted("{\n  \"mcpServers\": {}\n}\n");
        assert!(
            out.starts_with("{\n  \"mcpServers\": {\n    \"taskvoice\": {"),
            "{out}"
        );
        assert!(out.ends_with("    }\n  }\n}\n"), "{out}");
        assert_eq!(
            inserted("{}"),
            "{\n  \"mcpServers\": {\n    \"taskvoice\": {\n      \"args\": [\n        \"mcp\"\n      ],\n      \"command\": \"/bin/taskvoice\"\n    }\n  }\n}"
        );
    }

    /// Some agents read strict JSON after dropping comments, so no trailing comma is added.
    #[test]
    fn an_object_holding_only_comments_gets_no_trailing_comma() {
        for text in [
            "{\n  // nothing yet\n}\n",
            "{ /* nothing yet */ }",
            "{\n  \"mcpServers\": {\n    // nothing yet\n  }\n}\n",
        ] {
            let out = inserted(text);
            assert!(out.contains("nothing yet"), "{out}");
            let tokens = tokenize(&out).unwrap();
            assert!(
                !tokens
                    .windows(2)
                    .any(|t| t[0].kind == Kind::Comma && t[1].kind == Kind::Close),
                "{out}"
            );
            assert_eq!(
                parse_jsonc(&out).unwrap()["mcpServers"]["taskvoice"],
                entry()
            );
        }
    }

    #[test]
    fn an_existing_entry_is_never_replaced() {
        let same =
            r#"{"mcpServers": {"taskvoice": {"command": "/bin/taskvoice", "args": ["mcp"]}}}"#;
        assert_eq!(
            insert_server(same, "mcpServers", "taskvoice", &entry(), ours).unwrap(),
            JsonInsert::AlreadyPresent("taskvoice".into())
        );
        let renamed = r#"{"mcpServers": {"tasks": {"command": "/bin/taskvoice"}}}"#;
        assert_eq!(
            insert_server(renamed, "mcpServers", "taskvoice", &entry(), ours).unwrap(),
            JsonInsert::AlreadyPresent("tasks".into())
        );
        let other = r#"{"mcpServers": {"taskvoice": {"command": "/bin/other"}}}"#;
        assert_eq!(
            insert_server(other, "mcpServers", "taskvoice", &entry(), ours).unwrap(),
            JsonInsert::NameTaken
        );
    }

    #[test]
    fn broken_files_are_refused() {
        for text in [
            "{ \"mcpServers\": ",
            "[1, 2]",
            "{\"mcpServers\": []}",
            "{} {}",
            "/* open",
        ] {
            assert!(
                insert_server(text, "mcpServers", "taskvoice", &entry(), ours).is_err(),
                "{text}"
            );
        }
    }

    #[test]
    fn strings_with_braces_slashes_and_escapes_are_left_alone() {
        let text =
            "{\"url\": \"http://x/{y}//z\\\"\", \"mcpServers\": {\"a\": {\"command\": \"//\"}}}";
        let out = inserted(text);
        let parsed = parse_jsonc(&out).unwrap();
        assert_eq!(parsed["url"], "http://x/{y}//z\"");
        assert_eq!(parsed["mcpServers"]["a"]["command"], "//");
    }

    fn hook_group() -> Value {
        json!({"hooks": [{"type": "command", "command": "/bin/taskvoice harvest --agent claude", "timeout": 3}]})
    }

    fn harvest_hook(handler: &Value) -> bool {
        handler
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(|command| command.contains("taskvoice harvest"))
    }

    fn with_hook(text: &str) -> String {
        match insert_hook(text, "SessionEnd", &hook_group(), harvest_hook).unwrap() {
            JsonInsert::Inserted(out) => out,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_hook_joins_settings_and_hooks_already_there_without_disturbing_them() {
        let created = parse_jsonc(&with_hook("")).unwrap();
        assert_eq!(created, json!({"hooks": {"SessionEnd": [hook_group()]}}));

        // No `hooks` yet: the rest of the file, comments included, stays.
        let text = "{\n  // mine\n  \"model\": \"opus\",\n  \"permissions\": {\"allow\": []}\n}\n";
        let out = with_hook(text);
        assert!(
            out.starts_with("{\n  // mine\n  \"model\": \"opus\",\n"),
            "{out}"
        );
        let parsed = parse_jsonc(&out).unwrap();
        assert_eq!(parsed["model"], "opus");
        assert_eq!(parsed["hooks"]["SessionEnd"], json!([hook_group()]));

        // Another event's hooks stay, and the event is added beside them.
        let text = "{\n  \"hooks\": {\n    \"SessionStart\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"x\"}]}]\n  }\n}\n";
        let parsed = parse_jsonc(&with_hook(text)).unwrap();
        assert_eq!(
            parsed["hooks"]["SessionStart"][0]["hooks"][0]["command"],
            "x"
        );
        assert_eq!(parsed["hooks"]["SessionEnd"], json!([hook_group()]));

        // Another session-end hook stays first; ours is added after it.
        let text = "{\"hooks\": {\"SessionEnd\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"cleanup.sh\"}]},]}}";
        let parsed = parse_jsonc(&with_hook(text)).unwrap();
        let groups = parsed["hooks"]["SessionEnd"].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0]["hooks"][0]["command"], "cleanup.sh");
        assert_eq!(groups[1], hook_group());
    }

    #[test]
    fn a_hook_already_there_or_a_file_of_another_shape_changes_nothing() {
        let once = with_hook("{}");
        assert_eq!(
            insert_hook(&once, "SessionEnd", &hook_group(), harvest_hook).unwrap(),
            JsonInsert::AlreadyPresent("SessionEnd".into())
        );
        for text in [
            "{\"hooks\": []}",
            "{\"hooks\": {\"SessionEnd\": {}}}",
            "[]",
            "{ not json",
            "/",
            "{ / bad }",
            "{\"a\": 1 / 2}",
        ] {
            assert!(
                insert_hook(text, "SessionEnd", &hook_group(), harvest_hook).is_err(),
                "{text}"
            );
        }
    }

    #[test]
    fn lone_slash_returns_error_instead_of_looping_and_inline_comment_stays_on_last_member() {
        for bad in ["/", "{ / }", "{\"a\": 1 / 2}"] {
            assert!(parse_jsonc(bad).is_err(), "{bad}");
            assert!(
                insert_server(
                    bad,
                    "mcpServers",
                    "taskvoice",
                    &json!({"command": "x"}),
                    |_, _| false
                )
                .is_err(),
                "{bad}"
            );
        }
        let text = "{\n  \"mcpServers\": {\n    \"other\": {\"command\": \"x\"} // mine\n  }\n}\n";
        let JsonInsert::Inserted(out) = insert_server(
            text,
            "mcpServers",
            "taskvoice",
            &json!({"command": "taskvoice"}),
            |_, _| false,
        )
        .unwrap() else {
            panic!("expected insert");
        };
        assert!(
            out.contains("\"other\": {\"command\": \"x\"}, // mine\n    \"taskvoice\":"),
            "{out}"
        );
        let parsed = parse_jsonc(&out).unwrap();
        assert_eq!(parsed["mcpServers"]["other"]["command"], "x");
        assert_eq!(parsed["mcpServers"]["taskvoice"]["command"], "taskvoice");
    }
}
