//! Request behaviour shared by the ASR and LLM clients: bounded retries of failures that can
//! plausibly succeed when sent again, all within one overall deadline per request, naming what a
//! failed connection actually ran into, and quoting a server's response body in an error
//! message without letting it control the terminal.
//!
//! It does not build HTTP clients ([`crate::asr::build_http_client`] does) or interpret
//! response bodies; each client decides which of its outcomes are [`Attempt::Transient`].

use std::collections::hash_map::RandomState;
use std::error::Error as StdError;
use std::future::Future;
use std::hash::BuildHasher;
use std::net::IpAddr;
use std::time::{Duration, Instant, SystemTime};

use reqwest::StatusCode;
use reqwest::header::{HeaderMap, RETRY_AFTER};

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
    /// Anything else, such as a connection dropped while the request was being sent.
    Other,
}

impl ConnectFailure {
    /// Whether sending the request again can plausibly help. A failed TLS handshake fails the
    /// same way every time.
    pub fn is_transient(self) -> bool {
        !matches!(self, Self::Tls)
    }
}

/// Classify a send error that is not the request's own deadline and describe it, keeping the
/// underlying cause. `server` names the local server to suggest starting (e.g.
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
    let root = root_cause(err);

    if err.is_dns() {
        return (
            ConnectFailure::NameResolution,
            format!("could not resolve host `{host}`: {root}"),
        );
    }
    if has_io_error(err, |kind| kind == std::io::ErrorKind::ConnectionRefused) {
        let local = is_local_url(url);
        let details = if local {
            format!(
                "connection refused by {authority} (is your local {server} server running?): {root}"
            )
        } else {
            format!("connection refused by {authority}: {root}")
        };
        return (ConnectFailure::Refused { local }, details);
    }
    if err.is_connect() && err.is_timeout() {
        return (
            ConnectFailure::TimedOut,
            format!(
                "no connection to {authority} within {}s: {root}",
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
            format!("TLS handshake with {authority} failed: {root}"),
        );
    }
    (ConnectFailure::Other, root)
}

/// Whether a send error should be retried: connection failures other than TLS, and requests
/// that broke off while being sent. Builder and redirect errors are final.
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

/// The innermost error in `err`'s source chain, which names the actual cause.
fn root_cause(err: &reqwest::Error) -> String {
    let mut cause: &dyn StdError = err;
    while let Some(next) = cause.source() {
        cause = next;
    }
    cause.to_string()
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

/// A server's response `body` as quoted in an error message: escape sequences and control
/// characters removed (line breaks and tabs become spaces), since the message can reach the
/// terminal, then trimmed and cut to `max_chars` characters with `…` marking the cut.
pub fn error_body_excerpt(body: &str, max_chars: usize) -> String {
    let cleaned = crate::ui::sanitize_display_text(body);
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let prefix: String = trimmed.chars().take(max_chars).collect();
        format!("{prefix}…")
    }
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

    /// A port on this machine that nothing listens on.
    pub(crate) fn closed_local_port_url() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        format!("http://{addr}/v1")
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

    #[tokio::test]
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
        assert!(started.elapsed() < Duration::from_millis(300));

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
        assert!(is_transient_send_error(&err, failure));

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
        assert!(
            details.starts_with("could not resolve host `taskvoice-endpoint.invalid`: "),
            "{details}"
        );
        assert!(
            details.contains("no such host: taskvoice-endpoint.invalid"),
            "the resolver's own message is kept: {details}"
        );
        assert!(!details.contains("running?"), "{details}");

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
