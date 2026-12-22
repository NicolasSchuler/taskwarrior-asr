//! The speech-to-text and language-model clients, built in one place from the configuration.
//!
//! Every workflow that talks to both servers (captures, questions, the hotkey worker,
//! meetings, digests) gets them from [`Providers`], so a new ASR backend, a proxy setting or a
//! timeout policy changes here once. Both clients share one HTTP client, so ASR and LLM requests
//! reuse each other's keep-alive connections when they go to the same server.

use crate::asr::AsrClient;
use crate::config::Config;
use crate::http::build_http_client;
use crate::llm::LlmClient;

/// The configured ASR and LLM clients, sharing one HTTP connection pool.
#[derive(Debug, Clone)]
pub(crate) struct Providers {
    pub(crate) asr: AsrClient,
    pub(crate) llm: LlmClient,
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
            llm: LlmClient::with_http_client(cfg.llm.clone(), http)
                .with_timeout_secs(llm_timeout_secs),
        })
    }
}
