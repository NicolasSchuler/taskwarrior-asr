//! `taskvoice ask` through the command line: what is sent, how the answer's sources are checked
//! and shown, and the optional semantic search. Every server is a local mock.

use serde_json::{Value, json};
mod support;
use support::{IsolatedEnv, chat_reply, task_installed};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// An isolated environment with one open task (#1) and one finding; returns the finding's
/// short UUID.
fn env_with_task_and_finding(llm: &MockServer) -> (IsolatedEnv, String) {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    let add = env.cmd().args(["add", "Send the draft"]).output().unwrap();
    assert!(add.status.success(), "{add:?}");
    let note = env
        .cmd()
        .args(["note", "Kept v1 tokenizer because of BPE merges"])
        .output()
        .unwrap();
    assert!(note.status.success(), "{note:?}");
    let finding = env
        .export()
        .into_iter()
        .find(|task| task["status"] == "completed")
        .unwrap();
    let short = finding["uuid"].as_str().unwrap()[..8].to_string();
    (env, short)
}

async fn answering(content: &str) -> MockServer {
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_reply(content)))
        .mount(&llm)
        .await;
    llm
}

/// P10: the answer's references are checked against what was sent. Real ones become `sources`
/// with the words they were sent with; an invented one is marked in the answer and listed.
#[tokio::test(flavor = "multi_thread")]
async fn ask_json_lists_the_cited_sources_and_marks_an_invented_reference() {
    if !task_installed() {
        return;
    }
    let llm = MockServer::start().await;
    let (env, short) = env_with_task_and_finding(&llm);
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_reply(&format!(
            "- Kept v1 because of BPE merges [{short}]\n- The draft is still open [#1]\n- Also see [#42]"
        ))))
        .mount(&llm)
        .await;

    let out = env
        .cmd()
        .args(["ask", "Why did we keep the old tokenizer?", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    let sources = answer["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 2, "{answer}");
    assert_eq!(sources[0]["ref"], short.as_str());
    assert_eq!(sources[0]["kind"], "finding");
    assert_eq!(
        sources[0]["description"],
        "Kept v1 tokenizer because of BPE merges"
    );
    assert_eq!(sources[1]["ref"], "#1");
    assert_eq!(sources[1]["kind"], "todo");
    assert_eq!(answer["unverified_references"], json!(["#42"]));
    let markdown = answer["answer_markdown"].as_str().unwrap();
    assert!(markdown.contains("[#42 (unverified)]"), "{markdown}");
    assert!(markdown.contains(&format!("[{short}]")), "{markdown}");

    // What was sent carries the same references.
    let request: Value =
        serde_json::from_slice(&llm.received_requests().await.unwrap()[0].body).unwrap();
    let user = request["messages"][1]["content"].as_str().unwrap();
    assert!(user.contains("\"ref\":\"#1\""), "{user}");
    assert!(user.contains(&format!("\"ref\":\"{short}\"")), "{user}");
}

/// Piped output stays the answer alone unless `--sources` asks for the full records.
#[tokio::test(flavor = "multi_thread")]
async fn piped_ask_prints_sources_only_when_asked() {
    if !task_installed() {
        return;
    }
    let llm = answering("Open: the draft [#1]. Also [#7].").await;
    let (env, _) = env_with_task_and_finding(&llm);
    let plain = env.cmd().args(["ask", "What is open?"]).output().unwrap();
    assert!(plain.status.success(), "{plain:?}");
    assert_eq!(
        String::from_utf8_lossy(&plain.stdout),
        "Open: the draft [#1]. Also [#7 (unverified)].\n"
    );

    let full = env
        .cmd()
        .args(["ask", "What is open?", "--sources"])
        .output()
        .unwrap();
    assert!(full.status.success(), "{full:?}");
    let shown = String::from_utf8_lossy(&full.stdout);
    let task = env
        .export()
        .into_iter()
        .find(|task| task["status"] == "pending")
        .unwrap();
    let uuid = task["uuid"].as_str().unwrap();
    assert!(shown.contains("Sources\n  #1  Send the draft\n"), "{shown}");
    assert!(shown.contains(&format!("uuid {uuid}")), "{shown}");
    assert!(shown.contains("#7 is not among the tasks sent"), "{shown}");
    assert!(
        shown.contains("Searched 1 of 1 open tasks, 0 of 0 completed in the last 30 days and 1 of 1 findings in paper.ablation."),
        "{shown}"
    );
    assert!(!shown.contains('\u{1b}'), "{shown:?}");
}

/// An embeddings server whose vector is `[1, 0]` for a text about tokenizers or BPE and
/// `[0, 1]` for anything else.
async fn embedding_server(llm: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(|request: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let data: Vec<Value> = body["input"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(index, text)| {
                    let text = text.as_str().unwrap();
                    let close = text.contains("tokenizer") || text.contains("BPE");
                    let vector = if close { [1.0, 0.0] } else { [0.0, 1.0] };
                    json!({"index": index, "embedding": vector})
                })
                .collect();
            ResponseTemplate::new(200).set_body_json(json!({"data": data}))
        })
        .mount(llm)
        .await;
}

/// Sixty long open tasks and forty findings in `paper.ablation`, the oldest of which, sharing
/// no keyword with the question, is the one that answers it.
fn crowded_env(llm: &MockServer) -> IsolatedEnv {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &format!("{}/v1", llm.uri()),
    );
    let filler = "pending work item with a long description ".repeat(3);
    let mut tasks: Vec<Value> = (0..60)
        .map(|n| {
            json!({"uuid": format!("00000000-0000-4000-8000-{n:012}"),
                   "description": format!("Task {n}: {filler}"), "status": "pending",
                   "project": "paper.ablation", "entry": "20261201T090000Z"})
        })
        .collect();
    tasks.push(json!({"uuid": "20000000-0000-4000-8000-000000000000",
        "description": "Kept v1 because of BPE merges", "status": "completed",
        "project": "paper.ablation", "tags": ["finding"],
        "entry": "20261101T090000Z", "end": "20261101T090000Z"}));
    for n in 0..40 {
        tasks.push(json!({"uuid": format!("10000000-0000-4000-8000-{n:012}"),
            "description": format!("Finding {n}: {filler}"), "status": "completed",
            "project": "paper.ablation", "tags": ["finding"],
            "entry": "20261210T090000Z", "end": format!("20261210T09{n:02}00Z")}));
    }
    env.import_tasks(&tasks);
    env
}

fn ask_json(env: &IsolatedEnv, extra_env: &[(&str, &str)]) -> Value {
    let mut cmd = env.cmd();
    cmd.args(["ask", "Why did we drop the old tokenizer?", "--json"])
        .env("TASKVOICE_ASK_CONTEXT_CHARS", "4000");
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

async fn requests_to(server: &MockServer, endpoint: &str) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path() == endpoint)
        .map(|request| String::from_utf8_lossy(&request.body).into_owned())
        .collect()
}

/// FEAT-31: with `llm.embedding_model` set and more tasks than fit, `ask` sends the one closest
/// in meaning although it shares no keyword with the question. Off, it sends nothing to
/// `/embeddings`; when everything fits, or the embeddings fail, it works as before.
#[tokio::test(flavor = "multi_thread")]
async fn semantic_search_sends_the_task_closest_in_meaning_and_is_never_required() {
    if !task_installed() {
        return;
    }
    let llm = answering("It was kept because of BPE merges.").await;
    let env = crowded_env(&llm);
    let model = [("TASKVOICE_LLM_EMBEDDING_MODEL", "embedder")];

    // Off (the default): keywords only, and nothing goes to the embeddings endpoint.
    let answer = ask_json(&env, &[]);
    assert_eq!(answer["retrieval"], "keywords");
    assert!(answer["finding_count"].as_u64().unwrap() < 41, "{answer}");
    let chats = requests_to(&llm, "/v1/chat/completions").await;
    assert!(!chats[0].contains("BPE merges"));
    assert!(requests_to(&llm, "/v1/embeddings").await.is_empty());

    // Set up but failing: the same answer by keywords, with a note.
    let failing = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_reply("By keywords.")))
        .mount(&failing)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(ResponseTemplate::new(404).set_body_string("PRIVATE no such model"))
        .mount(&failing)
        .await;
    let url = format!("{}/v1", failing.uri());
    let answer = ask_json(&env, &[model[0], ("TASKVOICE_LLM_BASE_URL", &url)]);
    assert_eq!(answer["retrieval"], "keywords");
    let note = answer["retrieval_note"].as_str().unwrap();
    assert!(note.contains("semantic search failed"), "{note}");
    assert!(
        note.contains("`embedder`") && !note.contains("PRIVATE"),
        "{note}"
    );
    assert!(!env.state_dir.join("embeddings.bin").exists());

    // Working: the finding about BPE merges is sent and the vectors are cached.
    embedding_server(&llm).await;
    let answer = ask_json(&env, &model);
    assert_eq!(answer["retrieval"], "embeddings", "{answer}");
    let chats = requests_to(&llm, "/v1/chat/completions").await;
    assert!(chats.last().unwrap().contains("BPE merges"));
    let embeddings = requests_to(&llm, "/v1/embeddings").await;
    assert_eq!(
        embeddings.len(),
        2,
        "the question and 101 texts, 64 per request"
    );
    assert!(embeddings[0].contains("\"model\":\"embedder\""));
    assert!(embeddings[0].contains("Why did we drop the old tokenizer?"));
    let cache = env.state_dir.join("embeddings.bin");
    let stored = std::fs::read(&cache).unwrap();
    assert!(!String::from_utf8_lossy(&stored).contains("BPE"));

    // A second question needs only its own vector.
    ask_json(&env, &model);
    let embeddings = requests_to(&llm, "/v1/embeddings").await;
    assert_eq!(embeddings.len(), 3);
    assert!(!embeddings[2].contains("BPE"));

    // When everything fits, nothing is chosen and nothing is embedded.
    let answer = ask_json(&env, &[model[0], ("TASKVOICE_ASK_CONTEXT_CHARS", "100000")]);
    assert_eq!(answer["retrieval"], "everything");
    assert_eq!(requests_to(&llm, "/v1/embeddings").await.len(), 3);
}
