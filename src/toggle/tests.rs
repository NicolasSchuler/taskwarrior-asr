//! Tests of the launcher, the worker and its pipeline.

use super::launcher::*;
use super::pipeline::*;
use super::worker::*;
use super::*;
use crate::application::capture::NOTHING_HEARD_TITLE;
use crate::application::capture_origin;
use crate::audio::{AudioCapture, AudioCaptureResult};
use crate::capture_commit::CaptureOrigin;
use crate::config::Config;
use crate::context::{ResolvedContext, merge_instructions, resolve_context};
use crate::llm::LlmError;
use crate::perf::RunMetrics;
use crate::process::send_stop_signal;
use crate::recovery::store::*;
use crate::state::try_acquire_exclusive_lock;
use crate::taskwarrior::TaskwarriorClient;
use crate::worker_log::{WorkerLog, worker_log_path};
use chrono::{Local, Utc};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use tempfile::TempDir;

#[test]
fn pid_state_machine_handles_idle_running_and_stale_recovery() {
    let tmp = TempDir::new().unwrap();
    let pid_file = default_pid_file(tmp.path());

    assert_eq!(inspect_pid_file(&pid_file, |_| true), PidState::Idle);

    let rec = CapturePidRecord {
        pid: 999_999,
        started_at: Utc::now(),
        project: Some("my-paper".into()),
        cwd: tmp.path().to_path_buf(),
        mic_open: true,
    };
    write_pid_file(&pid_file, &rec).unwrap();

    assert_eq!(
        inspect_pid_file(&pid_file, |p| p == 999_999),
        PidState::Running(rec.clone())
    );
    assert_eq!(
        inspect_pid_file(&pid_file, |_| false),
        PidState::Stale(rec.clone())
    );

    // Guard matching logic: mismatched PID must not remove newer PID file.
    remove_pid_file_if_matches(&pid_file, 12345);
    assert!(pid_file.exists());
    remove_pid_file_if_matches(&pid_file, 999_999);
    assert!(!pid_file.exists());
}

#[test]
fn capture_lock_detects_active_holder_and_releases_on_drop() {
    let tmp = TempDir::new().unwrap();
    let lock_path = default_lock_file(tmp.path());

    assert!(!is_capture_lock_held(&lock_path));
    {
        let _held = try_acquire_exclusive_lock(&lock_path).unwrap().unwrap();
        assert!(is_capture_lock_held(&lock_path));
        assert!(try_acquire_exclusive_lock(&lock_path).unwrap().is_none());
    }
    assert!(!is_capture_lock_held(&lock_path));
}

#[test]
fn corrupt_pid_file_is_cleaned_up_as_idle() {
    let tmp = TempDir::new().unwrap();
    let pid_file = default_pid_file(tmp.path());
    fs::write(&pid_file, "not valid json").unwrap();
    assert_eq!(inspect_pid_file(&pid_file, |_| true), PidState::Idle);
    assert!(!pid_file.exists());
}

#[test]
fn failed_capture_preservation_sidecar_meta_and_removal() {
    let tmp = TempDir::new().unwrap();
    assert!(find_latest_failed_capture(tmp.path()).is_none());

    let meta = FailedCaptureMeta {
        project: Some("my-paper".into()),
        cwd: PathBuf::from("/tmp/repo"),
        stage: "asr".into(),
        created_at: Utc::now(),
        instructions: None,
        meeting_id: None,
        source_annotation: None,
        clipboard: None,
        captured_at: None,
        kind: Default::default(),
    };
    let wav = save_failed_audio_with_meta(tmp.path(), b"RIFFdemo", Some(&meta)).unwrap();
    assert!(wav.exists());
    assert_eq!(read_failed_meta(&wav), Some(meta.clone()));
    assert_eq!(
        find_latest_failed_capture(tmp.path()),
        Some(FailedCapture::AudioWav(wav.clone()))
    );

    std::thread::sleep(std::time::Duration::from_millis(5));
    let txt = save_failed_transcript(tmp.path(), "saved thought").unwrap();
    assert!(txt.exists());
    assert_eq!(list_failed_captures(tmp.path()).len(), 2);
    assert_eq!(
        find_latest_failed_capture(tmp.path()),
        Some(FailedCapture::Transcript(txt.clone()))
    );

    remove_failed_capture(&wav);
    assert!(!wav.exists());
    assert!(!meta_path_for(&wav).exists());
    assert_eq!(list_failed_captures(tmp.path()).len(), 1);
}

#[test]
fn failed_capture_meta_written_before_meeting_links_still_parses() {
    let tmp = TempDir::new().unwrap();
    let capture = tmp.path().join("20261201-101500-000-abc123.items.json");
    fs::write(
        meta_path_for(&capture),
        r#"{
  "project": "paper",
  "cwd": "/tmp/repo",
  "stage": "commit_partial",
  "created_at": "2026-12-01T10:15:00Z",
  "instructions": "focus on deadlines"
}"#,
    )
    .unwrap();
    let meta = read_failed_meta(&capture).expect("meta in the earlier shape parses");
    assert_eq!(meta.stage, "commit_partial");
    assert_eq!(meta.instructions.as_deref(), Some("focus on deadlines"));
    assert_eq!(meta.meeting_id, None);
    assert_eq!(meta.source_annotation, None);
}

#[test]
fn worker_command_forwards_capture_flags_and_keeps_instructions_off_the_command_line() {
    let exe = Path::new("/opt/taskvoice");
    let cwd = Path::new("/work/paper");
    let pid = Path::new("/state/capture.pid");
    let args = |cmd: &Command| -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    };
    let forwarded_instructions = |cmd: &Command| -> Vec<Option<String>> {
        cmd.get_envs()
            .filter(|(k, _)| *k == WORKER_INSTRUCTIONS_ENV)
            .map(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
            .collect()
    };

    let cmd = capture_worker_command(&WorkerLaunch {
        exe,
        config_path: Some(Path::new("/cfg/config.toml")),
        project: Some("paper"),
        auto_detect_repo: true,
        notify_enabled: false,
        capture: WorkerCapture {
            instructions: Some("  focus on deadlines  "),
            allow_fallback: false,
            mode: HotkeyMode::SaveAll,
        },
        cwd,
        pid_file: pid,
    });
    assert_eq!(cmd.get_program(), exe.as_os_str());
    assert_eq!(
        args(&cmd),
        [
            "--config",
            "/cfg/config.toml",
            "--project",
            "paper",
            "--no-notify",
            "_capture-worker",
            "--no-inbox",
            "--cwd",
            "/work/paper",
            "--pid-file",
            "/state/capture.pid",
        ]
    );
    assert_eq!(
        forwarded_instructions(&cmd),
        [Some("focus on deadlines".to_string())]
    );
    // Nothing else is set in the worker's environment.
    assert_eq!(cmd.get_envs().count(), 1);

    // Without instructions an inherited value is removed, not passed on.
    let cmd = capture_worker_command(&WorkerLaunch {
        exe,
        config_path: None,
        project: None,
        auto_detect_repo: false,
        notify_enabled: true,
        capture: WorkerCapture {
            instructions: Some("  "),
            allow_fallback: true,
            mode: HotkeyMode::QueueAll,
        },
        cwd,
        pid_file: pid,
    });
    assert_eq!(
        args(&cmd),
        [
            "--no-project",
            "--allow-fallback",
            "_capture-worker",
            "--inbox",
            "--cwd",
            "/work/paper",
            "--pid-file",
            "/state/capture.pid",
        ]
    );
    assert_eq!(forwarded_instructions(&cmd), [None]);
}

#[test]
fn worker_that_exits_at_startup_is_reported_with_its_logged_error_and_log_path() {
    let tmp = TempDir::new().unwrap();
    let log_path = worker_log_path(tmp.path()).display().to_string();

    let silent = worker_exited_early_error(tmp.path(), 4242, &"exit status: 1").to_string();
    assert!(
        silent.contains("exited immediately (exit status: 1)"),
        "{silent}"
    );
    assert!(silent.contains("without logging an error"), "{silent}");
    assert!(silent.contains(&log_path), "{silent}");

    // In the test, this process plays the worker that logged the error.
    let log = WorkerLog::new(tmp.path());
    log.error("microphone error: no audio input device available");
    log.info("a later event that is not an error");
    let msg =
        worker_exited_early_error(tmp.path(), std::process::id(), &"exit status: 1").to_string();
    assert!(
        msg.contains(
            "exited immediately (exit status: 1): microphone error: no audio input device available"
        ),
        "{msg}"
    );
    assert!(msg.contains(&log_path), "{msg}");
}

fn pid_record(pid: u32) -> CapturePidRecord {
    CapturePidRecord {
        pid,
        started_at: Utc::now(),
        project: Some("paper".into()),
        cwd: PathBuf::from("/tmp"),
        mic_open: false,
    }
}

/// A press of kind `intent` now, in `state`, with the default config and no notifications.
fn press(state: &Path, intent: ToggleIntent) -> ToggleRequest<'_> {
    static CONFIG: std::sync::LazyLock<Config> = std::sync::LazyLock::new(Config::default);
    ToggleRequest {
        cfg: &CONFIG,
        state_dir: state,
        cwd: state,
        explicit_project: None,
        capture: WorkerCapture::default(),
        config_path: None,
        notify_enabled: false,
        intent,
        pressed_at: Utc::now(),
        asr_configured: true,
    }
}

/// A `behavior.on_event` command that appends each event's `TASKVOICE_*` variables, sorted, as
/// one line to `dir/events.log`.
fn event_recorder(dir: &Path) -> Vec<String> {
    let log = dir.join("events.log");
    let script = format!(
        "printf '%s\\n' \"$(env | grep '^TASKVOICE_' | sort | tr '\\n' ' ')\" >> '{}'",
        log.display()
    );
    vec!["/bin/sh".into(), "-c".into(), script]
}

/// The events [`event_recorder`] saw, sorted, waiting up to a minute for `count` of them.
fn recorded_events(dir: &Path, count: usize) -> Vec<String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        let mut events: Vec<String> = fs::read_to_string(dir.join("events.log"))
            .unwrap_or_default()
            .lines()
            .map(|line| line.trim_end().to_string())
            .collect();
        if events.len() >= count || std::time::Instant::now() > deadline {
            events.sort();
            return events;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

type LevelReceiver = tokio::sync::mpsc::UnboundedReceiver<crate::audio::AudioLevel>;

/// A level channel whose sender is gone, as from a microphone that sends no levels.
fn no_levels() -> LevelReceiver {
    tokio::sync::mpsc::unbounded_channel().1
}

/// A process this test owns, standing in for a recording worker that a toggle press stops.
#[cfg(unix)]
fn spawn_stand_in_worker() -> std::process::Child {
    Command::new("sleep").arg("30").spawn().unwrap()
}

#[cfg(unix)]
fn assert_stopped_by_sigterm(child: &mut std::process::Child) {
    use std::os::unix::process::ExitStatusExt;
    let status = child.wait().unwrap();
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status}");
}

#[cfg(unix)]
/// A worker started for project `paper` in `state` (also its directory), without notifications.
fn worker_run<'a>(cfg: &'a Config, state: &'a Path) -> WorkerRun<'a> {
    WorkerRun {
        cfg,
        state_dir: state,
        cwd: state,
        explicit_project: Some("paper"),
        capture: WorkerCapture::default(),
        pid_file: None,
        notify_enabled: false,
    }
}

#[tokio::test]
async fn worker_without_stop_signal_handlers_stops_before_the_microphone_opens() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let mut cfg = Config::default();
    cfg.behavior.auto_detect_repo = false;
    FAIL_SIGNAL_REGISTRATION.with(|fail| fail.set(true));
    let result = run_capture_worker_with(
        worker_run(&cfg, state),
        || -> Result<(AudioCapture, LevelReceiver), crate::audio::AudioError> {
            panic!("the microphone must not open without stop-signal handlers")
        },
    )
    .await;
    FAIL_SIGNAL_REGISTRATION.with(|fail| fail.set(false));

    let err = result.expect_err("a worker that cannot be stopped must not record");
    assert!(format!("{err:#}").contains("stop signal"), "{err:#}");
    // Nothing was published, so `toggle` never signals this worker.
    assert!(!default_pid_file(state).exists());
    assert!(!is_capture_lock_held(&default_lock_file(state)));
    let log = fs::read_to_string(worker_log_path(state)).unwrap();
    assert!(
        log.contains("could not handle the stop signal")
            && log.contains("injected signal registration failure")
            && !log.contains("PID published"),
        "{log}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn worker_handles_a_stop_during_startup_and_releases_the_slot() {
    // Run the real Unix signal handlers in their own process. Neither the
    // test runner nor another concurrent test may receive this SIGTERM.
    const CHILD: &str = "TASKVOICE_TEST_WORKER_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let result = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "toggle::tests::worker_handles_a_stop_during_startup_and_releases_the_slot",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{result:?}"
        );
        return;
    }
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let pid = default_pid_file(state);
    let lock = default_lock_file(state);
    let mut cfg = Config::default();
    cfg.behavior.record_metrics = true;
    cfg.behavior.auto_detect_repo = false;
    for fail_open in [true, false] {
        let run = run_capture_worker_with(worker_run(&cfg, state), || {
            let PidState::Running(record) = inspect_pid_file(&pid, |p| p == std::process::id())
            else {
                panic!("worker must publish its own PID before starting audio");
            };
            assert!(!record.mic_open && is_capture_lock_held(&lock));
            if fail_open {
                return Err(crate::audio::AudioError::NoInputDevice);
            }
            send_stop_signal(std::process::id()).unwrap();
            // Too short to enter transcription or touch Taskwarrior.
            Ok((
                AudioCapture::without_device_for_tests(vec![0.0; 160], 16_000),
                no_levels(),
            ))
        });
        let result = tokio::time::timeout(crate::test_wait::PATIENCE, run)
            .await
            .unwrap();
        assert_eq!(result.is_err(), fail_open, "{result:?}");
        assert!(!pid.exists());
        assert!(!is_capture_lock_held(&lock));
    }
    let log = fs::read_to_string(worker_log_path(state)).unwrap();
    assert!(
        log.contains("microphone error") && log.contains("recording stopped (stop signal)"),
        "{log}"
    );
    let records = crate::perf::load_perf_records(state);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].outcome, "silent");
    assert_eq!(records[0].task_calls, 0);
}

/// With `audio.stop_after_silence_secs`, the worker stops by itself once the levels
/// show quiet after speech, then goes on with the recording as after a stop press (here to a
/// refused speech-to-text server, so the recording waits for `retry`).
#[cfg(unix)]
#[tokio::test]
async fn worker_stops_after_quiet_following_speech() {
    // Real stop-signal handlers, so in a process of its own as below.
    const CHILD: &str = "TASKVOICE_TEST_WORKER_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let result = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "toggle::tests::worker_stops_after_quiet_following_speech",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{result:?}"
        );
        return;
    }
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let mut cfg = Config::default();
    cfg.behavior.auto_detect_repo = false;
    cfg.behavior.record_metrics = false;
    let unreachable = crate::test_net::unreachable_url();
    cfg.asr.base_url = unreachable.clone();
    cfg.llm.base_url = unreachable;
    cfg.audio.stop_after_silence_secs = 2;
    let level = |rms: f32| crate::audio::AudioLevel {
        rms,
        peak: rms * 2.0,
        paused: false,
        duration: Duration::from_millis(100),
    };
    let worker = run_capture_worker_with(worker_run(&cfg, state), || {
        let (tx, levels) = tokio::sync::mpsc::unbounded_channel();
        // Quiet before speaking does not count; 1 s of speech, then 3 s of quiet.
        for rms in [vec![0.001; 30], vec![0.08; 10], vec![0.001; 30]].concat() {
            tx.send(level(rms)).unwrap();
        }
        let samples = (0..16_000).map(|i| (i as f32 * 0.09).sin() * 0.1).collect();
        Ok((
            AudioCapture::without_device_for_tests(samples, 16_000),
            levels,
        ))
    });
    let result = tokio::time::timeout(Duration::from_secs(60), worker)
        .await
        .expect("the worker kept recording");
    assert!(result.is_err(), "the speech-to-text server refuses");
    let log = fs::read_to_string(worker_log_path(state)).unwrap();
    assert!(
        log.contains("recording stopped (quiet after speech)"),
        "{log}"
    );
    assert!(!is_capture_lock_held(&default_lock_file(state)));
    assert_eq!(count_failed_captures(state), 1, "{log}");
}

#[cfg(unix)]
#[tokio::test]
async fn worker_that_records_nothing_frees_the_slot_and_logs_no_instructions() {
    // Real stop-signal handlers again, so in a process of its own as above.
    const CHILD: &str = "TASKVOICE_TEST_WORKER_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let result = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "toggle::tests::worker_that_records_nothing_frees_the_slot_and_logs_no_instructions",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{result:?}"
        );
        return;
    }
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let mut cfg = Config::default();
    cfg.behavior.auto_detect_repo = false;
    let instructions = "private instruction words";
    let events = TempDir::new().unwrap();
    cfg.behavior.on_event = event_recorder(events.path());
    let run = WorkerRun {
        capture: WorkerCapture {
            instructions: Some(instructions),
            allow_fallback: false,
            mode: HotkeyMode::default(),
        },
        ..worker_run(&cfg, state)
    };
    let worker = run_capture_worker_with(run, || {
        let capture = AudioCapture::without_device_for_tests(Vec::new(), 16_000);
        capture.report_microphone_lost_for_tests();
        Ok((capture, no_levels()))
    });
    let result = tokio::time::timeout(crate::test_wait::PATIENCE, worker)
        .await
        .unwrap();

    let err = result.expect_err("a recording without audio cannot be encoded");
    assert!(
        matches!(
            err.downcast_ref::<crate::audio::AudioError>(),
            Some(crate::audio::AudioError::MicrophoneLost(_))
        ),
        "{err:#}"
    );
    // The slot is given up before encoding, so the next press can start a worker at once.
    assert!(!default_pid_file(state).exists());
    assert!(!is_capture_lock_held(&default_lock_file(state)));
    let log = fs::read_to_string(worker_log_path(state)).unwrap();
    assert!(
        log.contains("instructions for this capture: given")
            && log.contains("recording stopped (microphone stream lost)")
            && log.contains("could not encode the recording"),
        "{log}"
    );
    assert!(!log.contains(instructions), "{log}");
    // Nothing was recorded, so nothing is offered for retry.
    assert_eq!(count_failed_captures(state), 0);
    // The event command heard each step, with only the documented variables (not even
    // this test's own `TASKVOICE_TEST_WORKER_CHILD`).
    let project = "TASKVOICE_PROJECT=paper TASKVOICE_SOURCE=hotkey";
    assert_eq!(
        recorded_events(events.path(), 3),
        [
            format!("TASKVOICE_COUNT= TASKVOICE_EVENT=failed {project}"),
            format!("TASKVOICE_COUNT= TASKVOICE_EVENT=recording_started {project}"),
            format!("TASKVOICE_COUNT= TASKVOICE_EVENT=recording_stopped {project}"),
        ]
    );
}

#[cfg(unix)]
#[test]
fn unpublished_workers_are_cancelled_and_reaped_even_if_another_process_holds_the_lock() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    for occupied in [false, true] {
        let _slot = occupied.then(|| {
            claim_capture_slot(
                &default_lock_file(state),
                &default_pid_file(state),
                &pid_record(std::process::id()),
            )
            .unwrap()
            .unwrap()
        });
        let mut child = spawn_stand_in_worker();
        let error = wait_for_startup(&mut child, state, Duration::ZERO).unwrap_err();
        assert!(error.to_string().contains("did not publish"), "{error}");
        assert!(child.try_wait().unwrap().is_some());
        assert_eq!(default_pid_file(state).exists(), occupied);
        assert_eq!(is_capture_lock_held(&default_lock_file(state)), occupied);
    }
}

#[cfg(unix)]
#[test]
fn published_workers_can_finish_opening_a_slow_microphone_after_the_deadline() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let mut child = spawn_stand_in_worker();
    let _slot = claim_capture_slot(
        &default_lock_file(state),
        &default_pid_file(state),
        &pid_record(child.id()),
    )
    .unwrap()
    .unwrap();
    wait_for_startup(&mut child, state, Duration::ZERO).unwrap();
    assert!(child.try_wait().unwrap().is_none());
    child.kill().unwrap();
    child.wait().unwrap();
}

#[cfg(unix)]
#[test]
fn a_second_toggle_stops_a_worker_that_claimed_the_slot_before_its_microphone_opened() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let mut worker = spawn_stand_in_worker();
    // The slot is claimed (lock held, PID published) but the microphone is not open yet.
    let slot = claim_capture_slot(
        &default_lock_file(state),
        &default_pid_file(state),
        &pid_record(worker.id()),
    )
    .unwrap()
    .expect("the slot is free");

    let outcome = run_toggle(press(state, ToggleIntent::Toggle)).unwrap();
    assert_eq!(outcome.action, "stopped");
    assert_eq!(outcome.pid, Some(worker.id()));
    assert_stopped_by_sigterm(&mut worker);
    drop(slot);
    assert!(!default_pid_file(state).exists());
    assert!(!is_capture_lock_held(&default_lock_file(state)));
}

/// A repeated key-down (`--start`) leaves the recording alone; the key-up (`--stop`)
/// stops it.
#[cfg(unix)]
#[test]
fn push_to_talk_start_repeats_harmlessly_and_stop_stops_the_recording() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let mut worker = spawn_stand_in_worker();
    let slot = claim_capture_slot(
        &default_lock_file(state),
        &default_pid_file(state),
        &pid_record(worker.id()),
    )
    .unwrap()
    .expect("the slot is free");

    for _ in 0..3 {
        let outcome = run_toggle(press(state, ToggleIntent::Start)).unwrap();
        assert_eq!(outcome.action, "already_recording");
        assert_eq!(outcome.pid, Some(worker.id()));
        assert_eq!(outcome.project.as_deref(), Some("paper"));
        assert!(
            worker.try_wait().unwrap().is_none(),
            "--start signalled the worker"
        );
    }
    let outcome = run_toggle(press(state, ToggleIntent::Stop)).unwrap();
    assert_eq!(outcome.action, "stopped");
    assert_eq!(outcome.pid, Some(worker.id()));
    assert_stopped_by_sigterm(&mut worker);
    drop(slot);
}

/// A key-up with nothing recording does nothing, again and again, and a key-down that
/// was pressed before it but reached the lock after it starts nothing. A key-down pressed later
/// starts a worker as usual.
#[cfg(unix)]
#[test]
fn a_stop_without_a_recording_does_nothing_and_cancels_the_start_it_overtook() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let overtaken = ToggleRequest {
        pressed_at: Utc::now() - chrono::Duration::milliseconds(50),
        ..press(state, ToggleIntent::Start)
    };
    for _ in 0..2 {
        let outcome = run_toggle(press(state, ToggleIntent::Stop)).unwrap();
        assert_eq!(outcome.action, "not_recording");
        assert_eq!(outcome.pid, None);
        assert_eq!(outcome.summary(), "Nothing is recording.");
    }
    let outcome = run_toggle(overtaken).unwrap();
    assert_eq!(outcome.action, "not_recording");
    assert!(!default_pid_file(state).exists());
    assert!(!is_capture_lock_held(&default_lock_file(state)));

    // A later key-down starts a worker: here this test binary, which refuses the worker's
    // arguments and exits at once, so the start fails instead of recording.
    let err = run_toggle(press(state, ToggleIntent::Start)).unwrap_err();
    assert!(
        format!("{err:#}").contains("background capture worker"),
        "{err:#}"
    );
}

/// With no speech-to-text server set up and nothing answering at the built-in address, a
/// press that would start records nothing and says why; a press that stops still stops.
#[cfg(unix)]
#[test]
fn a_press_without_a_speech_to_text_server_starts_nothing_but_still_stops() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let mut cfg = Config::default();
    cfg.asr.base_url = crate::test_net::unreachable_url();
    let unset_up = |intent| ToggleRequest {
        cfg: &cfg,
        asr_configured: false,
        ..press(state, intent)
    };
    for intent in [ToggleIntent::Toggle, ToggleIntent::Start] {
        let err = run_toggle(unset_up(intent)).unwrap_err();
        assert!(
            format!("{err:#}").contains("no speech server is set up"),
            "{err:#}"
        );
        assert!(!default_pid_file(state).exists());
        assert!(!is_capture_lock_held(&default_lock_file(state)));
    }

    // Nor does one with an address that nothing can be sent to, whoever set it.
    let mut unusable = Config::default();
    unusable.asr.base_url = "asr.example/v1".into();
    let err = run_toggle(ToggleRequest {
        cfg: &unusable,
        ..press(state, ToggleIntent::Toggle)
    })
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("the address of the speech server is not usable"),
        "{err:#}"
    );
    assert!(!default_pid_file(state).exists());

    let mut worker = spawn_stand_in_worker();
    let slot = claim_capture_slot(
        &default_lock_file(state),
        &default_pid_file(state),
        &pid_record(worker.id()),
    )
    .unwrap()
    .expect("the slot is free");
    let outcome = run_toggle(unset_up(ToggleIntent::Toggle)).unwrap();
    assert_eq!(outcome.action, "stopped");
    assert_stopped_by_sigterm(&mut worker);
    drop(slot);
}

#[cfg(unix)]
#[test]
fn a_toggle_while_the_lock_is_held_waits_for_the_pid_instead_of_starting_a_worker() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path().to_path_buf();
    let mut worker = spawn_stand_in_worker();
    let lock = try_acquire_exclusive_lock(&default_lock_file(&state))
        .unwrap()
        .unwrap();
    // The lock holder publishes its PID a moment after the press.
    let publisher = {
        let pid_file = default_pid_file(&state);
        let rec = pid_record(worker.id());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            write_pid_file(&pid_file, &rec).unwrap();
        })
    };

    let outcome = run_toggle(press(&state, ToggleIntent::Toggle)).unwrap();
    publisher.join().unwrap();
    assert_eq!(outcome.action, "stopped");
    assert_eq!(outcome.pid, Some(worker.id()));
    assert_stopped_by_sigterm(&mut worker);
    drop(lock);
}

#[cfg(unix)]
#[test]
fn a_toggle_while_the_lock_is_held_without_a_pid_is_an_error_not_a_second_worker() {
    let tmp = TempDir::new().unwrap();
    let state = tmp.path();
    let _lock = try_acquire_exclusive_lock(&default_lock_file(state))
        .unwrap()
        .unwrap();
    let err = run_toggle(press(state, ToggleIntent::Toggle))
        .unwrap_err()
        .to_string();
    assert!(err.contains("published no PID"), "{err}");
    assert!(err.contains("worker.log"), "{err}");
}

#[cfg(unix)]
#[test]
fn a_pid_that_cannot_be_published_fails_the_claim_and_frees_the_lock() {
    let tmp = TempDir::new().unwrap();
    let lock_path = default_lock_file(tmp.path());
    // A file where the PID file's directory belongs makes publication fail.
    fs::write(tmp.path().join("blocker"), "not a directory").unwrap();
    let pid_path = tmp.path().join("blocker").join("capture.pid");

    let err = claim_capture_slot(&lock_path, &pid_path, &pid_record(std::process::id()))
        .err()
        .expect("a failed publication is an error");
    assert!(
        format!("{err:#}").contains("could not publish the worker PID"),
        "{err:#}"
    );
    assert!(!is_capture_lock_held(&lock_path));

    // A slot that was claimed removes its PID and frees the lock when dropped; while it is
    // held, nobody else can claim it.
    let pid_path = default_pid_file(tmp.path());
    let slot = claim_capture_slot(&lock_path, &pid_path, &pid_record(std::process::id()))
        .unwrap()
        .unwrap();
    assert!(pid_path.exists());
    assert!(
        claim_capture_slot(&lock_path, &pid_path, &pid_record(1))
            .unwrap()
            .is_none()
    );
    drop(slot);
    assert!(!pid_path.exists());
    assert!(!is_capture_lock_held(&lock_path));
}

#[cfg(unix)]
#[test]
fn a_capture_record_that_cannot_be_rewritten_or_cleared_is_reported() {
    let tmp = TempDir::new().unwrap();
    let lock_path = default_lock_file(tmp.path());
    let pid_path = default_pid_file(tmp.path());
    let mut rec = pid_record(std::process::id());
    drop(claim_capture_slot(&lock_path, &pid_path, &rec).unwrap());
    // The lock is really held, but through a descriptor that cannot write its record.
    let lock = crate::state::try_lock_read_only_for_tests(&lock_path)
        .unwrap()
        .unwrap();
    write_pid_file(&pid_path, &rec).unwrap();
    let slot = CaptureSlot {
        lock_path: lock_path.clone(),
        pid_path: pid_path.clone(),
        pid: rec.pid,
        released: false,
        lock,
    };

    rec.mic_open = true;
    let err = slot
        .update(&rec)
        .expect_err("the lock record was not written");
    assert!(
        format!("{err:#}").contains(&lock_path.display().to_string()),
        "{err:#}"
    );
    // The PID file is still updated.
    let PidState::Running(published) = inspect_pid_file(&pid_path, |_| true) else {
        panic!("the PID file must stay published");
    };
    assert!(published.mic_open);

    assert!(slot.release().is_err(), "the lock record was not cleared");
    assert!(!pid_path.exists());
    assert!(!is_capture_lock_held(&lock_path));
}

const INSTRUCTIONS: &str = "focus on reviewer deadlines";

/// A finished recording handed to the worker's post-capture half, in a fresh state
/// directory with mock ASR and LLM endpoints and instructions given for this capture.
struct WorkerHarness {
    tmp: TempDir,
    cfg: Config,
    ctx: ResolvedContext,
    origin: CaptureOrigin,
    /// Never available unless a test replaces it: every Taskwarrior call fails.
    tw: TaskwarriorClient,
    /// `toggle --allow-fallback`.
    allow_fallback: bool,
    /// `toggle --inbox`.
    mode: HotkeyMode,
}

impl WorkerHarness {
    fn new(asr: &wiremock::MockServer, llm: &wiremock::MockServer) -> Self {
        let tmp = TempDir::new().unwrap();
        let mut cfg = Config::default();
        cfg.asr.base_url = format!("{}/v1", asr.uri());
        cfg.llm.base_url = format!("{}/v1", llm.uri());
        cfg.behavior.notify = false;
        cfg.behavior.record_metrics = false;
        cfg.behavior.inbox_tag = Some("inbox".into());
        let mut ctx = resolve_context(&cfg, tmp.path(), tmp.path(), Some("paper"), false, false);
        ctx.instructions = merge_instructions(&[ctx.instructions.as_deref(), Some(INSTRUCTIONS)]);
        let origin = capture_origin(
            &ctx,
            tmp.path(),
            Some(INSTRUCTIONS),
            Local::now().fixed_offset(),
        );
        let mut tw = TaskwarriorClient::default();
        tw.task_bin = tmp.path().join("no-such-task");
        Self {
            tmp,
            cfg,
            ctx,
            origin,
            tw,
            allow_fallback: false,
            mode: HotkeyMode::default(),
        }
    }

    fn state(&self) -> &Path {
        self.tmp.path()
    }

    /// Commit into a Taskwarrior store of its own.
    fn use_isolated_taskwarrior(&mut self) {
        let taskrc = self.state().join("taskrc");
        let data = self.state().join("taskdata");
        fs::create_dir_all(&data).unwrap();
        // An empty hook directory: never run the developer's own Taskwarrior hooks.
        let hooks = data.with_file_name("hooks");
        fs::create_dir_all(&hooks).unwrap();
        fs::write(
            &taskrc,
            format!(
                "data.location={}\nhooks.location={}\n",
                data.display(),
                hooks.display()
            ),
        )
        .unwrap();
        self.tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);
        // Create the store, as for someone who uses Taskwarrior: reads of a store being
        // created may run twice (`retry_alone`), which would change the counted calls.
        self.tw.check_ready().unwrap();
        self.tw.reset_call_count();
    }

    /// Replace `task` with a shell script.
    #[cfg(unix)]
    fn use_task_substitute(&mut self, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let bin = self.state().join("substitute-bin");
        fs::create_dir_all(&bin).unwrap();
        let task = bin.join("task");
        fs::write(&task, script).unwrap();
        fs::set_permissions(&task, fs::Permissions::from_mode(0o755)).unwrap();
        self.tw.task_bin = task;
    }

    fn in_flight_dirs(&self) -> Vec<PathBuf> {
        fs::read_dir(crate::in_flight::processing_dir(self.state()))
            .map(|rd| rd.filter_map(Result::ok).map(|e| e.path()).collect())
            .unwrap_or_default()
    }

    fn log(&self) -> String {
        fs::read_to_string(worker_log_path(self.state())).unwrap_or_default()
    }

    fn audio(peak_rms: f32) -> AudioCaptureResult {
        AudioCaptureResult {
            wav_bytes: crate::audio::encode_mono_wav_i16(&[0.1_f32; 8000], 16_000).unwrap(),
            duration: Duration::from_millis(500),
            peak_rms,
            first_audio_ms: Some(5),
            stream_error: None,
            microphone_lost: false,
            truncated_by_limit: false,
        }
    }

    async fn run_with(&self, peak_rms: f32) -> (WorkerNotice, anyhow::Result<()>) {
        self.run_audio(Self::audio(peak_rms)).await
    }

    async fn run_audio(&self, audio: AudioCaptureResult) -> (WorkerNotice, anyhow::Result<()>) {
        let mut log = WorkerLog::new(self.state());
        // As `run_capture_worker` does once the instructions are known.
        log.redact(INSTRUCTIONS);
        let job = WorkerJob {
            cfg: &self.cfg,
            state_dir: self.state(),
            ctx: &self.ctx,
            origin: &self.origin,
            tw: &self.tw,
            device_name: "Test Microphone",
            allow_fallback: self.allow_fallback,
            mode: self.mode,
        };
        let clients = WorkerProviders {
            providers: None,
            warming: None,
        };
        process_worker_capture(job, clients, audio, RunMetrics::new("toggle"), &mut log).await
    }

    async fn run(&self) -> (WorkerNotice, anyhow::Result<()>) {
        self.run_with(0.1).await
    }
}

async fn mount(server: &wiremock::MockServer, route: &str, response: wiremock::ResponseTemplate) {
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path(route))
        .respond_with(response)
        .mount(server)
        .await;
}

async fn mount_transcript(server: &wiremock::MockServer, text: &str) {
    mount(
        server,
        "/v1/audio/transcriptions",
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({ "text": text })),
    )
    .await;
}

async fn mount_one_todo(server: &wiremock::MockServer) {
    mount(
        server,
        "/v1/chat/completions",
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content":
                r#"{"items":[{"kind":"todo","description":"Email the reviewers","tags":[]}]}"#
            }}]
        })),
    )
    .await;
}

#[tokio::test]
async fn worker_says_the_recording_stopped_because_the_microphone_stopped_working() {
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    let harness = WorkerHarness::new(&asr, &llm);
    let audio = AudioCaptureResult {
        stream_error: Some("The requested device is no longer available".into()),
        microphone_lost: true,
        ..WorkerHarness::audio(0.1)
    };

    // The unmounted ASR endpoint fails, after the warnings are known and logged.
    let (_notice, result) = harness.run_audio(audio).await;
    assert!(result.is_err());
    let log = harness.log();
    assert!(
        log.contains("recording stopped early because the microphone stopped working"),
        "{log}"
    );
    assert!(!log.contains("mic warning"), "{log}");
}

#[tokio::test]
async fn worker_skips_a_silent_recording_and_names_the_input_device() {
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    let harness = WorkerHarness::new(&asr, &llm);

    let (notice, result) = harness.run_with(0.0).await;
    result.unwrap();
    assert_eq!(notice.title, NOTHING_HEARD_TITLE);
    assert!(
        notice.body.contains("\"Test Microphone\""),
        "{}",
        notice.body
    );
    assert!(asr.received_requests().await.unwrap().is_empty());
    assert!(harness.in_flight_dirs().is_empty());
    assert!(list_failed_captures(harness.state()).is_empty());
    assert!(harness.log().contains("nothing heard from Test Microphone"));
}

#[tokio::test]
async fn worker_warns_when_a_saved_task_has_no_undo_history() {
    if !crate::taskwarrior::task_available_for_tests(
        "worker_warns_when_a_saved_task_has_no_undo_history",
    ) {
        return;
    }
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    mount_transcript(&asr, "email the reviewers").await;
    mount_one_todo(&llm).await;
    let mut harness = WorkerHarness::new(&asr, &llm);
    harness.use_isolated_taskwarrior();
    fs::create_dir(harness.state().join("history.jsonl")).unwrap();

    let (notice, result) = harness.run().await;
    result.unwrap();
    assert!(notice.body.contains("undo"), "{}", notice.body);
    assert!(harness.log().contains("undo"));
    assert!(harness.in_flight_dirs().is_empty());
    assert!(list_failed_captures(harness.state()).is_empty());
    assert_eq!(
        harness
            .tw
            .export_tasks(Some("paper"), Some("pending"), None)
            .unwrap()
            .len(),
        1
    );
}

/// The notification of a partly committed hotkey capture names what was saved, what was
/// not, that `retry` has the rest, and Taskwarrior's own reason (printed on stdout only).
#[cfg(unix)]
#[tokio::test]
async fn worker_partial_commit_notification_says_what_was_saved_and_where_the_rest_went() {
    use std::os::unix::fs::PermissionsExt;
    if !crate::taskwarrior::task_available_for_tests(
        "worker_partial_commit_notification_says_what_was_saved_and_where_the_rest_went",
    ) {
        return;
    }
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    mount_transcript(&asr, "email the reviewers and book the train").await;
    mount(
        &llm,
        "/v1/chat/completions",
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content": r#"{"items":[
                    {"kind":"todo","description":"Email the reviewers","tags":[]},
                    {"kind":"todo","description":"Book the train","tags":[]}
                ]}"#}}]
        })),
    )
    .await;
    // By default the notification carries task numbers and counts, never task text;
    // `behavior.notify_task_text` brings the descriptions and Taskwarrior's reason back.
    for task_text in [false, true] {
        let mut harness = WorkerHarness::new(&asr, &llm);
        harness.cfg.behavior.notify_task_text = task_text;
        harness.use_isolated_taskwarrior();
        let wrapper = harness.state().join("task-rejecting");
        fs::write(
            &wrapper,
            "#!/bin/sh\ninput=''\nfor arg in \"$@\"; do [ \"$arg\" = import ] && input=$(cat); done\ncase \"$input $*\" in\n  *\"Book the train\"*) echo \"Task 2 'Book the train' is locked by policy.\"; exit 1 ;;\nesac\nif [ -n \"$input\" ]; then printf '%s' \"$input\" | task \"$@\"; exit $?; fi\nexec task \"$@\"\n",
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        harness.tw.task_bin = wrapper;

        let (notice, result) = harness.run().await;
        assert!(result.is_err());
        assert_eq!(notice.title, "taskvoice · saved 1 of 2 (paper)");
        let (shown, hidden): (&[&str], &[&str]) = if task_text {
            (
                &[
                    "#1 Email the reviewers",
                    "Task 2 'Book the train' is locked by policy.",
                ],
                &[],
            )
        } else {
            (
                &["1 new task (#1)", "Taskwarrior refused a change"],
                &["Email the reviewers", "Book the train"],
            )
        };
        for expected in shown.iter().chain(&["1 item waits in `taskvoice inbox`"]) {
            assert!(
                notice.body.contains(expected),
                "{expected}: {}",
                notice.body
            );
        }
        for private in hidden {
            assert!(!notice.body.contains(private), "{private}: {}", notice.body);
        }
        let saved = list_failed_captures(harness.state());
        assert_eq!(saved.len(), 1);
        assert_eq!(
            read_failed_items(saved[0].path()).unwrap()[0].description,
            "Book the train"
        );
        assert!(harness.in_flight_dirs().is_empty());
    }
}

/// Taskwarrior names the task it refuses to change. That title is in neither the transcript
/// nor the proposal, so redaction cannot catch it: worker.log must not quote Taskwarrior.
#[cfg(unix)]
#[tokio::test]
async fn worker_log_never_quotes_the_title_taskwarrior_gives_in_a_rejection() {
    use std::os::unix::fs::PermissionsExt;
    if !crate::taskwarrior::task_available_for_tests(
        "worker_log_never_quotes_the_title_taskwarrior_gives_in_a_rejection",
    ) {
        return;
    }
    const TITLE: &str = "Renew the lab license";
    const TRANSCRIPT: &str = "get going on the renewal thing";
    for (kind, word, redirect, message, task_text) in [
        (
            "start",
            "start",
            "",
            "Task 1 'Renew the lab license' is locked by policy.",
            false,
        ),
        (
            "start",
            "start",
            "",
            "Task 1 'Renew the lab license' is locked by policy.",
            true,
        ),
        (
            "done",
            "done",
            " >&2",
            "Task 1 'Renew the lab license' cannot be completed now.",
            true,
        ),
        // A hook quoting the capture's `transcript:` annotation.
        (
            "done",
            "done",
            " >&2",
            "hook refused: transcript: get going on the renewal thing",
            true,
        ),
    ] {
        let asr = wiremock::MockServer::start().await;
        let llm = wiremock::MockServer::start().await;
        mount_transcript(&asr, TRANSCRIPT).await;
        mount(
            &llm,
            "/v1/chat/completions",
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content": format!(
                    r#"{{"items":[{{"kind":"{kind}","target":"1","description":""}}]}}"#
                )}}]
            })),
        )
        .await;
        let mut harness = WorkerHarness::new(&asr, &llm);
        harness.cfg.behavior.notify_task_text = task_text;
        // Only `--no-inbox` changes existing tasks without a Review.
        harness.mode = HotkeyMode::SaveAll;
        harness.use_isolated_taskwarrior();
        let seeded = std::process::Command::new("task")
            .args(&harness.tw.extra_rc)
            .args(["rc.confirmation=no", "add", "project:paper", TITLE])
            .output()
            .unwrap();
        assert!(seeded.status.success(), "{seeded:?}");
        let wrapper = harness.state().join("task-rejecting");
        fs::write(
                &wrapper,
                format!(
                    "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"{word}\" ]; then echo \"{message}\"{redirect}; exit 1; fi\ndone\nexec task \"$@\"\n"
                ),
            )
            .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        harness.tw.task_bin = wrapper;

        let (notice, result) = harness.run().await;
        assert!(result.is_err(), "{kind}");
        if task_text {
            let shown = message.replace(TRANSCRIPT, "[your words]");
            assert!(notice.body.contains(&shown), "{kind}: {}", notice.body);
        } else {
            assert!(!notice.body.contains(TITLE), "{kind}: {}", notice.body);
            assert!(
                notice.body.contains("Taskwarrior refused a change"),
                "{kind}: {}",
                notice.body
            );
        }
        assert!(!notice.body.contains(TRANSCRIPT), "{kind}: {}", notice.body);
        let log = harness.log();
        assert!(log.contains("ERROR commit failed"), "{kind}: {log}");
        assert!(log.contains("exit code 1"), "{kind}: {log}");
        for private in [TITLE, TRANSCRIPT] {
            assert!(!log.contains(private), "{kind}: {private} in {log}");
        }
    }
}

/// Hooks can print anything, a task title included. For a rejected write, a write saved with
/// a warning, a write with an unknown outcome and a partial batch, worker.log quotes neither
/// Taskwarrior nor the hook, while the notification still says what happened.
#[cfg(unix)]
#[tokio::test]
async fn worker_log_stays_clean_when_a_hook_prints_task_text() {
    use std::os::unix::fs::PermissionsExt;
    if !crate::taskwarrior::task_available_for_tests(
        "worker_log_stays_clean_when_a_hook_prints_task_text",
    ) {
        return;
    }
    const TITLE: &str = "Renew the lab license";
    const TRANSCRIPT: &str = "draft the renewal form and book the venue";
    let one = r#"{"items":[{"kind":"todo","description":"Draft the renewal form","tags":[]}]}"#;
    let two = r#"{"items":[
            {"kind":"todo","description":"Draft the renewal form","tags":[]},
            {"kind":"todo","description":"Book the venue","tags":[]}
        ]}"#;
    let refuse_all =
        format!("#!/bin/sh\ncat >/dev/null\necho \"refused: clashes with '{TITLE}'\"\nexit 1\n");
    // A new task reaches on-add hooks with its annotations, the transcript among them,
    // which mentions the venue too: refuse by the title alone.
    let refuse_venue = format!(
        "#!/bin/sh\nread -r task\ncase \"$task\" in *'Book the venue'*) echo \"refused: clashes with '{TITLE}'\"; exit 1;; esac\necho \"$task\"\n"
    );
    let failing_sync = format!(
        "#!/bin/sh\nif [ -n \"$(cat)\" ]; then echo \"sync failed for '{TITLE}'\"; exit 1; fi\nexit 0\n"
    );
    // After the write, every read fails: the outcome cannot be checked.
    let unreadable_after_write = "#!/bin/sh\ndir=$(dirname \"$0\")\nfor arg in \"$@\"; do\n  if [ \"$arg\" = import ]; then task \"$@\"; status=$?; touch \"$dir/written\"; exit $status; fi\n  if [ \"$arg\" = export ] && [ -e \"$dir/written\" ]; then echo \"database locked\" >&2; exit 1; fi\ndone\nexec task \"$@\"\n";
    let cases = [
        (
            "rejected",
            one,
            ("on-add.policy", &refuse_all),
            false,
            ("nothing saved", "waits in `taskvoice inbox`"),
        ),
        (
            "saved with a warning",
            one,
            ("on-exit.sync", &failing_sync),
            false,
            ("saved 1", "#1 Draft the renewal form"),
        ),
        (
            "unknown",
            one,
            ("on-exit.sync", &failing_sync),
            true,
            ("nothing saved", "1 write may have happened"),
        ),
        (
            "partial",
            two,
            ("on-add.policy", &refuse_venue),
            false,
            ("saved 1 of 2", "1 item waits in `taskvoice inbox`"),
        ),
    ];
    for ((case, reply, (hook, script), unknown, (title, body)), task_text) in cases
        .iter()
        .flat_map(|case| [(*case, true), (*case, false)])
    {
        let asr = wiremock::MockServer::start().await;
        let llm = wiremock::MockServer::start().await;
        mount_transcript(&asr, TRANSCRIPT).await;
        mount(
            &llm,
            "/v1/chat/completions",
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{"message": {"content": reply}}]
            })),
        )
        .await;
        let mut harness = WorkerHarness::new(&asr, &llm);
        harness.cfg.behavior.notify_task_text = task_text;
        harness.use_isolated_taskwarrior();
        let hook_path = harness.state().join("hooks").join(hook);
        fs::write(&hook_path, script).unwrap();
        fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).unwrap();
        if unknown {
            let wrapper = harness.state().join("bin").join("task");
            fs::create_dir_all(wrapper.parent().unwrap()).unwrap();
            fs::write(&wrapper, unreadable_after_write).unwrap();
            fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
            harness.tw.task_bin = wrapper;
        }

        let (notice, result) = harness.run().await;
        assert_eq!(
            result.is_ok(),
            case == "saved with a warning",
            "{case}: {result:?}"
        );
        assert!(notice.title.contains(title), "{case}: {}", notice.title);
        // Without the opt-in a saved item is a task number, and a hook's words stay out.
        let body = match (task_text, case) {
            (false, "saved with a warning") => "1 new task (#1)",
            _ => body,
        };
        assert!(notice.body.contains(body), "{case}: {}", notice.body);
        assert_eq!(
            notice.body.contains(TITLE),
            task_text,
            "{case}: {}",
            notice.body
        );
        if !task_text && case == "saved with a warning" {
            assert!(
                notice
                    .body
                    .contains("Taskwarrior saved 1 change but reported an error"),
                "{case}: {}",
                notice.body
            );
        }
        assert!(!notice.body.contains(TRANSCRIPT), "{case}: {}", notice.body);
        let log = harness.log();
        for private in [TITLE, TRANSCRIPT, "clashes with", "sync failed"] {
            assert!(!log.contains(private), "{case}: {private} in {log}");
        }
    }
}

#[tokio::test]
async fn worker_commits_a_capture_and_leaves_nothing_behind() {
    if !crate::taskwarrior::task_available_for_tests(
        "worker_commits_a_capture_and_leaves_nothing_behind",
    ) {
        return;
    }
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    mount_transcript(&asr, "email the reviewers about the camera-ready").await;
    mount_one_todo(&llm).await;
    let mut harness = WorkerHarness::new(&asr, &llm);
    harness.use_isolated_taskwarrior();
    harness.cfg.behavior.record_metrics = true;
    let events = TempDir::new().unwrap();
    harness.cfg.behavior.on_event = event_recorder(events.path());

    let (notice, result) = harness.run().await;
    result.unwrap();
    assert_eq!(
        recorded_events(events.path(), 1),
        [
            "TASKVOICE_COUNT=1 TASKVOICE_EVENT=committed TASKVOICE_PROJECT=paper TASKVOICE_SOURCE=hotkey"
        ]
    );
    let metrics = crate::perf::load_perf_records(harness.state());
    // The worker has no Review cards. Only pending, projects and tags precede commit.
    assert_eq!(metrics[0].task_calls, 3 + harness.tw.call_count());
    assert!(
        notice.title.starts_with("taskvoice · saved 1 (paper)"),
        "{}",
        notice.title
    );
    assert!(!notice.body.contains('⚠'), "{}", notice.body);
    assert!(harness.in_flight_dirs().is_empty());
    assert!(list_failed_captures(harness.state()).is_empty());
    let committed = harness
        .tw
        .export_tasks(Some("paper"), Some("pending"), None)
        .unwrap();
    assert_eq!(committed.len(), 1);
    assert_eq!(committed[0].description, "Email the reviewers");

    let log = harness.log();
    assert!(log.contains("INFO committed 1 item(s)"), "{log}");
    // No transcript text, task description or instructions in the log.
    for private in ["camera-ready", "reviewers", "deadlines"] {
        assert!(
            !log.contains(private),
            "`{private}` leaked into the log:\n{log}"
        );
    }
}

#[tokio::test]
async fn worker_asr_failure_leaves_a_retryable_capture_and_a_log_entry() {
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    mount(
        &asr,
        "/v1/audio/transcriptions",
        wiremock::ResponseTemplate::new(400),
    )
    .await;
    let mut harness = WorkerHarness::new(&asr, &llm);
    let events = TempDir::new().unwrap();
    harness.cfg.behavior.on_event = event_recorder(events.path());

    let (notice, result) = harness.run().await;
    assert!(result.is_err());
    assert_eq!(notice.title, "taskvoice · not transcribed yet");
    assert_eq!(
        notice.body,
        "Nothing is lost: `taskvoice inbox` opens it. The speech server had an error (HTTP 400)."
    );
    assert_eq!(
        recorded_events(events.path(), 1),
        ["TASKVOICE_COUNT= TASKVOICE_EVENT=failed TASKVOICE_PROJECT=paper TASKVOICE_SOURCE=hotkey"]
    );
    let failed = list_failed_captures(harness.state());
    assert_eq!(failed.len(), 1);
    assert!(matches!(failed[0], FailedCapture::AudioWav(_)));
    let meta = read_failed_meta(failed[0].path()).unwrap();
    assert_eq!(meta.stage, "asr");
    assert_eq!(meta.project.as_deref(), Some("paper"));
    // `retry` keeps the instructions given with the hotkey press.
    assert_eq!(meta.instructions.as_deref(), Some(INSTRUCTIONS));
    assert!(harness.in_flight_dirs().is_empty());
    // The path is for the log.
    let log = harness.log();
    let entry = log
        .lines()
        .find(|l| l.contains("ERROR transcription failed"))
        .unwrap_or_else(|| panic!("no ASR error logged:\n{log}"));
    assert!(
        entry.contains(&failed[0].path().display().to_string()),
        "{entry}"
    );
    assert!(llm.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn worker_sends_the_forwarded_instructions_to_the_llm() {
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    mount_transcript(&asr, "email the reviewers").await;
    mount_one_todo(&llm).await;
    let harness = WorkerHarness::new(&asr, &llm);

    // Taskwarrior is unavailable, so the commit fails; the LLM request is what matters.
    let _ = harness.run().await;
    let requests = llm.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body = String::from_utf8_lossy(&requests[0].body);
    assert!(body.contains(INSTRUCTIONS), "{body}");
}

/// Nobody reviews a hotkey capture, so words the LLM could not structure are
/// kept for `taskvoice retry` (and the worker fails) unless `--allow-fallback` was given.
#[tokio::test]
async fn worker_without_llm_keeps_the_capture_for_retry_and_notifies() {
    if !crate::taskwarrior::task_available_for_tests(
        "worker_without_llm_keeps_the_capture_for_retry_and_notifies",
    ) {
        return;
    }
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    mount_transcript(&asr, "email the reviewers about the camera-ready").await;
    mount(
        &llm,
        "/v1/chat/completions",
        wiremock::ResponseTemplate::new(401),
    )
    .await;
    let mut harness = WorkerHarness::new(&asr, &llm);
    harness.use_isolated_taskwarrior();

    let (notice, result) = harness.run().await;
    let err = result.unwrap_err();
    assert!(
        err.chain().any(|cause| matches!(
            cause.downcast_ref::<LlmError>(),
            Some(LlmError::Unauthorized { .. })
        )),
        "the CLI hint needs the model error: {err:#}"
    );
    assert_eq!(notice.title, "taskvoice · not saved yet");
    assert_eq!(
        notice.body,
        "Your words are kept: `taskvoice inbox` opens them. The language model rejected the API key."
    );
    assert!(
        harness
            .tw
            .export_tasks(Some("paper"), Some("pending"), None)
            .unwrap()
            .is_empty()
    );
    let saved = list_failed_captures(harness.state());
    assert_eq!(saved.len(), 1);
    assert!(
        matches!(saved[0], FailedCapture::Transcript(_)),
        "{saved:?}"
    );
    assert_eq!(
        fs::read_to_string(saved[0].path()).unwrap(),
        "email the reviewers about the camera-ready"
    );
    let meta = read_failed_meta(saved[0].path()).unwrap();
    assert_eq!(meta.stage, "llm");
    assert_eq!(meta.instructions.as_deref(), Some(INSTRUCTIONS));
    assert_eq!(meta.captured_at, Some(harness.origin.captured_at));
    assert!(harness.in_flight_dirs().is_empty());
    let log = harness.log();
    assert!(log.contains("ERROR structuring failed"), "{log}");
    assert!(!log.contains("camera-ready"), "{log}");
}

/// The notification must not promise what is not so when the words could not be kept, and says
/// what shows more; the log says where the recording still is.
#[tokio::test]
async fn worker_without_llm_says_so_when_the_capture_cannot_be_kept_for_retry() {
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    mount_transcript(&asr, "email the reviewers about the camera-ready").await;
    mount(
        &llm,
        "/v1/chat/completions",
        wiremock::ResponseTemplate::new(401),
    )
    .await;
    let harness = WorkerHarness::new(&asr, &llm);
    // `failed/` cannot be created.
    fs::write(harness.state().join("failed"), "").unwrap();

    let (notice, result) = harness.run().await;
    assert!(result.is_err());
    assert_eq!(notice.title, "taskvoice · not saved, words NOT kept");
    let [in_flight] = harness.in_flight_dirs().try_into().unwrap();
    let in_flight = in_flight.display().to_string();
    let log = harness.log();
    assert!(
        notice.body.contains("`taskvoice doctor` shows why"),
        "{notice:?}"
    );
    assert!(!notice.body.contains(&in_flight), "{notice:?}");
    assert!(
        log.contains("could NOT be kept") && log.contains(&in_flight),
        "{log}"
    );
    for text in [notice.body, log] {
        assert!(!text.contains("camera-ready"), "{text}");
    }
}

#[tokio::test]
async fn worker_with_allow_fallback_commits_the_raw_transcript_with_the_inbox_tag() {
    if !crate::taskwarrior::task_available_for_tests(
        "worker_with_allow_fallback_commits_the_raw_transcript_with_the_inbox_tag",
    ) {
        return;
    }
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    mount_transcript(&asr, "email the reviewers about the camera-ready").await;
    mount(
        &llm,
        "/v1/chat/completions",
        wiremock::ResponseTemplate::new(503),
    )
    .await;
    let mut harness = WorkerHarness::new(&asr, &llm);
    harness.use_isolated_taskwarrior();
    harness.allow_fallback = true;

    let (notice, result) = harness.run().await;
    result.unwrap();
    assert!(
        notice.body.contains("saved your words as one task"),
        "{}",
        notice.body
    );
    let committed = harness
        .tw
        .export_tasks(Some("paper"), Some("pending"), None)
        .unwrap();
    assert_eq!(committed.len(), 1);
    assert!(
        committed[0]
            .description
            .contains("email the reviewers about the camera-ready"),
        "{}",
        committed[0].description
    );
    assert!(
        committed[0].tags.iter().any(|t| t == "inbox"),
        "{:?}",
        committed[0].tags
    );
    assert!(harness.in_flight_dirs().is_empty());
    assert!(list_failed_captures(harness.state()).is_empty());
    assert!(harness.log().contains("ERROR structuring fell back"));
}

#[cfg(unix)]
#[tokio::test]
async fn worker_reports_a_taskwarrior_that_cannot_be_read_in_its_notification_and_log() {
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    mount_transcript(&asr, "mark the benchmark task done").await;
    mount_one_todo(&llm).await;
    let mut harness = WorkerHarness::new(&asr, &llm);
    harness.use_task_substitute("#!/bin/sh\necho \"simulated export failure\" >&2\nexit 1\n");

    let (notice, result) = harness.run().await;
    // The commit fails too, but the reason the LLM saw no tasks is reported with it.
    assert!(result.is_err());
    assert!(
        notice.body.contains("your open tasks could not be read"),
        "{}",
        notice.body
    );
    let log = harness.log();
    assert!(
        log.contains("ERROR could not read your Taskwarrior open tasks, projects, tags"),
        "{log}"
    );
    // Neither the notification nor the log leaks raw Taskwarrior stderr (Taskwarrior and its
    // hooks can quote task text); the log keeps the concise summary.
    assert!(
        !notice.body.contains("simulated export failure"),
        "{}",
        notice.body
    );
    assert!(
        log.contains("(taskwarrior command failed (exit code 1))"),
        "{log}"
    );
    assert!(!log.contains("simulated export failure"), "{log}");
    // The capture is kept for `retry`.
    assert_eq!(list_failed_captures(harness.state()).len(), 1);
    assert!(harness.in_flight_dirs().is_empty());
}

#[test]
fn failed_captures_are_counted_without_metadata_or_stray_files() {
    let tmp = TempDir::new().unwrap();
    assert_eq!(count_failed_captures(tmp.path()), 0);
    let meta = FailedCaptureMeta {
        project: None,
        cwd: PathBuf::from("/tmp"),
        stage: "asr".into(),
        created_at: Utc::now(),
        instructions: None,
        meeting_id: None,
        source_annotation: None,
        clipboard: None,
        captured_at: None,
        kind: Default::default(),
    };
    save_failed_audio_with_meta(tmp.path(), b"RIFFdemo", Some(&meta)).unwrap();
    save_failed_transcript(tmp.path(), "saved thought").unwrap();
    fs::write(failed_dir(tmp.path()).join("notes.md"), "stray").unwrap();
    assert_eq!(count_failed_captures(tmp.path()), 2);
    assert_eq!(
        count_failed_captures(tmp.path()),
        list_failed_captures(tmp.path()).len()
    );
}

/// In inbox mode the hotkey records, transcribes and structures, then queues the proposals
/// for Review: a spoken "done" leaves the task open, the entry holds the target's UUID and its
/// state at capture, the recording is retired, the notification says where it went (no task
/// text), and the event command hears `queued` with the count.
#[tokio::test]
async fn inbox_mode_queues_a_spoken_done_without_touching_taskwarrior() {
    if !crate::taskwarrior::task_available_for_tests(
        "inbox_mode_queues_a_spoken_done_without_touching_taskwarrior",
    ) {
        return;
    }
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    mount_transcript(&asr, "the ablation run is done").await;
    mount(
        &llm,
        "/v1/chat/completions",
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content":
                r#"{"items":[{"kind":"complete","target":"1","description":"","tags":[]}]}"#
            }}]
        })),
    )
    .await;
    let mut harness = WorkerHarness::new(&asr, &llm);
    harness.use_isolated_taskwarrior();
    harness.mode = HotkeyMode::QueueAll;
    let events = TempDir::new().unwrap();
    harness.cfg.behavior.on_event = event_recorder(events.path());
    let seeded = std::process::Command::new("task")
        .args(&harness.tw.extra_rc)
        .args([
            "rc.confirmation=no",
            "add",
            "project:paper",
            "Run the ablation",
        ])
        .output()
        .unwrap();
    assert!(seeded.status.success(), "{seeded:?}");
    let task = harness.tw.fetch_task("1").unwrap().unwrap();

    let (notice, result) = harness.run().await;
    result.unwrap();
    assert_eq!(notice.title, "taskvoice · 1 item waits for you (paper)");
    assert_eq!(
        notice.body,
        "Open it with `taskvoice inbox`. Your tasks are unchanged"
    );
    assert!(!notice.body.contains("ablation"), "{}", notice.body);
    let still = harness.tw.fetch_task(&task.uuid).unwrap().unwrap();
    assert_eq!(still.status, "pending");
    assert!(harness.in_flight_dirs().is_empty());
    assert!(list_failed_captures(harness.state()).is_empty());
    let entries = crate::recovery::inbox::list_entries(harness.state());
    assert_eq!(entries.len(), 1);
    let entry = crate::recovery::inbox::read_entry(&entries[0]).unwrap();
    assert_eq!(entry.transcript, "the ablation run is done");
    let items = entry.items.unwrap();
    assert_eq!(items[0].target.as_deref(), Some(task.uuid.as_str()));
    assert_eq!(entry.targets[0].uuid, task.uuid);
    assert_eq!(entry.targets[0].modified, task.modified);
    let log = harness.log();
    assert!(log.contains("queued 1 item(s) in the inbox"), "{log}");
    assert!(!log.contains("ablation"), "{log}");
    let events = recorded_events(events.path(), 1);
    assert_eq!(
        events,
        [
            "TASKVOICE_COUNT=1 TASKVOICE_EVENT=queued TASKVOICE_PROJECT=paper TASKVOICE_SOURCE=hotkey"
        ]
    );
}

/// In inbox mode, words the model could not structure wait in the inbox too, instead of
/// the retry queue, and opening them structures them then.
#[tokio::test]
async fn inbox_mode_queues_the_words_when_the_model_is_unavailable() {
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    mount_transcript(&asr, "email the reviewers").await;
    let mut harness = WorkerHarness::new(&asr, &llm);
    harness.mode = HotkeyMode::QueueAll;

    let (notice, result) = harness.run().await;
    result.unwrap();
    assert_eq!(notice.title, "taskvoice · your words wait for you (paper)");
    assert!(
        notice
            .body
            .starts_with("Open it with `taskvoice inbox`. Your tasks are unchanged."),
        "{}",
        notice.body
    );
    // A missing program is a path: only the log names it.
    assert!(!notice.body.contains("no-such-task"), "{}", notice.body);
    assert!(harness.log().contains("ERROR structuring failed"));
    assert!(list_failed_captures(harness.state()).is_empty());
    let entries = crate::recovery::inbox::list_entries(harness.state());
    let entry = crate::recovery::inbox::read_entry(&entries[0]).unwrap();
    assert_eq!(entry.items, None);
    assert_eq!(entry.transcript, "email the reviewers");
}

async fn mount_items(server: &wiremock::MockServer, items: &str) {
    mount(
        server,
        "/v1/chat/completions",
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content": format!(r#"{{"items":{items}}}"#)}}]
        })),
    )
    .await;
}

const EMAIL_AND_DONE: &str = r#"[
    {"kind":"todo","description":"Email the reviewers"},
    {"kind":"done","target":"1","description":""}
]"#;
const EMAIL_AND_DONE_WORDS: &str = "email the reviewers and the ablation run is done";

/// The one entry in the inbox.
fn only_entry(state: &Path) -> crate::recovery::inbox::InboxPayload {
    let entries = crate::recovery::inbox::list_entries(state);
    assert_eq!(entries.len(), 1, "{entries:?}");
    crate::recovery::inbox::read_entry(&entries[0]).unwrap()
}

/// Two servers that hear `words` and propose `items`, and a worker with a store of its own that
/// holds the open task `Run the ablation` (#1).
async fn worker_that_hears(words: &str, items: &str) -> (WorkerHarness, [wiremock::MockServer; 2]) {
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    mount_transcript(&asr, words).await;
    mount_items(&llm, items).await;
    let mut harness = WorkerHarness::new(&asr, &llm);
    harness.use_isolated_taskwarrior();
    let seeded = Command::new("task")
        .args(&harness.tw.extra_rc)
        .args(["rc.confirmation=no", "add", "project:paper"])
        .arg("Run the ablation")
        .output()
        .unwrap();
    assert!(seeded.status.success(), "{seeded:?}");
    (harness, [asr, llm])
}

#[test]
fn the_flags_of_a_press_beat_the_setting() {
    for (inbox, no_inbox, setting, mode) in [
        (false, false, false, HotkeyMode::SaveNew),
        (false, false, true, HotkeyMode::QueueAll),
        (true, false, false, HotkeyMode::QueueAll),
        (false, true, true, HotkeyMode::SaveAll),
        (false, true, false, HotkeyMode::SaveAll),
    ] {
        assert_eq!(HotkeyMode::of(inbox, no_inbox, setting), mode);
    }
}

/// By default a new task is saved at once, while a spoken "done" waits: a misheard one must not
/// close a task. Undo takes back what was saved and leaves the waiting change alone.
#[tokio::test]
async fn the_hotkey_saves_new_tasks_and_lets_changes_wait() {
    if !crate::taskwarrior::task_available_for_tests(
        "the_hotkey_saves_new_tasks_and_lets_changes_wait",
    ) {
        return;
    }
    let (mut harness, _servers) = worker_that_hears(EMAIL_AND_DONE_WORDS, EMAIL_AND_DONE).await;
    let events = TempDir::new().unwrap();
    harness.cfg.behavior.on_event = event_recorder(events.path());

    let (notice, result) = harness.run().await;
    result.unwrap();
    assert_eq!(notice.title, "taskvoice · saved 1 (paper)");
    assert!(
        notice
            .body
            .starts_with("1 change waits in `taskvoice inbox` · "),
        "{}",
        notice.body
    );
    let open = || {
        let mut open: Vec<String> = harness
            .tw
            .export_tasks(Some("paper"), Some("pending"), None)
            .unwrap()
            .into_iter()
            .map(|task| task.description)
            .collect();
        open.sort();
        open
    };
    assert_eq!(open(), ["Email the reviewers", "Run the ablation"]);
    let entry = only_entry(harness.state());
    let waiting = entry.items.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].kind, crate::domain::ItemKind::Complete);
    assert_eq!(entry.targets[0].id, Some(1));
    // One capture is one event, and nothing of it is left anywhere else.
    assert_eq!(
        recorded_events(events.path(), 1),
        [
            "TASKVOICE_COUNT=1 TASKVOICE_EVENT=committed TASKVOICE_PROJECT=paper TASKVOICE_SOURCE=hotkey"
        ]
    );
    assert!(harness.in_flight_dirs().is_empty());
    assert!(list_failed_captures(harness.state()).is_empty());
    let log = harness.log();
    assert!(
        !log.contains("reviewers") && !log.contains("ablation"),
        "{log}"
    );

    harness
        .tw
        .undo_last_batch(harness.state())
        .unwrap()
        .unwrap();
    assert_eq!(open(), ["Run the ablation"]);
    assert_eq!(only_entry(harness.state()).items.unwrap().len(), 1);
}

/// `--no-inbox` saves the change too.
#[tokio::test]
async fn no_inbox_saves_changes_at_once() {
    if !crate::taskwarrior::task_available_for_tests("no_inbox_saves_changes_at_once") {
        return;
    }
    let (mut harness, _servers) = worker_that_hears(EMAIL_AND_DONE_WORDS, EMAIL_AND_DONE).await;
    harness.mode = HotkeyMode::SaveAll;
    let (notice, result) = harness.run().await;
    result.unwrap();
    assert_eq!(notice.title, "taskvoice · saved 2 (paper)");
    let open = harness
        .tw
        .export_tasks(Some("paper"), Some("pending"), None)
        .unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].description, "Email the reviewers");
    assert!(crate::recovery::inbox::list_entries(harness.state()).is_empty());
}

/// What cannot be saved waits with its reason, whatever the mode, and the notification counts it.
#[tokio::test]
async fn a_delete_request_waits_with_its_reason_and_deletes_nothing() {
    if !crate::taskwarrior::task_available_for_tests(
        "a_delete_request_waits_with_its_reason_and_deletes_nothing",
    ) {
        return;
    }
    for mode in [
        HotkeyMode::SaveNew,
        HotkeyMode::SaveAll,
        HotkeyMode::QueueAll,
    ] {
        let (mut harness, _servers) = worker_that_hears(
            "delete the ablation run",
            r#"[{"kind":"delete","target":"1","description":"delete the ablation run"}]"#,
        )
        .await;
        harness.mode = mode;
        let (notice, result) = harness.run().await;
        result.unwrap();
        assert_eq!(notice.title, "taskvoice · 1 item waits for you (paper)");
        assert_eq!(
            harness.tw.fetch_task("1").unwrap().unwrap().status,
            "pending"
        );
        let entry = only_entry(harness.state());
        assert_eq!(
            entry.left_out[0].reason,
            crate::domain::LeftOutReason::DeleteUnsupported
        );
        // Opening it has a card to show: the words, to change into something else.
        assert_eq!(
            entry.items.unwrap()[0].description,
            "delete the ablation run"
        );
        let log = harness.log();
        assert!(log.contains("taskvoice does not delete by voice"), "{log}");
        assert!(!log.contains("ablation"), "{log}");
    }
}

/// When Taskwarrior refuses the new task after the change was queued, each part waits once: the
/// words are not kept, because they would propose the change a second time.
#[cfg(unix)]
#[tokio::test]
async fn a_refused_new_task_waits_beside_the_queued_change() {
    use std::os::unix::fs::PermissionsExt;
    if !crate::taskwarrior::task_available_for_tests(
        "a_refused_new_task_waits_beside_the_queued_change",
    ) {
        return;
    }
    let (harness, _servers) = worker_that_hears(EMAIL_AND_DONE_WORDS, EMAIL_AND_DONE).await;
    let hook = harness.state().join("hooks").join("on-add.policy");
    fs::write(&hook, "#!/bin/sh\ncat >/dev/null\necho refused\nexit 1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let (notice, result) = harness.run().await;
    assert!(result.is_err());
    assert!(notice.title.contains("nothing saved"), "{}", notice.title);
    assert!(
        notice.body.contains("change waits") && notice.body.contains("taskvoice inbox"),
        "{}",
        notice.body
    );
    let entry = only_entry(harness.state());
    assert_eq!(
        entry.items.unwrap()[0].kind,
        crate::domain::ItemKind::Complete
    );
    let failed = list_failed_captures(harness.state());
    assert_eq!(failed.len(), 1);
    let kept = read_failed_items(failed[0].path()).unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].description, "Email the reviewers");
    assert!(harness.in_flight_dirs().is_empty());
}

/// The worker is killed while Taskwarrior writes the new task, after the change was queued. The
/// change waits once, and the recording is held for a check instead of being proposed again.
#[cfg(unix)]
#[tokio::test]
async fn a_worker_killed_between_queueing_and_saving_repeats_nothing() {
    const NAME: &str = "a_worker_killed_between_queueing_and_saving_repeats_nothing";
    const REPORT: &str = "TASKVOICE_TEST_KILLED_WORKER_REPORT";
    if !crate::taskwarrior::task_available_for_tests(NAME) {
        return;
    }
    if let Some(report) = std::env::var_os(REPORT) {
        // The worker that dies, in a process of its own.
        let (mut harness, _servers) = worker_that_hears(EMAIL_AND_DONE_WORDS, EMAIL_AND_DONE).await;
        fs::write(report, harness.state().as_os_str().as_encoded_bytes()).unwrap();
        harness.use_task_substitute(
            "#!/bin/sh\nfor arg in \"$@\"; do [ \"$arg\" = import ] && kill -9 $PPID; done\nexec task \"$@\"\n",
        );
        harness.run().await.1.unwrap();
        panic!("the worker must not outlive its write");
    }
    let tmp = TempDir::new().unwrap();
    let report = tmp.path().join("state-dir");
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("toggle::tests::{NAME}")])
        .env(REPORT, &report)
        .output()
        .unwrap()
        .status;
    assert!(!status.success());
    let state = PathBuf::from(fs::read_to_string(&report).unwrap());

    // The next command looks for captures whose worker is gone.
    let promoted = crate::in_flight::promote_orphaned_captures(&state);
    let waiting = only_entry(&state).items.unwrap();
    let in_flight = fs::read_dir(crate::in_flight::processing_dir(&state))
        .unwrap()
        .count();
    let failed = list_failed_captures(&state);
    let _ = fs::remove_dir_all(&state);
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].kind, crate::domain::ItemKind::Complete);
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!((promoted.len(), in_flight), (1, 1), "{promoted:?}");
}
