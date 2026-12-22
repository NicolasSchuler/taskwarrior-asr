//! Shared HTTP client construction, request deadlines, retry policy and safe diagnostics.
//! Endpoints own the request body and the interpretation of successful responses.

use std::collections::hash_map::RandomState;
use std::error::Error as StdError;
use std::future::Future;
use std::hash::BuildHasher;
use std::net::IpAddr;
use std::time::{Duration, SystemTime};

use reqwest::StatusCode;
use reqwest::header::{HeaderMap, RETRY_AFTER};
// The standard clock, except in tests that pause tokio's.
use tokio::time::Instant;

/// The least deadline of any request, and so the least `asr.timeout_secs` and `llm.timeout_secs`:
/// a server that is loading a model needs more than a moment.
pub const MIN_TIMEOUT_SECS: u64 = 5;

/// Build a shared HTTP client with a short TCP connect timeout so ASR and LLM requests
/// reuse TLS sessions and keep-alive connections across the pipeline. Transcription and chat
/// requests set their own overall deadline, which replaces `timeout_secs` for them.
///
/// Redirects are allowed only within the same host (preserving scheme+port, or upgrading `http`
/// to `https` on that same host), so audio, transcripts, and prompts are never redirected to a
/// different host.
pub fn build_http_client(timeout_secs: u64) -> Result<reqwest::Client, reqwest::Error> {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        let Some(prev) = attempt.previous().last() else {
            return attempt.follow();
        };
        let next = attempt.url();
        let same_host = prev.host() == next.host();
        let same_userinfo =
            prev.username() == next.username() && prev.password() == next.password();
        let same_origin = same_host
            && same_userinfo
            && prev.scheme() == next.scheme()
            && prev.port_or_known_default() == next.port_or_known_default();
        let safe_upgrade = same_host
            && same_userinfo
            && prev.scheme() == "http"
            && next.scheme() == "https"
            && prev.port_or_known_default() == Some(80)
            && next.port_or_known_default() == Some(443);
        if same_origin || safe_upgrade {
            attempt.follow()
        } else {
            attempt.error("refusing cross-host, cross-port, or scheme-downgrading HTTP redirect")
        }
    });
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(Duration::from_secs(timeout_secs.max(MIN_TIMEOUT_SECS)))
        .redirect(policy)
        .build()
}

/// At most this many sends per request: the first attempt plus two retries.
pub const MAX_ATTEMPTS: u32 = 3;

/// The wait before retry `n` (1-based) is a random duration between half of and the full
/// `BACKOFF_BASE * 2^(n-1)`: 0.25-0.5 s before the first retry, 0.5-1 s before the second.
/// The randomness keeps several clients that failed together from retrying in lockstep.
pub const BACKOFF_BASE: Duration = Duration::from_millis(500);

/// Longest `Retry-After` wait honoured. A server asking for longer is treated as unavailable
/// for now, and its failure is reported instead of retried.
pub const RETRY_AFTER_CAP: Duration = Duration::from_secs(10);

/// A retry is only sent when at least this much of the request's deadline is left after the
/// wait; a shorter attempt would end in a timeout that hides the server's real answer.
pub const MIN_TIME_FOR_RETRY: Duration = Duration::from_secs(1);

/// The connect timeout of every ASR/LLM HTTP client.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How often and how patiently a request is retried. Production code uses
/// [`RetryPolicy::default`]; tests shrink the waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub backoff_base: Duration,
    pub retry_after_cap: Duration,
    pub min_time_for_retry: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: MAX_ATTEMPTS,
            backoff_base: BACKOFF_BASE,
            retry_after_cap: RETRY_AFTER_CAP,
            min_time_for_retry: MIN_TIME_FOR_RETRY,
        }
    }
}

impl RetryPolicy {
    /// The jittered wait before retry `retry` (1-based).
    fn backoff(&self, retry: u32) -> Duration {
        let full = self
            .backoff_base
            .saturating_mul(1u32 << (retry.saturating_sub(1)).min(16));
        full.mul_f64(0.5 + 0.5 * random_fraction())
    }
}

/// A uniformly distributed number in `[0, 1)`, without a dependency: each `RandomState` hashes
/// with this thread's randomly seeded keys, advanced on every call. Plenty for backoff jitter.
fn random_fraction() -> f64 {
    let bits = RandomState::new().hash_one(0u8);
    (bits >> 11) as f64 / (1u64 << 53) as f64
}

/// What one send of a request came to.
pub enum Attempt<T, E> {
    /// Success, or a failure that would fail the same way again.
    Finished(Result<T, E>),
    /// A failure that can plausibly succeed when sent again; `retry_after` is the wait the
    /// server asked for, if any.
    Transient {
        error: E,
        retry_after: Option<Duration>,
    },
}

/// Send a request through `attempt` until it finishes, retrying transient failures according to
/// `policy` without ever running past `deadline` (measured from this call). `attempt` gets the
/// 1-based attempt number and the time left, which it must use as that send's timeout, and has
/// to build its request body afresh each time. A wait between attempts is a plain `sleep`
/// inside the returned future, so dropping the future (a cancelled spinner) cancels it too.
pub async fn send_with_retries<T, E, F>(
    policy: RetryPolicy,
    deadline: Duration,
    mut attempt: impl FnMut(u32, Duration) -> F,
) -> Result<T, E>
where
    F: Future<Output = Attempt<T, E>>,
{
    let started = Instant::now();
    let mut number = 1;
    loop {
        let remaining = deadline.saturating_sub(started.elapsed());
        let (error, retry_after) = match attempt(number, remaining).await {
            Attempt::Finished(result) => return result,
            Attempt::Transient { error, retry_after } => (error, retry_after),
        };
        if number >= policy.max_attempts {
            return Err(error);
        }
        let wait = match retry_after {
            Some(wait) if wait > policy.retry_after_cap => return Err(error),
            Some(wait) => wait,
            None => policy.backoff(number),
        };
        let left_after_wait = deadline
            .saturating_sub(started.elapsed())
            .saturating_sub(wait);
        if left_after_wait < policy.min_time_for_retry {
            return Err(error);
        }
        tokio::time::sleep(wait).await;
        number += 1;
    }
}

/// Whether an HTTP status may go away when the request is sent again: request timeout, rate
/// limiting, and server-side errors. Every other 4xx (including 401/403) is final.
pub fn is_transient_status(status: StatusCode) -> bool {
    status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

/// The wait a `Retry-After` header asks for, given as seconds or as an HTTP date.
pub fn retry_after(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let at: SystemTime = chrono::DateTime::parse_from_rfc2822(value).ok()?.into();
    Some(at.duration_since(now).unwrap_or(Duration::ZERO))
}

/// What a failed attempt to reach a server ran into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectFailure {
    /// Nothing accepted the connection. `local` when the address is this machine.
    Refused { local: bool },
    /// The host name in `base_url` did not resolve.
    NameResolution,
    /// The TCP connection opened but the TLS handshake failed (an `https://` URL pointing at a
    /// plain-HTTP server, or a certificate problem).
    Tls,
    /// No connection within [`CONNECT_TIMEOUT`].
    TimedOut,
    /// `base_url` is not an `http://` or `https://` address with a host, so nothing was sent.
    InvalidAddress,
    /// Anything else, such as a connection dropped while the request was being sent.
    Other,
}

impl ConnectFailure {
    /// Whether sending the request again can plausibly help: only a connection that timed out or
    /// broke off. A refused connection (nothing listens there), a host name that does not
    /// resolve and a failed TLS handshake fail the same way a moment later, so retrying them
    /// would only delay the error.
    pub fn is_transient(self) -> bool {
        matches!(self, Self::TimedOut | Self::Other)
    }
}

/// Whether `url` is an `http://` or `https://` address with a host.
pub(crate) fn is_http_address(url: &str) -> bool {
    reqwest::Url::parse(url)
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
}

/// Classify the cause without printing arbitrary error text from the resolver or provider.
/// `server` names the local server to suggest starting (e.g.
/// "Whisper/Parakeet") when a local address refused the connection.
pub fn describe_connect_error(
    err: &reqwest::Error,
    url: &str,
    server: &str,
) -> (ConnectFailure, String) {
    let parsed = reqwest::Url::parse(url).ok();
    let host = parsed
        .as_ref()
        .and_then(|u| u.host_str())
        .unwrap_or("?")
        .to_string();
    let authority = match parsed.as_ref().and_then(|u| u.port_or_known_default()) {
        Some(port) => format!("{host}:{port}"),
        None => host.clone(),
    };
    let https = parsed.as_ref().is_some_and(|u| u.scheme() == "https");

    if err.is_dns() {
        return (
            ConnectFailure::NameResolution,
            format!("could not resolve host `{host}`"),
        );
    }
    if has_io_error(err, |kind| kind == std::io::ErrorKind::ConnectionRefused) {
        let local = is_local_url(url);
        let details = if local {
            format!("connection refused by {authority} (is your local {server} server running?)")
        } else {
            format!("connection refused by {authority}")
        };
        return (ConnectFailure::Refused { local }, details);
    }
    if err.is_connect() && err.is_timeout() {
        return (
            ConnectFailure::TimedOut,
            format!(
                "no connection to {authority} within {}s",
                CONNECT_TIMEOUT.as_secs()
            ),
        );
    }
    // rustls reports handshake and certificate failures as `InvalidData` I/O errors.
    if err.is_connect()
        && https
        && has_io_error(err, |kind| kind == std::io::ErrorKind::InvalidData)
    {
        return (
            ConnectFailure::Tls,
            format!("TLS handshake with {authority} failed"),
        );
    }
    if err.is_builder() && !is_http_address(url) {
        return (
            ConnectFailure::InvalidAddress,
            "it is not an http:// or https:// address with a host, so nothing was sent".to_string(),
        );
    }
    let detail = if err.is_redirect() {
        "HTTP redirect rejected"
    } else if err.is_builder() {
        "invalid request configuration"
    } else {
        "could not send the HTTP request"
    };
    (ConnectFailure::Other, detail.to_string())
}

/// Whether a send error should be retried: connections that timed out or broke off while the
/// request was sent ([`ConnectFailure::is_transient`]). Builder and redirect errors are final.
pub fn is_transient_send_error(err: &reqwest::Error, failure: ConnectFailure) -> bool {
    (err.is_connect() || err.is_request()) && failure.is_transient()
}

/// Whether `url` points at this machine (`localhost` or a loopback/unspecified address).
pub fn is_local_url(url: &str) -> bool {
    let Some(parsed) = reqwest::Url::parse(url).ok() else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    match unbracketed.parse::<IpAddr>() {
        Ok(ip) => ip.is_loopback() || ip.is_unspecified(),
        Err(_) => host.eq_ignore_ascii_case("localhost") || host.ends_with(".localhost"),
    }
}

/// Whether an I/O error of a matching kind is in `err`'s source chain, including I/O errors
/// carried as another I/O error's payload (which `source()` skips; rustls's TLS errors arrive
/// that way).
fn has_io_error(err: &reqwest::Error, matches: impl Fn(std::io::ErrorKind) -> bool) -> bool {
    let mut source = err.source();
    while let Some(cause) = source {
        let mut io = cause.downcast_ref::<std::io::Error>();
        while let Some(inner) = io {
            if matches(inner.kind()) {
                return true;
            }
            io = inner
                .get_ref()
                .and_then(|payload| payload.downcast_ref::<std::io::Error>());
        }
        source = cause.source();
    }
    false
}

/// `base_url`, a server's configured address such as `https://host/v1`, joined with an endpoint
/// path such as `chat/completions`. A query in the address stays after the path
/// (`https://host/openai?api-version=1` gives `https://host/openai/chat/completions?api-version=1`),
/// and a fragment, which is never sent, goes. An address without either is joined as text.
pub(crate) fn endpoint_url(base_url: &str, endpoint: &str) -> String {
    let joined = |base: &str| format!("{}/{endpoint}", base.trim_end_matches('/'));
    match reqwest::Url::parse(base_url) {
        Ok(mut url) if url.query().is_some() || url.fragment().is_some() => {
            let path = joined(url.path());
            url.set_path(&path);
            url.set_fragment(None);
            url.into()
        }
        _ => joined(base_url),
    }
}

/// Keep credentials, deployment paths and query parameters out of diagnostics.
pub(crate) fn diagnostic_origin(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some())
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_else(|| "configured endpoint".to_string())
}

/// A fixed label for a provider's error body: never an excerpt of it. A server may repeat
/// arbitrary input (the transcript, the prompt, a key), so the body only decides which of two
/// fixed categories is shown.
pub fn error_body_category(body: &str) -> &'static str {
    if body.to_ascii_lowercase().contains("model") {
        "model request rejected"
    } else {
        "response body omitted"
    }
}

/// Successful transcription or chat envelope. The content type is for decoding only.
pub(crate) struct ResponseBody {
    pub text: String,
    pub content_type: String,
}

/// Endpoint-independent failures. No variant retains the request, bearer token or error body.
pub(crate) enum RequestError {
    Timeout,
    Connection {
        failure: ConnectFailure,
        details: String,
        attempts: u32,
    },
    Status {
        status: u16,
        diagnostic: String,
        attempts: u32,
    },
    Invalid(&'static str),
    /// The connection broke while a streamed body was arriving.
    Interrupted,
}

// Bound both a declared response length and a streamed response without Content-Length.
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 4096;

async fn read_text(mut response: reqwest::Response, limit: usize) -> Result<String, RequestError> {
    const TOO_LARGE: &str = "provider response exceeds the size limit";
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        return Err(RequestError::Invalid(TOO_LARGE));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|err| {
        if err.is_timeout() {
            RequestError::Timeout
        } else {
            RequestError::Invalid("failed to read the provider response")
        }
    })? {
        if chunk.len() > limit - bytes.len() {
            return Err(RequestError::Invalid(TOO_LARGE));
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(|_| RequestError::Invalid("provider response is not UTF-8"))
}

/// Build a fresh request, including a new multipart body where applicable, for each send.
/// One deadline covers sending, receiving the response and all waits between attempts.
pub(crate) async fn request(
    url: &str,
    local_server: &str,
    api_key: Option<&str>,
    retry: RetryPolicy,
    deadline: Duration,
    build: impl Fn() -> Result<reqwest::RequestBuilder, reqwest::Error>,
) -> Result<ResponseBody, RequestError> {
    send_with_retries(retry, deadline, |attempts, remaining| {
        let sent = send_checked(url, local_server, api_key, attempts, remaining, build());
        async move {
            match sent.await {
                Attempt::Finished(Ok(response)) => {
                    let content_type = content_type(&response);
                    Attempt::Finished(
                        read_text(response, MAX_RESPONSE_BYTES)
                            .await
                            .map(|text| ResponseBody { text, content_type }),
                    )
                }
                Attempt::Finished(Err(error)) => Attempt::Finished(Err(error)),
                Attempt::Transient { error, retry_after } => {
                    Attempt::Transient { error, retry_after }
                }
            }
        }
    })
    .await
}

/// A successful response whose body arrives piece by piece, such as a streamed chat answer; see
/// [`open_stream`]. The request's deadline still covers the whole body.
pub(crate) struct StreamingBody {
    response: reqwest::Response,
    /// The response's `Content-Type`, lowercased.
    pub content_type: String,
    received: usize,
}

impl StreamingBody {
    /// The next piece of the body, `None` at its end. A broken connection is
    /// [`RequestError::Interrupted`], the deadline [`RequestError::Timeout`], and more than
    /// [`MAX_RESPONSE_BYTES`] in total is refused.
    pub(crate) async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, RequestError> {
        let chunk = self.response.chunk().await.map_err(|err| {
            if err.is_timeout() {
                RequestError::Timeout
            } else {
                RequestError::Interrupted
            }
        })?;
        let Some(chunk) = chunk else {
            return Ok(None);
        };
        if chunk.len() > MAX_RESPONSE_BYTES - self.received {
            return Err(RequestError::Invalid(
                "provider response exceeds the size limit",
            ));
        }
        self.received += chunk.len();
        Ok(Some(chunk.to_vec()))
    }

    /// The rest of the body as text, for a server that answered all at once.
    pub(crate) async fn into_text(self) -> Result<String, RequestError> {
        read_text(self.response, MAX_RESPONSE_BYTES - self.received).await
    }
}

/// Like [`request`], but return as soon as a successful response has started, so its body can be
/// read as it arrives. Failures before that are retried as in [`request`]; nothing is retried
/// once the body has started.
pub(crate) async fn open_stream(
    url: &str,
    local_server: &str,
    api_key: Option<&str>,
    retry: RetryPolicy,
    deadline: Duration,
    build: impl Fn() -> Result<reqwest::RequestBuilder, reqwest::Error>,
) -> Result<StreamingBody, RequestError> {
    let response = send_with_retries(retry, deadline, |attempts, remaining| {
        send_checked(url, local_server, api_key, attempts, remaining, build())
    })
    .await?;
    Ok(StreamingBody {
        content_type: content_type(&response),
        response,
        received: 0,
    })
}

fn content_type(response: &reqwest::Response) -> String {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// `req` with `key` as its one `Authorization`. reqwest turns a user name and password in the
/// URL into Basic authentication when the request is built, and `bearer_auth` would add the key
/// as a second header, which a server may ignore for the first: the configured key wins. A key
/// that is not a valid header value goes through `bearer_auth`, which fails the request as
/// before.
fn with_bearer_key(req: reqwest::RequestBuilder, key: &str) -> reqwest::RequestBuilder {
    match reqwest::header::HeaderValue::try_from(format!("Bearer {key}")) {
        Ok(mut value) => {
            value.set_sensitive(true);
            let mut headers = HeaderMap::new();
            headers.insert(reqwest::header::AUTHORIZATION, value);
            req.headers(headers)
        }
        Err(_) => req.bearer_auth(key),
    }
}

/// Send one attempt of a request and classify the outcome: a successful status finishes with the
/// response (its body unread); failures are final or transient as described on [`request`].
async fn send_checked(
    url: &str,
    local_server: &str,
    api_key: Option<&str>,
    attempts: u32,
    remaining: Duration,
    builder: Result<reqwest::RequestBuilder, reqwest::Error>,
) -> Attempt<reqwest::Response, RequestError> {
    let Ok(mut req) = builder else {
        return Attempt::Finished(Err(RequestError::Invalid("could not construct request")));
    };
    if let Some(key) = api_key {
        req = with_bearer_key(req, key);
    }
    let response = match req.timeout(remaining).send().await {
        Ok(response) => response,
        Err(err) if err.is_timeout() && !err.is_connect() => {
            return Attempt::Finished(Err(RequestError::Timeout));
        }
        Err(err) => {
            let (failure, details) = describe_connect_error(&err, url, local_server);
            let error = RequestError::Connection {
                failure,
                details,
                attempts,
            };
            return if is_transient_send_error(&err, failure) {
                Attempt::Transient {
                    error,
                    retry_after: None,
                }
            } else {
                Attempt::Finished(Err(error))
            };
        }
    };

    let status = response.status();
    if !status.is_success() {
        let retry_after = retry_after(response.headers(), SystemTime::now());
        // Only doctor needs to distinguish a rejected model from a bad request.
        // Preserve the status if its optional diagnostic body is oversized or broken.
        let body = if matches!(status.as_u16(), 400 | 422) {
            read_text(response, MAX_ERROR_BYTES)
                .await
                .unwrap_or_default()
        } else {
            String::new()
        };
        let error = RequestError::Status {
            status: status.as_u16(),
            diagnostic: error_body_category(&body).to_string(),
            attempts,
        };
        return if is_transient_status(status) {
            Attempt::Transient { error, retry_after }
        } else {
            Attempt::Finished(Err(error))
        };
    }
    Attempt::Finished(Ok(response))
}

/// " (after N attempts)" for an error message when a request was sent more than once.
pub fn attempts_note(attempts: u32) -> String {
    if attempts > 1 {
        format!(" (after {attempts} attempts)")
    } else {
        String::new()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Short waits so retry tests stay fast; the structure matches production.
    pub(crate) const FAST_RETRIES: RetryPolicy = RetryPolicy {
        max_attempts: MAX_ATTEMPTS,
        backoff_base: Duration::from_millis(20),
        retry_after_cap: Duration::from_secs(2),
        min_time_for_retry: Duration::from_millis(50),
    };

    #[test]
    fn an_endpoint_goes_after_the_path_and_before_the_query() {
        for (base, joined) in [
            ("http://h:1/v1", "http://h:1/v1/models"),
            ("http://h:1/v1/", "http://h:1/v1/models"),
            (
                "https://h/openai?api-version=1",
                "https://h/openai/models?api-version=1",
            ),
            ("https://h/v1/?a=1&b=2#part", "https://h/v1/models?a=1&b=2"),
            ("https://h?a=1", "https://h/models?a=1"),
            ("https://u:p@h/v1", "https://u:p@h/v1/models"),
        ] {
            assert_eq!(endpoint_url(base, "models"), joined, "{base}");
        }
    }

    /// A port on this machine that refuses connections (see `tests/support/net.rs`).
    pub(crate) fn closed_local_port_url() -> String {
        crate::test_net::unreachable_url()
    }

    #[test]
    fn diagnostics_only_use_the_endpoint_origin_and_known_error_categories() {
        assert_eq!(
            diagnostic_origin("https://user:PRIVATE@example.com:8000/PRIVATE?auth=PRIVATE"),
            "https://example.com:8000"
        );
        assert_eq!(diagnostic_origin("PRIVATE"), "configured endpoint");
        assert_eq!(error_body_category("PRIVATE"), "response body omitted");
        assert_eq!(
            error_body_category("invalid MODEL PRIVATE"),
            "model request rejected"
        );
    }

    #[tokio::test]
    async fn a_provider_response_over_the_budget_is_rejected_without_printing_it() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("PRIVATE"))
            .mount(&server)
            .await;
        let response = build_http_client(5)
            .unwrap()
            .get(server.uri())
            .send()
            .await
            .unwrap();
        assert!(matches!(
            read_text(response, 4).await,
            Err(RequestError::Invalid(
                "provider response exceeds the size limit"
            ))
        ));
    }

    #[test]
    fn backoff_is_jittered_within_half_to_full_exponential_step() {
        let policy = RetryPolicy::default();
        for _ in 0..200 {
            let first = policy.backoff(1);
            assert!(first >= Duration::from_millis(250) && first <= Duration::from_millis(500));
            let second = policy.backoff(2);
            assert!(second >= Duration::from_millis(500) && second <= Duration::from_secs(1));
        }
        let distinct: std::collections::HashSet<_> = (0..20).map(|_| policy.backoff(1)).collect();
        assert!(distinct.len() > 1, "backoff is not jittered");
    }

    #[test]
    fn only_timeouts_rate_limits_and_server_errors_are_transient_statuses() {
        for code in [408, 429, 500, 502, 503, 504] {
            assert!(
                is_transient_status(StatusCode::from_u16(code).unwrap()),
                "{code}"
            );
        }
        for code in [400, 401, 403, 404, 413, 422] {
            assert!(
                !is_transient_status(StatusCode::from_u16(code).unwrap()),
                "{code}"
            );
        }
    }

    #[test]
    fn retry_after_reads_seconds_and_http_dates() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut headers = HeaderMap::new();
        assert_eq!(retry_after(&headers, now), None);
        headers.insert(RETRY_AFTER, "3".parse().unwrap());
        assert_eq!(retry_after(&headers, now), Some(Duration::from_secs(3)));
        // 1_700_000_000 is Tue, 14 Nov 2023 22:13:20 GMT.
        headers.insert(
            RETRY_AFTER,
            "Tue, 14 Nov 2023 22:13:25 GMT".parse().unwrap(),
        );
        assert_eq!(retry_after(&headers, now), Some(Duration::from_secs(5)));
        headers.insert(
            RETRY_AFTER,
            "Tue, 14 Nov 2023 22:00:00 GMT".parse().unwrap(),
        );
        assert_eq!(retry_after(&headers, now), Some(Duration::ZERO));
        headers.insert(RETRY_AFTER, "soon".parse().unwrap());
        assert_eq!(retry_after(&headers, now), None);
    }

    #[tokio::test]
    async fn retries_stop_after_the_attempt_limit_and_report_the_last_error() {
        let counter = AtomicU32::new(0);
        let calls = &counter;
        let result: Result<(), u32> =
            send_with_retries(FAST_RETRIES, Duration::from_secs(5), |n, _| async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Attempt::Transient {
                    error: n,
                    retry_after: None,
                }
            })
            .await;
        assert_eq!(result, Err(MAX_ATTEMPTS));
        assert_eq!(counter.load(Ordering::SeqCst), MAX_ATTEMPTS);
    }

    /// On tokio's paused clock, which only moves when every task waits for it: the elapsed time
    /// is the time the retries waited, however busy the machine is.
    #[tokio::test(start_paused = true)]
    async fn retries_never_wait_past_the_deadline_or_beyond_the_retry_after_cap() {
        // A Retry-After that would end after the deadline is not waited for.
        let started = Instant::now();
        let result: Result<(), u32> = send_with_retries(
            FAST_RETRIES,
            Duration::from_millis(400),
            |n, _| async move {
                Attempt::Transient {
                    error: n,
                    retry_after: Some(Duration::from_millis(500)),
                }
            },
        )
        .await;
        assert_eq!(result, Err(1));
        assert_eq!(started.elapsed(), Duration::ZERO);

        // Nor is one longer than the cap, however long the deadline.
        let result: Result<(), u32> =
            send_with_retries(FAST_RETRIES, Duration::from_secs(60), |n, _| async move {
                Attempt::Transient {
                    error: n,
                    retry_after: Some(Duration::from_secs(3)),
                }
            })
            .await;
        assert_eq!(result, Err(1));

        // Each attempt is offered only the time that is left.
        let offered = std::sync::Mutex::new(Vec::new());
        let offered_ref = &offered;
        let _: Result<(), u32> =
            send_with_retries(FAST_RETRIES, Duration::from_secs(5), |n, left| async move {
                offered_ref.lock().unwrap().push(left);
                Attempt::Transient {
                    error: n,
                    retry_after: None,
                }
            })
            .await;
        let offered = offered.into_inner().unwrap();
        assert_eq!(offered.len(), 3);
        assert!(offered.windows(2).all(|w| w[1] < w[0]), "{offered:?}");
        assert!(offered[0] <= Duration::from_secs(5));
    }

    #[test]
    fn local_urls_are_loopback_or_localhost_only() {
        for url in [
            "http://127.0.0.1:8081/v1",
            "http://localhost:8080/v1",
            "http://[::1]:9000/v1",
            "http://0.0.0.0:8000",
        ] {
            assert!(is_local_url(url), "{url}");
        }
        for url in [
            "https://api.openai.com/v1",
            "http://192.168.1.20:8080/v1",
            "not a url",
        ] {
            assert!(!is_local_url(url), "{url}");
        }
    }

    /// Fails every name lookup, as an unknown host does.
    struct FailingResolver;

    impl reqwest::dns::Resolve for FailingResolver {
        fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
            let message = format!("no such host: {}", name.as_str());
            Box::pin(async move { Err(message.into()) })
        }
    }

    #[tokio::test]
    async fn connection_failures_name_refused_unresolvable_and_tls_causes() {
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .no_proxy()
            .build()
            .unwrap();

        let refused_url = closed_local_port_url();
        let err = http.get(&refused_url).send().await.unwrap_err();
        let (failure, details) = describe_connect_error(&err, &refused_url, "Whisper");
        assert_eq!(failure, ConnectFailure::Refused { local: true });
        assert!(
            details.contains("is your local Whisper server running?"),
            "{details}"
        );
        assert!(details.to_lowercase().contains("refused"), "{details}");
        // Nothing listens there: sending again within a second would be refused the same way.
        assert!(!is_transient_send_error(&err, failure));

        // A resolver that fails every lookup stands in for the system resolver, so the result
        // does not depend on its timing and no lookup or request leaves this machine.
        let no_dns = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .no_proxy()
            .dns_resolver(std::sync::Arc::new(FailingResolver))
            .build()
            .unwrap();
        let unresolvable = "http://taskvoice-endpoint.invalid/v1";
        let err = no_dns.get(unresolvable).send().await.unwrap_err();
        let (failure, details) = describe_connect_error(&err, unresolvable, "Whisper");
        assert_eq!(failure, ConnectFailure::NameResolution);
        assert_eq!(
            details,
            "could not resolve host `taskvoice-endpoint.invalid`"
        );
        assert!(!details.contains("no such host"));
        assert!(!details.contains("running?"), "{details}");
        assert!(!is_transient_send_error(&err, failure));

        // `https://` against a plain-HTTP server fails the TLS handshake.
        let plain = wiremock::MockServer::start().await;
        let tls_url = plain.uri().replace("http://", "https://");
        let err = http.get(&tls_url).send().await.unwrap_err();
        let (failure, details) = describe_connect_error(&err, &tls_url, "Whisper");
        assert_eq!(failure, ConnectFailure::Tls);
        assert!(
            details.starts_with("TLS handshake with 127.0.0.1:"),
            "{details}"
        );
        assert!(!is_transient_send_error(&err, failure));
    }
}
