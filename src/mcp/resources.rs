//! MCP resources: the current project's brief (`taskvoice://context/current`) and three
//! templates for one task, the findings (optionally searched) and one meeting. Every
//! read resolves its project like a tool call without `cwd`, so `--lock-project` confines it,
//! and anything outside the lock reads exactly like a missing resource. Add a template by adding
//! a row.

use serde_json::{Value, json};
use uuid::Uuid;

use super::McpServer;
use super::arguments::{GetMeeting, SearchFindings};
use super::completion::Completer;
use super::protocol::{INTERNAL_ERROR, INVALID_PARAMS, ProtocolVersion, RpcError};
use crate::context::{BriefFinding, link_markdown, sanitize_plain_text};
use crate::domain::{TwTask, tw_timestamp_to_local_iso};
use crate::taskwarrior::{project_matches_scope, short_id};

pub(super) const CONTEXT_URI: &str = "taskvoice://context/current";
/// Legacy MCP code for an unknown resource (2026-07-28 uses `INVALID_PARAMS` instead).
const RESOURCE_NOT_FOUND: i64 = -32002;
/// Findings in one read of `taskvoice://findings`.
const FINDINGS_LIMIT: usize = 50;

/// One resource template.
pub(super) struct TemplateSpec {
    /// RFC 6570 template, also the `uri` of a `ref/resource` completion.
    pub uri_template: &'static str,
    name: &'static str,
    title: &'static str,
    description: &'static str,
    /// The template's variable and what `completion/complete` offers for it.
    pub variable: (&'static str, Option<Completer>),
    /// The variable's value in a URI made from this template, or `None` for another URI.
    /// `Some(None)` is an omitted optional variable.
    parse: fn(&str) -> Option<Option<String>>,
    /// The Markdown text, or `None` when there is no such resource (or it is outside the lock).
    read: fn(&McpServer, Option<String>) -> Result<Option<String>, RpcError>,
}

pub(super) const TEMPLATES: &[TemplateSpec] = &[
    TemplateSpec {
        uri_template: "taskvoice://task/{uuid}",
        name: "task",
        title: "Task",
        description: "One task by its full UUID: status, project, dates, priority, tags and notes, as Markdown.",
        variable: ("uuid", Some(Completer::OpenTask)),
        parse: |uri| path_variable(uri, "taskvoice://task/").map(Some),
        read: |server, uuid| server.task_markdown(uuid.as_deref().unwrap_or_default()),
    },
    TemplateSpec {
        uri_template: "taskvoice://findings{?q}",
        name: "findings",
        title: "Findings",
        description: "The current project's findings, newest first; `q` searches them with the syntax of search_findings.",
        variable: ("q", None),
        parse: parse_findings_uri,
        read: |server, query| server.findings_markdown(query).map(Some),
    },
    TemplateSpec {
        uri_template: "taskvoice://meeting/{id}",
        name: "meeting",
        title: "Meeting",
        description: "A meeting of the current project: summary, decisions, open questions and tasks, as Markdown without the transcript. `latest` names the newest.",
        variable: ("id", Some(Completer::Meeting)),
        parse: |uri| path_variable(uri, "taskvoice://meeting/").map(Some),
        read: |server, id| Ok(server.meeting_markdown(id.as_deref().unwrap_or_default())),
    },
];

impl TemplateSpec {
    /// The `resources/templates/list` entry, with the fields `version` defines.
    fn definition(&self, version: ProtocolVersion) -> Value {
        let mut template = json!({
            "uriTemplate": self.uri_template,
            "name": self.name,
            "description": self.description,
            "mimeType": "text/markdown",
        });
        if version.has_titles() {
            template["title"] = json!(self.title);
        }
        template
    }
}

pub(super) fn resource_definitions(version: ProtocolVersion) -> Value {
    let mut resource = json!({
        "uri": CONTEXT_URI,
        "name": "Current project context",
        "description": "Markdown brief of the most urgent open tasks and recent findings of the current project.",
        "mimeType": "text/markdown"
    });
    if version.has_titles() {
        resource["title"] = json!("Current project context");
    }
    json!([resource])
}

pub(super) fn template_definitions(version: ProtocolVersion) -> Vec<Value> {
    TEMPLATES.iter().map(|t| t.definition(version)).collect()
}

/// An unknown resource: `-32002` before 2026-07-28, `-32602` (with the URI) from it.
pub(super) fn resource_not_found(uri: &str, version: ProtocolVersion) -> RpcError {
    let message = format!("Resource not found: {uri}");
    if version.is_modern() {
        RpcError {
            code: INVALID_PARAMS,
            message,
            data: Some(json!({ "uri": uri })),
        }
    } else {
        RpcError::new(RESOURCE_NOT_FOUND, message)
    }
}

impl McpServer {
    pub(super) fn resource_read(
        &self,
        params: &Value,
        version: ProtocolVersion,
    ) -> Result<Value, RpcError> {
        let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
        if uri.is_empty() {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "Missing required field `uri`",
            ));
        }
        let text = if uri == CONTEXT_URI {
            Some(self.current_context_markdown().map_err(|e| {
                RpcError::new(INTERNAL_ERROR, format!("Failed to read context: {e}"))
            })?)
        } else {
            match TEMPLATES
                .iter()
                .find_map(|t| (t.parse)(uri).map(|value| (t, value)))
            {
                Some((template, value)) => (template.read)(self, value)?,
                None => None,
            }
        };
        let Some(text) = text else {
            return Err(resource_not_found(uri, version));
        };
        Ok(json!({
            "contents": [{ "uri": uri, "mimeType": "text/markdown", "text": text }]
        }))
    }

    /// `taskvoice://task/{uuid}`: any task but a deleted one, and on a locked server only the
    /// lock's.
    fn task_markdown(&self, uuid: &str) -> Result<Option<String>, RpcError> {
        let Ok(uuid) = Uuid::parse_str(uuid) else {
            return Ok(None);
        };
        let task = self
            .tw
            .fetch_task(&uuid.hyphenated().to_string())
            .map_err(|e| RpcError::new(INTERNAL_ERROR, format!("Failed to read the task: {e}")))?;
        Ok(task
            .filter(|t| t.status != "deleted")
            .filter(|t| {
                self.options
                    .lock_project
                    .as_deref()
                    .is_none_or(|lock| project_matches_scope(t.project.as_deref(), lock))
            })
            .map(|t| render_task_markdown(&t)))
    }

    /// `taskvoice://findings{?q}`: what `search_findings` returns without arguments but `query`.
    fn findings_markdown(&self, query: Option<String>) -> Result<String, RpcError> {
        if let Some(raw) = query.as_deref()
            && !raw.trim().is_empty()
            && let Err(err) = crate::text::search::SearchQuery::parse(raw)
        {
            return Err(RpcError::new(
                INVALID_PARAMS,
                format!("Invalid findings query: {err}"),
            ));
        }
        let args = SearchFindings {
            query,
            ..SearchFindings::default()
        };
        let (scope, findings) = self
            .matching_findings(&args)
            .map_err(|e| RpcError::new(INTERNAL_ERROR, format!("Failed to read findings: {e}")))?;
        Ok(render_findings_markdown(
            scope.ctx.project.as_deref(),
            args.query.as_deref(),
            &findings,
        ))
    }

    /// `taskvoice://meeting/{id}`: what `get_meeting` returns as `markdown`. A meeting outside
    /// the scope, or one that cannot be loaded, reads like a missing one.
    fn meeting_markdown(&self, id: &str) -> Option<String> {
        if id.trim().is_empty() {
            return None;
        }
        let args = GetMeeting {
            id: Some(id.to_string()),
            ..GetMeeting::default()
        };
        let meeting = self.tool_get_meeting(args).ok()?;
        meeting["markdown"].as_str().map(str::to_owned)
    }
}

/// The percent-decoded rest of `uri` after `prefix`, when it is one non-empty path segment.
fn path_variable(uri: &str, prefix: &str) -> Option<String> {
    let rest = uri.strip_prefix(prefix)?;
    if rest.is_empty() || rest.contains(['/', '?', '#']) {
        return None;
    }
    percent_decode(rest).filter(|v| !v.contains('/') && !v.trim().is_empty())
}

/// `taskvoice://findings`, or with `?q=TEXT`. A blank `q` counts as omitted.
fn parse_findings_uri(uri: &str) -> Option<Option<String>> {
    let rest = uri.strip_prefix("taskvoice://findings")?;
    if rest.is_empty() {
        return Some(None);
    }
    let raw = rest.strip_prefix("?q=")?;
    if raw.contains(['&', '#']) {
        return None;
    }
    let query = percent_decode(&raw.replace('+', " "))?;
    Some(Some(query).filter(|q| !q.trim().is_empty()))
}

/// Decode `%XX` escapes; `None` for a malformed escape or text that is not UTF-8.
fn percent_decode(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = raw.get(i + 1..i + 3)?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn render_task_markdown(task: &TwTask) -> String {
    let clean = |raw: &str| sanitize_plain_text(raw);
    let date = |raw: &Option<String>| raw.as_deref().map(|d| clean(&tw_timestamp_to_local_iso(d)));
    let mut out = format!("# {}\n\n", clean(&task.description));
    let mut status = clean(&task.status);
    if let Some(start) = date(&task.start) {
        status.push_str(&format!(", in progress since {start}"));
    }
    let mut lines = vec![format!("- Status: {status}")];
    let mut field = |label: &str, value: Option<String>| {
        if let Some(value) = value {
            lines.push(format!("- {label}: {value}"));
        }
    };
    field("Project", task.project.as_deref().map(clean));
    field("Due", date(&task.due));
    field("Scheduled", date(&task.scheduled));
    field("Waiting until", date(&task.wait));
    field("Priority", task.priority.as_deref().map(clean));
    field(
        "Tags",
        (!task.tags.is_empty()).then(|| {
            task.tags
                .iter()
                .map(|t| format!("#{}", clean(t)))
                .collect::<Vec<_>>()
                .join(" ")
        }),
    );
    for link in task.issue_links() {
        field("Issue", Some(link_markdown(&link)));
    }
    field(
        "Depends on",
        (!task.depends.is_empty()).then(|| {
            task.depends
                .iter()
                .map(|d| clean(short_id(d)))
                .collect::<Vec<_>>()
                .join(", ")
        }),
    );
    field("Created", date(&task.entry));
    field("Ended", date(&task.end));
    field("Urgency", task.urgency.map(|u| format!("{u:.1}")));
    let id = task
        .id
        .filter(|&n| n > 0)
        .map(|n| format!(" (ID {n})"))
        .unwrap_or_default();
    field("UUID", Some(format!("{}{id}", clean(&task.uuid))));
    out.push_str(&lines.join("\n"));
    out.push('\n');
    if !task.annotations.is_empty() {
        out.push_str("\n## Notes\n");
        for note in &task.annotations {
            let when = note
                .entry
                .as_deref()
                .map(|e| clean(&tw_timestamp_to_local_iso(e)))
                .map(|e| format!("[{}] ", e.get(..10).unwrap_or(&e)))
                .unwrap_or_default();
            out.push_str(&format!("- {when}{}\n", clean(&note.description)));
        }
    }
    out
}

fn render_findings_markdown(
    project: Option<&str>,
    query: Option<&str>,
    findings: &[BriefFinding],
) -> String {
    let scope = project.map_or_else(
        || "all projects".to_string(),
        |p| format!("project {}", sanitize_plain_text(p)),
    );
    let mut out = match query {
        Some(q) => format!(
            "# Findings in {scope} matching \"{}\"\n\n",
            sanitize_plain_text(q)
        ),
        None => format!("# Findings in {scope}\n\n"),
    };
    if findings.is_empty() {
        out.push_str("_No findings._\n");
        return out;
    }
    for finding in findings.iter().take(FINDINGS_LIMIT) {
        let logged = finding
            .logged_at
            .as_deref()
            .map(sanitize_plain_text)
            .unwrap_or_else(|| "unknown".into());
        let mut line = format!("- [{}]", logged.get(..10).unwrap_or(&logged));
        if project.is_none()
            && let Some(p) = &finding.project
        {
            line.push_str(&format!(" [{}]", sanitize_plain_text(p)));
        }
        line.push_str(&format!(" {}", sanitize_plain_text(&finding.description)));
        let tags: Vec<String> = finding
            .tags
            .iter()
            .map(|t| format!("#{}", sanitize_plain_text(t)))
            .collect();
        if !tags.is_empty() {
            line.push_str(&format!(" ({})", tags.join(" ")));
        }
        out.push_str(&line);
        out.push_str(&format!(
            " · uuid:{}\n",
            sanitize_plain_text(short_id(&finding.uuid))
        ));
        for note in &finding.annotations {
            out.push_str(&format!("  - {}\n", sanitize_plain_text(note)));
        }
    }
    let hidden = findings.len().saturating_sub(FINDINGS_LIMIT);
    if hidden > 0 {
        out.push_str(&format!(
            "_{hidden} older {} not shown; search with `q` or search_findings._\n",
            if hidden == 1 { "finding" } else { "findings" }
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_uris_parse_strictly() {
        let task = &TEMPLATES[0];
        assert_eq!(
            (task.parse)("taskvoice://task/abc%2Dd"),
            Some(Some("abc-d".into()))
        );
        for other in [
            "taskvoice://task/",
            "taskvoice://task/a/b",
            "taskvoice://task/a%2Fb",
            "taskvoice://task/%zz",
            "taskvoice://tasks/a",
        ] {
            assert_eq!((task.parse)(other), None, "{other}");
        }
        let findings = &TEMPLATES[1];
        assert_eq!((findings.parse)("taskvoice://findings"), Some(None));
        assert_eq!((findings.parse)("taskvoice://findings?q="), Some(None));
        assert_eq!(
            (findings.parse)("taskvoice://findings?q=cache%20miss+rate"),
            Some(Some("cache miss rate".into()))
        );
        for other in [
            "taskvoice://findings?x=1",
            "taskvoice://findings?q=a&x=1",
            "taskvoice://findingsx",
            "taskvoice://findings/",
        ] {
            assert_eq!((findings.parse)(other), None, "{other}");
        }
    }
}
