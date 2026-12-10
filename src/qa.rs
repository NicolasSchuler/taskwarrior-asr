//! `taskvoice ask`: answer a free-form question about the user's tasks.
//!
//! Exports pending and completed tasks for the resolved scope through [`TaskwarriorClient`],
//! ranks and caps them into a compact JSON context, and has the LLM answer from that context
//! only. Read-only: nothing here modifies Taskwarrior. The item caps below bound the prompt; tasks
//! beyond them are not shown to the model, and the payload tells it how many were left out.

use chrono::{Duration as ChronoDuration, Local, Utc};
use serde::Serialize;

use crate::llm::{LlmClient, TokenUsage, tokenize_lower};
use crate::taskwarrior::{TaskwarriorClient, TwTask, parse_tw_utc};

/// Maximum number of pending tasks sent to the LLM, after keyword ranking.
const MAX_PENDING_TASKS: usize = 120;
/// Maximum number of completed (non-finding) todos sent to the LLM, after keyword ranking.
const MAX_COMPLETED_TODOS: usize = 40;
/// Maximum number of logged findings sent to the LLM, after keyword ranking.
const MAX_FINDINGS: usize = 100;
/// How far back, in days, completed todos are considered (by `end`, else `modified`).
const COMPLETED_TODO_WINDOW_DAYS: i64 = 30;

/// One task as the LLM sees it. Findings carry no id, due date or priority; `uuid` is the short
/// form.
#[derive(Debug, Serialize)]
struct QaTaskView {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    uuid: String,
    status: String,
    description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    due: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    logged_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    priority: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    annotations: Vec<String>,
}

/// The JSON context sent with the question. `total_*` count everything in scope, `shown_*` what
/// survived the caps, so the model can tell when it is looking at a subset.
#[derive(Debug, Serialize)]
struct QaContextPayload {
    scope: String,
    finding_tag: String,
    total_pending: usize,
    shown_pending: usize,
    total_findings: usize,
    shown_findings: usize,
    pending_todos: Vec<QaTaskView>,
    recent_completed_todos: Vec<QaTaskView>,
    logged_findings: Vec<QaTaskView>,
}

/// The result of `taskvoice ask`; printed as JSON with `--json`.
#[derive(Debug, Clone, Serialize)]
pub struct QaAnswer {
    pub question: String,
    /// The project asked about, or `all projects`.
    pub scope: String,
    pub answer_markdown: String,
    /// Pending todos sent to the LLM.
    pub todo_count: usize,
    /// Pending todos in scope.
    pub total_todos: usize,
    /// Findings sent to the LLM.
    pub finding_count: usize,
    /// Completed tasks carrying the finding tag in scope.
    pub total_findings: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
}

/// Export pending tasks, todos completed in the last `COMPLETED_TODO_WINDOW_DAYS` days, and
/// logged findings from Taskwarrior, and answer `question` via the LLM.
///
/// Each list is ranked by how many question keywords its tasks contain before it is capped, so
/// an old finding that matches the question is kept ahead of newer ones that do not. Tasks that
/// do not make the cut are omitted; `total_*` versus `shown_*` in the payload records how many.
pub async fn run_qa(
    tw: &TaskwarriorClient,
    llm: &LlmClient,
    question: &str,
    project: Option<&str>,
    finding_tag: &str,
) -> anyhow::Result<QaAnswer> {
    let tw_clone = tw.clone();
    let project_owned = project.map(ToString::to_string);
    let (mut pending, all_completed) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let pending = tw_clone.export_tasks(project_owned.as_deref(), Some("pending"), None)?;
        let all_completed =
            tw_clone.export_tasks(project_owned.as_deref(), Some("completed"), None)?;
        Ok((pending, all_completed))
    })
    .await??;

    let total_todos = pending.len();
    pending.sort_by(|a, b| {
        b.urgency
            .unwrap_or(0.0)
            .total_cmp(&a.urgency.unwrap_or(0.0))
            .then_with(|| a.id.cmp(&b.id))
    });

    let cutoff_30d = Utc::now() - ChronoDuration::days(COMPLETED_TODO_WINDOW_DAYS);

    let mut findings: Vec<TwTask> = Vec::new();
    let mut completed_todos: Vec<TwTask> = Vec::new();
    for task in all_completed {
        if task.tags.iter().any(|t| t == finding_tag) {
            findings.push(task);
        } else {
            let ended_recent = task
                .end
                .as_deref()
                .or(task.modified.as_deref())
                .and_then(parse_tw_utc)
                .is_some_and(|dt| dt >= cutoff_30d);
            if ended_recent {
                completed_todos.push(task);
            }
        }
    }

    let total_findings = findings.len();
    let q_tokens = tokenize_lower(question);

    // Rank findings: keyword matches across description + tags + annotations come FIRST,
    // then newest timestamp.
    findings.sort_by(|a, b| {
        let sa = match_score(a, &q_tokens);
        let sb = match_score(b, &q_tokens);
        let ta = a.end.as_deref().or(a.entry.as_deref()).unwrap_or("");
        let tb = b.end.as_deref().or(b.entry.as_deref()).unwrap_or("");
        sb.cmp(&sa).then_with(|| tb.cmp(ta))
    });
    findings.truncate(MAX_FINDINGS);

    completed_todos.sort_by(|a, b| {
        let sa = match_score(a, &q_tokens);
        let sb = match_score(b, &q_tokens);
        let ta = a.end.as_deref().or(a.entry.as_deref()).unwrap_or("");
        let tb = b.end.as_deref().or(b.entry.as_deref()).unwrap_or("");
        sb.cmp(&sa).then_with(|| tb.cmp(ta))
    });
    completed_todos.truncate(MAX_COMPLETED_TODOS);

    // Keyword matches first, then urgency.
    pending.sort_by(|a, b| {
        let sa = match_score(a, &q_tokens);
        let sb = match_score(b, &q_tokens);
        sb.cmp(&sa).then_with(|| {
            b.urgency
                .unwrap_or(0.0)
                .total_cmp(&a.urgency.unwrap_or(0.0))
        })
    });
    pending.truncate(MAX_PENDING_TASKS);

    let scope = project.unwrap_or("all projects").to_string();
    let to_view = |t: &TwTask, is_finding: bool| QaTaskView {
        id: if is_finding {
            None
        } else {
            t.id.filter(|&v| v > 0)
        },
        uuid: crate::taskwarrior::short_id(&t.uuid).to_string(),
        status: t.status.clone(),
        description: t.description.clone(),
        project: t.project.clone(),
        due: if is_finding { None } else { t.due_iso() },
        logged_at: t.end_iso().or_else(|| t.entry_iso()),
        priority: if is_finding { None } else { t.priority.clone() },
        tags: t.tags.clone(),
        annotations: t
            .annotations
            .iter()
            .map(|a| a.description.clone())
            .collect(),
    };

    let payload = QaContextPayload {
        scope: scope.clone(),
        finding_tag: finding_tag.to_string(),
        total_pending: total_todos,
        shown_pending: pending.len(),
        total_findings,
        shown_findings: findings.len(),
        pending_todos: pending.iter().map(|t| to_view(t, false)).collect(),
        recent_completed_todos: completed_todos.iter().map(|t| to_view(t, false)).collect(),
        logged_findings: findings.iter().map(|t| to_view(t, true)).collect(),
    };

    let todo_count = payload.pending_todos.len();
    let finding_count = payload.logged_findings.len();
    // Compact rather than pretty-printed JSON, to keep the prompt small.
    let context_json = serde_json::to_string(&payload)?;

    let (answer_markdown, usage) = llm
        .answer_question(question, &context_json, &scope, Local::now())
        .await?;

    Ok(QaAnswer {
        question: question.trim().to_string(),
        scope,
        answer_markdown,
        todo_count,
        total_todos,
        finding_count,
        total_findings,
        usage: Some(usage),
    })
}

fn match_score(task: &TwTask, query_tokens: &[String]) -> usize {
    if query_tokens.is_empty() {
        return 0;
    }
    let mut hay = task.description.to_ascii_lowercase();
    for tag in &task.tags {
        hay.push(' ');
        hay.push_str(&tag.to_ascii_lowercase());
    }
    for ann in &task.annotations {
        hay.push(' ');
        hay.push_str(&ann.description.to_ascii_lowercase());
    }
    query_tokens
        .iter()
        .filter(|qt| hay.contains(qt.as_str()))
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LlmConfig;
    use crate::taskwarrior::{CommitOptions, ItemKind, StructuredItem};
    use serde_json::json;
    use std::fs;
    use tempfile::TempDir;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn run_qa_exports_scoped_todos_completed_and_findings_without_sibling_leak() {
        if !crate::taskwarrior::task_available_for_tests(
            "run_qa_exports_scoped_todos_completed_and_findings_without_sibling_leak",
        ) {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let data = tmp.path().join("data");
        let taskrc = tmp.path().join("taskrc");
        fs::create_dir_all(&data).unwrap();
        fs::write(&taskrc, format!("data.location={}\n", data.display())).unwrap();

        let tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);
        tw.commit_item(
            &StructuredItem {
                kind: ItemKind::Todo,
                description: "Benchmark RoPE context scaling".into(),
                target: None,
                project: Some("paper".into()),
                due: Some("2026-12-11".into()),
                wait: None,
                priority: None,
                tags: vec![],
            },
            &CommitOptions::default(),
        )
        .unwrap();
        tw.commit_item(
            &StructuredItem {
                kind: ItemKind::Finding,
                description: "Cosine warmup already verified".into(),
                target: None,
                project: Some("paper".into()),
                due: None,
                wait: None,
                priority: None,
                tags: vec![],
            },
            &CommitOptions::default(),
        )
        .unwrap();
        // Sibling project `paper-private` must be isolated from `paper`.
        tw.commit_item(
            &StructuredItem {
                kind: ItemKind::Todo,
                description: "Confidential paper-private secret".into(),
                target: None,
                project: Some("paper-private".into()),
                due: None,
                wait: None,
                priority: None,
                tags: vec![],
            },
            &CommitOptions::default(),
        )
        .unwrap();

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("Cosine warmup already verified"))
            .and(body_string_contains("Benchmark RoPE context scaling"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{
                    "message": {
                        "content": "Yes, cosine warmup was logged, and `#1` tracks RoPE benchmarking."
                    }
                }]
            })))
            .mount(&server)
            .await;

        let llm = LlmClient::new(LlmConfig {
            base_url: format!("{}/v1", server.uri()),
            model: "qwen3".into(),
            ..Default::default()
        })
        .unwrap();

        let ans = run_qa(
            &tw,
            &llm,
            "Have I tested cosine warmup?",
            Some("paper"),
            "finding",
        )
        .await
        .unwrap();
        assert_eq!(ans.scope, "paper");
        assert_eq!(ans.todo_count, 1);
        assert_eq!(ans.finding_count, 1);
        assert!(ans.answer_markdown.contains("#1"));
    }
}
