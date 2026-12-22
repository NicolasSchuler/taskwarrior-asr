//! `taskvoice spellings` through the command line: what is stored, where a remembered spelling
//! is sent, and how to remove it or turn it off. Every server is a local mock.

use std::fs;
use std::path::Path;

use serde_json::Value;
mod support;
use support::{IsolatedEnv, chat_reply, task_installed};
use taskvoice::testing::encode_mono_wav_i16;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn run(env: &IsolatedEnv, args: &[&str]) -> String {
    let out = env.cmd().args(args).output().unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// Capture a silent recording with `extra` arguments; returns the vocabulary line the
/// speech-to-text server received.
async fn vocabulary_sent(
    env: &IsolatedEnv,
    asr: &MockServer,
    extra: &[(&str, &str)],
    args: &[&str],
) -> String {
    let wav = env.repo.join("clip.wav");
    fs::write(&wav, encode_mono_wav_i16(&[0.0; 1600], 16_000).unwrap()).unwrap();
    let before = asr.received_requests().await.unwrap().len();
    let mut cmd = env.cmd();
    cmd.args(["--file", wav.to_str().unwrap(), "--yes", "--json"])
        .args(args);
    for (key, value) in extra {
        cmd.env(key, value);
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let requests = asr.received_requests().await.unwrap();
    assert_eq!(requests.len(), before + 1);
    let body = String::from_utf8_lossy(&requests[before].body).into_owned();
    body.lines()
        .find(|line| line.starts_with("Domain vocabulary: "))
        .unwrap_or("")
        .to_string()
}

fn mode_of(file: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(file).unwrap().permissions().mode() & 0o777
}

#[tokio::test]
async fn a_remembered_spelling_reaches_captures_in_its_project_until_removed_or_turned_off() {
    if !task_installed() {
        return;
    }
    let asr = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "text": "Train the adapter"
        })))
        .mount(&asr)
        .await;
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_reply(
            r#"{"items":[{"kind":"todo","description":"Train the adapter"}]}"#,
        )))
        .mount(&llm)
        .await;
    let env = IsolatedEnv::new(&format!("{}/v1", asr.uri()), &format!("{}/v1", llm.uri()));
    let stored = env.state_dir.join("spellings.json");

    assert!(run(&env, &["spellings"]).contains("No spellings remembered"));
    assert_eq!(
        vocabulary_sent(&env, &asr, &[], &[]).await,
        "Domain vocabulary: Taskwarrior, RoPE, FlashAttention-3"
    );
    assert!(!stored.exists(), "a capture remembers nothing by itself");

    let added = run(&env, &["spellings", "add", "LoRA", "--heard", "Laura"]);
    assert_eq!(added, "✓ Remembered LoRA for project paper.ablation\n");
    run(&env, &["spellings", "add", "PyTorch", "--global"]);
    assert_eq!(mode_of(&stored), 0o600);

    let listed: Value = serde_json::from_str(&run(&env, &["--json", "spellings"])).unwrap();
    assert_eq!(listed["enabled"], true);
    assert_eq!(listed["project"], "paper.ablation");
    let entries = listed["spellings"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["spelling"], "LoRA");
    assert_eq!(entries[0]["heard"], "Laura");
    assert_eq!(entries[0]["project"], "paper.ablation");
    assert_eq!(entries[0]["applies_here"], true);
    assert!(entries[1].get("project").is_none());
    let text = run(&env, &["spellings"]);
    assert!(
        text.contains("✓ LoRA     paper.ablation  heard as “Laura”"),
        "{text}"
    );
    assert!(text.contains("✓ PyTorch  every project"), "{text}");

    // In its project, the spelling joins the vocabulary sent to both servers; the word it was
    // heard as is never sent.
    assert_eq!(
        vocabulary_sent(&env, &asr, &[], &[]).await,
        "Domain vocabulary: Taskwarrior, PyTorch, LoRA, RoPE, FlashAttention-3"
    );
    let chats = llm.received_requests().await.unwrap();
    let last_chat = String::from_utf8_lossy(&chats.last().unwrap().body).into_owned();
    assert!(last_chat.contains("LoRA") && !last_chat.contains("Laura"));
    let other = run(&env, &["-p", "other", "spellings"]);
    assert!(other.contains("  LoRA     paper.ablation"), "{other}");
    assert_eq!(
        vocabulary_sent(&env, &asr, &[], &["-p", "other"]).await,
        "Domain vocabulary: Taskwarrior, PyTorch, RoPE, FlashAttention-3"
    );
    assert_eq!(
        vocabulary_sent(&env, &asr, &[("TASKVOICE_REMEMBER_SPELLINGS", "off")], &[]).await,
        "Domain vocabulary: Taskwarrior, RoPE, FlashAttention-3"
    );

    // Removing needs the scope it was remembered for.
    let missed = run(&env, &["spellings", "remove", "pytorch"]);
    assert!(
        missed.contains("It is remembered for every project: pass `-p PROJECT` or `--global`"),
        "{missed}"
    );
    assert_eq!(
        run(&env, &["spellings", "rm", "pytorch", "--global"]),
        "✓ Forgot pytorch for every project\n"
    );
    run(&env, &["spellings", "remove", "LoRA"]);
    assert_eq!(
        vocabulary_sent(&env, &asr, &[], &[]).await,
        "Domain vocabulary: Taskwarrior, RoPE, FlashAttention-3"
    );
    let stored_text = fs::read_to_string(&stored).unwrap();
    assert!(!stored_text.contains("LoRA") && !stored_text.contains("Laura"));
}

#[test]
fn spellings_with_control_characters_or_too_long_are_refused() {
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    for spelling in ["Lo\u{1b}[2JRA", &"x".repeat(61), "   "] {
        let out = env
            .cmd()
            .args(["spellings", "add", spelling])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{spelling:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains('\u{1b}'), "{stderr}");
    }
    assert!(!env.state_dir.join("spellings.json").exists());
}

/// The words exist nowhere else, so a file taskvoice cannot read is reported and kept, and a
/// capture goes on without them.
#[tokio::test]
async fn an_unreadable_spellings_file_is_reported_and_kept() {
    if !task_installed() {
        return;
    }
    let env = IsolatedEnv::new(
        &support::net::unreachable_url(),
        &support::net::unreachable_url(),
    );
    let stored = env.state_dir.join("spellings.json");
    fs::create_dir_all(&env.state_dir).unwrap();
    for (contents, reason) in [
        ("{\"v\": 1, \"entries\": [", "is damaged"),
        ("{\"v\": 9, \"words\": []}", "a newer taskvoice"),
    ] {
        fs::write(&stored, contents).unwrap();
        for args in [&["spellings"][..], &["spellings", "add", "LoRA"]] {
            let out = env.cmd().args(args).output().unwrap();
            assert!(!out.status.success(), "{args:?}: {out:?}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(stderr.contains(reason), "{stderr}");
        }
        assert_eq!(fs::read_to_string(&stored).unwrap(), contents);

        let out = env.cmd().args(["add", "Train it"]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("remembered spellings are not used") && stderr.contains(reason),
            "{stderr}"
        );
    }
}
