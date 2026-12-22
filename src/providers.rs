//! The speech-to-text and language-model clients, built in one place from the configuration.
//!
//! Every workflow that talks to both servers (captures, questions, the hotkey worker,
//! meetings, digests) gets them from [`Providers`], so a new ASR backend, a proxy setting or a
//! timeout policy changes here once. Both clients share one HTTP client, so ASR and LLM requests
//! reuse each other's keep-alive connections when they go to the same server.
//!
//! While the user speaks, [`Providers::warm_up`] opens the connections the capture is about to
//! need, so the first requests after the recording skip DNS, TCP and TLS setup.

use std::time::Duration;

use reqwest::Url;
use tokio::task::JoinHandle;

use crate::asr::AsrClient;
use crate::config::Config;
use crate::http::build_http_client;
use crate::llm::LlmClient;

/// How long one warm-up request may take before it is given up, silently.
const WARM_UP_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a long recording opens the connections again: below the idle timeouts of common
/// servers and proxies (60 s and more) and of the connection pool (90 s).
const WARM_UP_INTERVAL: Duration = Duration::from_secs(45);
/// The most of a warm-up reply that is read: enough for a model list, so the connection can be
/// reused, and no more.
const WARM_UP_MAX_BODY: usize = 256 * 1024;

/// The configured ASR and LLM clients, sharing one HTTP connection pool.
#[derive(Debug, Clone)]
pub(crate) struct Providers {
    pub(crate) asr: AsrClient,
    pub(crate) llm: LlmClient,
    http: reqwest::Client,
}

/// Which servers a capture is about to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WarmUp {
    /// A recording: speech-to-text, then the language model.
    Both,
    /// An audio file, whose transcription starts at once: only the language model.
    LanguageModel,
}

/// Background warm-up requests, stopped when this is dropped.
#[derive(Debug)]
#[must_use = "dropping it stops the warm-up at once"]
pub(crate) struct Warming(Vec<JoinHandle<()>>);

impl Drop for Warming {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

impl Providers {
    /// The clients for `cfg`'s `[asr]` and `[llm]` settings.
    pub(crate) fn new(cfg: &Config) -> Result<Self, reqwest::Error> {
        Self::with_llm_timeout(cfg, cfg.llm.timeout_secs)
    }

    /// The clients for a meeting: the summary may take longer than a capture's structuring, so
    /// the language model gets at least `meeting.llm_timeout_secs`.
    pub(crate) fn for_meeting(cfg: &Config) -> Result<Self, reqwest::Error> {
        Self::with_llm_timeout(cfg, cfg.meeting.llm_timeout_secs)
    }

    fn with_llm_timeout(cfg: &Config, llm_timeout_secs: u64) -> Result<Self, reqwest::Error> {
        let http = build_http_client(
            cfg.asr
                .timeout_secs
                .max(cfg.llm.timeout_secs)
                .max(llm_timeout_secs),
        )?;
        Ok(Self {
            asr: AsrClient::with_http_client(cfg.asr.clone(), http.clone()),
            llm: LlmClient::with_http_client(cfg.llm.clone(), http.clone())
                .with_timeout_secs(llm_timeout_secs),
            http,
        })
    }

    /// Open connections to the servers `which` names, in the background, and keep them open
    /// every [`WARM_UP_INTERVAL`] until the returned [`Warming`] is dropped. Each warm-up is a
    /// plain `GET {base_url}/models` without the API key or anything the user said; its answer,
    /// whatever it is, only serves to leave a connection in the pool. Failures are ignored and
    /// never logged, so an unreachable server delays nothing. Servers on this machine
    /// (`localhost`, loopback addresses) and a transcription command are skipped: there is no
    /// network setup to save. Must be called within a Tokio runtime.
    pub(crate) fn warm_up(&self, which: WarmUp) -> Warming {
        self.warm_up_targets(which, false)
    }

    fn warm_up_targets(&self, which: WarmUp, include_loopback: bool) -> Warming {
        self.warm_up_targets_inner(which, include_loopback, None)
    }

    fn warm_up_targets_inner(
        &self,
        which: WarmUp,
        include_loopback: bool,
        on_round_done: Option<std::sync::Arc<tokio::sync::Notify>>,
    ) -> Warming {
        let mut urls: Vec<Url> = Vec::new();
        let asr =
            (which == WarmUp::Both && !self.asr.uses_command()).then(|| self.asr.models_url());
        for url in asr.into_iter().chain([self.llm.models_url()]) {
            let Ok(mut url) = Url::parse(&url) else {
                continue;
            };
            // A bare request: nothing that could be a credential (user info, which reqwest
            // would send as Basic authentication, or a query).
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            let remote = include_loopback || !is_this_machine(&url);
            let fresh = !urls.iter().any(|seen| same_origin(seen, &url));
            if remote && fresh && matches!(url.scheme(), "http" | "https") {
                urls.push(url);
            }
        }
        let tasks = urls
            .into_iter()
            .map(|url| {
                let http = self.http.clone();
                let on_round_done = on_round_done.clone();
                tokio::spawn(async move {
                    loop {
                        open_connection(&http, url.clone()).await;
                        if let Some(notify) = &on_round_done {
                            notify.notify_waiters();
                        }
                        tokio::time::sleep(WARM_UP_INTERVAL).await;
                    }
                })
            })
            .collect();
        Warming(tasks)
    }
}

/// One warm-up request; every outcome is ignored.
async fn open_connection(http: &reqwest::Client, url: Url) {
    let request = http.get(url).timeout(WARM_UP_TIMEOUT).send();
    let Ok(Ok(mut response)) = tokio::time::timeout(WARM_UP_TIMEOUT, request).await else {
        return;
    };
    // Read the (small) body so the connection goes back to the pool instead of being closed.
    let mut read = 0;
    while let Ok(Ok(Some(chunk))) = tokio::time::timeout(WARM_UP_TIMEOUT, response.chunk()).await {
        read += chunk.len();
        if read > WARM_UP_MAX_BODY {
            return;
        }
    }
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Whether `url` points at this machine: `localhost` or a loopback address.
fn is_this_machine(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return true;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => {
            let name = host.trim_end_matches('.').to_ascii_lowercase();
            name == "localhost" || name.ends_with(".localhost")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

    use super::*;

    fn config(asr: &str, llm: &str) -> Config {
        let mut cfg = Config::default();
        cfg.asr.base_url = format!("{asr}/v1");
        cfg.asr.api_key = Some("sk-asr-secret".into());
        cfg.llm.base_url = format!("{llm}/v1");
        cfg.llm.api_key = Some("sk-llm-secret".into());
        cfg
    }

    #[tokio::test]
    async fn a_warm_up_is_a_bare_models_request_once_per_server() {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let providers = Providers::new(&config(&server.uri(), &server.uri())).unwrap();
        let warming = providers.warm_up_targets(WarmUp::Both, true);
        crate::test_wait::wait_for_async("a warm-up request", || async {
            let requests = server.received_requests().await?;
            (!requests.is_empty()).then_some(())
        })
        .await;
        // Time for a second, unwanted request to arrive.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let requests = server.received_requests().await.unwrap();
        drop(warming);
        let [request] = requests.try_into().unwrap();
        assert_eq!(request.method.as_str(), "GET");
        assert_eq!(request.url.path(), "/v1/models");
        assert!(request.headers.get("authorization").is_none());
        assert!(request.body.is_empty());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    /// Credentials or a query written into a `base_url` stay out of the warm-up request.
    #[tokio::test]
    async fn a_warm_up_carries_no_user_info_or_query_from_the_base_url() {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let secret = server.uri().replacen("http://", "http://user:SECRETPW@", 1);
        let mut cfg = config(&secret, &secret);
        cfg.llm.base_url = format!("{secret}/v1?api-version=1&key=SECRETQ#part");
        let providers = Providers::new(&cfg).unwrap();
        let warming = providers.warm_up_targets(WarmUp::LanguageModel, true);
        crate::test_wait::wait_for_async("a warm-up request", || async {
            let requests = server.received_requests().await?;
            (!requests.is_empty()).then_some(())
        })
        .await;
        drop(warming);
        let request = &server.received_requests().await.unwrap()[0];
        assert_eq!(request.url.path(), "/v1/models");
        assert_eq!(request.url.query(), None);
        assert!(request.headers.get("authorization").is_none());
    }

    #[test]
    fn servers_on_this_machine_and_a_command_are_not_warmed_up() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let local = Providers::new(&config("http://127.0.0.1:1", "http://localhost:2")).unwrap();
        assert!(local.warm_up(WarmUp::Both).0.is_empty());
        let mut cfg = config("https://asr.example", "https://llm.example");
        cfg.asr.command = vec!["whisper-cli".into(), "{file}".into()];
        let remote = Providers::new(&cfg).unwrap();
        assert_eq!(remote.warm_up(WarmUp::Both).0.len(), 1, "only the LLM");
        assert_eq!(remote.warm_up(WarmUp::LanguageModel).0.len(), 1);
        for (url, here) in [
            ("http://[::1]:8080/v1", true),
            ("http://127.5.5.5/v1", true),
            ("http://LOCALHOST./v1", true),
            ("http://gpu.localhost/v1", true),
            ("https://api.openai.com/v1", false),
            ("http://192.168.1.20:8080/v1", false),
        ] {
            assert_eq!(is_this_machine(&Url::parse(url).unwrap()), here, "{url}");
        }
    }

    /// Far below [`WARM_UP_TIMEOUT`], the wait a warm-up in the foreground would add, and far
    /// above what starting or dropping one takes on a loaded machine.
    const AT_ONCE: Duration = Duration::from_secs(2);

    /// A server that accepts connections and never answers: the warm-up starts in the
    /// background, and dropping it returns at once and closes the connection.
    #[tokio::test]
    async fn a_server_that_never_answers_delays_nothing() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let providers = Providers::new(&config(&address, &address)).unwrap();
        let started = Instant::now();
        let warming = providers.warm_up_targets(WarmUp::Both, true);
        assert!(started.elapsed() < AT_ONCE, "{:?}", started.elapsed());
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut request = vec![0; 1024];
        let read = socket.read(&mut request).await.unwrap();
        assert!(String::from_utf8_lossy(&request[..read]).starts_with("GET /v1/models "));
        let dropped = Instant::now();
        drop(warming);
        assert!(dropped.elapsed() < AT_ONCE, "{:?}", dropped.elapsed());
        let closed = tokio::time::timeout(Duration::from_secs(5), socket.read(&mut request))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(closed, 0, "the abandoned connection is closed");
    }

    /// The warmed connection is the one the next request uses.
    #[tokio::test]
    async fn the_next_request_reuses_the_warmed_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let replies = Arc::new(AtomicUsize::new(0));
        let (counted, replied) = (Arc::clone(&connections), Arc::clone(&replies));
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                counted.fetch_add(1, Ordering::SeqCst);
                let replied = Arc::clone(&replied);
                tokio::spawn(async move {
                    let mut buffer = vec![0; 4096];
                    while let Ok(read) = socket.read(&mut buffer).await {
                        if read == 0 {
                            return;
                        }
                        let reply = "HTTP/1.1 200 OK\r\ncontent-length: 11\r\n\r\n{\"data\":[]}";
                        if socket.write_all(reply.as_bytes()).await.is_err() {
                            return;
                        }
                        replied.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        });
        let providers = Providers::new(&config(&address, &address)).unwrap();
        let round_done = Arc::new(tokio::sync::Notify::new());
        let notified = round_done.notified();
        let warming = providers.warm_up_targets_inner(
            WarmUp::LanguageModel,
            true,
            Some(Arc::clone(&round_done)),
        );
        // Wait until the warm-up task has finished reading the reply and returned the connection
        // to the pool, without a fixed sleep.
        tokio::time::timeout(Duration::from_secs(5), notified)
            .await
            .expect("warm-up round completes");
        assert!(replies.load(Ordering::SeqCst) > 0);
        drop(warming);
        let reply = providers
            .http
            .get(providers.llm.models_url())
            .send()
            .await
            .unwrap();
        assert_eq!(reply.text().await.unwrap(), "{\"data\":[]}");
        assert_eq!(connections.load(Ordering::SeqCst), 1);
    }
}
