//! `taskvoice ask`: answer a free-form question about the user's tasks.
//!
//! Exports pending and completed tasks for the resolved scope through [`TaskwarriorClient`],
//! selects what fits a character budget (`ask.context_chars`) into a compact JSON context, and
//! has the LLM answer from that context only. Read-only: nothing here modifies Taskwarrior.
//!
//! The budget is filled in order of use: the few most urgent open tasks, then everything that
//! matches the question's keywords (best first), then the rest by urgency and date while there is
//! room. Each list is then sent in a fixed order (urgency, newest first), so the start of the
//! context changes little between questions and servers that cache prompt prefixes can reuse it.
//! The payload tells the model how many tasks were left out.

pub(crate) mod citations;
pub(crate) mod semantic;

use chrono::{Duration as ChronoDuration, Local, Utc};
use serde::Serialize;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc::UnboundedSender;

pub use citations::QaSource;
use citations::SentSources;

use crate::domain::{TwTask, parse_tw_utc};
use crate::llm::{AnswerPrompt, LlmClient, LlmError, TokenUsage};
use crate::taskwarrior::TaskwarriorClient;
use crate::text::tokenize_lower;

/// Most pending tasks sent to the LLM, whatever the budget.
const MAX_PENDING_TASKS: usize = 120;
/// Most completed (non-finding) todos sent to the LLM, whatever the budget.
const MAX_COMPLETED_TODOS: usize = 40;
/// Most logged findings sent to the LLM, whatever the budget.
const MAX_FINDINGS: usize = 100;
/// The most urgent pending tasks sent first, whether or not they match the question.
const URGENT_PENDING: usize = 5;
/// How far back, in days, completed todos are considered (by `end`, else `modified`).
const COMPLETED_TODO_WINDOW_DAYS: i64 = 30;

/// One task as the LLM sees it. Findings carry no id, due date or priority; `uuid` is the short
/// form. `ref` is how the answer cites it: `#ID` for an open task, the short UUID otherwise.
#[derive(Debug, Serialize)]
struct QaTaskView {
    #[serde(rename = "ref")]
    reference: String,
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
    wait: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    logged_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    priority: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    annotations: Vec<String>,
}

/// The JSON context sent with the question. The lists come first and the counts last, so the
/// text that varies least between questions leads. `total_*` count everything in scope, `shown_*`
/// what was sent, so the model can tell when it is looking at a subset.
#[derive(Debug, Serialize)]
struct QaContextPayload {
    scope: String,
    finding_tag: String,
    pending_todos: Vec<QaTaskView>,
    recent_completed_todos: Vec<QaTaskView>,
    logged_findings: Vec<QaTaskView>,
    total_pending: usize,
    shown_pending: usize,
    total_recent_completed: usize,
    shown_recent_completed: usize,
    total_findings: usize,
    shown_findings: usize,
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
    /// Todos completed in the last 30 days sent to the LLM.
    pub completed_count: usize,
    /// Todos completed in the last 30 days in scope.
    pub total_completed: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    /// The tasks and findings the answer cites that were sent with the question, in the order
    /// first cited, with the words they were sent with.
    pub sources: Vec<QaSource>,
    /// References in the answer that name nothing that was sent, as written; each is marked
    /// `(unverified)` in `answer_markdown`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unverified_references: Vec<String>,
    /// How the tasks sent were chosen.
    pub retrieval: Retrieval,
    /// Why semantic search was not used although it is set up.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retrieval_note: Option<String>,
}

/// What a streamed answer sends as it goes: first what was sent with the question (so lines can
/// be checked as they arrive), then pieces of visible text.
pub(crate) enum AnswerEvent {
    Sent(Arc<SentSources>),
    Text(String),
}

/// What `ask` was asked and where to look.
pub(crate) struct QaRequest<'a> {
    pub question: &'a str,
    /// The project to read, or `None` for every project.
    pub project: Option<&'a str>,
    pub finding_tag: &'a str,
    /// Characters of task data to send (`ask.context_chars`, already raised to its minimum).
    pub context_chars: usize,
    /// Semantic search (`llm.embedding_model`), or `None` to rank by keywords only.
    pub semantic: Option<SemanticSearch<'a>>,
}

/// Where semantic search gets its vectors and keeps them.
#[derive(Clone, Copy)]
pub(crate) struct SemanticSearch<'a> {
    pub llm: &'a LlmClient,
    pub model: &'a str,
    pub state_dir: &'a Path,
}

/// How the tasks sent with a question were chosen (`retrieval` in `ask --json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Retrieval {
    /// Everything in scope fitted: nothing was left out.
    Everything,
    /// By the question's keywords, then urgency and date.
    Keywords,
    /// By keywords, then closeness in meaning (`llm.embedding_model`), then urgency and date.
    Embeddings,
}

/// The context of one question, ready to send.
pub(crate) struct PreparedQuestion {
    question: String,
    payload: QaContextPayload,
    context_json: String,
    sent: Arc<SentSources>,
    retrieval: Retrieval,
    retrieval_note: Option<String>,
}

/// Export pending tasks, todos completed in the last `COMPLETED_TODO_WINDOW_DAYS` days and
/// logged findings for the request's scope (two `task` calls, on a blocking thread), and select
/// what fits its budget.
pub(crate) async fn prepare_question(
    tw: &TaskwarriorClient,
    request: &QaRequest<'_>,
) -> anyhow::Result<PreparedQuestion> {
    let tw = tw.clone();
    let project = request.project.map(ToString::to_string);
    let (pending, all_completed) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let pending = tw.export_open_tasks(project.as_deref())?;
        let all_completed = tw.export_tasks(project.as_deref(), Some("completed"), None)?;
        Ok((pending, all_completed))
    })
    .await??;
    let mut gathered = gather(pending, all_completed, request);
    let mut retrieval = Retrieval::Everything;
    let mut retrieval_note = None;
    if !gathered.fits_entirely(request.context_chars) {
        retrieval = Retrieval::Keywords;
        if let Some(semantic) = request.semantic {
            match gathered.rank_by_meaning(semantic, request.question).await {
                Ok(true) => retrieval = Retrieval::Embeddings,
                Ok(false) => {
                    retrieval_note = Some(
                        "semantic search returned no comparable vectors, so tasks were chosen by keywords"
                            .into(),
                    );
                }
                Err(err) => {
                    retrieval_note = Some(format!(
                        "semantic search failed ({}), so tasks were chosen by keywords",
                        err.summary()
                    ));
                }
            }
        }
    }
    let chosen = select_within_budget(&gathered.candidates, request.context_chars);
    let (payload, sent) = gathered.into_context(request, chosen);
    // Compact rather than pretty-printed JSON, to keep the prompt small.
    let context_json = serde_json::to_string(&payload)?;
    Ok(PreparedQuestion {
        question: request.question.trim().to_string(),
        payload,
        context_json,
        sent: Arc::new(sent),
        retrieval,
        retrieval_note,
    })
}

/// Have the LLM answer `prepared`, and check the answer's references against what was sent.
/// With `stream_to`, the server is asked to stream the answer and its visible text goes there as
/// it arrives (see [`LlmClient::answer_question_streaming`]).
pub(crate) async fn answer_question(
    llm: &LlmClient,
    prepared: &PreparedQuestion,
    stream_to: Option<&UnboundedSender<AnswerEvent>>,
) -> anyhow::Result<QaAnswer> {
    let prompt = AnswerPrompt {
        question: &prepared.question,
        context_json: &prepared.context_json,
        scope_label: &prepared.payload.scope,
        now: Local::now(),
    };
    let (answer_markdown, usage) = match stream_to {
        None => llm.answer_question(prompt).await?,
        Some(sender) => {
            llm.answer_question_streaming(prompt, &mut |text| {
                // The receiver is gone only once the command stopped listening.
                let _ = sender.send(AnswerEvent::Text(text.to_string()));
            })
            .await?
        }
    };
    let payload = &prepared.payload;
    let checked = citations::check(&answer_markdown, &prepared.sent);
    Ok(QaAnswer {
        question: prepared.question.clone(),
        scope: payload.scope.clone(),
        answer_markdown: checked.text,
        todo_count: payload.shown_pending,
        total_todos: payload.total_pending,
        finding_count: payload.shown_findings,
        total_findings: payload.total_findings,
        completed_count: payload.shown_recent_completed,
        total_completed: payload.total_recent_completed,
        usage: Some(usage),
        sources: checked.sources,
        unverified_references: checked.unverified,
        retrieval: prepared.retrieval,
        retrieval_note: prepared.retrieval_note.clone(),
    })
}

/// [`prepare_question`] and [`answer_question`], with their times in `timings.snapshot` and
/// `timings.llm`.
pub(crate) async fn run_qa_timed(
    tw: &TaskwarriorClient,
    llm: &LlmClient,
    request: &QaRequest<'_>,
    stream_to: Option<&UnboundedSender<AnswerEvent>>,
    timings: &mut crate::perf::StageTimingsMs,
) -> anyhow::Result<QaAnswer> {
    let started = Instant::now();
    let prepared = prepare_question(tw, request).await?;
    timings.snapshot = Some(started.elapsed().as_millis() as u64);
    if let Some(sender) = stream_to {
        let _ = sender.send(AnswerEvent::Sent(Arc::clone(&prepared.sent)));
    }
    let started = Instant::now();
    let answer = answer_question(llm, &prepared, stream_to).await?;
    timings.llm = Some(started.elapsed().as_millis() as u64);
    Ok(answer)
}

/// Which list of the payload a task belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum List {
    Pending,
    Completed,
    Finding,
}

impl List {
    const ALL: [Self; 3] = [Self::Pending, Self::Completed, Self::Finding];

    fn index(self) -> usize {
        match self {
            Self::Pending => 0,
            Self::Completed => 1,
            Self::Finding => 2,
        }
    }

    fn cap(self) -> usize {
        match self {
            Self::Pending => MAX_PENDING_TASKS,
            Self::Completed => MAX_COMPLETED_TODOS,
            Self::Finding => MAX_FINDINGS,
        }
    }
}

/// One task that may be sent: its list, its place in that list's sending order, how many of the
/// question's keywords it contains, how close it is in meaning (with semantic search) and the
/// size of its JSON.
struct Candidate {
    list: List,
    position: usize,
    matches: usize,
    similarity: Option<f32>,
    chars: usize,
}

/// Everything in scope that may be sent with one question, before the budget is applied.
struct Gathered {
    /// Pending, recently completed and findings, each in sending order.
    lists: [Vec<TwTask>; 3],
    views: [Vec<Option<QaTaskView>>; 3],
    candidates: Vec<Candidate>,
}

impl Gathered {
    /// Whether everything fits in `budget` and the lists' caps, so nothing has to be chosen.
    fn fits_entirely(&self, budget: usize) -> bool {
        let total = self.candidates.iter().fold(0usize, |sum, c| {
            sum.saturating_add(c.chars.saturating_add(1))
        });
        total <= budget
            && List::ALL
                .iter()
                .all(|list| self.lists[list.index()].len() <= list.cap())
    }

    /// Set each candidate's closeness in meaning to `question`. Texts are embedded in the order
    /// the budget is filled without semantic search, so a capped first question covers the
    /// tasks most likely to be sent.
    async fn rank_by_meaning(
        &mut self,
        semantic: SemanticSearch<'_>,
        question: &str,
    ) -> Result<bool, LlmError> {
        let order = fill_order(&self.candidates);
        let texts: Vec<String> = order
            .iter()
            .map(|&index| {
                let candidate = &self.candidates[index];
                semantic_text(&self.lists[candidate.list.index()][candidate.position])
            })
            .collect();
        let (scores, _) = semantic::similarities(
            semantic.llm,
            semantic.model,
            semantic.state_dir,
            question.trim(),
            &texts,
        )
        .await?;
        let mut any_scored = false;
        for (index, score) in order.into_iter().zip(scores) {
            if score.is_some() {
                any_scored = true;
            }
            self.candidates[index].similarity = score;
        }
        Ok(texts.is_empty() || any_scored)
    }

    /// The payload with the `chosen` candidates, each list in its sending order, and what it
    /// can cite.
    fn into_context(
        mut self,
        request: &QaRequest<'_>,
        chosen: Vec<usize>,
    ) -> (QaContextPayload, SentSources) {
        let mut sent: [Vec<(usize, QaTaskView)>; 3] = Default::default();
        let mut sources = SentSources::default();
        for index in chosen {
            let candidate = &self.candidates[index];
            let list = candidate.list.index();
            if let Some(view) = self.views[list][candidate.position].take() {
                let task = &self.lists[list][candidate.position];
                sources.add(source(task, &view, candidate.list));
                sent[list].push((candidate.position, view));
            }
        }
        let [pending_sent, completed_sent, findings_sent] = sent.map(|mut list| {
            list.sort_by_key(|(position, _)| *position);
            list.into_iter().map(|(_, view)| view).collect::<Vec<_>>()
        });
        let [pending, completed, findings] = &self.lists;
        let payload = QaContextPayload {
            scope: request.project.unwrap_or("all projects").to_string(),
            finding_tag: request.finding_tag.to_string(),
            total_pending: pending.len(),
            shown_pending: pending_sent.len(),
            total_recent_completed: completed.len(),
            shown_recent_completed: completed_sent.len(),
            total_findings: findings.len(),
            shown_findings: findings_sent.len(),
            pending_todos: pending_sent,
            recent_completed_todos: completed_sent,
            logged_findings: findings_sent,
        };
        (payload, sources)
    }
}

/// The text of `task` compared with the question: its description and annotations, cut to
/// [`semantic::MAX_TEXT_CHARS`].
fn semantic_text(task: &TwTask) -> String {
    let mut text = task.description.clone();
    for annotation in &task.annotations {
        text.push('\n');
        text.push_str(&annotation.description);
    }
    match text.char_indices().nth(semantic::MAX_TEXT_CHARS) {
        Some((end, _)) => text[..end].to_string(),
        None => text,
    }
}

/// The candidates as indices, one from each list in turn in their sending order.
fn fill_order(candidates: &[Candidate]) -> Vec<usize> {
    let mut by_list: [Vec<usize>; 3] = Default::default();
    for (index, candidate) in candidates.iter().enumerate() {
        by_list[candidate.list.index()].push(index);
    }
    let longest = by_list.iter().map(Vec::len).max().unwrap_or(0);
    let mut order = Vec::with_capacity(candidates.len());
    for position in 0..longest {
        for list in List::ALL {
            if let Some(&index) = by_list[list.index()].get(position) {
                order.push(index);
            }
        }
    }
    order
}

/// The context for `request` chosen by keywords alone (see [`prepare_question`] for semantic
/// search).
#[cfg(test)]
fn question_context(
    pending: Vec<TwTask>,
    all_completed: Vec<TwTask>,
    request: &QaRequest<'_>,
) -> (QaContextPayload, SentSources) {
    let gathered = gather(pending, all_completed, request);
    let chosen = select_within_budget(&gathered.candidates, request.context_chars);
    gathered.into_context(request, chosen)
}

/// Split the exports into the three lists in sending order, with a view and a candidate for
/// each task.
fn gather(
    mut pending: Vec<TwTask>,
    all_completed: Vec<TwTask>,
    request: &QaRequest<'_>,
) -> Gathered {
    let cutoff_30d = Utc::now() - ChronoDuration::days(COMPLETED_TODO_WINDOW_DAYS);

    let mut findings: Vec<TwTask> = Vec::new();
    let mut completed_todos: Vec<TwTask> = Vec::new();
    for task in all_completed {
        if task.tags.iter().any(|t| t == request.finding_tag) {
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

    // The order each list is sent in, independent of the question.
    let newest_first = |a: &TwTask, b: &TwTask| {
        let ta = a.end.as_deref().or(a.entry.as_deref()).unwrap_or("");
        let tb = b.end.as_deref().or(b.entry.as_deref()).unwrap_or("");
        tb.cmp(ta).then_with(|| a.uuid.cmp(&b.uuid))
    };
    pending.sort_by(|a, b| {
        b.urgency
            .unwrap_or(0.0)
            .total_cmp(&a.urgency.unwrap_or(0.0))
            .then_with(|| a.id.cmp(&b.id))
    });
    completed_todos.sort_by(newest_first);
    findings.sort_by(newest_first);

    let to_view = |t: &TwTask, is_finding: bool| QaTaskView {
        reference: reference(t, is_finding),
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
        wait: if is_finding { None } else { t.wait_iso() },
        logged_at: t.end_iso().or_else(|| t.entry_iso()),
        priority: if is_finding { None } else { t.priority.clone() },
        tags: t.tags.clone(),
        annotations: t
            .annotations
            .iter()
            .map(|a| a.description.clone())
            .collect(),
    };

    let q_tokens = tokenize_lower(request.question);
    let lists: [(List, &[TwTask]); 3] = [
        (List::Pending, &pending),
        (List::Completed, &completed_todos),
        (List::Finding, &findings),
    ];
    let mut views: [Vec<Option<QaTaskView>>; 3] = Default::default();
    let mut candidates = Vec::new();
    for (list, tasks) in lists {
        for (position, task) in tasks.iter().enumerate() {
            let view = to_view(task, list == List::Finding);
            let chars = serde_json::to_string(&view).map_or(usize::MAX, |json| json.len());
            candidates.push(Candidate {
                list,
                position,
                matches: match_score(task, &q_tokens),
                similarity: None,
                chars,
            });
            views[list.index()].push(Some(view));
        }
    }

    Gathered {
        lists: [pending, completed_todos, findings],
        views,
        candidates,
    }
}

/// How an answer cites `task`: `#ID` for an open task with an ID, the short UUID otherwise.
fn reference(task: &TwTask, is_finding: bool) -> String {
    match task.id.filter(|&id| id > 0 && !is_finding) {
        Some(id) => format!("#{id}"),
        None => crate::taskwarrior::short_id(&task.uuid).to_ascii_lowercase(),
    }
}

/// `task` as a source the answer can cite, with the words it was sent with.
fn source(task: &TwTask, view: &QaTaskView, list: List) -> QaSource {
    QaSource {
        reference: view.reference.clone(),
        uuid: task.uuid.clone(),
        kind: match list {
            List::Pending => "todo",
            List::Completed => "completed",
            List::Finding => "finding",
        },
        description: view.description.clone(),
        project: view.project.clone(),
        due: view.due.clone(),
        date: view.logged_at.clone(),
        annotations: view.annotations.clone(),
    }
}

/// The candidates to send, as indices into `candidates`, chosen in this order while each fits in
/// what is left of `budget` (in characters, a comma included) and under its list's cap: the
/// [`URGENT_PENDING`] most urgent pending tasks; every task with keyword matches, most matches
/// first; with semantic search, every task closest in meaning first; then the rest, taking one
/// from each list in turn in their sending order.
fn select_within_budget(candidates: &[Candidate], budget: usize) -> Vec<usize> {
    let mut chosen = Vec::new();
    let mut taken = vec![false; candidates.len()];
    let mut per_list = [0usize; 3];
    let mut left = budget;
    let mut take = |index: usize| {
        let candidate = &candidates[index];
        let cost = candidate.chars.saturating_add(1);
        let list = candidate.list.index();
        if taken[index] || cost > left || per_list[list] >= candidate.list.cap() {
            return;
        }
        taken[index] = true;
        left -= cost;
        per_list[list] += 1;
        chosen.push(index);
    };

    let urgent = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.list == List::Pending && c.position < URGENT_PENDING);
    for (index, _) in urgent {
        take(index);
    }

    let mut matching: Vec<usize> = (0..candidates.len())
        .filter(|&index| candidates[index].matches > 0)
        .collect();
    // Stable: equal scores keep the lists' order and their sending order.
    matching.sort_by(|&a, &b| candidates[b].matches.cmp(&candidates[a].matches));
    for index in matching {
        take(index);
    }

    let mut similar: Vec<(f32, usize)> = candidates
        .iter()
        .enumerate()
        .filter_map(|(index, c)| Some((c.similarity?, index)))
        .collect();
    similar.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (_, index) in similar {
        take(index);
    }

    for index in fill_order(candidates) {
        take(index);
    }
    chosen
}

/// How many of the question's keywords occur in the task's description, project, tags or
/// annotations, ignoring letter case.
fn match_score(task: &TwTask, query_tokens: &[String]) -> usize {
    if query_tokens.is_empty() {
        return 0;
    }
    let mut hay = task.description.to_lowercase();
    if let Some(project) = &task.project {
        hay.push(' ');
        hay.push_str(&project.to_lowercase());
    }
    for tag in &task.tags {
        hay.push(' ');
        hay.push_str(&tag.to_lowercase());
    }
    for ann in &task.annotations {
        hay.push(' ');
        hay.push_str(&ann.description.to_lowercase());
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
    use crate::domain::{CommitOptions, ItemKind, StructuredItem};
    use serde_json::json;
    use std::fs;
    use tempfile::TempDir;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn request(question: &str, context_chars: usize) -> QaRequest<'_> {
        QaRequest {
            question,
            project: None,
            finding_tag: "finding",
            context_chars,
            semantic: None,
        }
    }

    fn pending(id: u64, description: &str, urgency: f64) -> TwTask {
        serde_json::from_value(json!({
            "id": id,
            "uuid": format!("{id:08x}-2222-4222-8222-{id:012}"),
            "description": description,
            "status": "pending",
            "urgency": urgency,
        }))
        .unwrap()
    }

    #[test]
    fn question_context_caps_completed_todos_but_keeps_one_that_matches_in_an_annotation() {
        let mut completed: Vec<TwTask> = (0..=MAX_COMPLETED_TODOS)
            .map(|index| {
                serde_json::from_value(json!({
                    "uuid": format!("11111111-1111-4111-8111-{index:012}"),
                    "description":format!("todo {index}"),
                    "status":"completed",
                    "end": Utc::now().format("%Y%m%dT%H%M%SZ").to_string(),
                }))
                .unwrap()
            })
            .collect();
        // Last in sending order: only its match keeps it within the cap.
        let last = completed.last_mut().unwrap();
        last.description = "matching task".into();
        last.annotations
            .push(serde_json::from_value(json!({"description": "RoPE"})).unwrap());
        let (payload, _) = question_context(Vec::new(), completed, &request("RoPE", 1_000_000));
        assert_eq!(payload.shown_recent_completed, MAX_COMPLETED_TODOS);
        assert_eq!(payload.total_recent_completed, MAX_COMPLETED_TODOS + 1);
        assert!(
            payload
                .recent_completed_todos
                .iter()
                .any(|view| view.description == "matching task")
        );
    }

    /// The budget keeps the most urgent tasks and every match, leaves out the rest, and
    /// sends each list in an order that does not depend on the question.
    #[test]
    fn the_budget_keeps_urgent_tasks_and_matches_and_the_order_is_the_same_for_every_question() {
        let filler = "x".repeat(150);
        let tasks: Vec<TwTask> = (1..=200)
            .map(|id| pending(id, &format!("Task {id} {filler}"), 1000.0 - id as f64))
            .chain([pending(201, "Tune the tokenizer merges", 0.0)])
            .collect();
        let budget = 4_000;
        let (payload, sent) =
            question_context(tasks.clone(), Vec::new(), &request("tokenizer", budget));
        let sent_chars: usize = payload
            .pending_todos
            .iter()
            .map(|view| serde_json::to_string(view).unwrap().len() + 1)
            .sum();
        assert!(sent_chars <= budget, "{sent_chars}");
        let ids: Vec<u64> = payload.pending_todos.iter().filter_map(|v| v.id).collect();
        assert_eq!(&ids[..URGENT_PENDING], [1, 2, 3, 4, 5]);
        assert_eq!(
            ids.last(),
            Some(&201),
            "the match is sent, in urgency order"
        );
        assert!(ids.len() < 30, "{ids:?}");
        assert_eq!(payload.total_pending, 201);
        assert_eq!(payload.shown_pending, ids.len());
        // Only what was sent can be cited: by ID or by UUID prefix.
        assert_eq!(sent.len(), 2 * ids.len());

        // Another question: the same leading tasks, in the same order.
        let (other, _) = question_context(tasks, Vec::new(), &request("what is due", budget));
        let other_ids: Vec<u64> = other.pending_todos.iter().filter_map(|v| v.id).collect();
        assert_eq!(&other_ids[..URGENT_PENDING], &ids[..URGENT_PENDING]);
        assert!(!other_ids.contains(&201));

        // The counts come after the lists.
        let json = serde_json::to_string(&other).unwrap();
        assert!(json.find("\"logged_findings\"") < json.find("\"total_pending\""));
    }

    /// The budget can leave out a long task and still send shorter ones after it.
    #[test]
    fn a_task_too_long_for_what_is_left_is_skipped_not_the_rest() {
        let tasks = vec![
            pending(1, &"y".repeat(5_000), 10.0),
            pending(2, "Short one", 5.0),
        ];
        let (payload, _) = question_context(tasks, Vec::new(), &request("anything", 2_000));
        let ids: Vec<u64> = payload.pending_todos.iter().filter_map(|v| v.id).collect();
        assert_eq!(ids, [2]);
    }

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
        crate::taskwarrior::write_isolated_taskrc(&taskrc, &data, "");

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

        let ans = run_qa_timed(
            &tw,
            &llm,
            &QaRequest {
                question: "Have I tested cosine warmup?",
                project: Some("paper"),
                finding_tag: "finding",
                context_chars: 16_000,
                semantic: None,
            },
            None,
            &mut Default::default(),
        )
        .await
        .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert!(!body.to_string().contains("paper-private"));
        // The system prompt is the same every time; the data comes first in the user
        // message and the question last.
        assert_eq!(
            body["messages"][0]["content"],
            crate::llm::ANSWER_SYSTEM_PROMPT_FOR_TESTS
        );
        let user = body["messages"][1]["content"].as_str().unwrap();
        assert!(user.starts_with("Taskwarrior JSON export:"), "{user}");
        assert!(
            user.ends_with("Question: Have I tested cosine warmup?"),
            "{user}"
        );
        assert!(user.find("Current local date/time") > user.find("Cosine warmup"));
        assert_eq!(ans.scope, "paper");
        assert_eq!(ans.todo_count, 1);
        assert_eq!(ans.finding_count, 1);
        assert!(ans.answer_markdown.contains("#1"));
    }
}
