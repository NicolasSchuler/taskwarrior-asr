use super::analysis::has_prior_good_summary;
use super::live::{
    ConfirmDiscardKey, LiveProgress, LiveScreen, confirm_discard_key, is_meeting_cancel_key,
    live_capture_warnings,
};
use super::notes::{
    delete_meeting_session, delete_meeting_session_scoped, slugify_title, write_meeting_markdown,
};
use super::store::{
    list_meeting_sessions, load_meeting_session, lock_session, save_meeting_session,
    session_chunks_dir, session_dir,
};
use super::*;
use crate::audio::ChunkedCaptureSummary;
use crate::domain::{ItemKind, StructuredItem};
use crate::llm::{MeetingAnalysis, MeetingBookmark};
use crate::ui::UiContext;
use crate::ui::input::LastCancelKey;
use chrono::Utc;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::Ordering;

#[test]
fn holding_esc_or_ctrl_c_never_discards_a_meeting_recording_and_only_y_does() {
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    for key in [esc, ctrl_c] {
        for &(initial, interval) in &crate::ui::input::HELD_KEY_TIMINGS {
            let times = crate::ui::input::held_key_press_times(
                Duration::from_millis(initial),
                Duration::from_millis(interval),
                Duration::from_secs(5),
            );
            // As the recording loop does: the first press opens the question (recording longer
            // than 10 s), every later one goes through the question.
            let start = Instant::now();
            let mut last = LastCancelKey::default();
            last.since_previous(true, start);
            for &at in &times[1..] {
                let since = last.since_previous(is_meeting_cancel_key(&key), start + at);
                assert_eq!(
                    confirm_discard_key(&key, since),
                    ConfirmDiscardKey::Ignore,
                    "{key:?} at {at:?}"
                );
            }
            // Released, then pressed again after a pause: keeps recording.
            let again =
                *times.last().unwrap() + crate::ui::input::HELD_KEY_GAP + Duration::from_millis(1);
            let since = last.since_previous(true, start + again);
            assert_eq!(confirm_discard_key(&key, since), ConfirmDiscardKey::Keep);
        }
    }

    // A quick second tap inside the gap leaves the question open; a separate press closes it.
    let ms = Duration::from_millis;
    assert_eq!(
        confirm_discard_key(&esc, Some(ms(250))),
        ConfirmDiscardKey::Ignore
    );
    assert_eq!(
        confirm_discard_key(&esc, Some(crate::ui::input::HELD_KEY_GAP + ms(1))),
        ConfirmDiscardKey::Keep
    );
    assert_eq!(confirm_discard_key(&esc, None), ConfirmDiscardKey::Keep);
    // `y` discards and `n` keeps recording, whatever the timing; Enter still finishes; other
    // keys do nothing.
    let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
    assert_eq!(
        confirm_discard_key(&key('y'), Some(ms(10))),
        ConfirmDiscardKey::Discard
    );
    assert_eq!(
        confirm_discard_key(&key('n'), Some(ms(10))),
        ConfirmDiscardKey::Keep
    );
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        confirm_discard_key(&enter, Some(ms(10))),
        ConfirmDiscardKey::Finish
    );
    assert_eq!(
        confirm_discard_key(&key(' '), Some(ms(10))),
        ConfirmDiscardKey::Ignore
    );
    // A plain `c` is not a cancel key.
    assert!(!is_meeting_cancel_key(&key('c')));
    assert_eq!(
        confirm_discard_key(&key('c'), Some(ms(10))),
        ConfirmDiscardKey::Ignore
    );
}
use crate::domain::Priority;
use crate::llm::MeetingTopic;
use tempfile::TempDir;

#[test]
fn parse_attendees_splits_commas_and_deduplicates() {
    let raw = vec!["Alice, Bob ".into(), "bob".into(), "Charlie, ".into()];
    assert_eq!(parse_attendees(&raw), vec!["Alice", "Bob", "Charlie"]);
}

#[test]
fn slugify_and_offset_formatting_are_clean() {
    assert_eq!(
        slugify_title("Weekly ML Sync: FlashAttention-3 / RoPE!"),
        "weekly-ml-sync-flashattention-3-rope"
    );
    assert_eq!(slugify_title("   !!!  "), "meeting");
    assert_eq!(format_offset_ts(65.0), "01:05");
    assert_eq!(format_offset_ts(3725.0), "01:02:05");
    assert_eq!(format_human_duration(45.0), "45s");
    assert_eq!(format_human_duration(754.0), "12m 34s");
    assert_eq!(format_human_duration(3900.0), "1h 05m");
}

#[test]
fn session_persistence_lookup_markdown_and_delete_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path().join("state");
    let md_dir = tmp.path().join("notes");

    let now = Utc::now();
    let mut rec = MeetingRecord {
        id: "20261206-120000-abc123".into(),
        created_at: now,
        updated_at: now,
        title: "ICML Architecture Sync".into(),
        project: Some("paper.icml".into()),
        attendees: vec!["Alice".into(), "Bob".into()],
        duration_secs: Some(1520.0),
        source: "mic".into(),
        status: MeetingStatus::Summarized,
        bookmarks: vec![MeetingBookmark {
            offset_secs: 420.0,
            note: Some("switch to cosine schedule".into()),
        }],
        chunks: vec![MeetingChunkRecord {
            index: 0,
            start_secs: 0.0,
            end_secs: 120.0,
            audio_filename: None,
            status: ChunkStatus::Transcribed,
            transcript: Some("Alice will run the ablation by Friday.".into()),
            error: None,
            segments: Vec::new(),
        }],
        transcript: "Alice will run the ablation by Friday.".into(),
        analysis: Some(MeetingAnalysis {
            left_out: Vec::new(),
            title: "ICML Architecture Sync".into(),
            summary: "Aligned on cosine LR schedule and Friday ablation deadline.".into(),
            key_decisions: vec!["Adopt cosine LR schedule for all 7B runs".into()],
            discussion_topics: vec![MeetingTopic {
                topic: "Training stability".into(),
                bullets: vec!["Gradient spikes disappeared below lr=3e-4".into()],
            }],
            open_questions: vec!["Do we have 8xH100 quota for next week?".into()],
            items: vec![StructuredItem {
                kind: ItemKind::Todo,
                description: "[Alice] Run cosine ablation".into(),
                target: None,
                project: None,
                due: Some("2026-12-11T23:59:59".into()),
                wait: None,
                priority: Some(Priority::H),
                tags: vec!["ablation".into()],
            }],
            decision_times: Vec::new(),
            speakers: Vec::new(),
        }),
        markdown_path: None,
        committed_task_count: 1,
        progress: Default::default(),
        committed_uuids: vec![],
        warning: None,
        keep_audio: Some(false),
        speakers: None,
        source_cwd: None,
        source_meetings_dir: Some(md_dir.clone()),
        instructions: None,
        saved_tasks: Vec::new(),
    };

    let md_path = write_meeting_markdown(&rec, tmp.path(), &md_dir, None, None, false).unwrap();
    assert!(md_path.exists());
    assert!(md_path.is_absolute());
    rec.markdown_path = Some(md_path.clone());
    save_meeting_session(&state, &rec).unwrap();

    let md_text = fs::read_to_string(&md_path).unwrap();
    assert!(md_text.contains("# ICML Architecture Sync"));
    assert!(md_text.contains("## Executive Summary"));
    assert!(md_text.contains("Adopt cosine LR schedule"));
    assert!(md_text.contains("[Alice] Run cosine ablation"));
    assert!(md_text.contains("`[07:00]` switch to cosine schedule"));
    assert!(md_text.contains("## Transcript"));

    // Lookup by latest, exact ID, and prefix (a substring that is not a prefix does not match).
    assert_eq!(load_meeting_session(&state, "latest").unwrap().id, rec.id);
    assert_eq!(load_meeting_session(&state, "20261206").unwrap().id, rec.id);
    assert!(load_meeting_session(&state, "abc123").is_err());
    assert_eq!(list_meeting_sessions(&state, Some("paper"), 10).len(), 1);
    assert_eq!(
        list_meeting_sessions(&state, Some("paper-other"), 10).len(),
        0
    );

    // Delete by prefix removes session dir and optionally markdown
    delete_meeting_session(&state, "20261206", true).unwrap();
    assert!(list_meeting_sessions(&state, None, 10).is_empty());
    assert!(!md_path.exists());
}

#[tokio::test]
async fn live_chunk_pipeline_persists_wav_immediately_and_survives_skip_asr_cancel() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let asr_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(250))
                .set_body_json(serde_json::json!({"text": "Chunk zero transcribed"})),
        )
        .mount(&asr_server)
        .await;

    let tmp = TempDir::new().unwrap();
    let state = tmp.path().join("state");
    let now = Utc::now();
    let id = "20261206-150000-live01".to_string();
    let rec = MeetingRecord {
        id: id.clone(),
        created_at: now,
        updated_at: now,
        title: "Live Pipeline Test".into(),
        project: Some("paper".into()),
        attendees: vec!["Alice".into()],
        duration_secs: None,
        source: "mic".into(),
        status: MeetingStatus::Recording,
        bookmarks: vec![],
        chunks: vec![],
        transcript: String::new(),
        analysis: None,
        markdown_path: None,
        committed_task_count: 0,
        progress: Default::default(),
        committed_uuids: vec![],
        warning: None,
        keep_audio: Some(true),
        speakers: None,
        source_cwd: None,
        source_meetings_dir: None,
        instructions: None,
        saved_tasks: Vec::new(),
    };
    save_meeting_session(&state, &rec).unwrap();

    let (tx, rx, _spent_buffers) = crate::audio::chunk_channel(16);
    let asr = AsrClient::new(crate::config::AsrConfig {
        base_url: format!("{}/v1", asr_server.uri()),
        ..Default::default()
    })
    .unwrap();

    let pipeline = spawn_live_chunk_pipeline(
        rx,
        ChunkAsr {
            client: &asr,
            parallel: 1,
            speakers: crate::config::SpeakerLabels::Off,
        },
        lock_session(&state, &id).unwrap(),
        rec,
        vec!["RoPE".into()],
        true,
    );

    let tone: Vec<f32> = (0..16_000).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
    tx.send(crate::audio::RawAudioChunk {
        index: 0,
        start_secs: 0.0,
        end_secs: 1.0,
        source_sample_rate: 16_000,
        target_sample_rate: 16_000,
        mono_samples: tone.clone(),
        peak_rms: 0.25,
    })
    .await
    .unwrap();

    // The disk spooler writes chunk_0000.wav and session.json while ASR is still sleeping.
    let chunk0_path = session_chunks_dir(&state, &id).join("chunk_0000.wav");
    crate::test_wait::wait_for_async("chunk_0000.wav before recording stops", || async {
        chunk0_path.exists().then_some(())
    })
    .await;

    // Send chunk 1 and flip `skip_asr` so chunk 1 is spooled to disk without ASR.
    pipeline.skip_asr.store(true, Ordering::Relaxed);
    tx.send(crate::audio::RawAudioChunk {
        index: 1,
        start_secs: 1.0,
        end_secs: 2.0,
        source_sample_rate: 16_000,
        target_sample_rate: 16_000,
        mono_samples: tone,
        peak_rms: 0.25,
    })
    .await
    .unwrap();
    drop(tx);

    pipeline.spool_handle.await.unwrap().unwrap();
    pipeline.asr_handle.await.unwrap().unwrap();

    let reloaded = load_meeting_session(&state, &id).unwrap();
    assert_eq!(reloaded.chunks.len(), 2);
    assert!(
        session_chunks_dir(&state, &id)
            .join("chunk_0001.wav")
            .exists()
    );
    assert_eq!(reloaded.chunks[1].status, ChunkStatus::Pending);

    // Also verify orphan chunk reconciliation recovers WAVs absent from `chunks`.
    let mut orphan_rec = reloaded;
    orphan_rec.chunks.pop();
    rebuild_orphan_chunks_if_needed(&lock_session(&state, &id).unwrap(), &mut orphan_rec).unwrap();
    assert_eq!(orphan_rec.chunks.len(), 2);
    assert_eq!(
        orphan_rec.chunks[1].audio_filename.as_deref(),
        Some("chunk_0001.wav")
    );
}

fn live_test_record(id: &str) -> MeetingRecord {
    let now = Utc::now();
    MeetingRecord {
        id: id.into(),
        created_at: now,
        updated_at: now,
        title: "Live Pipeline Test".into(),
        project: Some("paper".into()),
        attendees: vec![],
        duration_secs: None,
        source: "mic".into(),
        status: MeetingStatus::Recording,
        bookmarks: vec![],
        chunks: vec![],
        transcript: String::new(),
        analysis: None,
        markdown_path: None,
        committed_task_count: 0,
        progress: Default::default(),
        committed_uuids: vec![],
        warning: None,
        keep_audio: Some(true),
        speakers: None,
        source_cwd: None,
        source_meetings_dir: None,
        instructions: None,
        saved_tasks: Vec::new(),
    }
}

#[test]
fn a_reused_note_path_is_not_owned_by_the_previous_session() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let note = state.join("shared.md");
    let mut first = live_test_record("first");
    first.markdown_path =
        Some(write_meeting_markdown(&first, state, state, Some(&note), None, false).unwrap());
    save_meeting_session(state, &first).unwrap();
    let second = live_test_record("second");
    write_meeting_markdown(&second, state, state, Some(&note), None, false).unwrap();
    let expected = fs::read(&note).unwrap();
    assert!(write_meeting_markdown(&first, state, state, None, None, false).is_err());
    assert!(delete_meeting_session(state, "first", true).is_err());
    assert_eq!(fs::read(&note).unwrap(), expected);
    assert!(load_meeting_session(state, "first").is_ok());
}

fn start_test_pipeline(
    session: &SessionLock,
    record: MeetingRecord,
    asr: AsrClient,
) -> (live::LivePipelineHandles, ChunkedCaptureSummary) {
    let (capture, callback, _levels, chunks) =
        ChunkedAudioCapture::without_stream(1, 8_000, 8_000, 15, None);
    let asr = ChunkAsr {
        client: &asr,
        parallel: 1,
        speakers: crate::config::SpeakerLabels::Off,
    };
    let pipeline = spawn_live_chunk_pipeline(chunks, asr, session.clone(), record, vec![], true);
    callback.ingest(&[0.3_f32; 8_000], |s| s);
    drop(callback);
    (pipeline, capture.stop())
}

#[tokio::test]
async fn cancellation_during_live_transcription_keeps_a_reprocessable_chunk() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(120))
                .set_body_json(serde_json::json!({"text":"late answer"})),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"text":"recovered words"})),
        )
        .mount(&server)
        .await;
    let asr = AsrClient::new(crate::config::AsrConfig {
        base_url: format!("{}/v1", server.uri()),
        ..Default::default()
    })
    .unwrap();
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let rec = live_test_record("interrupted");
    let session = SessionLock::start(state, &rec.id).unwrap();
    session.save(&rec).unwrap();
    let (pipeline, capture) = start_test_pipeline(&session, rec, asr.clone());
    crate::test_wait::wait_for_async("the first ASR request", || async {
        let requests = server.received_requests().await?;
        (!requests.is_empty()).then_some(())
    })
    .await;
    let bookmark = MeetingBookmark {
        offset_secs: 0.5,
        note: Some("Decision".into()),
    };
    // Well below the 120 s the first answer takes, and the 60 s ASR timeout.
    let (_, cancelled) = tokio::time::timeout(
        Duration::from_secs(30),
        pipeline.finish(&session, capture, vec![bookmark], 0, |progress| {
            progress.in_flight
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(cancelled);
    drop(session);
    let (session, mut saved) = lock_selected(state, "interrupted", None).unwrap();
    assert_eq!(saved.duration_secs, Some(1.0));
    assert_eq!(saved.bookmarks[0].note.as_deref(), Some("Decision"));
    assert_eq!(saved.chunks[0].status, ChunkStatus::Pending);
    assert!(
        session
            .chunks_dir()
            .unwrap()
            .join("chunk_0000.wav")
            .is_file()
    );
    let ctx = resolve_context(
        &Config::default(),
        state,
        state,
        Some("paper"),
        false,
        false,
    );
    let ui = UiContext::plain_for_tests(80);
    let mut renderer = InlineRenderer::new(ui);
    assert!(
        !transcribe_pending_or_failed_chunks(
            &mut renderer,
            ChunkAsr {
                client: &asr,
                parallel: 1,
                speakers: crate::config::SpeakerLabels::Off,
            },
            &session,
            &mut saved,
            &ctx,
            ui,
        )
        .await
        .unwrap()
    );
    let recovered = load_meeting_session(state, "interrupted").unwrap();
    assert_eq!(recovered.chunks[0].status, ChunkStatus::Transcribed);
    assert!(recovered.transcript.contains("recovered words"));
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn stopping_the_live_pipeline_joins_disk_writes_before_releasing_the_session() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let record = live_test_record("stopped");
    let session = SessionLock::start(state, &record.id).unwrap();
    session.save(&record).unwrap();
    let asr = AsrClient::new(crate::config::AsrConfig {
        base_url: crate::http::tests::closed_local_port_url(),
        ..Default::default()
    })
    .unwrap();
    let (pipeline, _) = start_test_pipeline(&session, record, asr);
    pipeline.stop().await.unwrap();
    drop(session);
    let (lock, saved) = lock_selected(state, "stopped", None).unwrap();
    assert_eq!(saved.chunks.len(), 1);
    let file = saved.chunks[0].audio_filename.as_deref().unwrap();
    assert!(lock.chunks_dir().unwrap().join(file).is_file());
}

#[tokio::test]
async fn live_storage_failure_releases_the_workers_and_reports_missing_audio() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let rec = live_test_record("storage-error");
    let session = SessionLock::start(state, &rec.id).unwrap();
    session.save(&rec).unwrap();
    fs::write(session_chunks_dir(state, &rec.id), "not a directory").unwrap();
    let asr = AsrClient::new(crate::config::AsrConfig {
        base_url: crate::http::tests::closed_local_port_url(),
        ..Default::default()
    })
    .unwrap();
    let (pipeline, capture) = start_test_pipeline(&session, rec, asr);
    let error = pipeline
        .finish(&session, capture, vec![], 0, |_| false)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("Some audio may be missing"),
        "{error:#}"
    );
    drop(session);
    let (_session, saved) = lock_selected(state, "storage-error", None).unwrap();
    assert!(saved.chunks.is_empty());
}

#[tokio::test]
async fn an_unwritten_chunk_cannot_be_recovered_by_reprocessing() {
    let tmp = TempDir::new().unwrap();
    let rec = live_test_record("unwritten");
    let session = SessionLock::start(tmp.path(), &rec.id).unwrap();
    session.save(&rec).unwrap();
    fs::create_dir_all(session.chunks_dir().unwrap().join("chunk_0000.wav")).unwrap();
    let asr = AsrClient::new(crate::config::AsrConfig {
        base_url: crate::http::tests::closed_local_port_url(),
        ..Default::default()
    })
    .unwrap();
    let (pipeline, capture) = start_test_pipeline(&session, rec, asr);
    let (mut rec, cancelled) = pipeline
        .finish(&session, capture, vec![], 0, |_| false)
        .await
        .unwrap();
    assert!(!cancelled);
    assert_eq!(rec.chunks[0].status, ChunkStatus::Failed);
    assert!(rec.chunks[0].audio_filename.is_none());
    assert!(
        load_meeting_session(tmp.path(), "unwritten")
            .unwrap()
            .chunks[0]
            .error
            .as_deref()
            .unwrap()
            .contains("failed writing audio chunk")
    );
    let err = finalize_chunks_and_cleanup(&session, &mut rec, false).unwrap_err();
    assert!(
        err.to_string().contains(
            "1 part of the recording could not be transcribed, and no audio of it is left"
        ),
        "{err}"
    );
    assert!(!err.to_string().contains("audio preserved"));
    assert!(!rec.warning.as_deref().unwrap().contains("reprocess"));
}

#[test]
fn failed_audio_cleanup_keeps_the_chunk_association() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let mut rec = live_test_record("cleanup");
    rec.keep_audio = Some(false);
    let path = session_chunks_dir(state, &rec.id).join("chunk_0000.wav");
    // A directory cannot be unlinked as a file, even by root.
    fs::create_dir_all(&path).unwrap();
    rec.chunks.push(MeetingChunkRecord {
        index: 0,
        start_secs: 0.0,
        end_secs: 15.0,
        audio_filename: Some("chunk_0000.wav".into()),
        status: ChunkStatus::Transcribed,
        transcript: Some("already transcribed".into()),
        error: None,
        segments: Vec::new(),
    });
    let session = SessionLock::acquire(state, &rec.id).unwrap();
    finalize_chunks_and_cleanup(&session, &mut rec, false).unwrap();
    assert!(rec.chunks[0].audio_filename.is_some());
    assert_eq!(
        rec.warning.as_deref(),
        Some(
            "Could not delete the audio of 1 part of the recording. Look in the meeting's audio folder"
        )
    );
    fs::remove_dir(&path).unwrap();
    fs::write(&path, "audio").unwrap();
    rebuild_orphan_chunks_if_needed(&session, &mut rec).unwrap();
    assert_eq!(rec.chunks.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_pipeline_writes_every_chunk_to_disk_while_asr_lags_and_stop_returns_promptly() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // More chunks than the chunk queue and the former 8-slot ASR queue held together.
    const CHUNKS: usize = 30;
    const RATE: u32 = 8_000;
    // Only bounds a hang; nothing here depends on how fast this machine is.
    const DEADLINE: Duration = Duration::from_secs(60);

    // The ASR server answers nothing until every chunk is on disk, so a writer that waited for
    // it would never finish.
    let (answer_asr, asr_may_answer) = std::sync::mpsc::channel::<()>();
    let asr_may_answer = Mutex::new(asr_may_answer);
    let asr_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(move |_: &wiremock::Request| {
            // Returns once `answer_asr` is dropped, also when an assertion fails.
            let _ = asr_may_answer.lock().unwrap().recv();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"text": "words"}))
        })
        .mount(&asr_server)
        .await;
    // Declared after the server so that it is dropped first: the server's drop waits for a
    // request in progress, and a failed assertion would hang instead of being reported.
    let answer_asr = answer_asr;
    let asr = AsrClient::new(crate::config::AsrConfig {
        base_url: format!("{}/v1", asr_server.uri()),
        ..Default::default()
    })
    .unwrap()
    .with_test_timing(crate::http::tests::FAST_RETRIES, 2 * DEADLINE);

    let tmp = TempDir::new().unwrap();
    let state = tmp.path().join("state");
    let rec = live_test_record("20261210-100000-slow01");
    save_meeting_session(&state, &rec).unwrap();

    let (capture, callback, _levels, chunks) =
        ChunkedAudioCapture::without_stream(1, RATE, RATE, 15, None);
    let pipeline = spawn_live_chunk_pipeline(
        chunks,
        ChunkAsr {
            client: &asr,
            parallel: 1,
            speakers: crate::config::SpeakerLabels::Off,
        },
        lock_session(&state, &rec.id).unwrap(),
        rec.clone(),
        vec![],
        true,
    );

    // Continuous sound: a chunk is handed over every 30 s of audio. It arrives far faster than
    // real time, so wait for each chunk to reach the disk: a writer that gets no CPU for a
    // moment would otherwise fall minutes of audio behind, where the capture stops itself.
    let second = vec![0.3_f32; RATE as usize];
    let record_t0 = Instant::now();
    for written in 1..=CHUNKS {
        for _ in 0..30 {
            callback.ingest(&second, |s| s);
        }
        while pipeline.shared_record.lock().unwrap().chunks.len() < written {
            assert!(
                record_t0.elapsed() < DEADLINE,
                "chunk {written} of {CHUNKS} never reached the disk"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
    callback.ingest(&second[..RATE as usize / 2], |s| s);
    drop(callback);
    let fed = CHUNKS * 30 * RATE as usize + RATE as usize / 2;

    let stop_t0 = Instant::now();
    let summary = tokio::task::spawn_blocking(move || capture.stop())
        .await
        .unwrap();
    let stop_took = stop_t0.elapsed();
    tokio::time::timeout(DEADLINE, pipeline.spool_handle)
        .await
        .expect("the writer waits for ASR")
        .unwrap()
        .unwrap();

    // Generous for a loaded machine; a stop that waited for the writer or ASR never returns.
    assert!(
        stop_took < Duration::from_secs(10),
        "stop waited {stop_took:?}"
    );
    assert!(!summary.buffer_limit_hit, "the writer fell behind");
    assert_eq!(summary.lost_secs, 0.0);
    assert_eq!(summary.active_secs, fed as f64 / RATE as f64);

    // Every chunk is on disk with a valid header, contiguous, and together they hold every
    // sample recorded.
    let record = pipeline.shared_record.lock().unwrap().clone();
    let chunks_dir = session_chunks_dir(&state, &record.id);
    let mut samples_on_disk = 0usize;
    let mut expected_start = 0.0;
    for (i, chunk) in record.chunks.iter().enumerate() {
        assert_eq!(chunk.index, i);
        assert_eq!(chunk.start_secs, expected_start);
        expected_start = chunk.end_secs;
        let name = chunk.audio_filename.as_deref().expect("chunk written");
        let reader = hound::WavReader::open(chunks_dir.join(name)).unwrap();
        assert_eq!(reader.spec().sample_rate, RATE);
        assert_eq!(reader.spec().channels, 1);
        samples_on_disk += reader.duration() as usize;
    }
    assert_eq!(samples_on_disk, fed, "no recorded sample may be dropped");
    assert!(record.chunks.len() > 16, "{} chunks", record.chunks.len());

    // Live ASR is far behind; the chunks it has not reached wait on disk as `Pending`, which
    // the post-recording pass and `meeting reprocess` transcribe.
    pipeline.skip_asr.store(true, Ordering::Relaxed);
    drop(answer_asr);
    pipeline.asr_handle.await.unwrap().unwrap();
    let reloaded = load_meeting_session(&state, &record.id).unwrap();
    assert_eq!(reloaded.chunks.len(), record.chunks.len());
    let pending = reloaded
        .chunks
        .iter()
        .filter(|c| c.status == ChunkStatus::Pending)
        .count();
    assert!(pending > 0, "the ASR worker cannot have kept up");
    assert!(
        reloaded
            .chunks
            .iter()
            .all(|c| matches!(c.status, ChunkStatus::Pending | ChunkStatus::Transcribed))
    );
}

#[test]
fn a_lost_microphone_ends_the_meeting_recording_and_keeps_what_was_recorded() {
    let tmp = TempDir::new().unwrap();
    let cfg = Config::default();
    let ctx = resolve_context(&cfg, tmp.path(), tmp.path(), Some("paper"), false, false);
    let ui = UiContext::plain_for_tests(80);
    let mut renderer = InlineRenderer::new(ui);

    let (capture, callback, mut levels, mut chunks) =
        ChunkedAudioCapture::without_stream(1, 8_000, 8_000, 15, None);
    // One second of speech, then the headset disappears.
    callback.ingest(&[0.3_f32; 8_000], |s| s);
    drop(callback);
    capture.report_microphone_lost_for_tests();

    let progress = Arc::new(Mutex::new(LiveProgress::default()));
    let t0 = Instant::now();
    let result = run_live_meeting_recording_loop(
        &mut renderer,
        capture,
        &mut levels,
        LiveScreen {
            ctx: &ctx,
            title: "Sync",
            live_transcribe: true,
            progress: &progress,
        },
        ui,
    )
    .unwrap();
    assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", t0.elapsed());
    let LiveRecordingResult::Finished {
        capture: summary, ..
    } = result
    else {
        panic!("a lost microphone must not discard the meeting");
    };
    assert!(summary.microphone_lost);
    assert_eq!(summary.active_secs, 1.0);
    let last = chunks.blocking_recv().expect("the recorded second is kept");
    assert_eq!(last.mono_samples.len(), 8_000);
    assert!(chunks.blocking_recv().is_none());

    let warns = live_capture_warnings(&summary, 0);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert!(
        warns[0].contains("microphone stopped working") && warns[0].contains("1s"),
        "{warns:?}"
    );

    let behind = ChunkedCaptureSummary {
        handoff_overrun: true,
        ..Default::default()
    };
    assert!(live_capture_warnings(&behind, 0)[0].contains("none was lost"));
    let lost = ChunkedCaptureSummary {
        handoff_overrun: true,
        lost_secs: 2.5,
        ..Default::default()
    };
    assert!(live_capture_warnings(&lost, 0)[0].contains("2.5s of audio could not be saved"));
}

#[test]
fn meeting_markdown_isolation_concurrent_titles_and_scoped_lookup() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path().join("state");
    let md_dir = tmp.path().join("notes");
    let now = Utc::now();

    let make_rec = |id: &str, project: &str, title: &str| MeetingRecord {
        id: id.into(),
        created_at: now,
        updated_at: now,
        title: title.into(),
        project: Some(project.into()),
        attendees: vec![],
        duration_secs: Some(60.0),
        source: "transcript".into(),
        status: MeetingStatus::Summarized,
        bookmarks: vec![],
        chunks: vec![],
        transcript: "hello".into(),
        analysis: None,
        markdown_path: None,
        committed_task_count: 0,
        progress: Default::default(),
        committed_uuids: vec![],
        warning: None,
        keep_audio: Some(false),
        speakers: None,
        source_cwd: None,
        source_meetings_dir: Some(md_dir.clone()),
        instructions: None,
        saved_tasks: Vec::new(),
    };

    let mut rec_a = make_rec("20261206-100000-aaa111", "alpha", "Weekly Sync");
    let mut rec_b = make_rec("20261206-110000-bbb222", "beta", "Weekly Sync");

    // Relative output paths resolve against the `cwd` passed in, not the process directory.
    let rel = write_meeting_markdown(
        &rec_a,
        tmp.path(),
        Path::new("relative-notes"),
        Some(Path::new("relative-notes/sync.md")),
        None,
        true,
    )
    .unwrap();
    let canonical_tmp = tmp.path().canonicalize().unwrap();
    assert_eq!(rel, canonical_tmp.join("relative-notes/sync.md"));
    assert!(rel.exists());
    let rel_dir =
        write_meeting_markdown(&rec_a, tmp.path(), Path::new("rel-dir"), None, None, true).unwrap();
    assert!(
        rel_dir.starts_with(canonical_tmp.join("rel-dir")),
        "{rel_dir:?}"
    );

    // Committing records the count and the UUIDs together, without duplicating UUIDs.
    let committed = |uuid: &str| crate::history::CommittedItem {
        kind: crate::domain::CommittedKind::Todo,
        id: None,
        uuid: Some(uuid.into()),
        description: "t".into(),
        project: None,
        due: None,
        wait: None,
        priority: None,
        tags: vec![],
        annotation: None,
        warning: None,
        prior_state: None,
        undo: None,
    };
    let mut counted = rec_a.clone();
    counted.record_committed(&[committed("u1"), committed("u2")]);
    counted.record_committed(&[committed("u2")]);
    assert_eq!(counted.committed_task_count, 3);
    assert_eq!(counted.committed_uuids, ["u1", "u2"]);

    // Same title writes two distinct files without clobbering.
    let p1 = write_meeting_markdown(&rec_a, tmp.path(), &md_dir, None, None, true).unwrap();
    let p2 = write_meeting_markdown(&rec_b, tmp.path(), &md_dir, None, None, true).unwrap();
    assert_ne!(p1, p2);
    assert!(p1.exists() && p2.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&p1).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // A relative `markdown_path` from an older session is not deleted by `delete_meeting_session_scoped`.
    rec_a.markdown_path = Some(PathBuf::from("relative-notes.md"));
    rec_b.markdown_path = Some(p2.clone());
    save_meeting_session(&state, &rec_a).unwrap();
    save_meeting_session(&state, &rec_b).unwrap();

    // Scoped lookup isolates `latest` and prefix/exact IDs by project.
    assert_eq!(
        load_meeting_session_scoped(&state, "latest", Some("alpha"))
            .unwrap()
            .id,
        rec_a.id
    );
    assert!(load_meeting_session_scoped(&state, &rec_b.id, Some("alpha")).is_err());
    assert_eq!(
        load_meeting_session_scoped(&state, &rec_b.id, None)
            .unwrap()
            .id,
        rec_b.id
    );

    let err = delete_meeting_session_scoped(&state, &rec_a.id, Some("alpha"), true).unwrap_err();
    assert!(
        err.to_string().contains("relative markdown path"),
        "unexpected err: {err}"
    );
}

#[test]
fn has_prior_good_summary_protects_partial_asr_and_recovered_sessions() {
    let now = Utc::now();
    let mut rec = MeetingRecord {
        id: "rec-good".into(),
        created_at: now,
        updated_at: now,
        title: "Sprint Sync".into(),
        project: Some("alpha".into()),
        attendees: vec![],
        duration_secs: Some(60.0),
        source: "audio".into(),
        status: MeetingStatus::Recording,
        bookmarks: vec![],
        chunks: vec![],
        transcript: "hello".into(),
        analysis: None,
        markdown_path: None,
        committed_task_count: 0,
        progress: Default::default(),
        committed_uuids: vec![],
        warning: None,
        keep_audio: Some(false),
        speakers: None,
        source_cwd: None,
        source_meetings_dir: None,
        instructions: None,
        saved_tasks: Vec::new(),
    };
    assert!(!has_prior_good_summary(&rec));

    // Real summary with Summarized, PartialAsrError, or recovered Transcribed status.
    rec.analysis = Some(MeetingAnalysis {
        left_out: Vec::new(),
        title: "Sprint Sync".into(),
        summary: "Aligned on release scope.".into(),
        key_decisions: vec!["Ship Friday".into()],
        discussion_topics: vec![],
        open_questions: vec![],
        items: vec![],
        decision_times: Vec::new(),
        speakers: Vec::new(),
    });
    for status in [
        MeetingStatus::Summarized,
        MeetingStatus::PartialAsrError,
        MeetingStatus::Transcribed,
    ] {
        rec.status = status;
        assert!(
            has_prior_good_summary(&rec),
            "expected good summary to be preserved for status {status:?}"
        );
    }

    // LlmFallback status or fallback placeholder analysis is NOT a good summary.
    rec.status = MeetingStatus::LlmFallback;
    assert!(!has_prior_good_summary(&rec));

    rec.status = MeetingStatus::PartialAsrError;
    rec.analysis = Some(MeetingAnalysis {
        left_out: Vec::new(),
        title: "Meeting Notes (2026-12-10 10:00)".into(),
        summary: "Raw transcript preserved (42 words); LLM summarization was unavailable. Re-run `taskvoice meeting reprocess` once your LLM is online.".into(),
        key_decisions: vec![],
        discussion_topics: vec![],
        open_questions: vec![],
        items: vec![],
        decision_times: Vec::new(),
        speakers: Vec::new(),
    });
    assert!(!has_prior_good_summary(&rec));
}

#[cfg(unix)]
#[test]
fn retry_and_delete_respect_the_session_lock_and_unsaved_remainders() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let mut record = live_test_record("recording-123");
    record.progress.pending_retry = true;
    record.committed_task_count = 1;
    save_meeting_session(state, &record).unwrap();
    assert!(
        lock_session(state, "recording").is_err(),
        "retry cannot resolve a prefix"
    );
    assert!(lock_session(state, "recording-123/").is_err());
    let owner = lock_session(state, &record.id).unwrap();
    assert!(lock_selected(state, "latest", None).is_err());
    assert!(delete_meeting_session(state, "latest", false).is_err());
    assert!(save_meeting_session(state, &record).is_err());
    drop(owner);
    let err = delete_meeting_session(state, "latest", false).unwrap_err();
    assert!(err.to_string().contains("taskvoice inbox"));
    let retry = lock_session(state, &record.id).unwrap();
    retry.record_retry_outcome(&[], true, true).unwrap();
    retry.record_committed(&[], false).unwrap();
    drop(retry);
    let resolved = load_meeting_session(state, &record.id).unwrap();
    assert_eq!(resolved.committed_task_count, 1);
    assert!(!resolved.progress.pending_retry);
    assert!(resolved.progress.commit_pending);
    assert!(resolved.skip_commit(false));
    assert!(
        save_meeting_session(state, &record).is_err(),
        "stale session overwrote a retry"
    );
    delete_meeting_session(state, "latest", false).unwrap();
    assert!(lock_session(state, &record.id).is_err());
}

#[test]
fn scope_is_rechecked_if_the_lightweight_index_is_stale() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let mut record = live_test_record("current-123");
    record.project = Some("own".into());
    save_meeting_session(state, &record).unwrap();
    let file = session_dir(state, &record.id).join("session.json");
    record.project = Some("other".into());
    fs::write(file, serde_json::to_string(&record).unwrap()).unwrap();
    for query in ["latest", "current", "current-123"] {
        assert!(load_meeting_session_scoped(state, query, Some("own")).is_err());
        assert!(delete_meeting_session_scoped(state, query, Some("own"), false).is_err());
    }
    assert!(list_meeting_sessions(state, Some("own"), 0).is_empty());
    assert!(load_meeting_session_scoped(state, "current-123", Some("other")).is_ok());
}

#[test]
fn old_sessions_without_progress_and_new_analysis_outcomes_remain_distinct() {
    let mut json = serde_json::to_value(live_test_record("legacy")).unwrap();
    json.as_object_mut().unwrap().remove("progress");
    let mut old: MeetingRecord = serde_json::from_value(json).unwrap();
    assert!(!old.skip_commit(false));
    old.progress.commit_pending = true;
    assert!(old.skip_commit(false));
    assert!(!old.skip_commit(true));
    old.progress.pending_retry = true;
    assert!(old.skip_commit(true));

    // The words in the summary must not affect a typed outcome.
    old.analysis = Some(MeetingAnalysis {
        left_out: Vec::new(),
        title: "Incident review".into(),
        summary: "LLM summarization was unavailable.".into(),
        key_decisions: vec![],
        discussion_topics: vec![],
        open_questions: vec![],
        items: vec![],
        decision_times: Vec::new(),
        speakers: Vec::new(),
    });
    old.progress.analysis = Some(AnalysisStatus::Summarized);
    assert!(has_prior_good_summary(&old));
    old.progress.analysis = Some(AnalysisStatus::Fallback);
    old.analysis.as_mut().unwrap().summary = "Localised fallback".into();
    assert!(!has_prior_good_summary(&old));
}

#[cfg(unix)]
#[test]
fn symlinked_directories_cannot_redirect_audio_or_implicit_note_operations() {
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let repo = state.canonicalize().unwrap().join("repo");
    let outside = state.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let mut record = live_test_record("protected");
    record.progress.note_repository = Some(repo.clone());
    let notes = repo.join("notes");
    let path = write_meeting_markdown(&record, &repo, &notes, None, None, false).unwrap();
    record.markdown_path = Some(path.clone());
    save_meeting_session(state, &record).unwrap();
    let moved = outside.join("moved");
    fs::rename(&notes, &moved).unwrap();
    symlink(&moved, &notes).unwrap();
    let expected = fs::read(&path).unwrap();
    record.title = "Wrong replacement".into();
    assert!(write_meeting_markdown(&record, &repo, &notes, None, None, false).is_err());
    assert!(delete_meeting_session(state, "protected", true).is_err());
    assert_eq!(fs::read(&path).unwrap(), expected);

    record.markdown_path = None;
    assert!(
        write_meeting_markdown(&record, &repo, &notes.join("subdir"), None, None, false).is_err()
    );
    assert!(!moved.join("subdir").exists());
    // An explicit choice of a new output outside the project remains valid.
    let chosen = outside.join("explicit.md");
    write_meeting_markdown(&record, &repo, &notes, Some(&chosen), None, false).unwrap();
    assert!(chosen.exists());

    let session = lock_session(state, &record.id).unwrap();
    fs::write(outside.join("chunk_0000.wav"), "unrelated audio").unwrap();
    symlink(&outside, session_chunks_dir(state, &record.id)).unwrap();
    assert!(rebuild_orphan_chunks_if_needed(&session, &mut record).is_err());
    assert!(record.chunks.is_empty());
    assert!(finalize_chunks_and_cleanup(&session, &mut record, false).is_err());
    assert!(outside.join("chunk_0000.wav").exists());
}

#[test]
fn the_buffer_limit_is_reported_as_an_early_stop() {
    let summary = ChunkedCaptureSummary {
        handoff_overrun: true,
        buffer_limit_hit: true,
        ..Default::default()
    };
    let warnings = live_capture_warnings(&summary, 0);
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("stopped early"));
    assert!(!warnings[0].contains("none was lost"));
}

#[test]
fn a_recording_with_the_computers_sound_warns_when_none_came_or_its_stream_failed() {
    // Without `--system-audio` nothing is said about it.
    assert!(live_capture_warnings(&ChunkedCaptureSummary::default(), 0).is_empty());
    let heard = ChunkedCaptureSummary {
        system_audio_heard: Some(true),
        ..Default::default()
    };
    assert!(live_capture_warnings(&heard, 0).is_empty());

    let silent = ChunkedCaptureSummary {
        system_audio_heard: Some(false),
        system_audio_error: Some("device disconnected".into()),
        ..Default::default()
    };
    let warnings = live_capture_warnings(&silent, 0);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings[0].contains("no sound came from the computer")
            && warnings[0].contains("may not be allowed"),
        "{warnings:?}"
    );
    assert_eq!(warnings[1], "computer sound warning: device disconnected");
}

#[test]
fn recording_the_computers_sound_is_announced_with_a_consent_reminder() {
    let reminder = super::system_audio_reminder(false);
    assert!(
        reminder.contains("as well as your microphone"),
        "{reminder}"
    );
    assert!(
        reminder.contains("Tell them") && reminder.contains("consent"),
        "{reminder}"
    );
}

#[test]
fn save_meeting_session_rejects_stale_record_even_with_newer_updated_at() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let record = live_test_record("rev-check");
    save_meeting_session(state, &record).unwrap();

    let mut stale = load_meeting_session(state, &record.id).unwrap();
    let retry = lock_session(state, &record.id).unwrap();
    retry.record_committed(&[], false).unwrap();
    drop(retry);

    // Even if the stale caller advances `updated_at`, the monotonic revision check rejects it.
    stale.title = "Stale overwrite".into();
    stale.updated_at = Utc::now() + chrono::Duration::seconds(5);
    assert!(save_meeting_session(state, &stale).is_err());
    assert_ne!(
        load_meeting_session(state, &record.id).unwrap().title,
        "Stale overwrite"
    );
}

#[cfg(unix)]
#[test]
fn check_repo_note_path_accepts_non_canonical_repo_root_symlink_ancestor() {
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new().unwrap();
    let real_parent = tmp.path().join("real");
    let alias_parent = tmp.path().join("alias");
    let real_repo = real_parent.join("repo");
    fs::create_dir_all(&real_repo).unwrap();
    symlink(&real_parent, &alias_parent).unwrap();
    let alias_repo = alias_parent.join("repo");

    let mut record = live_test_record("noncanon");
    record.progress.note_repository = Some(alias_repo.clone());
    let path = write_meeting_markdown(
        &record,
        &alias_repo,
        &alias_repo.join("notes"),
        None,
        None,
        false,
    )
    .unwrap();
    assert!(path.exists());
}

#[test]
fn chunk_warnings_count_in_words_one_chunk_or_several() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let mut rec = live_test_record("counted");
    rec.chunks.push(MeetingChunkRecord {
        index: 0,
        start_secs: 0.0,
        end_secs: 15.0,
        audio_filename: Some("chunk_0000.wav".into()),
        status: ChunkStatus::Transcribed,
        transcript: Some("We start.".into()),
        error: None,
        segments: Vec::new(),
    });
    for index in 1..=2 {
        rec.chunks.push(MeetingChunkRecord {
            index,
            start_secs: 15.0 * index as f64,
            end_secs: 15.0 * (index + 1) as f64,
            audio_filename: Some(format!("chunk_{index:04}.wav")),
            status: ChunkStatus::Failed,
            transcript: None,
            error: Some("ASR server returned HTTP 500".into()),
            segments: Vec::new(),
        });
    }
    rec.chunks.push(MeetingChunkRecord {
        index: 3,
        start_secs: 45.0,
        end_secs: 60.0,
        audio_filename: None,
        status: ChunkStatus::Failed,
        transcript: None,
        error: Some("failed writing audio chunk".into()),
        segments: Vec::new(),
    });
    let session = SessionLock::start(state, &rec.id).unwrap();
    session.save(&rec).unwrap();
    let chunks = session.chunks_dir().unwrap();
    fs::create_dir_all(&chunks).unwrap();
    for index in 1..=2 {
        fs::write(chunks.join(format!("chunk_{index:04}.wav")), "audio").unwrap();
    }
    finalize_chunks_and_cleanup(&session, &mut rec, false).unwrap();
    let warning = rec.warning.as_deref().unwrap();
    assert!(
        warning.contains(
            "1 part of the recording could not be transcribed, and no audio of it is left"
        ),
        "{warning}"
    );
    assert!(
        warning.contains("2 parts of the recording could not be transcribed. The audio is kept"),
        "{warning}"
    );
    assert!(!warning.contains("(s)"), "{warning}");
}

#[test]
fn listing_reads_only_meta_names_damaged_and_newer_sessions_and_stops_at_the_limit() {
    use super::store::{MeetingScan, scan_meetings};
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let base = chrono::DateTime::parse_from_rfc3339("2026-12-01T09:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    // Oldest first: damaged, legacy (no meta.json), newer format, meta-only, newest.
    let mut ids = Vec::new();
    for hour in 0..5 {
        let created = base + chrono::Duration::hours(hour);
        let mut rec = live_test_record(&generate_meeting_id(created));
        rec.created_at = created;
        rec.updated_at = created;
        rec.transcript = "one two three four ".repeat(1 + hour as usize);
        rec.analysis = Some(MeetingAnalysis {
            left_out: Vec::new(),
            title: format!("Meeting {hour}"),
            summary: "Summary.".into(),
            key_decisions: vec!["Ship it".into()],
            discussion_topics: vec![],
            open_questions: vec![],
            items: vec![],
            decision_times: Vec::new(),
            speakers: Vec::new(),
        });
        save_meeting_session(state, &rec).unwrap();
        ids.push(rec.id);
    }
    let dir = |i: usize| session_dir(state, &ids[i]);
    fs::write(dir(0).join("session.json"), "{ damaged").unwrap();
    fs::write(dir(0).join("meta.json"), "").unwrap();
    fs::remove_file(dir(1).join("meta.json")).unwrap();
    fs::write(
        dir(2).join("meta.json"),
        format!(r#"{{"v": 2, "id": "{}"}}"#, ids[2]),
    )
    .unwrap();
    // A listing that read session.json could not list this one.
    fs::write(dir(3).join("session.json"), "not json").unwrap();

    let MeetingScan {
        entries,
        newer,
        unreadable,
    } = scan_meetings(state, None, 0);
    let listed: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(listed, [&ids[4], &ids[3], &ids[1]]);
    assert_eq!(unreadable, [ids[0].clone()]);
    assert_eq!(newer.len(), 1);
    assert_eq!(newer[0].0, ids[2]);
    // The legacy row, read from session.json without keeping its transcript, matches the one
    // derived from the full record.
    let legacy = &entries[2];
    let full = super::store::MeetingListEntry::from(&load_meeting_session(state, &ids[1]).unwrap());
    assert_eq!(
        serde_json::to_value(legacy).unwrap(),
        serde_json::to_value(&full).unwrap()
    );
    assert_eq!(legacy.word_count, 8);
    assert_eq!(legacy.decision_count, 1);

    // With a limit the scan stops before the older, damaged sessions.
    let limited = scan_meetings(state, None, 2);
    let listed: Vec<&str> = limited.entries.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(listed, [&ids[4], &ids[3]]);
    assert!(limited.unreadable.is_empty() && limited.newer.is_empty());
    let three = scan_meetings(state, None, 3);
    assert_eq!(three.entries.last().unwrap().id, ids[1]);
    assert_eq!(three.newer.len(), 1, "the newer session sits between them");

    // Showing a damaged session names it instead of reporting no match.
    for query in [ids[0].as_str(), &ids[0][..17]] {
        let err = load_meeting_session(state, query).unwrap_err().to_string();
        assert!(
            err.contains(&ids[0]) && err.contains("could not be read"),
            "{err}"
        );
    }
    assert_eq!(load_meeting_session(state, "latest").unwrap().id, ids[4]);
}

#[test]
fn listing_without_generated_ids_or_with_ties_matches_the_full_scan() {
    use super::store::scan_meetings;
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let same_second = chrono::DateTime::parse_from_rfc3339("2026-12-01T09:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let mut ids = Vec::new();
    for (n, suffix) in ["aaaaaa", "ffffff", "cccccc"].iter().enumerate() {
        let id = format!("20261201-090000-{suffix}");
        let mut rec = live_test_record(&id);
        // Sub-second creation order differs from the IDs' order.
        rec.created_at = same_second + chrono::Duration::milliseconds(100 * (3 - n as i64));
        save_meeting_session(state, &rec).unwrap();
        ids.push(id);
    }
    let full: Vec<String> = scan_meetings(state, None, 0)
        .entries
        .into_iter()
        .map(|e| e.id)
        .collect();
    assert_eq!(full[0], ids[0], "the earliest suffix was created last");
    for limit in 1..=3 {
        let limited: Vec<String> = scan_meetings(state, None, limit)
            .entries
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(limited, full[..limit], "limit {limit}");
    }
    let mut odd = live_test_record("handmade");
    odd.created_at = same_second + chrono::Duration::hours(1);
    save_meeting_session(state, &odd).unwrap();
    let limited = scan_meetings(state, None, 1).entries;
    assert_eq!(
        limited[0].id, "handmade",
        "a name that is no ID turns the early stop off"
    );
}

/// A file being split, driven by the test: `send(i)` writes chunk `i`'s audio and hands over its
/// record; `finish(result)` ends the split.
struct ManualSplit {
    chunks_dir: PathBuf,
    tx: Option<tokio::sync::mpsc::UnboundedSender<MeetingChunkRecord>>,
    done: Option<tokio::sync::oneshot::Sender<Result<f64, crate::audio::AudioError>>>,
}

impl ManualSplit {
    fn start(session: &SessionLock) -> (Self, transcription::SplitFeed) {
        let chunks_dir = session.chunks_dir().unwrap();
        fs::create_dir_all(&chunks_dir).unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let done = tokio::spawn(async move { done_rx.await.unwrap() });
        let feed = transcription::SplitFeed::new_for_tests(rx, done);
        let split = Self {
            chunks_dir,
            tx: Some(tx),
            done: Some(done_tx),
        };
        (split, feed)
    }

    fn send(&self, index: usize) {
        let name = format!("chunk_{index:04}.wav");
        let tone: Vec<f32> = (0..16_000).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
        fs::write(
            self.chunks_dir.join(&name),
            crate::audio::encode_mono_wav_i16(&tone, 16_000).unwrap(),
        )
        .unwrap();
        let chunk = MeetingChunkRecord {
            index,
            start_secs: index as f64,
            end_secs: index as f64 + 1.0,
            audio_filename: Some(name),
            status: ChunkStatus::Pending,
            transcript: None,
            error: None,
            segments: Vec::new(),
        };
        self.tx.as_ref().unwrap().send(chunk).unwrap();
    }

    fn finish(&mut self, result: Result<f64, crate::audio::AudioError>) {
        self.tx = None;
        let _ = self.done.take().unwrap().send(result);
    }
}

async fn received(server: &wiremock::MockServer, n: usize) {
    crate::test_wait::wait_for_async("ASR requests", || async {
        (server.received_requests().await.unwrap().len() >= n).then_some(())
    })
    .await;
}

async fn echo_chunk_server(delay: Duration) -> wiremock::MockServer {
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::method};
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(move |req: &Request| {
            let body = String::from_utf8_lossy(&req.body);
            let name = body
                .split("filename=\"")
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .unwrap_or("?")
                .to_string();
            ResponseTemplate::new(200)
                .set_delay(delay)
                .set_body_json(serde_json::json!({ "text": format!("words of {name}") }))
        })
        .mount(&server)
        .await;
    server
}

fn file_test_setup(
    server: &wiremock::MockServer,
    id: &str,
) -> (TempDir, AsrClient, SessionLock, MeetingRecord) {
    let asr = AsrClient::new(crate::config::AsrConfig {
        base_url: format!("{}/v1", server.uri()),
        ..Default::default()
    })
    .unwrap();
    let tmp = TempDir::new().unwrap();
    let mut rec = live_test_record(id);
    rec.source = "file".into();
    let session = SessionLock::start(tmp.path(), &rec.id).unwrap();
    session.save(&rec).unwrap();
    (tmp, asr, session, rec)
}

#[tokio::test]
async fn a_file_chunk_is_sent_while_the_file_is_still_being_split() {
    let server = echo_chunk_server(Duration::from_millis(20)).await;
    let (tmp, asr, session, mut rec) = file_test_setup(&server, "split-early");
    let ctx = resolve_context(
        &Config::default(),
        tmp.path(),
        tmp.path(),
        None,
        false,
        false,
    );
    let ui = UiContext::plain_for_tests(80);
    let mut renderer = InlineRenderer::new(ui);
    let (mut split, feed) = ManualSplit::start(&session);
    split.send(0);
    let asr = ChunkAsr {
        client: &asr,
        parallel: 2,
        speakers: crate::config::SpeakerLabels::Off,
    };
    let drive = async {
        // Chunk 0 reaches the server while the split goes on, and is saved before it is sent.
        received(&server, 1).await;
        let saved = load_meeting_session(tmp.path(), "split-early").unwrap();
        assert_eq!(saved.chunks.len(), 1);
        split.send(1);
        split.send(2);
        received(&server, 3).await;
        split.finish(Ok(3.0));
    };
    let (cancelled, ()) = tokio::join!(
        transcribe_chunks(&mut renderer, asr, &session, &mut rec, &ctx, ui, Some(feed)),
        drive
    );
    assert!(!cancelled.unwrap());
    assert_eq!(rec.duration_secs, Some(3.0));
    let texts: Vec<_> = rec.chunks.iter().map(|c| c.transcript.as_deref()).collect();
    assert_eq!(
        texts,
        [
            Some("words of chunk_0000.wav"),
            Some("words of chunk_0001.wav"),
            Some("words of chunk_0002.wav")
        ]
    );
    let saved = load_meeting_session(tmp.path(), "split-early").unwrap();
    assert_eq!(saved.transcript, rec.transcript);
    assert!(
        saved.transcript.find("chunk_0001").unwrap() < saved.transcript.find("chunk_0002").unwrap()
    );
}

#[tokio::test]
async fn cancelling_while_a_file_is_split_still_records_every_chunk() {
    let server = echo_chunk_server(Duration::from_secs(10)).await;
    let (tmp, asr, session, mut rec) = file_test_setup(&server, "split-cancel");
    let ctx = resolve_context(
        &Config::default(),
        tmp.path(),
        tmp.path(),
        None,
        false,
        false,
    );
    let ui = UiContext::plain_for_tests(80);
    let mut renderer = InlineRenderer::new(ui);
    let (mut split, feed) = ManualSplit::start(&session);
    split.send(0);
    // One at a time: chunk 1 waits behind chunk 0, which the server holds for 10 s.
    let asr = ChunkAsr {
        client: &asr,
        parallel: 1,
        speakers: crate::config::SpeakerLabels::Off,
    };
    let drive = async {
        received(&server, 1).await;
        split.send(1);
        crate::test_wait::wait_for_async("chunk 1 to be recorded", || async {
            let saved = load_meeting_session(tmp.path(), "split-cancel").unwrap();
            (saved.chunks.len() == 2).then_some(())
        })
        .await;
        crate::shutdown::TEST_TERMINATION_REQUESTED.with(|flag| flag.set(true));
        // The split goes on after the cancel, and every chunk it writes is recorded.
        split.send(2);
        split.finish(Ok(3.0));
    };
    let started = Instant::now();
    let (cancelled, ()) = tokio::join!(
        transcribe_chunks(&mut renderer, asr, &session, &mut rec, &ctx, ui, Some(feed)),
        drive
    );
    crate::shutdown::TEST_TERMINATION_REQUESTED.with(|flag| flag.set(false));
    assert!(cancelled.unwrap());
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the request was not stopped"
    );
    let saved = load_meeting_session(tmp.path(), "split-cancel").unwrap();
    let statuses: Vec<_> = saved.chunks.iter().map(|c| c.status).collect();
    assert_eq!(statuses, [ChunkStatus::Pending; 3]);
    assert_eq!(saved.duration_secs, Some(3.0));
    // Nothing more was sent after the cancel.
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_split_that_fails_stops_the_requests_and_keeps_the_chunks_written() {
    let server = echo_chunk_server(Duration::from_secs(10)).await;
    let (tmp, asr, session, mut rec) = file_test_setup(&server, "split-error");
    let ctx = resolve_context(
        &Config::default(),
        tmp.path(),
        tmp.path(),
        None,
        false,
        false,
    );
    let ui = UiContext::plain_for_tests(80);
    let mut renderer = InlineRenderer::new(ui);
    let (mut split, feed) = ManualSplit::start(&session);
    split.send(0);
    let asr = ChunkAsr {
        client: &asr,
        parallel: 2,
        speakers: crate::config::SpeakerLabels::Off,
    };
    let drive = async {
        received(&server, 1).await;
        split.finish(Err(crate::audio::AudioError::EncodeError(
            "failed decoding int16 WAV".into(),
        )));
    };
    let started = Instant::now();
    let (result, ()) = tokio::join!(
        transcribe_chunks(&mut renderer, asr, &session, &mut rec, &ctx, ui, Some(feed)),
        drive
    );
    let err = result.unwrap_err();
    assert!(
        format!("{err:#}").contains("failed decoding int16 WAV"),
        "{err:#}"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    let saved = load_meeting_session(tmp.path(), "split-error").unwrap();
    assert_eq!(saved.chunks.len(), 1);
    assert_eq!(saved.chunks[0].status, ChunkStatus::Pending);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_chunks_go_one_at_a_time_while_recording_and_the_backlog_in_parallel_after_stop() {
    const RATE: u32 = 8_000;
    // The server answers each chunk after this long; what goes out meanwhile is checked well
    // within it.
    const REPLY_AFTER: Duration = Duration::from_secs(3);
    let server = echo_chunk_server(REPLY_AFTER).await;
    let (tmp, asr, session, rec) = file_test_setup(&server, "live-backlog");
    let (capture, callback, _levels, chunks) =
        ChunkedAudioCapture::without_stream(1, RATE, RATE, 15, None);
    let pipeline = spawn_live_chunk_pipeline(
        chunks,
        ChunkAsr {
            client: &asr,
            parallel: 2,
            speakers: crate::config::SpeakerLabels::Off,
        },
        session.clone(),
        rec,
        vec![],
        true,
    );
    let second = vec![0.3_f32; RATE as usize];
    for written in 1..=3 {
        for _ in 0..30 {
            callback.ingest(&second, |s| s);
        }
        crate::test_wait::wait_for_async("the chunk to be written", || async {
            (pipeline.shared_record.lock().unwrap().chunks.len() >= written).then_some(())
        })
        .await;
    }
    received(&server, 1).await;
    let first_sent = Instant::now();
    // While recording, the next chunk waits for the tail of the one before it: nothing else goes
    // out in a window of a tenth of the server's delay (a check that something does not happen
    // needs a window).
    tokio::time::sleep(REPLY_AFTER / 10).await;
    assert_eq!(server.received_requests().await.unwrap().len(), 1);

    drop(callback);
    let summary = tokio::task::spawn_blocking(move || capture.stop())
        .await
        .unwrap();
    // Once recording stopped, the backlog goes out beside the request still in flight.
    received(&server, 2).await;
    assert!(
        first_sent.elapsed() < REPLY_AFTER * 9 / 10,
        "the second request waited for the first"
    );
    let (record, cancelled) = pipeline
        .finish(&session, summary, vec![], 0, |_| false)
        .await
        .unwrap();
    assert!(!cancelled);
    assert!(
        record
            .chunks
            .iter()
            .all(|c| c.status == ChunkStatus::Transcribed)
    );
    let at: Vec<_> = record
        .chunks
        .iter()
        .map(|c| {
            let name = c.audio_filename.as_deref().unwrap();
            record.transcript.find(&format!("words of {name}")).unwrap()
        })
        .collect();
    assert!(at.is_sorted(), "{}", record.transcript);
    drop(tmp);
}

#[test]
fn a_session_without_meta_is_listed_only_when_show_can_open_it() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let mut rec = live_test_record("20261222-100000-aaaaaa");
    rec.created_at = chrono::DateTime::parse_from_rfc3339("2026-12-22T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    save_meeting_session(state, &rec).unwrap();
    let dir = session_dir(state, &rec.id);
    fs::remove_file(dir.join("meta.json")).unwrap();
    // Valid JSON with every field a list row needs, but a chunk this version cannot read.
    let raw = fs::read_to_string(dir.join("session.json")).unwrap();
    assert!(raw.contains("\"chunks\": []"), "{raw}");
    fs::write(
        dir.join("session.json"),
        raw.replace("\"chunks\": []", "\"chunks\": [{\"index\": \"first\"}]"),
    )
    .unwrap();
    let scan = super::store::scan_meetings(state, None, 0);
    assert!(scan.entries.is_empty());
    assert_eq!(scan.unreadable, [rec.id.clone()]);
    assert!(load_meeting_session(state, &rec.id).is_err());
}

fn saved(
    kind: crate::domain::CommittedKind,
    id: u64,
    description: &str,
) -> super::store::SavedTask {
    super::store::SavedTask {
        kind,
        id: Some(id),
        uuid: Some(format!("{id:08}-aaaa-bbbb-cccc-dddddddddddd")),
        description: description.into(),
    }
}

fn record_with_actions() -> MeetingRecord {
    let mut rec = live_test_record("20261222-100000-abcdef");
    rec.analysis = Some(MeetingAnalysis {
        left_out: Vec::new(),
        title: "Sync".into(),
        summary: "We met.".into(),
        key_decisions: vec![],
        discussion_topics: vec![],
        open_questions: vec![],
        items: [
            (ItemKind::Todo, "Send the  draft"),
            (ItemKind::Finding, "Warmup converged"),
            (ItemKind::Todo, "Book the room"),
        ]
        .into_iter()
        .map(|(kind, description)| StructuredItem {
            kind,
            description: description.into(),
            target: None,
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
        })
        .collect(),
        decision_times: Vec::new(),
        speakers: Vec::new(),
    });
    rec
}

#[test]
fn the_note_tells_saved_tasks_from_actions_only_discussed() {
    use crate::domain::CommittedKind;
    let mut rec = record_with_actions();
    let actions = |rec: &MeetingRecord, own: bool| {
        let view = super::notes::NoteView {
            transcript: false,
            bookmarks: false,
            own,
        };
        super::notes::render_section(rec, super::sections::NoteSection::Actions, view)
    };
    assert_eq!(
        actions(&rec, true),
        "## Action Items & Findings\n\n_Discussed in the meeting; none saved as tasks yet._\n\n\
         - [ ] Send the  draft\n- **[Finding]** Warmup converged\n- [ ] Book the room\n\n"
    );
    // Saved: the first as proposed (spacing and case aside), the finding, and the room as edited
    // in Review.
    rec.saved_tasks = vec![
        saved(CommittedKind::Todo, 12, "send the draft"),
        saved(CommittedKind::Finding, 13, "Warmup converged"),
        saved(CommittedKind::Todo, 14, "Book the big room"),
    ];
    assert_eq!(
        actions(&rec, true),
        "## Action Items & Findings\n\n\
         - [ ] Send the  draft · saved as task 12\n\
         - **[Finding]** Warmup converged · saved as a finding\n\
         - [ ] Book the room · not saved\n\n\
         Saved as changed in Review:\n\n- task 14: Book the big room\n\n"
    );
    // A shareable copy lists the actions and not what became of them in the writer's task list.
    assert_eq!(
        actions(&rec, false),
        "## Action Items & Findings\n\n\
         - [ ] Send the  draft\n- **[Finding]** Warmup converged\n- [ ] Book the room\n\n\
         Reworded after the meeting:\n\n- Book the big room\n\n"
    );
    // Saved by a version that did not record which.
    rec.saved_tasks.clear();
    rec.committed_task_count = 2;
    assert!(
        actions(&rec, true)
            .contains("_2 tasks were saved from this meeting before taskvoice recorded which")
    );
}

#[test]
fn saving_tasks_updates_only_the_actions_of_the_note_and_keeps_the_users_edits() {
    use crate::domain::CommittedKind;
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let mut rec = record_with_actions();
    rec.bookmarks = vec![MeetingBookmark {
        offset_secs: 61.0,
        note: Some("Budget".into()),
    }];
    let session = SessionLock::start(state, &rec.id).unwrap();
    let path =
        write_meeting_markdown(&rec, state, state, Some(&state.join("n.md")), None, false).unwrap();
    rec.markdown_path = Some(path.clone());
    let written = fs::read_to_string(&path).unwrap();
    let edited = written.replace("We met.\n", "We met.\n\nMy remark.\n");
    fs::write(&path, &edited).unwrap();

    let cfg = Config::default();
    rec.saved_tasks = vec![saved(CommittedKind::Todo, 7, "Send the draft")];
    super::notes::update_saved_tasks(&session, &rec, &path, &cfg).unwrap();
    let updated = fs::read_to_string(&path).unwrap();
    let start = edited.find("## Action Items").unwrap();
    let end = edited.find("## Bookmarks").unwrap();
    assert_eq!(&updated[..start], &edited[..start]);
    assert!(
        updated[start..]
            .starts_with("## Action Items & Findings\n\n- [ ] Send the  draft · saved as task 7\n")
    );
    assert!(updated.ends_with(&edited[end..]));

    // A note whose actions heading was renamed is left alone and the error says why.
    let renamed = updated.replace("## Action Items & Findings", "## Our actions");
    fs::write(&path, &renamed).unwrap();
    let err = super::notes::update_saved_tasks(&session, &rec, &path, &cfg).unwrap_err();
    assert!(
        format!("{err:#}").contains("is gone although that section had content"),
        "{err:#}"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), renamed);
}

#[test]
fn a_shareable_copy_leaves_out_what_is_private_unless_asked() {
    use crate::domain::CommittedKind;
    let mut rec = record_with_actions();
    rec.attendees = vec!["Ana".into()];
    rec.warning = Some("Taskwarrior workspace data was incomplete".into());
    rec.transcript = "[00:00] Ana: the draft is in /home/ana/private/draft.pdf".into();
    rec.bookmarks = vec![MeetingBookmark {
        offset_secs: 61.0,
        note: Some("Budget talk".into()),
    }];
    rec.saved_tasks = vec![saved(CommittedKind::Todo, 12, "Send the draft")];
    if let Some(analysis) = rec.analysis.as_mut() {
        analysis.summary =
            "The draft is in /home/ana/private/draft.pdf, not /home/anabel or /data/home/ana."
                .into();
    }
    let home = [std::path::PathBuf::from("/home/ana")];
    let view = |transcript, bookmarks| super::notes::NoteView {
        transcript,
        bookmarks,
        own: false,
    };

    let copy = super::notes::render_share_copy(&rec, view(false, false), &home);
    assert!(copy.starts_with("# "), "{copy}");
    assert!(copy.contains("Attendees: Ana"), "{copy}");
    for private in [
        rec.id.as_str(),
        "ID:",
        "incomplete",
        "task 12",
        "/home/ana/",
        "## Transcript",
        "## Bookmarks",
        "Budget talk",
    ] {
        assert!(!copy.contains(private), "{private} in {copy}");
    }
    assert!(
        copy.contains("The draft is in ~/private/draft.pdf, not /home/anabel or /data/home/ana."),
        "{copy}"
    );
    assert!(copy.contains("- [ ] Send the  draft\n"), "{copy}");
    assert!(!copy.contains("saved"), "{copy}");
    assert!(!super::notes::is_own_note(&copy));
    assert!(super::notes::is_own_note(&render_meeting_markdown(
        &rec, false
    )));

    let full = super::notes::render_share_copy(&rec, view(true, true), &home);
    assert!(
        full.contains("## Bookmarks\n\n- `[01:01]` Budget talk\n"),
        "{full}"
    );
    assert!(
        full.contains("## Transcript\n\n[00:00] Ana: the draft is in ~/private/draft.pdf\n"),
        "{full}"
    );
    assert!(!full.contains(rec.id.as_str()), "{full}");
}

#[test]
fn a_shareable_copy_shows_no_task_number_from_a_target() {
    let mut rec = record_with_actions();
    if let Some(analysis) = rec.analysis.as_mut() {
        analysis.items = ItemKind::ALL
            .into_iter()
            .enumerate()
            .map(|(i, kind)| StructuredItem {
                kind,
                description: format!("Item {i}"),
                target: kind.targets_existing().then(|| format!("{}", 41 + i)),
                project: None,
                due: None,
                wait: None,
                priority: None,
                tags: vec!["ops".into()],
            })
            .collect();
    }
    let targets: Vec<String> = rec
        .analysis
        .as_ref()
        .unwrap()
        .items
        .iter()
        .filter_map(|item| item.target.clone())
        .collect();
    assert_eq!(targets.len(), ItemKind::ALL.len() - 2, "{targets:?}");
    let shared = super::notes::render_share_copy(
        &rec,
        super::notes::NoteView {
            transcript: false,
            bookmarks: false,
            own: false,
        },
        &[],
    );
    let own = render_meeting_markdown(&rec, false);
    for target in &targets {
        assert!(
            !shared.contains(&format!("#{target}")),
            "#{target} in {shared}"
        );
        assert!(
            own.contains(&format!("#{target}")),
            "#{target} not in {own}"
        );
    }
    for line in [
        "- [x] Done: Item 2",
        "- **[Update]** Item 3 (#ops)",
        "- **[Note]** Item 4",
        "- **[Start]** Item 5",
        "- **[Stop]** Item 6",
    ] {
        assert!(shared.contains(line), "{line} not in {shared}");
    }
}

#[test]
fn a_summary_notification_names_the_meeting_by_its_id_only() {
    let id = "20261222-100000-abcdef";
    let error = crate::llm::LlmError::Timeout {
        url: "http://127.0.0.1:9/v1".into(),
        timeout_secs: 60,
    };
    for (title, body) in [
        super::analysis::summary_notification(id, None, None),
        super::analysis::summary_notification(id, None, Some(&error)),
    ] {
        assert_eq!(title, "taskvoice meeting");
        assert!(body.contains(id), "{body}");
        assert!(!body.contains(".md") && !body.contains('/'), "{body}");
    }
    // With `behavior.notify_task_text` the title is shown; the note's path still is not.
    let (title, body) = super::analysis::summary_notification(id, Some("Weekly sync"), None);
    assert_eq!(title, "taskvoice meeting · Weekly sync");
    assert!(body.contains(id) && !body.contains(".md"), "{body}");
}
