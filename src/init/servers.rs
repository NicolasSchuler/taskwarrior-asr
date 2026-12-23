//! The servers `taskvoice init` offers: ones answering on this computer, presets for common
//! local and cloud providers, and the connection test.
//!
//! Only `127.0.0.1` is searched, only once the wizard reaches a server question, all ports at
//! once and with short timeouts, without a proxy and without a key. A cloud server is contacted
//! only when the user picked it and agreed to the test.

use std::time::Duration;

use crate::config::{Config, ProviderSection};
use crate::doctor::ServerFailure;
use crate::http::is_local_url;

/// A provider the wizard can fill in. A row with no model for a role is not offered for it.
/// It sets only what its provider documents.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Preset {
    pub label: &'static str,
    pub base_url: &'static str,
    /// The language model suggested, if this provider serves chat completions.
    pub llm_model: Option<&'static str>,
    /// The speech-to-text model suggested, if this provider serves transcriptions.
    pub asr_model: Option<&'static str>,
    /// The environment variable the provider's own tools read the key from.
    pub key_env: Option<&'static str>,
    /// A server elsewhere (as opposed to one you run on this computer).
    pub cloud: bool,
    /// `llm.reasoning_effort` for the suggested model, when its documentation gives one that
    /// turns thinking off.
    pub reasoning_effort: Option<&'static str>,
    /// False when the suggested speech-to-text model takes no `language` field (taskvoice sends
    /// `language` when `asr.language` is set).
    pub language_field: bool,
    /// False when the suggested speech-to-text endpoint rejects OpenAI's `prompt` field
    /// (such as Mistral Voxtral).
    pub send_prompt: bool,
}

impl Preset {
    pub fn model(&self, section: ProviderSection) -> Option<&'static str> {
        match section {
            ProviderSection::Asr => self.asr_model,
            ProviderSection::Llm => self.llm_model,
        }
    }
}

const LOCAL: Preset = Preset {
    label: "",
    base_url: "",
    llm_model: None,
    asr_model: None,
    key_env: None,
    cloud: false,
    reasoning_effort: None,
    language_field: true,
    send_prompt: true,
};

/// Presets, local first. Model IDs and fields were checked against each provider's
/// documentation on 2026-12-22 (sources in docs/connect-servers.md); none of these setups has
/// been tested against the real service by the project.
pub(crate) const PRESETS: &[Preset] = &[
    // docs.ollama.com/api/openai-compatibility and /capabilities/audio: chat and
    // `/v1/audio/transcriptions` (WAV) on one server; `reasoning_effort: "none"` turns thinking
    // off where the model allows it.
    Preset {
        label: "Ollama",
        base_url: "http://127.0.0.1:11434/v1",
        llm_model: Some("qwen3:8b"),
        asr_model: Some("gemma4:e2b"),
        reasoning_effort: Some("none"),
        ..LOCAL
    },
    // lmstudio.ai/docs/developer/openai-compat: chat, no transcription endpoint.
    Preset {
        label: "LM Studio",
        base_url: "http://127.0.0.1:1234/v1",
        llm_model: Some("qwen/qwen3-8b"),
        ..LOCAL
    },
    // llama.cpp tools/server/README.md: `--port` defaults to 9931 (8080 in older builds).
    Preset {
        label: "llama.cpp server",
        base_url: "http://127.0.0.1:9931/v1",
        llm_model: Some("qwen3"),
        ..LOCAL
    },
    // speaches.ai: transcription for models downloaded beforehand.
    Preset {
        label: "speaches (faster-whisper)",
        base_url: "http://127.0.0.1:8000/v1",
        asr_model: Some("Systran/faster-whisper-small"),
        ..LOCAL
    },
    // developers.openai.com: gpt-4.1/gpt-4o chat models shut down on 2027-01-14 and the older
    // transcription models on 2027-02-26; `gpt-transcribe` takes `languages[]`, not `language`.
    Preset {
        label: "OpenAI",
        base_url: "https://api.openai.com/v1",
        llm_model: Some("gpt-6-luna"),
        asr_model: Some("gpt-transcribe"),
        key_env: Some("OPENAI_API_KEY"),
        cloud: true,
        reasoning_effort: Some("none"),
        language_field: false,
        send_prompt: true,
    },
    // console.groq.com/docs: `whisper-large-v3-turbo` takes `language`.
    Preset {
        label: "Groq",
        base_url: "https://api.groq.com/openai/v1",
        llm_model: Some("openai/gpt-oss-20b"),
        asr_model: Some("whisper-large-v3-turbo"),
        key_env: Some("GROQ_API_KEY"),
        cloud: true,
        ..LOCAL
    },
    // docs.mistral.ai/capabilities/audio: `voxtral-mini-transcribe-3` (rejects OpenAI `prompt`).
    Preset {
        label: "Mistral",
        base_url: "https://api.mistral.ai/v1",
        llm_model: Some("mistral-small-latest"),
        asr_model: Some("voxtral-mini-transcribe-3"),
        key_env: Some("MISTRAL_API_KEY"),
        cloud: true,
        send_prompt: false,
        ..LOCAL
    },
];

/// The preset whose server is at `base_url`, whoever entered the address.
pub(crate) fn preset_at(base_url: &str) -> Option<&'static Preset> {
    PRESETS
        .iter()
        .find(|preset| preset.base_url == base_url.trim_end_matches('/'))
}

/// A port on this computer where a known server usually listens.
#[derive(Debug, Clone)]
pub struct LocalServer {
    /// The API root, such as `http://127.0.0.1:11434/v1`.
    pub base_url: String,
    /// What usually listens there, shown next to a server that answers.
    pub label: String,
}

/// The ports searched: Ollama, LM Studio, llama.cpp (current, then older builds) and LocalAI, taskvoice's default
/// speech-to-text port, vLLM and speaches, and Jan.
pub(crate) fn default_local_servers() -> Vec<LocalServer> {
    [
        (11434, "Ollama"),
        (1234, "LM Studio"),
        (9931, "llama.cpp server"),
        (
            8080,
            "llama.cpp (older builds), LocalAI, whisper.cpp or similar",
        ),
        (8081, "speech-to-text server (taskvoice's default port)"),
        (8000, "vLLM, speaches or similar"),
        (1337, "Jan"),
    ]
    .into_iter()
    .map(|(port, label)| LocalServer {
        base_url: format!("http://127.0.0.1:{port}/v1"),
        label: label.to_string(),
    })
    .collect()
}

/// What a server on this computer said when asked for its models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Models {
    Listed(Vec<String>),
    /// It wants a key before it lists anything.
    NeedsKey,
    /// It answered, but not with a model list.
    Unlisted,
}

/// A server that answered on this computer.
#[derive(Debug, Clone)]
pub(crate) struct Found {
    pub base_url: String,
    pub label: String,
    pub models: Models,
}

impl Found {
    /// One line for the server menu.
    pub fn describe(&self) -> String {
        let models = match &self.models {
            Models::Listed(ids) if ids.len() == 1 => "1 model".to_string(),
            Models::Listed(ids) => format!("{} models", ids.len()),
            Models::NeedsKey => "wants a key".to_string(),
            Models::Unlisted => "lists no models".to_string(),
        };
        format!(
            "{} (running, {}, {models})",
            self.label,
            host_and_port(&self.base_url)
        )
    }
}

/// `127.0.0.1:11434` for `http://127.0.0.1:11434/v1`: the origin without its scheme, for menus.
pub(crate) fn host_and_port(url: &str) -> String {
    let origin = crate::http::diagnostic_origin(url);
    origin
        .split_once("://")
        .map_or(origin.clone(), |(_, rest)| rest.to_string())
}

/// How long the search waits for one port: connecting to a closed port on this computer fails
/// at once, so this only bounds a server that accepts and then stalls.
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

/// Ask every candidate on this computer for its models at once. Candidates that are not on
/// this computer are skipped; ports that do not answer are left out.
pub(crate) async fn discover(candidates: &[LocalServer]) -> Vec<Found> {
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(PROBE_TIMEOUT)
        .timeout(PROBE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        return Vec::new();
    };
    let mut tasks = Vec::new();
    for candidate in candidates.iter().filter(|c| is_local_url(&c.base_url)) {
        let client = client.clone();
        let candidate = candidate.clone();
        tasks.push(tokio::spawn(async move {
            let url = format!("{}/models", candidate.base_url.trim_end_matches('/'));
            let response = client.get(url).send().await.ok()?;
            let models = match response.status().as_u16() {
                200..=299 => match response.json::<serde_json::Value>().await {
                    Ok(body) => model_ids(&body).map_or(Models::Unlisted, Models::Listed),
                    Err(_) => Models::Unlisted,
                },
                401 | 403 => Models::NeedsKey,
                _ => Models::Unlisted,
            };
            Some(Found {
                base_url: candidate.base_url,
                label: candidate.label,
                models,
            })
        }));
    }
    let mut found = Vec::new();
    for task in tasks {
        if let Ok(Some(server)) = task.await {
            found.push(server);
        }
    }
    found
}

/// The model IDs of an OpenAI-style `GET /models` reply (`{"data": [{"id": …}]}`), cleaned for
/// display.
fn model_ids(body: &serde_json::Value) -> Option<Vec<String>> {
    let ids: Vec<String> = body
        .get("data")?
        .as_array()?
        .iter()
        .filter_map(|model| model.get("id")?.as_str())
        .map(crate::ui::sanitize_display_text)
        .filter(|id| !id.trim().is_empty())
        .collect();
    Some(ids)
}

/// Whether a model ID looks like a speech-to-text model, to list those first for speech and
/// last for the language model.
pub(crate) fn looks_like_speech_model(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    [
        "whisper",
        "transcri",
        "parakeet",
        "canary",
        "voxtral",
        "speech",
        "moonshine",
        "sensevoice",
    ]
    .iter()
    .any(|hint| id.contains(hint))
}

/// `ids` with the ones suited to `section` first, keeping their order otherwise.
pub(crate) fn order_for(section: ProviderSection, ids: &[String]) -> Vec<String> {
    let wanted = |id: &String| looks_like_speech_model(id) == (section == ProviderSection::Asr);
    ids.iter()
        .filter(|id| wanted(id))
        .chain(ids.iter().filter(|id| !wanted(id)))
        .cloned()
        .collect()
}

/// What a test request found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TestResult {
    Passed(String),
    Failed {
        failure: ServerFailure,
        summary: String,
        next_step: Option<String>,
    },
    /// Not tested, and why.
    Skipped(String),
}

/// Send `section`'s test request with the settings in `cfg`: one second of silence to the
/// speech-to-text server, or a one-line prompt to the language model. Neither carries any text
/// of the user's. `cancelled` is polled so Ctrl+C ends a slow test.
pub(crate) async fn run_test(
    cfg: &Config,
    section: ProviderSection,
    cancelled: impl Fn() -> bool,
) -> Option<TestResult> {
    let test = crate::doctor::test_server(cfg, section);
    tokio::pin!(test);
    loop {
        tokio::select! {
            result = &mut test => {
                return Some(match result.failure {
                    None => TestResult::Passed(result.summary),
                    Some(failure) => TestResult::Failed {
                        failure,
                        summary: result.summary,
                        next_step: result.next_step,
                    },
                });
            }
            () = tokio::time::sleep(Duration::from_millis(100)) => {
                if cancelled() {
                    return None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn discovery_lists_models_of_servers_on_this_computer_only() {
        let listing = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "object": "list",
                "data": [{"id": "qwen3:8b"}, {"id": "whisper-large-v3"}, {"id": "\u{1b}[31mred"}]
            })))
            .expect(1)
            .mount(&listing)
            .await;
        let locked = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&locked)
            .await;
        let closed = crate::http::tests::closed_local_port_url();
        let candidates = vec![
            LocalServer {
                base_url: format!("{}/v1", listing.uri()),
                label: "One".into(),
            },
            LocalServer {
                base_url: format!("{}/v1", locked.uri()),
                label: "Two".into(),
            },
            LocalServer {
                base_url: closed,
                label: "Closed".into(),
            },
            LocalServer {
                base_url: "https://api.openai.com/v1".into(),
                label: "Not local".into(),
            },
        ];
        let found = discover(&candidates).await;
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(
            found[0].models,
            Models::Listed(vec![
                "qwen3:8b".into(),
                "whisper-large-v3".into(),
                "red".into()
            ])
        );
        assert_eq!(found[1].models, Models::NeedsKey);
        let requests = locked.received_requests().await.unwrap();
        assert!(
            requests
                .iter()
                .all(|r| !r.headers.contains_key("authorization"))
        );
    }

    #[test]
    fn speech_models_come_first_for_speech_and_last_for_the_language_model() {
        let ids = vec!["qwen3:8b".to_string(), "whisper-1".into(), "gemma3".into()];
        assert_eq!(
            order_for(ProviderSection::Asr, &ids),
            ["whisper-1", "qwen3:8b", "gemma3"]
        );
        assert_eq!(
            order_for(ProviderSection::Llm, &ids),
            ["qwen3:8b", "gemma3", "whisper-1"]
        );
    }
}
