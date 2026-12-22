//! What taskvoice sends to the speech and language servers: the audio format of `--file`
//! uploads, command-based transcription, pass-through fields, structured output and connection
//! warm-up. Servers are mocked; no microphone is opened.

use std::fs;
use std::path::Path;

use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

mod support;
use support::{IsolatedEnv, chat_reply, task_installed};

const ONE_TODO: &str = r#"{"items":[{"kind":"todo","description":"Benchmark RoPE","project":null,"due":null,"priority":null,"tags":[]}]}"#;

async fn mock_transcript(asr: &MockServer, text: &str) {
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "text": text })))
        .mount(asr)
        .await;
}

async fn mock_structuring(llm: &MockServer, content: &str) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_reply(content)))
        .mount(llm)
        .await;
}

async fn servers() -> (MockServer, MockServer, IsolatedEnv) {
    let asr = MockServer::start().await;
    let llm = MockServer::start().await;
    let env = IsolatedEnv::new(&format!("{}/v1", asr.uri()), &format!("{}/v1", llm.uri()));
    (asr, llm, env)
}

/// Requests the mock received at `route`.
async fn received(server: &MockServer, route: &str) -> Vec<Request> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.url.path() == route)
        .collect()
}

fn capture_file(env: &IsolatedEnv, file: &Path) -> Value {
    let out = env
        .cmd()
        .args(["--file", file.to_str().unwrap(), "--yes", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// The audio file inside a multipart transcription request: the bytes from `RIFF` to the end
/// of the WAV's own length.
fn uploaded_wav(request: &Request) -> Vec<u8> {
    let body = &request.body;
    let start = body
        .windows(4)
        .position(|w| w == b"RIFF")
        .expect("a WAV in the upload");
    let len = u32::from_le_bytes(body[start + 4..start + 8].try_into().unwrap()) as usize + 8;
    body[start..start + len].to_vec()
}

/// A WAV with a 440 Hz tone at `rate` Hz with `channels` channels, 16-bit.
fn tone_wav(rate: u32, channels: u16, secs: f32) -> Vec<u8> {
    let spec = hound::WavSpec {
        channels,
        sample_rate: rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut cursor = std::io::Cursor::new(Vec::new());
    let mut writer = hound::WavWriter::new(&mut cursor, spec).unwrap();
    for i in 0..(rate as f32 * secs) as usize {
        let t = i as f32 / rate as f32;
        let s = ((std::f32::consts::TAU * 440.0 * t).sin() * 8_000.0) as i16;
        for _ in 0..channels {
            writer.write_sample(s).unwrap();
        }
    }
    writer.finalize().unwrap();
    cursor.into_inner()
}

#[tokio::test]
async fn a_48khz_stereo_file_is_uploaded_as_16khz_mono_and_left_unchanged_on_disk() {
    if !task_installed() {
        return;
    }
    let (asr, llm, env) = servers().await;
    mock_transcript(&asr, "Benchmark RoPE").await;
    mock_structuring(&llm, ONE_TODO).await;
    let original = tone_wav(48_000, 2, 2.0);
    let file = env.repo.join("memo.wav");
    fs::write(&file, &original).unwrap();

    let receipt = capture_file(&env, &file);
    assert_eq!(receipt["items"].as_array().unwrap().len(), 1);

    let [upload] = received(&asr, "/v1/audio/transcriptions")
        .await
        .try_into()
        .unwrap();
    let wav = uploaded_wav(&upload);
    let reader = hound::WavReader::new(std::io::Cursor::new(&wav)).unwrap();
    let spec = reader.spec();
    assert_eq!(
        (spec.channels, spec.sample_rate, spec.bits_per_sample),
        (1, 16_000, 16)
    );
    assert!(
        (reader.duration() as i64 - 32_000).abs() <= 2,
        "{}",
        reader.duration()
    );
    assert!(
        wav.len() * 5 < original.len(),
        "{} of {} bytes",
        wav.len(),
        original.len()
    );
    assert_eq!(
        fs::read(&file).unwrap(),
        original,
        "the user's file changed"
    );
}

#[tokio::test]
async fn files_the_converter_does_not_handle_are_uploaded_byte_for_byte() {
    if !task_installed() {
        return;
    }
    let (asr, llm, env) = servers().await;
    mock_transcript(&asr, "Benchmark RoPE").await;
    mock_structuring(&llm, ONE_TODO).await;

    // A compressed file, a WAV whose header cannot be read, and one already in speech format.
    let mp3 = b"ID3\x04\x00\x00\x00\x00\x00\x00 not really audio".to_vec();
    let broken = b"RIFF\x24\x00\x00\x00WAVEjunkjunkjunk".to_vec();
    let speech = tone_wav(16_000, 1, 0.5);
    for (name, bytes) in [
        ("memo.mp3", &mp3),
        ("broken.wav", &broken),
        ("speech.wav", &speech),
    ] {
        let file = env.repo.join(name);
        fs::write(&file, bytes).unwrap();
        capture_file(&env, &file);
        let uploads = received(&asr, "/v1/audio/transcriptions").await;
        let body = &uploads.last().unwrap().body;
        assert!(
            body.windows(bytes.len()).any(|w| w == bytes.as_slice()),
            "{name} was not sent as it is"
        );
    }
}
