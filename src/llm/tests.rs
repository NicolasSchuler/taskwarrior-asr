use super::meeting::MEETING_DIRECT_MAX_CHARS;
use super::validation::validate_map_segment_reply;
use super::*;
use crate::config::LlmConfig;
use crate::domain::{ItemKind, Priority};
use serde_json::{Value, json};
use std::time::Duration;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[test]
fn extract_json_strips_think_blocks_fences_and_handles_tags_null_and_arrays() {
    let raw = r#"<think>Let me parse the deadline: Friday is 2026-12-11.</think>
Here is the structured output:
```json
{
  "items": [
    {
      "kind": "todo",
      "description": "Run cosine warmup ablation",
      "project": null,
      "due": "2026-12-11",
      "wait": "2026-12-08",
      "priority": "H",
      "tags": null
    }
  ]
}
```
Hope that helps!"#;

    let items = parse_and_validate_items(raw, "23:59:59").unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].kind, ItemKind::Todo);
    assert_eq!(items[0].description, "Run cosine warmup ablation");
    assert_eq!(items[0].due.as_deref(), Some("2026-12-11T23:59:59"));
    assert_eq!(items[0].wait.as_deref(), Some("2026-12-08T09:00:00"));
    assert_eq!(items[0].priority, Some(Priority::H));
    assert!(items[0].tags.is_empty());

    // Top-level array & voice `done` mutation also parse cleanly.
    let arr = r##"[{"kind":"done","target":"#12","description":"Converged at 0.31"}]"##;
    let done_items = parse_and_validate_items(arr, "23:59:59").unwrap();
    assert_eq!(done_items[0].kind, ItemKind::Complete);
    assert_eq!(done_items[0].target.as_deref(), Some("12"));
}

#[test]
fn clean_json_preserves_literal_think_tag_inside_description() {
    let clean =
        r#"{"items":[{"kind":"todo","description":"Fix <think> parser edge case","tags":[]}]}"#;
    let items = parse_and_validate_items(clean, "23:59:59").unwrap();
    assert_eq!(items[0].description, "Fix <think> parser edge case");
}

#[test]
fn validation_rejects_a_bad_due_date_and_a_change_without_a_task() {
    // Nothing to save is a valid answer; what to do with it is up to the caller.
    assert!(
        parse_and_validate_items(r#"{"items": []}"#, "23:59:59")
            .unwrap()
            .is_empty()
    );
    assert!(
        parse_and_validate_items(
            r#"{"items": [{"kind":"todo","description":"Test","due":"next Friday"}]}"#,
            "23:59:59"
        )
        .is_err()
    );
    let err = parse_and_validate_items(
        r#"{"items": [{"kind":"done","description":"Missing target"}]}"#,
        "23:59:59",
    )
    .unwrap_err()
    .to_string();
    // The kind as the prompt names it, not Rust's `Complete`.
    assert!(
        err.ends_with("item[0].target is required for `done`"),
        "{err}"
    );
}

#[test]
fn a_delete_request_never_becomes_an_item_and_an_unknown_kind_is_rejected() {
    let payload =
        |kind| format!(r#"{{"items": [{{"kind":"{kind}","description":"x","target":"1"}}]}}"#);
    assert!(
        parse_and_validate_items(&payload("delete"), "23:59:59")
            .unwrap()
            .is_empty()
    );
    let err = parse_and_validate_items(&payload("snooze"), "23:59:59").unwrap_err();
    assert_eq!(
        err.to_string(),
        "the language model's reply was not usable: item[0].kind is invalid \
         (expected todo, finding, done, update, annotate, start, or stop)"
    );
}

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The system prompts fill in their kind lists from `ItemKind`. For today's kinds the result is
/// byte for byte the text that was written out by hand before (these are the SHA-256 digests of
/// that text), so servers that cache the prompt prefix and the model see no change. Changing a
/// prompt on purpose means updating its digest here: the current digests include the rule that
/// keeps descriptions in the language of the input, the capture prompt the rules for a delete
/// request and for words without a task, and the meeting prompt the rule that starts a decision
/// with the recording time the transcript marks, the `speakers` that name speaker labels after
/// attendees, and the owner that starts another person's task.
#[test]
fn the_system_prompts_built_from_the_kinds_are_unchanged() {
    use super::prompt::{STATIC_MEETING_SYSTEM_PROMPT, STATIC_STRUCTURING_SYSTEM_PROMPT};
    for prompt in [
        &*STATIC_STRUCTURING_SYSTEM_PROMPT,
        &*STATIC_MEETING_SYSTEM_PROMPT,
    ] {
        assert!(prompt.contains(
            r#"      "kind": "todo" | "finding" | "done" | "update" | "annotate" | "start" | "stop","#
        ));
        assert!(prompt.contains(
            r#"      "target": "existing task #ID or UUID ONLY for done/update/annotate/start/stop, else null","#
        ));
        assert!(!prompt.contains("{KIND_UNION}") && !prompt.contains("{TARGETING_KINDS}"));
    }
    assert_eq!(
        sha256_hex(&STATIC_STRUCTURING_SYSTEM_PROMPT),
        "78246b6249f2497aef8ed20fd6714d84c0380522c6b81b7a559f63c76dace3b3"
    );
    assert_eq!(
        sha256_hex(&STATIC_MEETING_SYSTEM_PROMPT),
        "e541d6f33f62deeee1c1bc00d9c6f7c72aaa02b294a77367a05b0e9a6af10ea6"
    );
}

/// The rules in each system prompt are prose and stay hand-written, so check that they still
/// name every kind, and that the "ONLY when ... existing task" rule names exactly the kinds that
/// need a target.
#[test]
fn the_prompt_rules_name_every_kind() {
    use super::prompt::{STATIC_MEETING_SYSTEM_PROMPT, STATIC_STRUCTURING_SYSTEM_PROMPT};
    for prompt in [
        &*STATIC_STRUCTURING_SYSTEM_PROMPT,
        &*STATIC_MEETING_SYSTEM_PROMPT,
    ] {
        let (_, rules) = prompt.split_once("\nRules:\n").unwrap();
        for kind in ItemKind::ALL {
            assert!(
                rules.contains(&format!("\"{}\"", kind.prompt_name())),
                "{kind:?}"
            );
        }
        let targeting_rule = rules
            .lines()
            .find(|line| line.contains(" ONLY when "))
            .unwrap();
        for kind in ItemKind::ALL {
            assert_eq!(
                targeting_rule.contains(&format!("\"{}\"", kind.prompt_name())),
                kind.targets_existing(),
                "{kind:?}"
            );
        }
    }
}

/// Every name, prompt name and alias a reply may use is accepted, in any case, as its kind.
#[test]
fn every_kind_spelling_is_accepted() {
    for kind in ItemKind::ALL {
        let spellings = [kind.as_str(), kind.prompt_name()]
            .into_iter()
            .chain(kind.aliases().iter().copied());
        for spelling in spellings {
            let target = if kind.targets_existing() {
                r#","target":"1""#
            } else {
                ""
            };
            let payload = format!(
                r#"{{"items": [{{"kind":" {} ","description":"x"{target}}}]}}"#,
                spelling.to_uppercase()
            );
            let items = parse_and_validate_items(&payload, "23:59:59").unwrap();
            assert_eq!(items[0].kind, kind, "{spelling}");
        }
    }
}

fn open_task(id: u64, uuid: &str, description: &str) -> TwTask {
    TwTask {
        id: Some(id),
        uuid: uuid.into(),
        description: description.into(),
        status: "pending".into(),
        project: None,
        due: None,
        wait: None,
        scheduled: None,
        start: None,
        entry: None,
        end: None,
        modified: None,
        priority: None,
        tags: vec![],
        annotations: vec![],
        depends: vec![],
        urgency: None,
        ..Default::default()
    }
}

#[test]
fn llm_items_with_slightly_wrong_scalar_types_are_accepted_or_rejected_by_field() {
    let uuid = "22222222-2222-4222-8222-222222222222";
    let open_tasks = vec![open_task(12, uuid, "Benchmark RoPE")];

    // Harmless variations a small model produces: each must parse to the intended item.
    let accepted: &[(&str, &str)] = &[
        (
            "numeric target id",
            r#"{"items":[{"kind":"done","target":12,"description":"Benchmark RoPE"}]}"#,
        ),
        (
            "null description on a mutation",
            r#"{"items":[{"kind":"done","target":"12","description":null}]}"#,
        ),
        (
            "single string where a tag list is expected",
            r#"{"items":[{"kind":"todo","description":"Write intro","tags":"paper"}]}"#,
        ),
        (
            "top-level array with numeric target",
            r#"[{"kind":"start","target":12,"description":null,"tags":null}]"#,
        ),
    ];
    for (case, payload) in accepted {
        let items = parse_and_validate_items_in_snapshot(payload, "23:59:59", &open_tasks)
            .unwrap_or_else(|e| panic!("{case}: {e}"));
        assert_eq!(items.len(), 1, "{case}");
        if items[0].kind != ItemKind::Todo {
            assert_eq!(items[0].target.as_deref(), Some(uuid), "{case}");
        } else {
            assert_eq!(items[0].tags, vec!["paper".to_string()], "{case}");
        }
    }

    // Still-invalid input is rejected with an error naming the item index and field, so the
    // repair request can tell the model exactly what to fix.
    let rejected: &[(&str, &str, &str)] = &[
        (
            "numeric priority",
            r#"{"items":[{"kind":"todo","description":"a"},{"kind":"todo","description":"b","priority":1}]}"#,
            "item[1].priority",
        ),
        (
            "list of numbers as tags",
            r#"{"items":[{"kind":"todo","description":"a","tags":["ok",3]}]}"#,
            "item[0].tags[1]",
        ),
        (
            "object as description",
            r#"{"items":[{"kind":"todo","description":{"text":"a"}}]}"#,
            "item[0].description",
        ),
        (
            "fractional target",
            r#"{"items":[{"kind":"done","target":12.5,"description":"a"}]}"#,
            "item[0].target",
        ),
        (
            "missing kind",
            r#"{"items":[{"description":"a"}]}"#,
            "item[0].kind",
        ),
        (
            "numeric target outside the snapshot",
            r#"{"items":[{"kind":"done","target":999,"description":"a"}]}"#,
            "item[0].target is not in workspace.open_tasks",
        ),
    ];
    for (case, payload, expected) in rejected {
        let err = parse_and_validate_items_in_snapshot(payload, "23:59:59", &open_tasks)
            .expect_err(case)
            .to_string();
        assert!(err.contains(expected), "{case}: {err}");
    }
}

#[test]
fn meeting_payload_with_slightly_wrong_types_is_accepted_or_rejected_by_field() {
    let uuid = "33333333-3333-4333-8333-333333333333";
    let open_tasks = vec![open_task(4, uuid, "Ship release")];

    let analysis = parse_and_validate_meeting_analysis_in_snapshot(
        r#"{"title":null,"summary":"Shipped.","key_decisions":"Ship Friday","open_questions":null,
                "discussion_topics":[{"topic":"Release","bullets":"All green"}],
                "items":[{"kind":"done","target":4,"description":null,"tags":"release"}]}"#,
        "23:59:59",
        None,
        &open_tasks,
    )
    .unwrap();
    assert_eq!(analysis.title, "Meeting Notes");
    assert_eq!(analysis.key_decisions, vec!["Ship Friday".to_string()]);
    assert!(analysis.open_questions.is_empty());
    assert_eq!(analysis.discussion_topics[0].bullets, vec!["All green"]);
    assert_eq!(analysis.items[0].target.as_deref(), Some(uuid));

    let err = parse_and_validate_meeting_analysis_in_snapshot(
        r#"{"summary":"x","key_decisions":["ok",{"a":1}],"items":[]}"#,
        "23:59:59",
        None,
        &open_tasks,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("key_decisions[1]"), "{err}");

    let err = parse_and_validate_meeting_analysis_in_snapshot(
        r#"{"summary":"x","items":[{"kind":"todo","description":"a","priority":2}]}"#,
        "23:59:59",
        None,
        &open_tasks,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("item[0].priority"), "{err}");

    assert!(
            validate_map_segment_reply(
                r#"{"segment_summary":"Discussed launch.","key_decisions":"Ship Friday","candidate_actions":null}"#
            )
            .is_ok()
        );
}

#[tokio::test]
async fn structure_retries_once_on_malformed_json_and_injects_glossary() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("FlashAttention"))
            .and(body_string_contains("calendar_14d"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "message": {
                        "content": "{\"items\":[{\"kind\":\"todo\",\"description\":\"Benchmark FlashAttention\",\"due\":\"by Friday\"}]}"
                    }
                }],
                "usage": {"prompt_tokens": 120, "completion_tokens": 30}
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

    Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("failed validation"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "message": {
                        "content": "```json\n{\"items\":[{\"kind\":\"todo\",\"description\":\"Benchmark FlashAttention\",\"due\":\"2026-12-11\",\"priority\":\"M\",\"tags\":[\"perf\"]}]}\n```"
                    }
                }],
                "usage": {"prompt_tokens": 180, "completion_tokens": 40}
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

    let client = LlmClient::new(LlmConfig {
        base_url: format!("{}/v1", server.uri()),
        model: "qwen3".into(),
        ..Default::default()
    })
    .unwrap();

    let ctx = WorkspaceSnapshot {
        active_project: Some("my-paper".into()),
        vocabulary: vec!["FlashAttention".into()],
        ..Default::default()
    };

    let outcome = client
        .structure_with_fallback("benchmark flash attention by friday", &ctx)
        .await;

    match outcome {
        StructureOutcome::Structured {
            items,
            repaired,
            usage,
            ..
        } => {
            assert!(repaired);
            assert_eq!(usage.completion_tokens, Some(70));
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].description, "Benchmark FlashAttention");
            assert_eq!(items[0].due.as_deref(), Some("2026-12-11T23:59:59"));
        }
        StructureOutcome::Fallback { warning, .. } => {
            panic!("expected repaired success, got fallback: {warning}");
        }
    }
}

#[tokio::test]
async fn structure_falls_back_gracefully_when_llm_unreachable_or_broken() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(503).set_body_string("overloaded"))
        .mount(&server)
        .await;

    let client = LlmClient::new(LlmConfig {
        base_url: format!("{}/v1", server.uri()),
        model: "qwen3".into(),
        ..Default::default()
    })
    .unwrap()
    .with_retry_policy(crate::http::tests::FAST_RETRIES);

    let ctx = WorkspaceSnapshot {
        active_project: Some("demo".into()),
        ..Default::default()
    };
    let outcome = client
        .structure_with_fallback("Don't lose this spoken thought", &ctx)
        .await;

    match outcome {
        StructureOutcome::Fallback { items, warning, .. } => {
            assert!(warning.contains("503"));
            assert!(warning.contains("(after 3 attempts)"), "{warning}");
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].kind, ItemKind::Todo);
            assert_eq!(items[0].description, "Don't lose this spoken thought");
            assert_eq!(items[0].project.as_deref(), Some("demo"));
        }
        StructureOutcome::Structured { .. } => panic!("expected fallback"),
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

fn chat_reply(content: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "choices": [{"message": {"content": content}}]
    }))
}

fn fast_llm_client(server: &MockServer) -> LlmClient {
    LlmClient::new(LlmConfig {
        base_url: format!("{}/v1", server.uri()),
        model: "qwen3".into(),
        ..Default::default()
    })
    .unwrap()
    .with_retry_policy(crate::http::tests::FAST_RETRIES)
}

fn snapshot_with_extra_task(limit: usize) -> WorkspaceSnapshot {
    WorkspaceSnapshot {
        open_tasks: (1..=limit + 1)
            .map(|id| {
                open_task(
                    id as u64,
                    &format!("11111111-1111-4111-8111-{id:012}"),
                    if id > limit { "outside" } else { "inside" },
                )
            })
            .collect(),
        ..Default::default()
    }
}

async fn assert_selection_on_both_attempts(server: &MockServer, limit: usize) {
    let requests = server.received_requests().await.unwrap();
    let attempted = &requests[requests.len() - 2..];
    for (i, request) in attempted.iter().enumerate() {
        let body: Value = request.body_json().unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2 + i * 2);
        let prompt = messages[1]["content"].as_str().unwrap();
        let data: Value = serde_json::from_str(prompt.lines().nth(1).unwrap()).unwrap();
        let tasks = data.get("workspace").unwrap_or(&data)["open_tasks"]
            .as_array()
            .unwrap();
        assert_eq!(tasks.len(), limit);
        assert!(tasks.iter().all(|task| task["description"] == "inside"));
    }
}

#[tokio::test]
async fn capture_rejects_the_first_omitted_task_even_on_repair() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(chat_reply(r#"{"items":[{"kind":"done","target":16}]}"#))
        .expect(2)
        .mount(&server)
        .await;
    let ctx = snapshot_with_extra_task(15);
    let result = fast_llm_client(&server)
        .structure_with_fallback("finish", &ctx)
        .await;
    assert!(matches!(result, StructureOutcome::Fallback { .. }));
    assert_selection_on_both_attempts(&server, 15).await;
}

#[tokio::test]
async fn capture_can_target_a_selected_task_beyond_the_first_page_by_id() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(chat_reply(r#"{"items":[{"kind":"done","target":16}]}"#))
        .expect(1)
        .mount(&server)
        .await;
    let ctx = snapshot_with_extra_task(15);
    let result = fast_llm_client(&server)
        .structure_with_fallback("finish outside", &ctx)
        .await;
    assert_eq!(
        result.items()[0].target.as_deref(),
        Some(ctx.open_tasks[15].uuid.as_str())
    );
}

#[tokio::test]
async fn a_meeting_keeps_its_summary_when_a_task_outside_the_list_is_named_twice() {
    let ctx = snapshot_with_extra_task(25);
    for transcript in [String::from("finish"), "finish outside ".repeat(2500)] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("Segment "))
            .and(body_string_contains(" of 2 (attendees"))
            .respond_with(chat_reply(r#"{"segment_summary":"finish"}"#))
            .expect(if transcript.len() > MEETING_DIRECT_MAX_CHARS {
                2
            } else {
                0
            })
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_string_contains("Meeting transcript:"))
            .respond_with(chat_reply(
                r#"{"summary":"result","items":[{"kind":"done","target":26}]}"#,
            ))
            .expect(2)
            .mount(&server)
            .await;
        let result = fast_llm_client(&server)
            .analyze_meeting_with_fallback(&transcript, &MeetingAnalysisContext::default(), &ctx)
            .await;
        let MeetingAnalysisOutcome::Analyzed { analysis, .. } = result else {
            panic!("one unusable item must not cost the summary: {result:?}");
        };
        assert_eq!(analysis.summary, "result");
        assert!(analysis.items.is_empty());
        assert_eq!(
            analysis.left_out[0].reason,
            crate::domain::LeftOutReason::NoOpenTask
        );
        assert_selection_on_both_attempts(&server, 25).await;
    }
}

#[tokio::test]
async fn a_reasoning_only_question_reply_is_an_error() {
    for response in ["   ", " <think>private</think> ", "<think>unfinished"] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(chat_reply(response))
            .mount(&server)
            .await;
        let result = fast_llm_client(&server)
            .answer_question(AnswerPrompt {
                question: "hello",
                context_json: "[]",
                scope_label: "all",
                now: Local::now(),
            })
            .await;
        assert!(matches!(result, Err(LlmError::InvalidSchema(_))));
    }
}

#[test]
fn schema_diagnostics_name_fields_without_repeating_values() {
    for field in ["kind", "priority", "target", "due", "wait"] {
        let mut item = json!({"kind":"todo","description":"item"});
        item[field] = json!("PRIVATE\u{1b}[31m");
        let err = parse_and_validate_items(&json!({"items":[item]}).to_string(), "23:59:59")
            .unwrap_err()
            .to_string();
        assert!(err.contains(field), "{err}");
        assert!(
            !err.contains("PRIVATE") && !err.chars().any(char::is_control),
            "{err:?}"
        );
    }
}

#[tokio::test]
async fn failed_repair_keeps_usage_and_excludes_private_data_from_the_warning() {
    let server = MockServer::start().await;
    for (reply, count) in [(r#"{"items":[{"kind":"PRIVATE"}]}"#, 5), ("", 7)] {
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices":[{"message":{"content":reply}}],
                "usage":{"prompt_tokens":count},
            })))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }
    let outcome = fast_llm_client(&server)
        .structure_with_fallback("PRIVATE transcript", &WorkspaceSnapshot::default())
        .await;
    let StructureOutcome::Fallback {
        items,
        warning,
        usage,
        error,
        ..
    } = outcome
    else {
        panic!("expected fallback after failed repair");
    };
    assert_eq!(usage.prompt_tokens, Some(12));
    assert_eq!(usage.completion_tokens, None);
    assert_eq!(items[0].description, "PRIVATE transcript");
    assert!(!warning.contains("PRIVATE"));
    assert!(matches!(error, LlmError::InvalidSchema(_)), "{error:?}");
    assert_eq!(
        error.summary(),
        "The language model's reply could not be used"
    );
}

#[test]
fn model_error_summaries_are_one_short_line_without_paths_or_provider_text() {
    let cases = [
        (
            LlmError::ConnectionFailed {
                url: "http://127.0.0.1:9".into(),
                failure: crate::http::ConnectFailure::Refused { local: true },
                details: "connection refused".into(),
                attempts: 2,
            },
            "The language model is not reachable (127.0.0.1:9)",
        ),
        (
            LlmError::Unauthorized {
                hint: "PRIVATE key source".into(),
            },
            "The language model rejected the API key",
        ),
        (
            LlmError::Timeout {
                url: "https://api.example.com".into(),
                timeout_secs: 30,
            },
            "The language model did not answer within 30s",
        ),
        (
            LlmError::NotFound {
                url: "https://api.example.com".into(),
                model: "qwen3".into(),
            },
            "The server has no language model `qwen3`",
        ),
        (
            LlmError::HttpStatus {
                status: 500,
                url: "https://api.example.com".into(),
                body: "PRIVATE".into(),
                attempts: 3,
            },
            "The language model's server had an error (HTTP 500)",
        ),
        (
            LlmError::HttpStatus {
                status: 429,
                url: "https://api.example.com".into(),
                body: "PRIVATE".into(),
                attempts: 3,
            },
            "The language model's server gets too many requests",
        ),
    ];
    for (error, summary) in cases {
        assert_eq!(error.summary(), summary);
    }
}

#[tokio::test]
async fn doctor_and_malformed_envelope_errors_never_quote_model_responses() {
    for response in [
        chat_reply(r#"{"ok":false,"note":"PRIVATE"}"#),
        ResponseTemplate::new(200).set_body_json(json!({"choices":"PRIVATE"})),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(response)
            .mount(&server)
            .await;
        let err = fast_llm_client(&server).doctor_check().await.unwrap_err();
        assert!(!err.to_string().contains("PRIVATE"), "{err}");
    }
}

#[tokio::test]
async fn one_transient_llm_failure_is_retried_instead_of_falling_back() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(503).set_body_string("swapping model"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(chat_reply(
            r#"{"items":[{"kind":"todo","description":"Email the reviewers"}]}"#,
        ))
        .mount(&server)
        .await;

    let outcome = fast_llm_client(&server)
        .structure_with_fallback("email the reviewers", &WorkspaceSnapshot::default())
        .await;
    match outcome {
        StructureOutcome::Structured {
            items, repaired, ..
        } => {
            assert!(!repaired);
            assert_eq!(items[0].description, "Email the reviewers");
        }
        StructureOutcome::Fallback { warning, .. } => panic!("fell back: {warning}"),
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn llm_rejected_credentials_are_attempted_once() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    let err = fast_llm_client(&server)
        .answer_question(AnswerPrompt {
            question: "what is due?",
            context_json: "[]",
            scope_label: "all",
            now: Local::now(),
        })
        .await
        .unwrap_err();
    assert!(matches!(err, LlmError::Unauthorized { .. }), "{err}");
    // The message covers the 403 it got, not only 401.
    assert!(err.to_string().contains("(HTTP 401/403)"), "{err}");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn an_error_body_cannot_carry_escape_sequences_or_control_characters_into_the_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_string("\x1b[31mbad\x07 request\x1b]0;owned\x07\r\nline\x00two\x1b[0m"),
        )
        .mount(&server)
        .await;
    let err = fast_llm_client(&server)
        .answer_question(AnswerPrompt {
            question: "what is due?",
            context_json: "[]",
            scope_label: "all",
            now: Local::now(),
        })
        .await
        .unwrap_err();
    let LlmError::HttpStatus { status, body, .. } = &err else {
        panic!("{err}");
    };
    assert_eq!(*status, 400);
    // Do not repeat server text, even when it would be safe for a terminal.
    assert_eq!(body, "response body omitted");
    let text = err.to_string();
    assert!(!text.chars().any(char::is_control), "{text:?}");
    assert!(!text.contains("bad") && !text.contains("owned"), "{text:?}");
}

#[tokio::test]
async fn llm_retry_waits_as_long_as_retry_after_asks() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "1"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(chat_reply("Nothing is due."))
        .mount(&server)
        .await;

    let started = std::time::Instant::now();
    let (answer, _) = fast_llm_client(&server)
        .answer_question(AnswerPrompt {
            question: "what is due?",
            context_json: "[]",
            scope_label: "all",
            now: Local::now(),
        })
        .await
        .unwrap();
    assert_eq!(answer, "Nothing is due.");
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_secs(1), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
}

#[tokio::test]
async fn repair_request_names_the_item_and_field_that_failed() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("failed validation"))
        .respond_with(chat_reply(
            r#"{"items":[{"kind":"todo","description":"Run eval","priority":"H"}]}"#,
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(chat_reply(
            r#"{"items":[{"kind":"todo","description":"Run eval","priority":1}]}"#,
        ))
        .up_to_n_times(1)
        .mount(&server)
        .await;

    let outcome = fast_llm_client(&server)
        .structure_with_fallback("run eval, high priority", &WorkspaceSnapshot::default())
        .await;
    assert!(matches!(
        outcome,
        StructureOutcome::Structured { repaired: true, .. }
    ));
    let requests = server.received_requests().await.unwrap();
    let repair = String::from_utf8_lossy(&requests[1].body);
    assert!(
        repair.contains(r#"item[0].priority must be \"H\", \"M\", \"L\" or null, got a number"#),
        "{repair}"
    );
}

#[test]
fn extract_json_handles_nested_braces_in_strings_and_unclosed_think() {
    let with_braces = r#"Preamble {"items":[{"kind":"todo","description":"Fix {foo: bar} parser \"quoted\" bug","due":null,"priority":null,"tags":[]}]} trailing"#;
    let items = parse_and_validate_items(with_braces, "23:59:59").unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].description, "Fix {foo: bar} parser \"quoted\" bug");

    assert_eq!(strip_think_blocks("ok<think>unclosed reasoning"), "ok");
}

#[tokio::test]
async fn doctor_check_requires_ok_true_and_reports_401_404() {
    let s_false = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content": "{\"ok\": false}"}}]
        })))
        .mount(&s_false)
        .await;
    let c_false = LlmClient::new(LlmConfig {
        base_url: format!("{}/v1", s_false.uri()),
        ..Default::default()
    })
    .unwrap();
    assert!(matches!(
        c_false.doctor_check().await.unwrap_err(),
        LlmError::InvalidSchema(_)
    ));

    let s401 = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&s401)
        .await;
    let c401 = LlmClient::new(LlmConfig {
        base_url: format!("{}/v1", s401.uri()),
        api_key_env: Some("MY_LLM_SECRET".into()),
        ..Default::default()
    })
    .unwrap();
    let e401 = c401.doctor_check().await.unwrap_err();
    assert!(matches!(e401, LlmError::Unauthorized { .. }));
    assert!(e401.to_string().contains("MY_LLM_SECRET"));

    let s404 = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&s404)
        .await;
    let c404 = LlmClient::new(LlmConfig {
        base_url: format!("{}/v1", s404.uri()),
        ..Default::default()
    })
    .unwrap();
    assert!(matches!(
        c404.doctor_check().await.unwrap_err(),
        LlmError::NotFound { .. }
    ));
}

#[tokio::test]
async fn disable_thinking_and_reasoning_effort_only_serialize_when_configured() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("\"enable_thinking\":false"))
        .and(body_string_contains("\"reasoning_effort\":\"none\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content": "{\"ok\": true}"}}]
        })))
        .mount(&server)
        .await;

    let client = LlmClient::new(LlmConfig {
        base_url: format!("{}/v1", server.uri()),
        model: "qwen4".into(),
        disable_thinking: true,
        reasoning_effort: Some("none".into()),
        ..Default::default()
    })
    .unwrap();
    assert!(client.doctor_check().await.is_ok());
}

#[tokio::test]
async fn meeting_analysis_validates_repairs_and_supports_empty_items() {
    let server = MockServer::start().await;

    // First call returns invalid due date, triggering one targeted repair retry.
    Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("Alice"))
            .and(body_string_contains("lr schedule"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "message": {
                        "content": r#"{"title":"Sync","summary":"Aligned on roadmap.","key_decisions":["Use RoPE"],"discussion_topics":[],"open_questions":[],"items":[{"kind":"todo","description":"[Alice] Run eval","due":"next Friday"}]}"#
                    }
                }],
                "usage": {"prompt_tokens": 200, "completion_tokens": 50}
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

    Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("failed validation"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "message": {
                        "content": r#"{"title":"ML Roadmap Sync","summary":"Aligned on RoPE and Friday eval.","key_decisions":["Adopt RoPE across all 7B models"],"discussion_topics":[{"topic":"LR Schedule","bullets":["Cosine decay stabilized training"]}],"open_questions":["Need H100 quota confirmation"],"items":[{"kind":"todo","description":"[Alice] Run 7B RoPE eval","due":"2026-12-11","priority":"H","tags":["eval"]},{"kind":"finding","description":"Cosine decay eliminated loss spikes","tags":["opt"]}]}"#
                    }
                }],
                "usage": {"prompt_tokens": 260, "completion_tokens": 90}
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

    let client = LlmClient::new(LlmConfig {
        base_url: format!("{}/v1", server.uri()),
        model: "qwen3".into(),
        ..Default::default()
    })
    .unwrap();

    let meeting_ctx = MeetingAnalysisContext {
        my_name: None,
        title_hint: None,
        attendees: vec!["Alice".into(), "Bob".into()],
        bookmarks: vec![MeetingBookmark {
            offset_secs: 95.0,
            note: Some("lr schedule".into()),
        }],
        duration_secs: Some(600.0),
    };
    let ws = WorkspaceSnapshot {
        active_project: Some("paper".into()),
        vocabulary: vec!["RoPE".into()],
        ..Default::default()
    };

    let outcome = client
        .analyze_meeting_with_fallback("Alice will run 7B RoPE eval by Friday.", &meeting_ctx, &ws)
        .await;

    match outcome {
        MeetingAnalysisOutcome::Analyzed {
            analysis,
            repaired,
            map_reduced,
            usage,
        } => {
            assert!(repaired);
            assert!(!map_reduced);
            assert_eq!(usage.completion_tokens, Some(140));
            assert_eq!(analysis.title, "ML Roadmap Sync");
            assert_eq!(analysis.key_decisions.len(), 1);
            assert_eq!(analysis.discussion_topics.len(), 1);
            assert_eq!(analysis.open_questions.len(), 1);
            assert_eq!(analysis.items.len(), 2);
            assert_eq!(
                analysis.items[0].due.as_deref(),
                Some("2026-12-11T23:59:59")
            );
        }
        MeetingAnalysisOutcome::Fallback { warning, .. } => {
            panic!("expected analyzed outcome, got fallback: {warning}");
        }
    }

    // Informational meetings with zero action items (`items: []`) are valid.
    let empty_ok = parse_and_validate_meeting_analysis(
        r#"{"title":"All Hands","summary":"Quarterly update with no tasks.","items":[]}"#,
        "23:59:59",
        None,
    )
    .unwrap();
    assert!(empty_ok.items.is_empty());
    assert_eq!(empty_ok.title, "All Hands");
}

#[tokio::test]
async fn meeting_analysis_map_reduces_very_long_transcripts() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("Segment 1 of"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "message": { "content": r#"{"segment_summary":"Discussed architecture.","key_decisions":["Use FlashAttention-3"],"discussion_topics":[],"open_questions":[],"candidate_actions":["Benchmark FA3"]}"# }
                }]
            })))
            .mount(&server)
            .await;

    Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("Segment 2 of"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "message": { "content": r#"{"segment_summary":"Discussed launch dates.","key_decisions":[],"discussion_topics":[],"open_questions":["GPU budget"],"candidate_actions":["Ship release Friday"]}"# }
                }]
            })))
            .mount(&server)
            .await;

    Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("Condensed chronological segment summaries"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "message": { "content": r#"{"title":"Long Architecture Review","summary":"Covered FlashAttention-3 and launch dates.","key_decisions":["Use FlashAttention-3"],"discussion_topics":[],"open_questions":["GPU budget"],"items":[{"kind":"todo","description":"Benchmark FlashAttention-3","due":null,"priority":"H","tags":[]}]}"# }
                }]
            })))
            .mount(&server)
            .await;

    let client = LlmClient::new(LlmConfig {
        base_url: format!("{}/v1", server.uri()),
        model: "qwen3".into(),
        ..Default::default()
    })
    .unwrap();

    // Build >32,000 char transcript to trigger map-reduce path.
    let line = "Alice and Bob discussed FlashAttention-3 benchmarks and launch milestones.\n";
    let huge = line.repeat(500);
    assert!(huge.len() > MEETING_DIRECT_MAX_CHARS);

    let outcome = client
        .analyze_meeting_with_fallback(
            &huge,
            &MeetingAnalysisContext::default(),
            &WorkspaceSnapshot::default(),
        )
        .await;
    match outcome {
        MeetingAnalysisOutcome::Analyzed {
            analysis,
            map_reduced,
            ..
        } => {
            assert!(map_reduced);
            assert_eq!(analysis.title, "Long Architecture Review");
            assert_eq!(analysis.items.len(), 1);
        }
        MeetingAnalysisOutcome::Fallback { warning, .. } => {
            panic!("expected map-reduce success, got fallback: {warning}");
        }
    }
}

#[test]
fn validate_items_in_snapshot_pins_uuid_rejects_out_of_scope_and_empty_update() {
    let uuid = "11111111-1111-4111-8111-111111111111";
    let snapshot = WorkspaceSnapshot {
        open_tasks: vec![TwTask {
            id: Some(7),
            uuid: uuid.into(),
            description: "Benchmark RoPE".into(),
            status: "pending".into(),
            project: Some("paper".into()),
            due: None,
            wait: None,
            scheduled: None,
            start: None,
            entry: None,
            end: None,
            modified: None,
            priority: None,
            tags: vec![],
            annotations: vec![],
            depends: vec![],
            urgency: None,
            ..Default::default()
        }],
        ..Default::default()
    };

    // Numeric ID #7 in scope is pinned to its canonical UUID.
    let pinned = parse_and_validate_items_in_snapshot(
        r#"{"items":[{"kind":"complete","target":"7","description":"Benchmark RoPE"}]}"#,
        &snapshot.default_due_time,
        &snapshot.open_tasks,
    )
    .unwrap();
    assert_eq!(pinned[0].target.as_deref(), Some(uuid));

    // Out-of-scope ID #999 (absent from open_tasks) must be rejected.
    let oos = parse_and_validate_items_in_snapshot(
        r#"{"items":[{"kind":"complete","target":"999","description":"Other project task"}]}"#,
        &snapshot.default_due_time,
        &snapshot.open_tasks,
    );
    assert!(oos.is_err());

    // An update that changes nothing must be rejected.
    let noop = parse_and_validate_items_in_snapshot(
        r#"{"items":[{"kind":"update","target":"7","description":""}]}"#,
        &snapshot.default_due_time,
        &snapshot.open_tasks,
    );
    assert!(noop.is_err());
}

#[tokio::test]
async fn map_reduce_retries_malformed_segment_and_splits_unspaced_cjk_safely() {
    let cjk = "研究会議の議事録と実験結果を詳しく確認する。".repeat(80);
    let segs = split_transcript_segments(&cjk, 600);
    assert!(segs.len() >= 2);
    for seg in &segs {
        assert!(seg.chars().count() <= 600);
    }

    let server = MockServer::start().await;
    // First map call returns invalid JSON; repair call returns valid segment JSON.
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("Segment 1 of"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{ "message": { "content": "NOT VALID JSON" } }]
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("failed JSON validation"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "message": { "content": r#"{"segment_summary":"Repaired segment 1.","key_decisions":["Use RoPE"],"discussion_topics":[],"open_questions":[],"candidate_actions":[]}"# }
                }]
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

    Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("Segment 2 of"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "message": { "content": r#"{"segment_summary":"Segment 2 ok.","key_decisions":[],"discussion_topics":[],"open_questions":[],"candidate_actions":[]}"# }
                }]
            })))
            .mount(&server)
            .await;

    Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("Condensed chronological segment summaries"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "message": { "content": r#"{"title":"Repaired Map-Reduce","summary":"Both segments succeeded.","key_decisions":["Use RoPE"],"discussion_topics":[],"open_questions":[],"items":[]}"# }
                }]
            })))
            .mount(&server)
            .await;

    let client = LlmClient::new(LlmConfig {
        base_url: format!("{}/v1", server.uri()),
        model: "qwen3".into(),
        ..Default::default()
    })
    .unwrap();

    let huge = "Alice and Bob reviewed experiment metrics and RoPE ablations.\n".repeat(600);
    let outcome = client
        .analyze_meeting_with_fallback(
            &huge,
            &MeetingAnalysisContext::default(),
            &WorkspaceSnapshot::default(),
        )
        .await;
    match outcome {
        MeetingAnalysisOutcome::Analyzed {
            analysis,
            map_reduced,
            repaired,
            ..
        } => {
            assert!(map_reduced && repaired);
            assert_eq!(analysis.title, "Repaired Map-Reduce");
        }
        MeetingAnalysisOutcome::Fallback { warning, .. } => {
            panic!("expected repaired map-reduce success, got fallback: {warning}");
        }
    }
}

#[test]
fn custom_instructions_included_in_structuring_and_meeting_prompts_only_when_set() {
    let base_ws = WorkspaceSnapshot::default();
    let plain_struct = LlmClient::build_structuring_user_prompt("run eval", &base_ws);
    assert!(!plain_struct.contains("Custom instructions:"));

    let plain_meeting = LlmClient::build_meeting_user_prompt(
        "Alice: let's ship",
        &MeetingAnalysisContext::default(),
        &base_ws,
    );
    assert!(!plain_meeting.contains("Custom instructions:"));

    let focused_ws = WorkspaceSnapshot {
        custom_instructions: Some("  Focus on GPU memory regressions  ".into()),
        ..Default::default()
    };
    let focused_struct = LlmClient::build_structuring_user_prompt("run eval", &focused_ws);
    assert!(
        focused_struct
            .contains("Custom instructions:\nFocus on GPU memory regressions\n\nUtterance")
    );

    let focused_meeting = LlmClient::build_meeting_user_prompt(
        "Alice: let's ship",
        &MeetingAnalysisContext::default(),
        &focused_ws,
    );
    assert!(
        focused_meeting.contains(
            "Custom instructions:\nFocus on GPU memory regressions\n\nMeeting transcript:"
        )
    );
}

/// Descriptions stay in the language of the input; a repository's `language` names another one
/// and reaches the model only as `workspace.language`.
#[test]
fn the_language_rule_is_static_and_the_repository_language_is_data() {
    use super::prompt::{STATIC_MEETING_SYSTEM_PROMPT, STATIC_STRUCTURING_SYSTEM_PROMPT};
    assert!(STATIC_STRUCTURING_SYSTEM_PROMPT.contains(
        "Write each description in the language of the utterance; do not translate it unless \
         workspace.language or the custom instructions name another language."
    ));
    assert!(STATIC_MEETING_SYSTEM_PROMPT.contains("in the language of the transcript"));

    let plain = LlmClient::build_structuring_user_prompt("Folien vorbereiten", &Default::default());
    assert!(!plain.contains("\"language\""), "{plain}");
    let german = WorkspaceSnapshot {
        language: Some("de".into()),
        ..Default::default()
    };
    let prompt = LlmClient::build_structuring_user_prompt("prepare the slides", &german);
    assert!(prompt.contains("\"language\":\"de\""), "{prompt}");
    let meeting = LlmClient::build_meeting_user_prompt(
        "Alice: let's ship",
        &MeetingAnalysisContext::default(),
        &german,
    );
    assert!(meeting.contains("\"language\":\"de\""), "{meeting}");
}

#[test]
fn invalid_model_project_requires_repair_without_echoing_its_value() {
    let bad = r#"{"items":[{"kind":"todo","description":"Example","project":"+++@"}]}"#;
    let err = parse_and_validate_items(bad, "23:59:59")
        .unwrap_err()
        .to_string();
    assert!(err.contains("project"));
    assert!(!err.contains("+++@"));
    let global = bad.replace("+++@", "");
    assert_eq!(
        parse_and_validate_items(&global, "23:59:59").unwrap()[0]
            .project
            .as_deref(),
        Some("")
    );
}

#[test]
fn extract_json_recovers_past_unmatched_open_delimiters_and_prefers_objects_over_arrays() {
    let with_unmatched = "Sure [here is the response:\n{\"items\":[{\"kind\":\"todo\",\"description\":\"Ship it\"}]}";
    assert_eq!(
        extract_json_object(with_unmatched).as_deref(),
        Some(r#"{"items":[{"kind":"todo","description":"Ship it"}]}"#)
    );
    let with_array_prefix =
        "Segment [1]:\n{\"segment_summary\":\"Discussed RoPE.\",\"key_decisions\":[]}";
    assert_eq!(
        extract_json_object(with_array_prefix).as_deref(),
        Some(r#"{"segment_summary":"Discussed RoPE.","key_decisions":[]}"#)
    );
}

fn question() -> AnswerPrompt<'static> {
    AnswerPrompt {
        question: "what is due?",
        context_json: "[]",
        scope_label: "all",
        now: Local::now(),
    }
}

/// A `text/event-stream` body of chat completion events, one per piece, then `[DONE]`.
fn sse_body(pieces: &[&str], done: bool) -> String {
    let mut body = String::from(": warming up\n\n");
    for piece in pieces {
        let event = json!({"choices": [{"delta": {"content": piece}, "finish_reason": null}]});
        body.push_str(&format!("data: {event}\n\n"));
    }
    if done {
        let last = json!({
            "choices": [{"delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 120, "completion_tokens": 9}
        });
        body.push_str(&format!("data: {last}\n\ndata: [DONE]\n\n"));
    }
    body
}

async fn streamed_answer(client: &LlmClient) -> (Result<(String, TokenUsage), LlmError>, String) {
    let mut shown = String::new();
    let result = client
        .answer_question_streaming(question(), &mut |piece| shown.push_str(piece))
        .await;
    (result, shown)
}

/// The answer is streamed; a reasoning block split over events never reaches the caller,
/// and `llm.extra_body` still goes with the request.
#[tokio::test]
async fn a_streamed_answer_arrives_in_pieces_without_its_reasoning() {
    let server = MockServer::start().await;
    let body = sse_body(
        &[
            "<thi",
            "nk>secret plan</th",
            "ink>\n- Send",
            " the draft",
            " `#3`\n",
        ],
        true,
    );
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(&server)
        .await;
    let client = LlmClient::new(LlmConfig {
        base_url: format!("{}/v1", server.uri()),
        extra_body: [("top_p".to_string(), json!(0.5))].into(),
        ..Default::default()
    })
    .unwrap();
    let (result, shown) = streamed_answer(&client).await;
    let (answer, usage) = result.unwrap();
    assert_eq!(answer, "- Send the draft `#3`");
    assert_eq!(shown, "\n- Send the draft `#3`\n");
    assert!(!shown.contains("secret"));
    assert_eq!(usage.completion_tokens, Some(9));
    let sent: Value =
        serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
    assert_eq!(sent["stream"], true);
    assert_eq!(sent["top_p"], 0.5);
}

/// A server that ignores `stream` answers all at once: one piece, the same answer.
#[tokio::test]
async fn a_server_that_does_not_stream_gives_the_whole_answer_as_one_piece() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(chat_reply("<think>x</think>Nothing is due."))
        .mount(&server)
        .await;
    let (result, shown) = streamed_answer(&fast_llm_client(&server)).await;
    assert_eq!(result.unwrap().0, "Nothing is due.");
    assert_eq!(shown, "Nothing is due.");
}

/// A server that refuses `stream` (HTTP 400) is asked once more without it.
#[tokio::test]
async fn a_server_that_refuses_stream_is_asked_again_without_it() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_string_contains("\"stream\":true"))
        .respond_with(ResponseTemplate::new(400))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(chat_reply("Nothing is due."))
        .mount(&server)
        .await;
    let (result, shown) = streamed_answer(&fast_llm_client(&server)).await;
    assert_eq!(result.unwrap().0, "Nothing is due.");
    assert_eq!(shown, "Nothing is due.");
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(!String::from_utf8_lossy(&requests[1].body).contains("stream"));
}

/// A stream that ends before the server said it was complete, or that reports an error, is an
/// interrupted answer; what arrived before was passed on. Nothing of the server's error is quoted.
#[tokio::test]
async fn a_stream_that_stops_early_is_an_interrupted_answer() {
    let cut_short = sse_body(&["- Send", " the draft"], false);
    let with_error = format!(
        "{}data: {}\n\n",
        sse_body(&["- Send"], false),
        json!({"error": {"message": "PRIVATE server detail"}})
    );
    for body in [cut_short, with_error] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
            .mount(&server)
            .await;
        let (result, shown) = streamed_answer(&fast_llm_client(&server)).await;
        let err = result.unwrap_err();
        assert!(matches!(err, LlmError::Interrupted { .. }), "{err}");
        assert!(!err.to_string().contains("PRIVATE"), "{err}");
        assert!(shown.starts_with("- Send"), "{shown}");
    }
}

/// The connection breaks in the middle of the body: the same interrupted answer, not a hang.
#[tokio::test]
async fn a_connection_broken_mid_stream_is_an_interrupted_answer() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        // Read the whole request: closing a socket with unread input resets the connection,
        // which can throw away the answer before the client has read it.
        let mut request = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = socket.read(&mut buf).unwrap();
            request.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&request);
            let Some(end) = text.find("\r\n\r\n") else {
                assert!(n > 0, "the request ended early");
                continue;
            };
            let length: usize = text[..end]
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap())
                })
                .unwrap_or(0);
            if request.len() >= end + 4 + length {
                break;
            }
            assert!(n > 0, "the request ended early");
        }
        let event = format!(
            "data: {}\n\n",
            json!({"choices": [{"delta": {"content": "- Send"}}]})
        );
        let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
        let chunk = format!("{:x}\r\n{event}\r\n", event.len());
        socket.write_all(head.as_bytes()).unwrap();
        socket.write_all(chunk.as_bytes()).unwrap();
        socket.flush().unwrap();
        // Dropped without the closing chunk.
    });
    let client = LlmClient::new(LlmConfig {
        base_url: format!("http://{address}/v1"),
        ..Default::default()
    })
    .unwrap()
    .with_retry_policy(crate::http::tests::FAST_RETRIES);
    let (result, shown) = streamed_answer(&client).await;
    let err = result.unwrap_err();
    assert!(matches!(err, LlmError::Interrupted { .. }), "{err}");
    assert_eq!(shown, "- Send");
    server.join().unwrap();
}

/// One item the user cannot have must not cost the others: the model gets one chance to correct
/// its reply, and what is still unusable is left out with its reason.
#[tokio::test]
async fn usable_items_survive_an_unusable_one_after_one_correction() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(chat_reply(
            r#"{"items":[
                {"kind":"todo","description":"Book the room"},
                {"kind":"done","target":26,"description":"close the ticket"},
                {"kind":"todo","description":"Order paper","due":"next Friday"}
            ]}"#,
        ))
        .expect(2)
        .mount(&server)
        .await;
    let outcome = fast_llm_client(&server)
        .structure_with_fallback("words", &snapshot_with_extra_task(25))
        .await;
    let StructureOutcome::Structured {
        items, left_out, ..
    } = outcome
    else {
        panic!("the usable item must be kept: {outcome:?}");
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].description, "Book the room");
    let lines: Vec<String> = left_out.iter().map(|left| left.line()).collect();
    assert_eq!(
        lines,
        [
            "“close the ticket”: no open task matches.",
            "“Order paper”: its date or another value could not be read.",
        ]
    );
}

/// The correction can come back worse than the first reply, which then counts.
#[tokio::test]
async fn a_failed_correction_keeps_what_the_first_reply_had() {
    let server = MockServer::start().await;
    for reply in [
        r#"{"items":[{"kind":"todo","description":"Book the room"},{"kind":"done"}]}"#,
        "Sorry, I cannot do that.",
    ] {
        Mock::given(method("POST"))
            .respond_with(chat_reply(reply))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }
    let outcome = fast_llm_client(&server)
        .structure_with_fallback("words", &WorkspaceSnapshot::default())
        .await;
    let StructureOutcome::Structured {
        items, left_out, ..
    } = outcome
    else {
        panic!("the first reply must count: {outcome:?}");
    };
    assert_eq!(items[0].description, "Book the room");
    assert_eq!(left_out.len(), 1);
}

/// "Nothing to save" is an answer, not a broken reply: it is not sent back for correction.
#[tokio::test]
async fn an_empty_reply_means_there_is_nothing_to_save() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(chat_reply(r#"{"items":[]}"#))
        .expect(1)
        .mount(&server)
        .await;
    let outcome = fast_llm_client(&server)
        .structure_with_fallback("thank you very much", &WorkspaceSnapshot::default())
        .await;
    assert!(
        matches!(
            &outcome,
            StructureOutcome::Fallback {
                error: LlmError::NothingToSave,
                ..
            }
        ),
        "{outcome:?}"
    );
}

/// A repair that drops everything (`items: []`) must not discard the valid items from the first
/// reply.
#[tokio::test]
async fn an_empty_repair_preserves_valid_items_from_the_first_reply() {
    let server = MockServer::start().await;
    for reply in [
        r#"{"items":[{"kind":"todo","description":"Book the room"},{"kind":"done"}]}"#,
        r#"{"items":[]}"#,
    ] {
        Mock::given(method("POST"))
            .respond_with(chat_reply(reply))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }
    let outcome = fast_llm_client(&server)
        .structure_with_fallback("book the room", &WorkspaceSnapshot::default())
        .await;
    let StructureOutcome::Structured {
        items, left_out, ..
    } = outcome
    else {
        panic!("the valid item from the first reply must survive: {outcome:?}");
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].description, "Book the room");
    assert_eq!(left_out.len(), 1);
}

/// `{"items": null}` is malformed JSON, not "nothing to save", so it triggers repair; and a new
/// task carrying a bogus `target` is classified as an invalid value rather than a missing task.
#[tokio::test]
async fn null_items_triggers_repair_and_target_on_todo_is_invalid_value() {
    let server = MockServer::start().await;
    for reply in [
        r#"{"items":null}"#,
        r#"{"items":[{"kind":"todo","description":"Send draft"}]}"#,
    ] {
        Mock::given(method("POST"))
            .respond_with(chat_reply(reply))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }
    let outcome = fast_llm_client(&server)
        .structure_with_fallback("send draft", &WorkspaceSnapshot::default())
        .await;
    let StructureOutcome::Structured {
        items, repaired, ..
    } = outcome
    else {
        panic!("expected repair after null items: {outcome:?}");
    };
    assert!(repaired);
    assert_eq!(items[0].description, "Send draft");

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(chat_reply(
            r#"{"items":[
                {"kind":"todo","description":"Keep this"},
                {"kind":"todo","target":"none","description":"Send draft"}
            ]}"#,
        ))
        .expect(2)
        .mount(&server)
        .await;
    let outcome = fast_llm_client(&server)
        .structure_with_fallback("keep this and send draft", &WorkspaceSnapshot::default())
        .await;
    let StructureOutcome::Structured {
        items, left_out, ..
    } = outcome
    else {
        panic!("expected valid item kept alongside left_out: {outcome:?}");
    };
    assert_eq!(items.len(), 1);
    assert_eq!(left_out.len(), 1);
    assert_eq!(
        left_out[0].reason,
        crate::domain::LeftOutReason::InvalidValue
    );
}
