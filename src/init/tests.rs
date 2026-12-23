//! Scripted runs of the setup wizard: piped answers, a line holding only Esc goes back, and the
//! end of input cancels.

use super::*;
use crate::config::Config;
use std::fs;
use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ESC: &str = "\x1b\n";

fn no_devices() -> Vec<String> {
    Vec::new()
}

fn two_devices() -> Vec<String> {
    vec!["Built-in Microphone".into(), "USB Headset".into()]
}

fn no_agents() -> Vec<(&'static str, &'static str)> {
    Vec::new()
}

static TASKWARRIOR_SETUPS: AtomicUsize = AtomicUsize::new(0);

fn environment(tmp: &TempDir, in_kitty: bool) -> InitEnvironment {
    InitEnvironment {
        in_kitty,
        taskwarrior: TaskwarriorClient::with_isolated_store(
            tmp.path().join("no-such-task"),
            &tmp.path().join("taskrc"),
            &tmp.path().join("data"),
        ),
        input_devices: no_devices,
        local_servers: Vec::new(),
        initialize_taskwarrior: |_| {
            TASKWARRIOR_SETUPS.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        },
        agents_on_path: no_agents,
    }
}

/// Run the wizard on `script` and return its result and everything it printed.
async fn run_scripted(
    config: &Path,
    env: &InitEnvironment,
    script: &str,
) -> (anyhow::Result<()>, String) {
    let mut input = Cursor::new(script.as_bytes().to_vec());
    let mut out = Vec::new();
    let result = {
        let mut prompter = Prompter {
            input: &mut input,
            out: &mut out,
            terminal: false,
            color: false,
        };
        run_init_with(config, &mut prompter, env).await
    };
    (result, String::from_utf8(out).unwrap())
}

/// The number of "Another server" in the language-model menu of a fresh config (no server
/// found): the six presets that serve chat, then it. "Skip for now" comes last.
const LLM_OTHER: usize = 7;
/// The same in the speech server menu: the language model's server, five presets, then it.
const ASR_OTHER: usize = 7;

/// A typed-only setup on another computer's server, skipping the test; `url` is its address.
fn typed_script(url: &str) -> String {
    format!("2\n{LLM_OTHER}\n{url}\n\n\nn\n\n")
}

async fn chat_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content": r#"{"ok":true}"#}}]
        })))
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn typed_only_setup_writes_only_the_language_model_section() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    let (result, out) = run_scripted(
        &config,
        &environment(&tmp, false),
        &typed_script("http://10.0.0.7:8080/v1"),
    )
    .await;
    result.unwrap();
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        "[llm]\nbase_url = \"http://10.0.0.7:8080/v1\"\n"
    );
    assert!(!out.contains("Speech server"), "{out}");
    assert!(!out.contains("Not ready yet"), "{out}");
    assert!(!out.contains("Microphone"), "{out}");
    assert!(out.contains("not tested (you skipped it)"), "{out}");
    assert!(
        out.contains("taskvoice text \"email the reviewers by Friday\""),
        "{out}"
    );
}

#[tokio::test]
async fn esc_goes_back_and_skips_questions_that_asked_nothing() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    // Typed, then Esc at the server question returns to the mode; agents only, then Esc at the
    // summary returns to the mode again; agents only, save.
    let script = format!("2\n{ESC}3\n{ESC}3\n\n");
    let (result, out) = run_scripted(&config, &environment(&tmp, false), &script).await;
    result.unwrap();
    assert_eq!(out.matches("How will you capture?").count(), 3, "{out}");
    assert!(out.contains("Capture:        coding agents only"), "{out}");
    assert!(
        out.contains("Connect a coding agent:  taskvoice install claude"),
        "{out}"
    );
    // Esc at the first question says so instead of leaving.
    let fresh = tmp.path().join("fresh.toml");
    let (result, out) =
        run_scripted(&fresh, &environment(&tmp, false), &format!("{ESC}3\n\n")).await;
    result.unwrap();
    assert!(out.contains("This is the first question"), "{out}");
}

#[tokio::test]
async fn cancelling_or_declining_leaves_the_old_file_byte_identical() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    let original = "# my endpoints\n[llm]\nbase_url = \"http://10.0.0.5:8080/v1\" # GPU box\n\n[custom]\nkept = true\n";
    fs::write(&config, original).unwrap();

    for answers in ["\n", "n\n", "maybe\nno\n"] {
        let (result, out) = run_scripted(&config, &environment(&tmp, false), answers).await;
        result.unwrap();
        assert!(out.contains("Update it? [y/N]"), "{out}");
        assert!(out.contains("No changes written."), "{out}");
        assert_eq!(fs::read_to_string(&config).unwrap(), original);
    }
    // The end of input partway through, or "no" at the summary.
    let other = LLM_OTHER + 1;
    let partway = format!("y\n\n{other}\nhttp://10.0.0.9/v1\n");
    let (result, _) = run_scripted(&config, &environment(&tmp, false), &partway).await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("nothing was changed")
    );
    assert_eq!(fs::read_to_string(&config).unwrap(), original);
    let declined = format!("y\n\n{other}\nhttp://10.0.0.9/v1\n\n\nn\nn\n");
    let (result, out) = run_scripted(&config, &environment(&tmp, false), &declined).await;
    result.unwrap();
    assert!(out.contains("No changes written."), "{out}");
    assert_eq!(fs::read_to_string(&config).unwrap(), original);

    // Keeping everything changes nothing; a new model is the only line added.
    let keep = "y\n\n1\n\n\nn\n\n";
    run_scripted(&config, &environment(&tmp, false), keep)
        .await
        .0
        .unwrap();
    assert_eq!(fs::read_to_string(&config).unwrap(), original);
    let model = "y\n\n1\nmy-model\n\nn\n\n";
    let (result, out) = run_scripted(&config, &environment(&tmp, false), model).await;
    result.unwrap();
    assert!(
        out.contains("Keep the current server (http://10.0.0.5:8080)"),
        "{out}"
    );
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        "# my endpoints\n[llm]\nbase_url = \"http://10.0.0.5:8080/v1\" # GPU box\nmodel = \"my-model\"\n\n[custom]\nkept = true\n"
    );
}

#[tokio::test]
async fn a_server_found_on_this_computer_offers_its_models_and_is_tested_without_asking() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    let server = chat_server().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": "whisper-large-v3"}, {"id": "qwen3:8b"}]
        })))
        .mount(&server)
        .await;
    let mut env = environment(&tmp, false);
    env.local_servers = vec![LocalServer {
        base_url: format!("{}/v1", server.uri()),
        label: "Test server".into(),
    }];
    // Typed; the found server is first; its first model (the chat one); the test runs by itself.
    let (result, out) = run_scripted(&config, &env, "2\n1\n1\n\n").await;
    result.unwrap();
    assert!(out.contains("Test server"), "{out}");
    assert!(out.contains("[1] qwen3:8b"), "{out}");
    assert!(!out.contains("Test the connection now?"), "{out}");
    assert!(out.contains("test passed"), "{out}");
    let saved = Config::load_from_file(&config).unwrap();
    assert_eq!(saved.llm.base_url, format!("{}/v1", server.uri()));
    assert_eq!(saved.llm.model, "qwen3:8b");
    let requests = server.received_requests().await.unwrap();
    assert!(
        requests
            .iter()
            .all(|r| !r.headers.contains_key("authorization"))
    );
    // A not-running preset at this computer's usual port is still offered.
    assert!(
        out.contains("Ollama (not running, 127.0.0.1:11434)"),
        "{out}"
    );
}

#[tokio::test]
async fn a_new_server_never_gets_the_old_servers_key_and_one_that_refuses_is_given_a_key() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    fs::write(
        &config,
        "[llm]\nbase_url = \"https://old.example/v1\"\napi_key = \"sk-synthetic-old\"\n",
    )
    .unwrap();
    let server = chat_server().await;
    let url = format!("{}/v1", server.uri());
    // Update; typed (the default); another server; its address; model; save. It is on this
    // computer, so nothing asks for a key or about the test.
    let other = LLM_OTHER + 1;
    let script = format!("y\n\n{other}\n{url}\n\n\n");
    let (result, out) = run_scripted(&config, &environment(&tmp, false), &script).await;
    result.unwrap();
    assert!(!out.contains("Test the connection now?"), "{out}");
    assert!(!out.contains("API key"), "{out}");
    assert!(!out.contains("sk-synthetic-old"), "{out}");
    assert!(out.contains("no key · test passed"), "{out}");
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].headers.contains_key("authorization"));
    let saved = Config::load_from_file(&config).unwrap();
    assert!(saved.llm.api_key.is_none());

    // Once it refuses a request without a key, the key is asked for and the test runs again. A
    // refused key can be entered again.
    server.reset().await;
    Mock::given(method("POST"))
        .and(header("authorization", "Bearer sk-synthetic-new"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content": r#"{"ok":true}"#}}]
        })))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let script = "y\n\n1\n\nsk-synthetic-typo\n\nsk-synthetic-new\n\n";
    let (result, out) = run_scripted(&config, &environment(&tmp, false), script).await;
    result.unwrap();
    assert!(out.contains("The server wants a key."), "{out}");
    assert!(out.contains("The server refused the key."), "{out}");
    assert!(out.contains("[1] Enter the key again"), "{out}");
    assert_eq!(out.matches("What now?").count(), 1, "{out}");
    assert!(!out.contains("sk-synthetic"), "{out}");
    assert!(out.contains("key saved in the file · test passed"), "{out}");
    assert!(!out.contains("Not ready yet"), "{out}");
    let keys: Vec<Option<String>> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| {
            r.headers
                .get("authorization")
                .map(|value| value.to_str().unwrap().to_string())
        })
        .collect();
    assert_eq!(
        keys,
        [
            None,
            Some("Bearer sk-synthetic-typo".to_string()),
            Some("Bearer sk-synthetic-new".to_string())
        ]
    );
}

#[tokio::test]
async fn a_server_elsewhere_is_tested_only_after_a_yes() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    let url = "http://10.0.0.7:8080/v1";
    let (result, out) = run_scripted(&config, &environment(&tmp, false), &typed_script(url)).await;
    result.unwrap();
    assert!(out.contains("API key"), "{out}");
    assert!(out.contains("Test the connection now?"), "{out}");
    assert!(out.contains("and none of your text"), "{out}");
}

#[tokio::test]
async fn after_a_failed_test_the_server_is_chosen_again_skipped_or_saved_anyway() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    let closed = crate::http::tests::closed_local_port_url();
    // The test fails; Enter goes back to the server question; another address; save it anyway.
    // The second time, "Keep the current server" comes first.
    let again = LLM_OTHER + 1;
    let script = format!("2\n{LLM_OTHER}\n{closed}\n\n\n{again}\n{closed}\n\n3\n\n");
    let (result, out) = run_scripted(&config, &environment(&tmp, false), &script).await;
    result.unwrap();
    assert_eq!(out.matches("What now?").count(), 2, "{out}");
    assert!(out.contains("test failed"), "{out}");
    assert_eq!(
        Config::load_from_file(&config).unwrap().llm.base_url,
        closed
    );
    // The end says what is missing, how to check it and what works meanwhile.
    let end = &out[out.find("Not ready yet").expect("names the problem")..];
    assert!(end.contains("Language model: "), "{end}");
    assert!(end.contains("taskvoice doctor"), "{end}");
    assert!(
        end.contains("taskvoice add \"Email the reviewers\""),
        "{end}"
    );
    assert!(!end.contains("Next"), "{end}");

    // Skipping leaves the failed server out of the file.
    let fresh = tmp.path().join("fresh.toml");
    let script = format!("2\n{LLM_OTHER}\n{closed}\n\n2\n\n");
    let (result, out) = run_scripted(&fresh, &environment(&tmp, false), &script).await;
    result.unwrap();
    assert!(!out.contains("Not ready yet"), "{out}");
    assert_eq!(fs::read_to_string(&fresh).unwrap(), "");
}

/// With nothing answering on this computer, pressing Enter all the way sets up nothing and ends
/// with what works without a server.
#[tokio::test]
async fn without_a_server_enter_skips_it_and_adding_by_hand_is_next() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    let (result, out) = run_scripted(&config, &environment(&tmp, false), "\n\n\n").await;
    result.unwrap();
    let skip = LLM_OTHER + 1;
    assert!(
        out.contains(&format!("[{skip}] Skip for now and add tasks by hand")),
        "{out}"
    );
    assert!(out.contains("Capture:        tasks added by hand"), "{out}");
    assert!(!out.contains("Microphone"), "{out}");
    assert_eq!(fs::read_to_string(&config).unwrap(), "");
    let end = &out[out.find("\nNext\n").unwrap()..];
    for command in ["taskvoice add ", "taskvoice today", "taskvoice init"] {
        assert!(end.contains(command), "{end}");
    }
}

/// A server that works can be combined with skipping speech, and skipping keeps what an
/// existing file says.
#[tokio::test]
async fn skipping_speech_keeps_the_language_model_and_an_existing_speech_server() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    let server = chat_server().await;
    let url = format!("{}/v1", server.uri());
    let skip = ASR_OTHER + 1;
    let script = format!("\n{LLM_OTHER}\n{url}\n\n{skip}\n\n");
    let (result, out) = run_scripted(&config, &environment(&tmp, false), &script).await;
    result.unwrap();
    assert!(out.contains("Capture:        typed text"), "{out}");
    assert!(out.contains("Speech server:  skipped for now"), "{out}");
    assert!(
        out.contains("Set up a speech server later:  taskvoice init"),
        "{out}"
    );
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        format!("[llm]\nbase_url = \"{url}\"\n")
    );

    let original = "[asr]\nbase_url = \"http://10.0.0.5:8081/v1\"\nlanguage = \"de\"\n\n[behavior]\nfinding_tag = \"note\"\n";
    fs::write(&config, original).unwrap();
    let (result, out) = run_scripted(&config, &environment(&tmp, false), "y\n\n\n\n").await;
    result.unwrap();
    assert!(
        out.contains("skipped; its settings stay as they are"),
        "{out}"
    );
    assert_eq!(fs::read_to_string(&config).unwrap(), original);
}

/// The whole setup with one server on this computer that does both jobs: seven times Enter.
#[tokio::test]
async fn a_voice_setup_with_servers_on_this_computer_asks_seven_questions() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    let server = chat_server().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"text": ""})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": "whisper-large-v3"}, {"id": "qwen3:8b"}]
        })))
        .mount(&server)
        .await;
    let mut env = environment(&tmp, false);
    env.input_devices = two_devices;
    env.local_servers = vec![LocalServer {
        base_url: format!("{}/v1", server.uri()),
        label: "Test server".into(),
    }];
    let (result, _) = run_scripted(&config, &env, &"\n".repeat(6)).await;
    assert!(result.is_err(), "six answers are not the whole setup");
    let (result, out) = run_scripted(&config, &env, &"\n".repeat(7)).await;
    result.unwrap();
    assert_eq!(out.matches("test passed").count(), 2, "{out}");
    assert!(out.contains("Then record a capture:  taskvoice\n"), "{out}");
    let saved = Config::load_from_file(&config).unwrap();
    assert_eq!(saved.llm.model, "qwen3:8b");
    assert_eq!(saved.asr.model, "whisper-large-v3");
}

#[tokio::test]
async fn a_voice_setup_asks_for_both_servers_and_the_microphone() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    let mut env = environment(&tmp, false);
    env.input_devices = two_devices;
    // Voice; LLM at another address; ASR on the same server (its key follows); an invalid
    // device number, then the second device.
    let script = format!(
        "1\n{LLM_OTHER}\nhttps://llm.example/v1\n\nsk-synthetic-shared\nn\n1\n\nn\n7\n2\n\n"
    );
    let (result, out) = run_scripted(&config, &env, &script).await;
    result.unwrap();
    assert!(out.contains("there is no device 7"), "{out}");
    assert!(!out.contains("sk-synthetic-shared"), "{out}");
    let saved = Config::load_from_file(&config).unwrap();
    assert_eq!(saved.asr.base_url, "https://llm.example/v1");
    assert_eq!(saved.asr.api_key.as_deref(), Some("sk-synthetic-shared"));
    assert_eq!(saved.audio.device.as_deref(), Some("USB Headset"));
    // The spoken language is set elsewhere and kept.
    let mut document = ConfigDocument::open(&config).unwrap();
    let mut with_language = saved.clone();
    with_language.asr.language = Some("de".into());
    document.update(&with_language);
    document.save().unwrap();
    let (result, out) = run_scripted(&config, &env, "y\n\n\n\n\nn\n\n\n\nn\n\n\n").await;
    result.unwrap();
    assert!(!out.contains("language itself"), "{out}");
    let saved = Config::load_from_file(&config).unwrap();
    assert_eq!(saved.asr.language.as_deref(), Some("de"));

    // A cloud preset fills in its model and the key variable its tools use, and sets only the
    // fields its provider documents; OpenAI's transcription model takes no `language`.
    let openai = PRESETS.iter().position(|p| p.label == "OpenAI").unwrap();
    let llm_choice = 1 + PRESETS[..=openai]
        .iter()
        .filter(|p| p.llm_model.is_some())
        .count();
    // Keep, the language model's server, then the presets with a speech-to-text model.
    let asr_choice = 2 + PRESETS[..=openai]
        .iter()
        .filter(|p| p.asr_model.is_some())
        .count();
    let script = format!("y\n1\n{llm_choice}\n\n\nn\n{asr_choice}\n\n\nn\n\n\n");
    let (result, out) = run_scripted(&config, &env, &script).await;
    result.unwrap();
    assert!(out.contains("API key [OPENAI_API_KEY]"), "{out}");
    assert!(
        out.contains("gpt-transcribe finds the spoken language itself"),
        "{out}"
    );
    let saved = Config::load_from_file(&config).unwrap();
    assert_eq!(saved.llm.model, "gpt-6-luna");
    assert_eq!(saved.llm.reasoning_effort.as_deref(), Some("none"));
    assert_eq!(saved.llm.api_key_env.as_deref(), Some("OPENAI_API_KEY"));
    assert!(
        saved.llm.api_key.is_none(),
        "the old server's key is not carried over"
    );
    assert_eq!(saved.asr.model, "gpt-transcribe");
    assert_eq!(saved.asr.language, None);
    assert_eq!(
        ASR_OTHER,
        1 + PRESETS.iter().filter(|p| p.asr_model.is_some()).count() + 1
    );
    assert_eq!(
        LLM_OTHER,
        PRESETS.iter().filter(|p| p.llm_model.is_some()).count() + 1
    );
}

/// "The language model's server" for speech to text means the provider's own speech model, as
/// choosing the provider again does, not taskvoice's default for local servers.
#[tokio::test]
async fn the_language_models_provider_suggests_its_speech_model() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    let env = environment(&tmp, false);
    let openai = PRESETS.iter().position(|p| p.label == "OpenAI").unwrap();
    let llm_choice = PRESETS[..=openai]
        .iter()
        .filter(|p| p.llm_model.is_some())
        .count();
    // Voice; OpenAI with its model and key; no test; the language model's server; its model.
    let script = format!("1\n{llm_choice}\n\n\nn\n1\n\nn\n\n");
    run_scripted(&config, &env, &script).await.0.unwrap();
    let saved = Config::load_from_file(&config).unwrap();
    assert_eq!(saved.asr.base_url, saved.llm.base_url);
    assert_eq!(saved.asr.model, "gpt-transcribe");
}

#[tokio::test]
async fn invalid_urls_are_asked_again_with_a_suggestion() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    let script = format!(
        "2\n{LLM_OTHER}\nlocalhost:8080/v1\nftp://x.example/v1\nhttp://10.0.0.7:8080/v1\nmodel-a\n\nn\n\n"
    );
    let (result, out) = run_scripted(&config, &environment(&tmp, false), &script).await;
    result.unwrap();
    assert_eq!(
        out.matches("is not an http:// or https:// URL").count(),
        2,
        "{out}"
    );
    assert!(out.contains("did you mean http://localhost:8080"), "{out}");
}

#[tokio::test]
async fn kitty_questions_are_asked_only_inside_kitty_and_missing_taskwarrior_is_reported() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    let (result, out) = run_scripted(&config, &environment(&tmp, false), "3\n\n").await;
    result.unwrap();
    assert!(!out.contains("Kitty overlay exit mode"), "{out}");
    assert!(out.contains("Taskwarrior (`task`) was not found"), "{out}");
    assert!(out.contains("brew install task"), "{out}");

    let (result, out) = run_scripted(&config, &environment(&tmp, true), "y\n3\npause\nn\n\n").await;
    result.unwrap();
    assert!(out.contains("Kitty overlay exit mode"), "{out}");
    assert!(out.contains("kitty.conf after saving? [y/N]"), "{out}");
    assert_eq!(
        Config::load_from_file(&config).unwrap().ui.overlay_exit,
        OverlayExit::Pause
    );
}

#[tokio::test]
async fn a_malformed_config_is_refused_and_left_alone() {
    let tmp = TempDir::new().unwrap();
    let broken = tmp.path().join("config.toml");
    fs::write(&broken, "[asr\napi_key = \"sk-keep-me\"\n").unwrap();
    let (result, _) = run_scripted(&broken, &environment(&tmp, false), "").await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Refusing to overwrite malformed config")
    );
    assert!(fs::read_to_string(&broken).unwrap().contains("sk-keep-me"));
}

/// An installed Taskwarrior without a configuration file cannot save tasks. The wizard
/// says so and, with the user's agreement, lets `task` create it after saving.
#[tokio::test]
async fn taskwarrior_without_a_configuration_file_is_offered_its_first_run() {
    let Some(task) = crate::taskwarrior::find_executable(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        "task",
    ) else {
        return;
    };
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    let mut env = environment(&tmp, false);
    env.taskwarrior = TaskwarriorClient::with_isolated_store(
        task,
        &tmp.path().join("missing-taskrc"),
        &tmp.path().join("data"),
    );
    let before = TASKWARRIOR_SETUPS.load(Ordering::SeqCst);
    let (result, out) = run_scripted(&config, &env, "\n3\n\n").await;
    result.unwrap();
    assert!(out.contains("has no configuration file yet"), "{out}");
    assert!(
        out.contains("let `task` create its configuration file"),
        "{out}"
    );
    assert!(out.contains("Taskwarrior is ready."), "{out}");
    assert!(TASKWARRIOR_SETUPS.load(Ordering::SeqCst) > before);
    assert!(!tmp.path().join("missing-taskrc").exists());
}

#[test]
fn classify_auth_routes_env_vars_and_literal_keys_cleanly() {
    assert_eq!(
        classify_auth_input("OPENAI_API_KEY", None, None),
        (None, Some("OPENAI_API_KEY".into()))
    );
    assert_eq!(
        classify_auth_input("sk-abc123xyz", None, None),
        (Some("sk-abc123xyz".into()), None)
    );
    assert_eq!(
        classify_auth_input("Bearer sk-abc123xyz", None, None),
        (Some("sk-abc123xyz".into()), None)
    );
    assert_eq!(
        classify_auth_input("none", Some("sk-old"), None),
        (None, None)
    );
    assert_eq!(
        classify_auth_input("<saved inline key>", None, Some("sk-migrated")),
        (Some("sk-migrated".into()), None)
    );
}

#[tokio::test]
async fn a_blank_answer_keeps_saved_urls_and_keys_without_echoing_them() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    let mut original = Config::default();
    original.llm.base_url =
        "https://user:example-password@llm.example/private-path?token=example-token".into();
    original.llm.api_key = Some("sk-synthetic-fallback".into());
    original.llm.api_key_env = Some("SYNTHETIC_API_KEY".into());
    original.save_to_file(&config).unwrap();
    let (result, out) =
        run_scripted(&config, &environment(&tmp, false), "y\n2\n1\n\n\nn\n\n").await;
    result.unwrap();
    assert_eq!(Config::load_from_file(&config).unwrap().llm, original.llm);
    assert!(out.contains("https://llm.example"), "{out}");
    for sensitive in [
        "example-password",
        "private-path",
        "example-token",
        "sk-synthetic-fallback",
    ] {
        assert!(!out.contains(sensitive), "{out}");
    }
}

#[tokio::test]
async fn backing_out_of_voice_to_agents_only_does_not_save_abandoned_changes() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");
    let mut original = Config::default();
    original.llm.model = "keep-model".into();
    original.save_to_file(&config).unwrap();

    // Existing config -> keep updating (y), mode 1 (Voice), pick Custom LLM (LLM_OTHER + 1),
    // enter a new URL, then Esc back twice to mode selection, choose mode 3 (Agents only), save.
    let other = LLM_OTHER + 1;
    let script = format!("y\n1\n{other}\nhttp://127.0.0.1:9999/v1\n{ESC}{ESC}{ESC}3\n\n");
    let (result, _out) = run_scripted(&config, &environment(&tmp, false), &script).await;
    result.unwrap();
    let saved = Config::load_from_file(&config).unwrap();
    assert_eq!(saved.llm.base_url, original.llm.base_url);
    assert_eq!(saved.llm.model, "keep-model");
}

#[test]
fn mistral_preset_disables_send_prompt() {
    let mistral = crate::init::servers::PRESETS
        .iter()
        .find(|p| p.label == "Mistral")
        .expect("Mistral preset");
    assert!(!mistral.send_prompt);
}

#[tokio::test]
async fn backing_out_of_preset_or_summary_keeps_consistent_server_state() {
    let tmp = TempDir::new().unwrap();
    let config = tmp.path().join("config.toml");

    // 1. Existing config with Mistral `send_prompt = false`: pick OpenAI preset, Esc back, then
    // Keep — `send_prompt = false` must be preserved.
    let mut initial = Config::default();
    initial.asr.base_url = "https://api.mistral.ai/v1".into();
    initial.asr.model = "voxtral-mini-latest".into();
    initial.asr.send_prompt = false;
    initial.llm.base_url = "http://10.0.0.5:8080/v1".into();
    initial.llm.model = "my-llm".into();
    initial.save_to_file(&config).unwrap();

    let openai_asr = 2
        + PRESETS
            .iter()
            .take_while(|p| p.label != "OpenAI")
            .filter(|p| p.asr_model.is_some())
            .count()
        + 1;
    // Update (y), Voice (1), Keep LLM (1), keep model (\n), keep key (\n), skip test (n),
    // pick OpenAI ASR, Esc back to ASR menu, Keep ASR (1), keep model (\n), keep key (\n),
    // skip test (n), save (\n).
    let script = format!("y\n1\n1\n\n\nn\n{openai_asr}\n{ESC}1\n\n\nn\n\n");
    let (result, out) = run_scripted(&config, &environment(&tmp, false), &script).await;
    result.unwrap();
    let saved = Config::load_from_file(&config).unwrap();
    assert!(!saved.asr.send_prompt, "{out}");
    assert_eq!(saved.asr.model, "voxtral-mini-latest");

    // 2. Preset -> Esc -> Other resets abandoned preset model back to default.
    let fresh = tmp.path().join("fresh.toml");
    let openai_llm = PRESETS
        .iter()
        .take_while(|p| p.label != "OpenAI")
        .filter(|p| p.llm_model.is_some())
        .count()
        + 1;
    let other = LLM_OTHER + 1;
    let script = format!("2\n{openai_llm}\n{ESC}{other}\nhttp://10.0.0.9:8080/v1\n\n\nn\n\n");
    let (result, out) = run_scripted(&fresh, &environment(&tmp, false), &script).await;
    result.unwrap();
    let saved = Config::load_from_file(&fresh).unwrap();
    assert_eq!(saved.llm.model, Config::default().llm.model, "{out}");
    assert_eq!(saved.llm.reasoning_effort, None);

    // 3. Failed test -> Skip -> Summary -> Esc back keeps the chosen server visible on re-entry.
    let unreachable = tmp.path().join("unreachable.toml");
    // Typed (2), Other, local unreachable address (skips key & tests automatically), model,
    // test fails -> skip (2) -> Summary -> Esc back to test-failed -> save anyway (3) ->
    // Summary -> save (\n).
    let script = format!("2\n{LLM_OTHER}\nhttp://127.0.0.1:1/v1\ncustom-llm\n2\n{ESC}3\n\n");
    let (result, out) = run_scripted(&unreachable, &environment(&tmp, false), &script).await;
    result.unwrap();
    let saved = Config::load_from_file(&unreachable).unwrap();
    assert_eq!(saved.llm.base_url, "http://127.0.0.1:1/v1", "{out}");
    assert_eq!(saved.llm.model, "custom-llm", "{out}");
}
