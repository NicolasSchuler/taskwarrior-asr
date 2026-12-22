//! Optional semantic search for `ask`: how close in meaning each task or finding is to
//! the question, from the embedding model named by `llm.embedding_model` on the configured
//! server.
//!
//! Off by default. When on, it runs only when not everything in scope fits in the question's
//! budget. Task vectors are cached in `embeddings.bin` in the state directory (mode `0600`,
//! written under `embeddings.lock`), keyed by a SHA-256 of the model name and the text, never
//! the text itself, and kept below [`MAX_CACHE_BYTES`] by dropping the least recently used.
//! The question's vector is not cached. Every failure is returned to the caller, which falls
//! back to keyword matching; a cache that cannot be read or written only costs time.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::llm::{LlmClient, LlmError};
use crate::state::{acquire_blocking_lock, write_private_file_atomic};

const CACHE_FILE: &str = "embeddings.bin";
const CACHE_LOCK: &str = "embeddings.lock";
const MAGIC: &[u8; 8] = b"TVEMB01\n";
/// Largest cache file; the least recently used vectors are dropped to stay below it.
pub(crate) const MAX_CACHE_BYTES: usize = 8 << 20;
/// Most texts embedded for one question; the others keep only their keyword ranking until a
/// later question embeds them.
pub(crate) const MAX_NEW_PER_QUESTION: usize = 256;
/// Texts per `/embeddings` request.
const BATCH_SIZE: usize = 64;
/// Characters of a task's text that are embedded.
pub(crate) const MAX_TEXT_CHARS: usize = 2_000;
/// Longest vector accepted.
const MAX_DIMENSIONS: usize = 8_192;
/// After this long no further batch is sent for the question.
pub(crate) const EMBEDDING_TIME: Duration = Duration::from_secs(15);

type Key = [u8; 32];

struct Entry {
    /// Seconds since the epoch when the vector was last used.
    used: u64,
    vector: Vec<f32>,
}

impl Entry {
    fn size(&self) -> usize {
        RECORD_HEADER + 4 * self.vector.len()
    }
}

/// Key, last use and dimension count before each vector.
const RECORD_HEADER: usize = 32 + 8 + 4;

fn key(origin: &str, model: &str, text: &str) -> Key {
    let mut hasher = Sha256::new();
    hasher.update(b"taskvoice embedding v2\0");
    hasher.update(origin.as_bytes());
    hasher.update(b"\0");
    hasher.update(model.as_bytes());
    hasher.update(b"\0");
    hasher.update(text.as_bytes());
    hasher.finalize().into()
}

fn is_valid_vector(vector: &[f32]) -> bool {
    !vector.is_empty()
        && vector.len() <= MAX_DIMENSIONS
        && vector.iter().all(|value| value.is_finite())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// The records of a cache file, up to the first damaged one; nothing when it is not a cache.
/// Records with non-finite floats are skipped.
fn parse(bytes: &[u8]) -> HashMap<Key, Entry> {
    let mut entries = HashMap::new();
    let Some(mut rest) = bytes.strip_prefix(MAGIC.as_slice()) else {
        return entries;
    };
    while rest.len() >= RECORD_HEADER {
        let (header, body) = rest.split_at(RECORD_HEADER);
        let key: Key = header[..32].try_into().unwrap_or([0; 32]);
        let used = u64::from_le_bytes(header[32..40].try_into().unwrap_or_default());
        let dimensions = u32::from_le_bytes(header[40..44].try_into().unwrap_or_default());
        let dimensions = usize::try_from(dimensions).unwrap_or(usize::MAX);
        if dimensions == 0 || dimensions > MAX_DIMENSIONS || body.len() < 4 * dimensions {
            break;
        }
        let (data, next) = body.split_at(4 * dimensions);
        let vector: Vec<f32> = data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| f32::from_le_bytes(*chunk))
            .collect();
        if is_valid_vector(&vector) {
            entries.insert(key, Entry { used, vector });
        }
        rest = next;
    }
    entries
}

fn encode(entries: &HashMap<Key, Entry>) -> Vec<u8> {
    let valid_size: usize = entries
        .values()
        .filter(|entry| is_valid_vector(&entry.vector))
        .map(Entry::size)
        .sum();
    let mut bytes = Vec::with_capacity(MAGIC.len() + valid_size);
    bytes.extend_from_slice(MAGIC);
    let mut keys: Vec<&Key> = entries.keys().collect();
    keys.sort();
    for key in keys {
        let entry = &entries[key];
        if !is_valid_vector(&entry.vector) {
            continue;
        }
        bytes.extend_from_slice(key);
        bytes.extend_from_slice(&entry.used.to_le_bytes());
        let dimensions = u32::try_from(entry.vector.len()).unwrap_or(u32::MAX);
        bytes.extend_from_slice(&dimensions.to_le_bytes());
        for value in &entry.vector {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
    }
    bytes
}

/// Drop the least recently used entries until the file would fit in `limit` bytes.
fn evict(entries: &mut HashMap<Key, Entry>, limit: usize) {
    let mut size = MAGIC.len() + entries.values().map(Entry::size).sum::<usize>();
    if size <= limit {
        return;
    }
    let mut by_age: Vec<(u64, Key)> = entries.iter().map(|(key, e)| (e.used, *key)).collect();
    by_age.sort();
    for (_, key) in by_age {
        if size <= limit {
            break;
        }
        if let Some(entry) = entries.remove(&key) {
            size -= entry.size();
        }
    }
}

fn load(state_dir: &Path) -> HashMap<Key, Entry> {
    match fs::read(state_dir.join(CACHE_FILE)) {
        // A file far above the limit was not written by this version; start again.
        Ok(bytes) if bytes.len() <= 2 * MAX_CACHE_BYTES => parse(&bytes),
        _ => HashMap::new(),
    }
}

/// Merge `fresh` (new vectors and ones used now) into the cache file under its lock, dropping
/// `stale` keys (e.g. from a changed model dimension) and keeping the file below `limit` bytes.
fn save(
    state_dir: &Path,
    fresh: HashMap<Key, Entry>,
    stale: &HashSet<Key>,
    limit: usize,
) -> io::Result<()> {
    let _lock = acquire_blocking_lock(&state_dir.join(CACHE_LOCK))?;
    let mut entries = load(state_dir);
    for key in stale {
        entries.remove(key);
    }
    entries.extend(fresh);
    evict(&mut entries, limit);
    write_private_file_atomic(&state_dir.join(CACHE_FILE), &encode(&entries), true)
}

/// Cosine similarity, or `None` for vectors of different length, non-finite values, or zero norm.
fn cosine(a: &[f32], b: &[f32]) -> Option<f32> {
    if a.is_empty() || a.len() != b.len() {
        return None;
    }
    let (mut dot, mut norm_a, mut norm_b) = (0.0f64, 0.0f64, 0.0f64);
    for (x, y) in a.iter().zip(b) {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        let (x, y) = (f64::from(*x), f64::from(*y));
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    let norms = norm_a.sqrt() * norm_b.sqrt();
    if !(norms > 0.0 && norms.is_finite()) {
        return None;
    }
    let sim = (dot / norms) as f32;
    sim.is_finite().then_some(sim)
}

/// What a question's semantic search used.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Usage {
    /// `/embeddings` requests sent.
    pub requests: usize,
    /// Task texts embedded now (the rest came from the cache or were left out).
    pub embedded: usize,
}

/// How close in meaning each of `texts` is to `question`, by `model` (cosine similarity), in the
/// order given. Texts without a cached vector are embedded in that order, at most
/// [`MAX_NEW_PER_QUESTION`] and for at most [`EMBEDDING_TIME`] (one request at a time, each
/// bounded by `llm.timeout_secs`); those left over are `None`. Only a failure of the first
/// request, which carries the question, is an error: a later one keeps what arrived.
pub(crate) async fn similarities(
    llm: &LlmClient,
    model: &str,
    state_dir: &Path,
    question: &str,
    texts: &[String],
) -> Result<(Vec<Option<f32>>, Usage), LlmError> {
    similarities_within(llm, model, state_dir, question, texts, MAX_CACHE_BYTES).await
}

async fn similarities_within(
    llm: &LlmClient,
    model: &str,
    state_dir: &Path,
    question: &str,
    texts: &[String],
    limit: usize,
) -> Result<(Vec<Option<f32>>, Usage), LlmError> {
    let origin = llm.origin();
    let mut cached = load(state_dir);
    let keys: Vec<Key> = texts.iter().map(|text| key(&origin, model, text)).collect();
    let mut wanted = HashSet::new();
    let mut pending: Vec<usize> = (0..texts.len())
        .filter(|&index| !cached.contains_key(&keys[index]) && wanted.insert(keys[index]))
        .take(MAX_NEW_PER_QUESTION)
        .collect();

    let mut usage = Usage::default();
    let question_vector;
    let started = Instant::now();
    let now = now_secs();
    let mut fresh: HashMap<Key, Entry> = HashMap::new();
    let mut stale: HashSet<Key> = HashSet::new();

    // First request carries the question and the first missing batch (if any).
    let first_len = pending.len().min(BATCH_SIZE);
    let first_batch: Vec<usize> = pending.drain(..first_len).collect();
    {
        let mut inputs: Vec<&str> = Vec::with_capacity(first_batch.len() + 1);
        inputs.push(question);
        inputs.extend(first_batch.iter().map(|&index| texts[index].as_str()));
        let mut vectors = llm.embed(model, &inputs).await?.into_iter();
        question_vector = vectors.next().unwrap_or_default();
        if !is_valid_vector(&question_vector) {
            return Err(LlmError::InvalidSchema(
                "embedding server returned an empty, oversized, or non-finite vector".into(),
            ));
        }
        let dim = question_vector.len();
        usage.requests += 1;
        for (&index, vector) in first_batch.iter().zip(vectors) {
            if is_valid_vector(&vector) && vector.len() == dim {
                usage.embedded += 1;
                fresh.insert(keys[index], Entry { used: now, vector });
            }
        }
    }

    // Drop cached entries whose dimension no longer matches the model's current vector dimension,
    // and schedule them for re-embedding within the per-question budget.
    let dim = question_vector.len();
    for (index, key) in keys.iter().enumerate() {
        if cached
            .get(key)
            .is_some_and(|entry| entry.vector.len() != dim)
        {
            cached.remove(key);
            stale.insert(*key);
            if usage.embedded + pending.len() < MAX_NEW_PER_QUESTION && wanted.insert(*key) {
                pending.push(index);
            }
        }
    }

    for batch in pending.chunks(BATCH_SIZE) {
        if started.elapsed() >= EMBEDDING_TIME {
            break;
        }
        let inputs: Vec<&str> = batch.iter().map(|&index| texts[index].as_str()).collect();
        let vectors = match llm.embed(model, &inputs).await {
            Ok(vectors) => vectors,
            Err(_) => break,
        };
        usage.requests += 1;
        for (&index, vector) in batch.iter().zip(vectors) {
            if is_valid_vector(&vector) && vector.len() == dim {
                usage.embedded += 1;
                stale.remove(&keys[index]);
                fresh.insert(keys[index], Entry { used: now, vector });
            }
        }
    }

    let scores: Vec<Option<f32>> = keys
        .iter()
        .map(|key| {
            let entry = fresh.get(key).or_else(|| cached.get(key))?;
            cosine(&question_vector, &entry.vector)
        })
        .collect();
    // Only matching-dimension vectors used now count as recently used.
    for key in &keys {
        if let Some(mut entry) = cached.remove(key)
            && entry.vector.len() == dim
        {
            entry.used = now;
            fresh.entry(*key).or_insert(entry);
        }
    }
    // A cache that cannot be written only costs time on the next question.
    let _ = save(state_dir, fresh, &stale, limit);
    Ok((scores, usage))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LlmConfig;
    use serde_json::{Value, json};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    /// A server whose vector for a text is `[1, 0]` when it mentions a tokenizer and `[0, 1]`
    /// otherwise.
    async fn embedding_server() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(|request: &Request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let data: Vec<Value> = body["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .enumerate()
                    .map(|(index, text)| {
                        let about = text.as_str().unwrap().contains("tokenizer");
                        let vector = if about { [1.0, 0.0] } else { [0.0, 1.0] };
                        json!({"index": index, "embedding": vector})
                    })
                    .collect();
                ResponseTemplate::new(200).set_body_json(json!({"data": data}))
            })
            .mount(&server)
            .await;
        server
    }

    fn client(server: &MockServer) -> LlmClient {
        LlmClient::new(LlmConfig {
            base_url: format!("{}/v1", server.uri()),
            ..LlmConfig::default()
        })
        .unwrap()
    }

    fn texts(items: &[&str]) -> Vec<String> {
        items.iter().map(ToString::to_string).collect()
    }

    #[tokio::test]
    async fn vectors_are_cached_by_model_and_text_and_the_question_is_not() {
        let server = embedding_server().await;
        let llm = client(&server);
        let state = tempfile::tempdir().unwrap();
        let items = texts(&["Kept the v1 tokenizer", "Book the venue", "Book the venue"]);

        let (scores, usage) = similarities(&llm, "m", state.path(), "the tokenizer?", &items)
            .await
            .unwrap();
        assert_eq!(scores, [Some(1.0), Some(0.0), Some(0.0)]);
        // One request: the question and the two distinct texts.
        assert_eq!(
            usage,
            Usage {
                requests: 1,
                embedded: 2
            }
        );

        let (again, usage) = similarities(&llm, "m", state.path(), "the venue?", &items)
            .await
            .unwrap();
        assert_eq!(again, [Some(0.0), Some(1.0), Some(1.0)]);
        assert_eq!(
            usage,
            Usage {
                requests: 1,
                embedded: 0
            }
        );
        let sent: Vec<Value> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| serde_json::from_slice(&request.body).unwrap())
            .collect();
        assert_eq!(sent[1], json!({"model": "m", "input": ["the venue?"]}));

        // Another model has its own vectors; only digests and vectors are stored.
        let (_, usage) = similarities(&llm, "other", state.path(), "q", &items)
            .await
            .unwrap();
        assert_eq!(usage.embedded, 2);
        let file = fs::read(state.path().join(CACHE_FILE)).unwrap();
        assert!(!String::from_utf8_lossy(&file).contains("venue"));
        assert_eq!(load(state.path()).len(), 4);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(state.path().join(CACHE_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[tokio::test]
    async fn the_cache_stays_below_its_limit_and_a_damaged_file_is_replaced() {
        let server = embedding_server().await;
        let llm = client(&server);
        let state = tempfile::tempdir().unwrap();
        fs::write(state.path().join(CACHE_FILE), b"TVEMB01\n\x01\x02").unwrap();
        let items: Vec<String> = (0..10).map(|n| format!("task {n}")).collect();
        // Room for three two-dimensional records.
        let limit = MAGIC.len() + 3 * (RECORD_HEADER + 8);
        similarities_within(&llm, "m", state.path(), "q", &items, limit)
            .await
            .unwrap();
        let bytes = fs::read(state.path().join(CACHE_FILE)).unwrap();
        assert!(bytes.len() <= limit, "{}", bytes.len());
        assert_eq!(parse(&bytes).len(), 3);
    }

    #[tokio::test]
    async fn at_most_a_fixed_number_of_texts_is_embedded_per_question() {
        let server = embedding_server().await;
        let llm = client(&server);
        let state = tempfile::tempdir().unwrap();
        let items: Vec<String> = (0..MAX_NEW_PER_QUESTION + 10)
            .map(|n| format!("task {n}"))
            .collect();
        let (scores, usage) = similarities(&llm, "m", state.path(), "q", &items)
            .await
            .unwrap();
        assert_eq!(usage.embedded, MAX_NEW_PER_QUESTION);
        assert_eq!(usage.requests, MAX_NEW_PER_QUESTION.div_ceil(BATCH_SIZE));
        assert!(scores[..MAX_NEW_PER_QUESTION].iter().all(Option::is_some));
        assert!(scores[MAX_NEW_PER_QUESTION..].iter().all(Option::is_none));
    }

    #[tokio::test]
    async fn only_a_failure_of_the_first_request_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let state = tempfile::tempdir().unwrap();
        let failing = client(&server).with_retry_policy(crate::http::tests::FAST_RETRIES);
        let result = similarities(&failing, "m", state.path(), "q", &texts(&["a"])).await;
        assert!(
            matches!(result, Err(LlmError::HttpStatus { status: 500, .. })),
            "{result:?}"
        );

        // With the question answered, a later failure only leaves the rest unranked.
        let partial = PartialServer::start(BATCH_SIZE + 1).await;
        let items: Vec<String> = (0..2 * BATCH_SIZE).map(|n| format!("task {n}")).collect();
        let (scores, usage) = similarities(&client(&partial.0), "m", state.path(), "q", &items)
            .await
            .unwrap();
        assert_eq!(
            usage,
            Usage {
                requests: 1,
                embedded: BATCH_SIZE
            }
        );
        assert!(scores[..BATCH_SIZE].iter().all(Option::is_some));
        assert!(scores[BATCH_SIZE..].iter().all(Option::is_none));
        assert_eq!(load(state.path()).len(), BATCH_SIZE);
    }

    /// A server that answers the first request with `count` vectors and fails every later one.
    struct PartialServer(MockServer);

    impl PartialServer {
        async fn start(count: usize) -> Self {
            let server = MockServer::start().await;
            let data: Vec<Value> = (0..count)
                .map(|index| json!({"index": index, "embedding": [0.5, 0.5]}))
                .collect();
            Mock::given(method("POST"))
                .and(path("/v1/embeddings"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": data})))
                .up_to_n_times(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/v1/embeddings"))
                .respond_with(ResponseTemplate::new(400))
                .mount(&server)
                .await;
            Self(server)
        }
    }

    #[tokio::test]
    async fn an_unusable_reply_is_an_error_for_the_caller() {
        for reply in [
            json!({"data": [{"embedding": [1.0, 0.0]}]}),
            json!({"data": [{"embedding": [1.0]}, {"embedding": [1.0, 0.0]}]}),
            json!({"data": [{"embedding": []}, {"embedding": []}]}),
            json!({"object": "error"}),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/embeddings"))
                .respond_with(ResponseTemplate::new(200).set_body_json(reply.clone()))
                .mount(&server)
                .await;
            let state = tempfile::tempdir().unwrap();
            let result =
                similarities(&client(&server), "m", state.path(), "q", &texts(&["a"])).await;
            assert!(
                matches!(result, Err(LlmError::InvalidSchema(_))),
                "{reply}: {result:?}"
            );
            assert!(!state.path().join(CACHE_FILE).exists());
        }
    }

    #[tokio::test]
    async fn dimension_change_and_different_origins_self_heal_cache_and_reject_non_finite() {
        // Non-finite vectors are rejected by is_valid_vector and never persisted.
        assert!(!is_valid_vector(&[f32::NAN, 1.0]));
        assert!(!is_valid_vector(&[f32::INFINITY, 1.0]));
        assert!(!is_valid_vector(&[]));

        // Two origins with the same model name and text get distinct cache keys.
        assert_ne!(
            key("http://host-a:8080/v1", "embed", "hello"),
            key("http://host-b:8080/v1", "embed", "hello")
        );

        // Pre-populate cache with a 2-dim vector for the same server/model/text;
        // when the server now returns 3-dim vectors, stale 2-dim entries are re-embedded.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .respond_with(|req: &wiremock::Request| {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                let n = body["input"].as_array().unwrap().len();
                let data: Vec<Value> = (0..n)
                    .map(|index| json!({"index": index, "embedding": [1.0, 0.0, 0.0]}))
                    .collect();
                ResponseTemplate::new(200).set_body_json(json!({"data": data}))
            })
            .mount(&server)
            .await;
        let state = tempfile::tempdir().unwrap();
        let llm = client(&server);
        let k = key(&llm.origin(), "m", "task alpha");
        let mut seed = HashMap::new();
        seed.insert(
            k,
            Entry {
                used: now_secs(),
                vector: vec![1.0, 0.0],
            },
        );
        save(state.path(), seed, &HashSet::new(), MAX_CACHE_BYTES).unwrap();

        let (scores, usage) = similarities(&llm, "m", state.path(), "q", &texts(&["task alpha"]))
            .await
            .unwrap();
        assert_eq!(usage.embedded, 1, "mismatched dimension was re-embedded");
        assert!(scores[0].is_some());
        let cached = load(state.path());
        assert_eq!(cached[&k].vector.len(), 3);
    }
}
