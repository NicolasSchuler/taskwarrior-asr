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
    let env = IsolatedEnv::new("http://127.0.0.1:9/v1", &format!("{}/v1", llm.uri()));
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
