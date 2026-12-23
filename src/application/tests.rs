use crate::application::require_confirmation_possible;
use crate::audio::speech::heard_nothing;
use crate::audio::{AudioCapture, AudioCaptureResult};
use crate::capture_commit::CaptureOrigin;
use crate::cli::Cli;
use crate::config::Config;
use crate::context::{ResolvedContext, resolve_context};
use crate::domain::{ItemKind, Priority, StructuredItem, TwTask};
use crate::in_flight::InFlightCapture;
use crate::perf::RunMetrics;
use crate::providers::{Providers, WarmUp};
use crate::recovery::store::CaptureStage;
use crate::recovery::store::{FailedCapture, list_failed_captures, read_failed_meta};
use crate::shutdown::TEST_TERMINATION_REQUESTED;
use crate::taskwarrior::TaskwarriorClient;
use crate::ui::renderer::InlineRenderer;
use crate::ui::{TerminalGuard, UiContext};
use crate::{
    ConfigWarningDestination, audio, config_warning_destination, in_flight,
    installs_termination_watcher, report_config_warnings, worker_log,
};
use clap::Parser;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde_json::json;
use std::fs;
use std::io::{self};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::capture::*;
use super::commit::*;
use super::editor::*;
use super::review::*;
use super::workspace::*;
use super::*;
use crate::ui::input::*;

#[test]
fn every_command_that_enters_raw_mode_or_holds_a_capture_gets_the_signal_watcher() {
    let command = |args: &[&str]| Cli::try_parse_from(args).unwrap().command;
    for args in [
        &["taskvoice"][..],
        &["taskvoice", "record"],
        &["taskvoice", "text", "buy milk"],
        &["taskvoice", "retry"],
        &["taskvoice", "retry", "--list"],
        &["taskvoice", "meeting"],
        &["taskvoice", "ask", "what is open"],
        &["taskvoice", "today"],
        &["taskvoice", "done", "1"],
        &["taskvoice", "add", "buy milk"],
        &["taskvoice", "note", "result"],
        &["taskvoice", "undo"],
        &["taskvoice", "triage"],
        &["taskvoice", "doctor"],
        &["taskvoice", "mcp"],
    ] {
        assert!(
            installs_termination_watcher(command(args).as_ref()),
            "{args:?} must install the watcher"
        );
    }
    // Short commands keep the default signal behaviour; the hotkey worker has its own.
    for args in [
        &["taskvoice", "status"][..],
        &["taskvoice", "toggle"],
        &["taskvoice", "_capture-worker"],
    ] {
        assert!(
            !installs_termination_watcher(command(args).as_ref()),
            "{args:?} must not install the watcher"
        );
    }
}

/// Clears the simulated termination signal when a test ends, however it ends.
struct SimulatedSignalReset;

impl Drop for SimulatedSignalReset {
    fn drop(&mut self) {
        TEST_TERMINATION_REQUESTED.with(|c| c.set(false));
    }
}

fn simulate_termination_signal() {
    TEST_TERMINATION_REQUESTED.with(|c| c.set(true));
}

/// A microphone recording that has been encoded and written to the in-flight spool, ready
/// for `process_recording`, in a fresh state directory with mock ASR and LLM endpoints.
struct RecordingHarness {
    tmp: tempfile::TempDir,
    cfg: Config,
    ctx: ResolvedContext,
    origin: CaptureOrigin,
    /// Never available: the workspace snapshot comes back empty and every commit fails.
    tw: TaskwarriorClient,
}

impl RecordingHarness {
    fn new(asr: &wiremock::MockServer, llm: &wiremock::MockServer) -> Self {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut cfg = Config::default();
        cfg.asr.base_url = format!("{}/v1", asr.uri());
        cfg.llm.base_url = format!("{}/v1", llm.uri());
        cfg.behavior.notify = false;
        let ctx = resolve_context(&cfg, tmp.path(), tmp.path(), Some("paper"), false, false);
        let origin = capture_origin(
            &ctx,
            tmp.path(),
            Some("focus on deadlines"),
            chrono::Local::now().fixed_offset(),
        );
        let mut tw = TaskwarriorClient::default();
        tw.task_bin = tmp.path().join("no-such-task");
        Self {
            tmp,
            cfg,
            ctx,
            origin,
            tw,
        }
    }

    fn state(&self) -> &Path {
        self.tmp.path()
    }

    fn in_flight_dirs(&self) -> Vec<PathBuf> {
        fs::read_dir(in_flight::processing_dir(self.state()))
            .map(|rd| rd.filter_map(Result::ok).map(|e| e.path()).collect())
            .unwrap_or_default()
    }

    async fn run(&self, cli_args: &[&str]) -> anyhow::Result<RecordingOutcome> {
        let cli = Cli::try_parse_from(cli_args).unwrap();
        let ui = UiContext {
            quiet: true,
            ..UiContext::plain_for_tests(80)
        };
        let wav = audio::encode_mono_wav_i16(&[0.1_f32; 1600], 16_000).unwrap();
        let providers = Providers::new(&self.cfg).unwrap();
        let in_flight = InFlightCapture::begin_with_audio(
            self.state(),
            &wav,
            &self.origin.failed_meta(CaptureStage::Processing),
        )
        .unwrap();
        let prefetch = spawn_workspace_prefetch_at(
            self.tw.clone(),
            self.ctx.clone(),
            self.cfg.behavior.default_due_time.clone(),
            chrono::Local::now(),
            false,
        );
        let mut renderer = InlineRenderer::new(ui);
        let mut guard = TerminalGuard::enter(ui).unwrap();
        process_recording(
            &mut renderer,
            &mut guard,
            CaptureExecution {
                cfg: &self.cfg,
                ctx: &self.ctx,
                state_dir: self.state(),
                origin: &self.origin,
                tw: &self.tw,
                source: CaptureSource::Voice,
            },
            RecordingInput {
                providers: &providers,
                warming: providers.warm_up(WarmUp::Both),
                prefetch_handle: prefetch,
                allow_rerecord: true,
                allow_fallback: cli.allow_fallback,
                llm_set_up: true,
                clipboard: None,
                recording: Recording {
                    bytes: wav,
                    filename: "audio.wav".into(),
                    in_flight: Some(in_flight),
                    no_safety_copy: None,
                    warning: None,
                    input: ProcessingInput::Microphone(Duration::from_millis(100)),
                },
            },
            RunMetrics::new("voice"),
            CaptureOutput {
                mode: OutputMode::of(&cli),
                ui,
                notify_enabled: false,
            },
        )
        .await
    }
}

async fn mount_asr(server: &wiremock::MockServer, response: wiremock::ResponseTemplate) {
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/audio/transcriptions"))
        .respond_with(response)
        .mount(server)
        .await;
}

async fn mount_llm(server: &wiremock::MockServer, response: wiremock::ResponseTemplate) {
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/v1/chat/completions"))
        .respond_with(response)
        .mount(server)
        .await;
}

fn transcript_response(text: &str) -> wiremock::ResponseTemplate {
    wiremock::ResponseTemplate::new(200).set_body_json(json!({ "text": text }))
}

fn one_todo_response() -> wiremock::ResponseTemplate {
    wiremock::ResponseTemplate::new(200).set_body_json(json!({
        "choices": [{"message": {"content":
            r#"{"items":[{"kind":"todo","description":"Email the reviewers","tags":[]}]}"#
        }}]
    }))
}

#[tokio::test]
async fn signal_during_transcription_moves_the_recording_into_failed_and_ends_promptly() {
    let _reset = SimulatedSignalReset;
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    mount_asr(
        &asr,
        transcript_response("never arrives").set_delay(Duration::from_secs(30)),
    )
    .await;
    let harness = RecordingHarness::new(&asr, &llm);

    simulate_termination_signal();
    let started = Instant::now();
    let failure = harness.run(&["taskvoice", "--plain"]).await.unwrap_err();
    // Half the 30 s the server takes to answer.
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "must not wait for ASR"
    );

    let failed = list_failed_captures(harness.state());
    assert_eq!(failed.len(), 1);
    assert!(matches!(failed[0], FailedCapture::AudioWav(_)));
    let meta = read_failed_meta(failed[0].path()).unwrap();
    assert_eq!(meta.stage, CaptureStage::Interrupted);
    assert_eq!(meta.project.as_deref(), Some("paper"));
    assert_eq!(meta.instructions.as_deref(), Some("focus on deadlines"));
    assert!(harness.in_flight_dirs().is_empty());
    let msg = format!("{:#}", failure);
    assert!(msg.contains("stopped by"), "{msg}");
    assert!(
        msg.contains(&failed[0].path().display().to_string()),
        "{msg}"
    );
}

#[tokio::test]
async fn signal_after_transcription_moves_the_transcript_not_the_recording_into_failed() {
    let _reset = SimulatedSignalReset;
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    mount_asr(&asr, transcript_response("email the reviewers")).await;
    mount_llm(&llm, one_todo_response().set_delay(Duration::from_secs(30))).await;
    let harness = RecordingHarness::new(&asr, &llm);

    // The signal arrives once the transcript is safe on disk, while structuring runs.
    let processing = in_flight::processing_dir(harness.state());
    tokio::spawn(async move {
        loop {
            let transcribed = fs::read_dir(&processing).is_ok_and(|rd| {
                rd.filter_map(Result::ok)
                    .any(|e| e.path().join("transcript.txt").exists())
            });
            if transcribed {
                simulate_termination_signal();
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    let started = Instant::now();
    let failure = harness.run(&["taskvoice", "--plain"]).await.unwrap_err();
    // Half the 30 s the server takes to answer.
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "must not wait for the LLM"
    );

    let failed = list_failed_captures(harness.state());
    assert_eq!(failed.len(), 1, "only the furthest-along artefact is kept");
    assert!(matches!(failed[0], FailedCapture::Transcript(_)));
    assert_eq!(
        fs::read_to_string(failed[0].path()).unwrap(),
        "email the reviewers"
    );
    assert_eq!(
        read_failed_meta(failed[0].path()).unwrap().stage,
        CaptureStage::Interrupted
    );
    assert!(harness.in_flight_dirs().is_empty());
    assert!(format!("{:#}", failure).contains("stopped by"));
}

#[tokio::test]
async fn asr_failure_moves_the_recording_into_failed() {
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    mount_asr(&asr, wiremock::ResponseTemplate::new(400)).await;
    let harness = RecordingHarness::new(&asr, &llm);

    let failure = harness.run(&["taskvoice", "--plain"]).await.unwrap_err();
    let failed = list_failed_captures(harness.state());
    assert_eq!(failed.len(), 1);
    assert!(matches!(failed[0], FailedCapture::AudioWav(_)));
    assert_eq!(read_failed_meta(failed[0].path()).unwrap().stage, "asr");
    assert!(harness.in_flight_dirs().is_empty());
    let msg = format!("{:#}", failure);
    assert!(msg.contains("audio preserved at"), "{msg}");
}

#[test]
fn doctor_shows_config_warnings_in_its_row_instead_of_printing_them_again() {
    let dest = |args: &[&str]| config_warning_destination(&Cli::try_parse_from(args).unwrap());
    assert_eq!(
        dest(&["taskvoice", "doctor"]),
        ConfigWarningDestination::NotPrinted
    );
    assert_eq!(
        dest(&["taskvoice", "today"]),
        ConfigWarningDestination::Stderr
    );
    assert_eq!(
        dest(&["taskvoice", "--json", "today"]),
        ConfigWarningDestination::NotPrinted
    );
}

#[test]
fn the_hotkey_worker_writes_config_warnings_to_its_log() {
    let tmp = tempfile::TempDir::new().unwrap();
    let warnings = vec!["table `[llmm]` in config.toml is not a taskvoice setting".to_string()];
    let worker = Cli::try_parse_from(["taskvoice", "_capture-worker", "--cwd", "/tmp"]).unwrap();
    report_config_warnings(
        &warnings,
        &worker,
        tmp.path(),
        UiContext::plain_for_tests(80),
    );
    let log = fs::read_to_string(worker_log::worker_log_path(tmp.path())).unwrap();
    assert!(log.contains("INFO config warning: table `[llmm]`"), "{log}");

    // Other commands do not write the worker log (they print to stderr, or stay silent).
    let quiet = tempfile::TempDir::new().unwrap();
    let hook = Cli::try_parse_from(["taskvoice", "status", "--oneline"]).unwrap();
    report_config_warnings(
        &warnings,
        &hook,
        quiet.path(),
        UiContext::plain_for_tests(80),
    );
    assert!(!worker_log::worker_log_path(quiet.path()).exists());
}

#[test]
fn a_capture_that_could_not_be_confirmed_is_refused_before_it_starts() {
    let ui_for = |can_prompt: bool| UiContext {
        can_prompt,
        ..UiContext::plain_for_tests(80)
    };
    let check = |args: &[&str], can_prompt: bool| {
        let cli = Cli::try_parse_from(args).unwrap();
        require_confirmation_possible(
            OutputMode::of(&cli),
            ui_for(can_prompt),
            "structure the text",
        )
    };

    let err = check(&["taskvoice", "text", "x", "--json"], true).unwrap_err();
    assert!(err.0.contains("`--json`"), "{}", err.0);
    assert!(err.0.contains("pass --yes"), "{}", err.0);
    let err = check(&["taskvoice", "text", "x", "--plain"], false).unwrap_err();
    assert!(err.0.contains("no terminal"), "{}", err.0);

    assert!(check(&["taskvoice", "text", "x"], true).is_ok());
    assert!(check(&["taskvoice", "text", "x", "--plain"], true).is_ok());
    assert!(check(&["taskvoice", "text", "x", "--json", "--yes"], true).is_ok());
    assert!(check(&["taskvoice", "text", "x", "--yes"], false).is_ok());
}

#[tokio::test]
async fn review_refused_without_confirmation_moves_the_transcript_into_failed() {
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    mount_asr(&asr, transcript_response("email the reviewers")).await;
    mount_llm(&llm, one_todo_response()).await;
    let harness = RecordingHarness::new(&asr, &llm);

    // Non-interactive without `--yes`: Review refuses to commit, and the capture must survive.
    let failure = harness.run(&["taskvoice", "--plain"]).await.unwrap_err();
    assert!(format!("{:#}", failure).contains("pass --yes"));
    let failed = list_failed_captures(harness.state());
    assert_eq!(failed.len(), 1);
    assert!(matches!(failed[0], FailedCapture::Transcript(_)));
    assert_eq!(read_failed_meta(failed[0].path()).unwrap().stage, "review");
    assert!(harness.in_flight_dirs().is_empty());
}

#[tokio::test]
async fn failed_commit_keeps_one_copy_of_the_capture_for_retry() {
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    mount_asr(&asr, transcript_response("email the reviewers")).await;
    mount_llm(&llm, one_todo_response()).await;
    let harness = RecordingHarness::new(&asr, &llm);

    // `task` cannot run: nothing is committed and the transcript is saved for `retry`; the
    // in-flight copy is then redundant and deleted.
    let failure = harness
        .run(&["taskvoice", "--plain", "--yes", "--json"])
        .await
        .unwrap_err();
    let failed = list_failed_captures(harness.state());
    assert_eq!(failed.len(), 1);
    assert!(matches!(failed[0], FailedCapture::Transcript(_)));
    assert_eq!(read_failed_meta(failed[0].path()).unwrap().stage, "commit");
    assert!(
        failure
            .to_string()
            .contains(&failed[0].path().display().to_string())
    );
    assert!(harness.in_flight_dirs().is_empty());
}

#[tokio::test]
async fn committed_capture_leaves_nothing_behind() {
    if !crate::taskwarrior::task_available_for_tests("committed_capture_leaves_nothing_behind") {
        return;
    }
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    mount_asr(&asr, transcript_response("email the reviewers")).await;
    mount_llm(&llm, one_todo_response()).await;
    let mut harness = RecordingHarness::new(&asr, &llm);
    let taskrc = harness.state().join("taskrc");
    let data = harness.state().join("taskdata");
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
    harness.tw = TaskwarriorClient::with_isolated_store("task", &taskrc, &data);

    let outcome = harness
        .run(&["taskvoice", "--plain", "--yes", "--json"])
        .await
        .unwrap_or_else(|f| panic!("{f:#}"));
    assert_eq!(outcome, RecordingOutcome::Committed);
    assert!(harness.in_flight_dirs().is_empty());
    assert!(list_failed_captures(harness.state()).is_empty());
}

#[test]
fn silence_thresholds_and_the_nothing_heard_message_name_the_device() {
    assert!(heard_nothing(Duration::from_millis(249), 0.5));
    assert!(heard_nothing(Duration::from_secs(3), 0.001));
    assert!(!heard_nothing(Duration::from_millis(250), 0.0015));

    let macos = nothing_heard_message_for("MacBook Pro Microphone", true);
    assert!(
        macos.starts_with("Nothing heard from \"MacBook Pro Microphone\""),
        "{macos}"
    );
    assert!(macos.contains("0.25s"), "{macos}");
    assert!(macos.contains("nothing was saved"), "{macos}");
    assert!(
        macos.contains("System Settings → Privacy & Security → Microphone"),
        "{macos}"
    );
    let other = nothing_heard_message_for("USB Audio", false);
    assert!(other.contains("\"USB Audio\""), "{other}");
    assert!(!other.contains("System Settings"), "{other}");
    // Short enough for a desktop notification body.
    assert!(macos.chars().count() < 240, "{}", macos.chars().count());
}

#[cfg(unix)]
#[tokio::test]
async fn workspace_reads_run_side_by_side_and_a_failed_one_runs_again_alone() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = Config::default();
    let ctx = resolve_context(&cfg, tmp.path(), tmp.path(), Some("paper"), false, false);
    // Each read waits until all four have started, which proves they overlap: a read that gives
    // up waiting leaves `alone` behind. The first `_projects` fails as a race on a new store
    // would.
    let script = tmp.path().join("task");
    let dir = tmp.path().display();
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
for arg in "$@"; do last="$arg"; done
echo "$last" >> "{dir}/calls"
if [ ! -e "{dir}/second" ] && [ ! -e "{dir}/alone" ]; then
  n=0
  while [ "$(wc -l < "{dir}/calls")" -lt 4 ] && [ $n -lt 2000 ]; do sleep 0.01; n=$((n+1)); done
  [ "$(wc -l < "{dir}/calls")" -lt 4 ] && touch "{dir}/alone"
fi
case "$last" in
  _projects)
    if [ ! -e "{dir}/second" ]; then touch "{dir}/second"; echo "attempt to write a readonly database" >&2; exit 2; fi
    echo paper ;;
  _tags) echo research ;;
  *) echo '[]' ;;
esac
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut tw = TaskwarriorClient::default();
    tw.task_bin = script;
    let prefetched = spawn_workspace_prefetch_at(
        tw,
        ctx,
        cfg.behavior.default_due_time.clone(),
        chrono::Local::now(),
        true,
    )
    .await
    .unwrap();
    assert_eq!(prefetched.warning, None);
    assert_eq!(prefetched.snapshot.existing_projects, ["paper"]);
    assert_eq!(prefetched.snapshot.existing_tags, ["research"]);
    assert_eq!(prefetched.task_calls, 5, "four reads and one repeat");
    assert!(
        !tmp.path().join("alone").exists(),
        "a read ran before the others had started"
    );
}

#[tokio::test]
async fn workspace_prefetch_reports_a_taskwarrior_it_cannot_read() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = Config::default();
    let ctx = resolve_context(&cfg, tmp.path(), tmp.path(), Some("paper"), false, false);
    let mut tw = TaskwarriorClient::default();
    tw.task_bin = tmp.path().join("no-such-task");

    let automatic = spawn_workspace_prefetch_at(
        tw.clone(),
        ctx.clone(),
        cfg.behavior.default_due_time.clone(),
        chrono::Local::now(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(automatic.task_calls, 3);
    assert!(automatic.recent_findings.is_empty());
    assert!(
        automatic
            .warning
            .unwrap()
            .starts_with("could not read your Taskwarrior open tasks, projects, tags")
    );
    let prefetched = spawn_workspace_prefetch_at(
        tw,
        ctx,
        cfg.behavior.default_due_time.clone(),
        chrono::Local::now(),
        true,
    )
    .await
    .unwrap();
    assert_eq!(prefetched.task_calls, 4);
    assert!(prefetched.snapshot.open_tasks.is_empty());
    let warning = prefetched.warning.expect("the failure is kept");
    assert!(
        warning.starts_with("could not read your Taskwarrior open tasks, findings, projects, tags"),
        "{warning}"
    );
    assert!(warning.contains("not found"), "{warning}");
}

#[test]
fn a_lost_microphone_ends_the_recording_and_keeps_what_was_captured() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = Config::default();
    let ctx = resolve_context(&cfg, tmp.path(), tmp.path(), Some("paper"), false, false);
    let ui = UiContext::plain_for_tests(80);
    let mut renderer = InlineRenderer::new(ui);
    let capture = AudioCapture::without_device_for_tests(vec![0.2; 16_000], 16_000);
    capture.report_microphone_lost_for_tests();
    let (_level_tx, mut level_rx) = tokio::sync::mpsc::unbounded_channel();

    let t0 = Instant::now();
    let out = capture_microphone_loop(
        &mut renderer,
        capture,
        &mut level_rx,
        &ctx,
        ui,
        crate::ui::views::AfterRecording::Review,
        None,
    )
    .unwrap();
    assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", t0.elapsed());
    let CaptureStageOutput::RawMic {
        raw,
        stopped_by_signal,
    } = out
    else {
        panic!("a lost microphone must not cancel the capture");
    };
    assert!(!stopped_by_signal);
    assert!(raw.microphone_lost);
    assert_eq!(raw.mono_samples.len(), 16_000);

    let warning = mic_warning(
        raw.stream_error.as_deref(),
        raw.microphone_lost,
        Duration::from_secs(1),
    )
    .unwrap();
    assert!(
        warning.contains("stopped early") && warning.contains("1.0s recorded"),
        "{warning}"
    );
    assert_eq!(
        mic_warning(
            Some("Buffer underrun/overrun occurred."),
            false,
            Duration::ZERO
        )
        .unwrap(),
        "mic warning: Buffer underrun/overrun occurred."
    );
    assert_eq!(mic_warning(None, false, Duration::ZERO), None);

    // Voice `ask` on a terminal shows the reason from the encoded recording.
    let encoded = raw.into_wav_result().unwrap();
    assert!(encoded.microphone_lost);
    let note = microphone_lost_note(&encoded).unwrap();
    assert!(
        note.contains("the microphone stopped working") && note.contains("1.0s recorded"),
        "{note}"
    );
    let healthy = AudioCaptureResult {
        microphone_lost: false,
        ..encoded
    };
    assert_eq!(microphone_lost_note(&healthy), None);
}

fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn repeat(code: KeyCode) -> KeyEvent {
    KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Repeat)
}

fn ctrl_c() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)
}

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

#[test]
fn a_long_recording_asks_first_and_only_y_discards() {
    let long = RECORDING_DISCARD_CONFIRM_AFTER + Duration::from_secs(1);
    let y = press(KeyCode::Char('y'));
    for cancel in [KeyCode::Esc, KeyCode::Char('q')] {
        // The first press opens the question; `y` discards.
        assert_eq!(
            recording_discard_key(&press(cancel), false, long, None),
            DiscardKey::Ask
        );
        assert_eq!(
            recording_discard_key(&y, true, long, Some(ms(10))),
            DiscardKey::Discard
        );
        // A second, separate press keeps the recording, as does `n`.
        assert_eq!(
            recording_discard_key(&press(cancel), true, long, None),
            DiscardKey::Keep
        );
    }
    assert_eq!(
        recording_discard_key(&press(KeyCode::Char('n')), true, long, Some(ms(10))),
        DiscardKey::Keep
    );
    // Other keys do nothing while the question is open; Enter still sends the recording.
    for other in [KeyCode::Char(' '), KeyCode::Char('x')] {
        assert_eq!(
            recording_discard_key(&press(other), true, long, None),
            DiscardKey::Ignore,
            "{other:?}"
        );
    }
    assert_eq!(
        recording_discard_key(&press(KeyCode::Enter), true, long, None),
        DiscardKey::Other
    );
    // Without the question, other keys are the view's own.
    assert_eq!(
        recording_discard_key(&press(KeyCode::Char(' ')), false, long, None),
        DiscardKey::Other
    );
    assert_eq!(
        recording_discard_key(&y, false, long, None),
        DiscardKey::Other
    );
    // Holding Esc down cannot answer: its auto-repeat neither opens nor answers the question.
    assert_eq!(
        recording_discard_key(&repeat(KeyCode::Esc), true, long, None),
        DiscardKey::Ignore
    );
    assert_eq!(
        recording_discard_key(&repeat(KeyCode::Esc), false, long, None),
        DiscardKey::Other
    );
}

#[test]
fn a_short_recording_is_discarded_at_once_and_ctrl_c_always_is() {
    let short = RECORDING_DISCARD_CONFIRM_AFTER;
    assert_eq!(
        recording_discard_key(&press(KeyCode::Esc), false, Duration::from_secs(1), None),
        DiscardKey::Discard
    );
    assert_eq!(
        recording_discard_key(&press(KeyCode::Char('q')), false, short, None),
        DiscardKey::Discard
    );
    let long = RECORDING_DISCARD_CONFIRM_AFTER * 10;
    assert_eq!(
        recording_discard_key(&ctrl_c(), false, long, None),
        DiscardKey::Discard
    );
    assert_eq!(
        recording_discard_key(&ctrl_c(), true, long, None),
        DiscardKey::Discard
    );
}

/// Feed `key` presses at `times` (from the first) through `decide`, as a key loop does, starting
/// with the question closed; returns each decision. Esc and q count as cancel keys.
fn press_at(
    key: KeyEvent,
    times: &[Duration],
    mut decide: impl FnMut(&KeyEvent, bool, Option<Duration>) -> DiscardKey,
) -> Vec<DiscardKey> {
    let start = Instant::now();
    let mut last = LastCancelKey::default();
    let mut question = false;
    let mut steps = Vec::new();
    for &at in times {
        let since = last.since_previous(is_discard_key(&key), start + at);
        let step = decide(&key, question, since);
        question = match step {
            DiscardKey::Ask => true,
            DiscardKey::Keep => false,
            _ => question,
        };
        steps.push(step);
    }
    steps
}

/// [`press_at`] for Esc or q.
fn press_cancel_key_at(
    code: KeyCode,
    times: &[Duration],
    decide: impl FnMut(&KeyEvent, bool, Option<Duration>) -> DiscardKey,
) -> Vec<DiscardKey> {
    press_at(press(code), times, decide)
}

/// [`review_key`] as a [`DiscardKey`], for the discard steps.
fn review_discard_step(key: &KeyEvent, question: bool, since: Option<Duration>) -> DiscardKey {
    match review_key(key, 2, false, true, question, since) {
        ReviewKey::AskDiscard => DiscardKey::Ask,
        ReviewKey::KeepReviewing => DiscardKey::Keep,
        ReviewKey::Discard => DiscardKey::Discard,
        ReviewKey::Nothing => DiscardKey::Ignore,
        other => panic!("{other:?}"),
    }
}

fn held_key_bursts() -> Vec<Vec<Duration>> {
    HELD_KEY_TIMINGS
        .iter()
        .map(|&(initial, interval)| {
            held_key_press_times(
                Duration::from_millis(initial),
                Duration::from_millis(interval),
                Duration::from_secs(5),
            )
        })
        .collect()
}

#[test]
fn holding_esc_or_q_never_discards_a_long_recording_or_a_reviewed_capture() {
    let long = RECORDING_DISCARD_CONFIRM_AFTER * 4;
    let recording =
        |key: &KeyEvent, question, since| recording_discard_key(key, question, long, since);
    for code in [KeyCode::Esc, KeyCode::Char('q')] {
        for burst in held_key_bursts() {
            for steps in [
                press_cancel_key_at(code, &burst, recording),
                press_cancel_key_at(code, &burst, review_discard_step),
            ] {
                // The first press asks; the auto-repeats change nothing.
                assert_eq!(steps[0], DiscardKey::Ask, "{code:?} {steps:?}");
                assert!(
                    steps[1..].iter().all(|s| *s == DiscardKey::Ignore),
                    "{code:?} {steps:?}"
                );
            }

            // Released, and pressed again after a pause: that press keeps going.
            let mut then = burst.clone();
            then.push(*burst.last().unwrap() + HELD_KEY_GAP + Duration::from_millis(200));
            for steps in [
                press_cancel_key_at(code, &then, recording),
                press_cancel_key_at(code, &then, review_discard_step),
            ] {
                assert_eq!(steps.last(), Some(&DiscardKey::Keep), "{code:?}");
            }
        }
    }
}

#[test]
fn a_second_cancel_press_closes_the_question_only_after_the_held_key_gap() {
    let long = RECORDING_DISCARD_CONFIRM_AFTER * 4;
    let ms = Duration::from_millis;
    let after_gap = HELD_KEY_GAP + ms(100);
    for (code, review) in [(KeyCode::Esc, false), (KeyCode::Char('q'), true)] {
        let decide = |times: &[Duration]| {
            if review {
                press_cancel_key_at(code, times, review_discard_step)
            } else {
                press_cancel_key_at(code, times, |key, question, since| {
                    recording_discard_key(key, question, long, since)
                })
            }
        };
        // A separate press after the gap closes the question.
        assert_eq!(
            decide(&[Duration::ZERO, after_gap]),
            [DiscardKey::Ask, DiscardKey::Keep]
        );
        // A quick second tap inside the gap changes nothing, and restarts the gap: a third
        // press one gap after the first but not after the second still changes nothing.
        assert_eq!(
            decide(&[Duration::ZERO, ms(200), after_gap]),
            [DiscardKey::Ask, DiscardKey::Ignore, DiscardKey::Ignore]
        );
        assert_eq!(
            decide(&[Duration::ZERO, ms(200), ms(200) + after_gap]),
            [DiscardKey::Ask, DiscardKey::Ignore, DiscardKey::Keep]
        );
    }
    // Short recordings and Ctrl-C are unaffected by the gap.
    assert_eq!(
        recording_discard_key(
            &press(KeyCode::Esc),
            false,
            RECORDING_DISCARD_CONFIRM_AFTER,
            Some(ms(10))
        ),
        DiscardKey::Discard
    );
    assert_eq!(
        recording_discard_key(&ctrl_c(), true, long, Some(ms(10))),
        DiscardKey::Discard
    );
    assert_eq!(
        review_key(&ctrl_c(), 2, false, true, true, Some(ms(10))),
        ReviewKey::Discard
    );
    // `y` discards whatever the timing; other keys do nothing.
    let y = press(KeyCode::Char('y'));
    assert_eq!(
        recording_discard_key(&y, true, long, Some(ms(10))),
        DiscardKey::Discard
    );
    assert_eq!(
        review_key(&y, 2, false, true, true, Some(ms(10))),
        ReviewKey::Discard
    );
    assert_eq!(
        recording_discard_key(&press(KeyCode::Char(' ')), true, long, Some(ms(10))),
        DiscardKey::Ignore
    );
    assert_eq!(
        review_key(&press(KeyCode::Enter), 2, false, true, true, Some(ms(10))),
        ReviewKey::Nothing
    );
}

#[test]
fn processing_a_long_recording_asks_first_and_only_y_discards() {
    let long = ProcessingInput::Microphone(RECORDING_DISCARD_CONFIRM_AFTER + ms(1));
    let after_gap = Some(HELD_KEY_GAP + ms(100));
    // The first Esc only opens the question; `y` discards and a separate Esc keeps going.
    assert_eq!(
        processing_discard_key(&press(KeyCode::Esc), false, long, None),
        DiscardKey::Ask
    );
    assert_eq!(
        processing_discard_key(&press(KeyCode::Char('y')), true, long, Some(ms(10))),
        DiscardKey::Discard
    );
    assert_eq!(
        processing_discard_key(&press(KeyCode::Esc), true, long, after_gap),
        DiscardKey::Keep
    );
    // q asks and answers like Esc.
    let q = press(KeyCode::Char('q'));
    assert_eq!(
        processing_discard_key(&q, false, long, None),
        DiscardKey::Ask
    );
    assert_eq!(
        processing_discard_key(&q, true, long, after_gap),
        DiscardKey::Keep
    );
    // Any other key does nothing while the question is open, Enter included.
    for other in [KeyCode::Char('x'), KeyCode::Enter] {
        assert_eq!(
            processing_discard_key(&press(other), true, long, after_gap),
            DiscardKey::Ignore,
            "{other:?}"
        );
        assert_eq!(
            processing_discard_key(&press(other), false, long, None),
            DiscardKey::Other,
            "{other:?}"
        );
    }
    // Ctrl-C discards at once, question or not.
    assert_eq!(
        processing_discard_key(&ctrl_c(), false, long, None),
        DiscardKey::Discard
    );
    assert_eq!(
        processing_discard_key(&ctrl_c(), true, long, Some(ms(10))),
        DiscardKey::Discard
    );
}

#[test]
fn holding_or_double_tapping_esc_never_discards_a_long_recording_being_processed() {
    let long = ProcessingInput::Microphone(RECORDING_DISCARD_CONFIRM_AFTER * 4);
    let decide = |times: &[Duration]| {
        press_cancel_key_at(KeyCode::Esc, times, |key, question, since| {
            processing_discard_key(key, question, long, since)
        })
    };
    for burst in held_key_bursts() {
        let steps = decide(&burst);
        assert_eq!(steps[0], DiscardKey::Ask);
        assert!(
            steps[1..].iter().all(|s| *s == DiscardKey::Ignore),
            "{steps:?}"
        );
        // Released, and pressed again after a pause: that press keeps the recording.
        let mut then = burst.clone();
        then.push(*burst.last().unwrap() + HELD_KEY_GAP + ms(200));
        assert_eq!(decide(&then).last(), Some(&DiscardKey::Keep));
    }
    // A quick double tap inside the gap leaves the question open.
    assert_eq!(
        decide(&[Duration::ZERO, ms(150)]),
        [DiscardKey::Ask, DiscardKey::Ignore]
    );
    // Auto-repeats reported as such neither open nor answer the question.
    assert_eq!(
        processing_discard_key(&repeat(KeyCode::Esc), true, long, None),
        DiscardKey::Ignore
    );
}

#[test]
fn processing_a_short_recording_a_file_or_text_cancels_on_one_esc() {
    for input in [
        ProcessingInput::Microphone(RECORDING_DISCARD_CONFIRM_AFTER),
        ProcessingInput::Microphone(ms(800)),
        ProcessingInput::File,
        ProcessingInput::Text,
        ProcessingInput::Question,
    ] {
        for esc in [press(KeyCode::Esc), repeat(KeyCode::Esc)] {
            assert_eq!(
                processing_discard_key(&esc, false, input, None),
                DiscardKey::Discard,
                "{input:?} {esc:?}"
            );
            // Even right after a previous Esc.
            assert_eq!(
                processing_discard_key(&esc, false, input, Some(ms(10))),
                DiscardKey::Discard,
                "{input:?} {esc:?}"
            );
        }
        assert_eq!(
            processing_discard_key(&ctrl_c(), false, input, None),
            DiscardKey::Discard,
            "{input:?}"
        );
        // q leaves here as it does everywhere else.
        assert_eq!(
            processing_discard_key(&press(KeyCode::Char('q')), false, input, None),
            DiscardKey::Discard,
            "{input:?}"
        );
    }
}

#[test]
fn the_processing_question_carries_its_state_between_key_events() {
    let start = Instant::now();
    let mut cancel = ProcessingCancel::new(ProcessingInput::Microphone(
        RECORDING_DISCARD_CONFIRM_AFTER * 2,
    ));
    let esc = press(KeyCode::Esc);
    assert_eq!(cancel.on_key(&esc, start), DiscardKey::Ask);
    assert!(cancel.notice_showing);
    assert_eq!(
        cancel.on_key(&press(KeyCode::Char('x')), start + ms(300)),
        DiscardKey::Ignore
    );
    assert!(cancel.notice_showing);
    assert_eq!(
        cancel.on_key(&press(KeyCode::Char('n')), start + ms(400)),
        DiscardKey::Keep
    );
    assert!(!cancel.notice_showing);
    // The next Esc asks again; inside the gap a second one changes nothing, after it the
    // question closes.
    let again = start + HELD_KEY_GAP * 2;
    assert_eq!(cancel.on_key(&esc, again), DiscardKey::Ask);
    assert!(cancel.notice_showing);
    assert_eq!(cancel.on_key(&esc, again + ms(500)), DiscardKey::Ignore);
    assert!(cancel.notice_showing);
    assert_eq!(
        cancel.on_key(&esc, again + ms(500) + HELD_KEY_GAP + ms(1)),
        DiscardKey::Keep
    );
    assert!(!cancel.notice_showing);
    assert_eq!(
        cancel.on_key(&esc, again + HELD_KEY_GAP * 3),
        DiscardKey::Ask
    );
    assert_eq!(
        cancel.on_key(&press(KeyCode::Char('y')), again + HELD_KEY_GAP * 3 + ms(5)),
        DiscardKey::Discard
    );

    let mut short = ProcessingCancel::new(ProcessingInput::File);
    assert_eq!(short.on_key(&esc, start), DiscardKey::Discard);
    assert!(!short.notice_showing);

    // Held `q` repeats are debounced identically to `Esc`, `Ctrl+q` is ignored, and
    // `clear_notice` resets the state before a retry.
    let mut held_q = ProcessingCancel::new(ProcessingInput::Microphone(
        RECORDING_DISCARD_CONFIRM_AFTER * 2,
    ));
    let q = press(KeyCode::Char('q'));
    let ctrl_q = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL);
    assert_eq!(held_q.on_key(&ctrl_q, start), DiscardKey::Other);
    assert_eq!(held_q.on_key(&q, start), DiscardKey::Ask);
    assert!(held_q.notice_showing);
    assert_eq!(held_q.on_key(&q, start + ms(200)), DiscardKey::Ignore);
    assert_eq!(
        held_q.on_key(&q, start + ms(200) + HELD_KEY_GAP + ms(1)),
        DiscardKey::Keep
    );
    assert_eq!(held_q.on_key(&q, start + HELD_KEY_GAP * 3), DiscardKey::Ask);
    held_q.clear_notice();
    assert!(!held_q.notice_showing);
}

#[test]
fn review_asks_before_discarding_and_ignores_every_other_key_meanwhile() {
    // Esc or q opens the question; `y` discards, a separate Esc / q or `n` keeps reviewing.
    assert_eq!(
        review_key(&press(KeyCode::Esc), 2, false, true, false, None),
        ReviewKey::AskDiscard
    );
    assert_eq!(
        review_key(&press(KeyCode::Char('q')), 2, false, true, false, None),
        ReviewKey::AskDiscard
    );
    for answer in ['y', 'Y'] {
        assert_eq!(
            review_key(&press(KeyCode::Char(answer)), 2, false, true, true, None),
            ReviewKey::Discard
        );
    }
    for keep in [KeyCode::Char('q'), KeyCode::Esc, KeyCode::Char('n')] {
        assert_eq!(
            review_key(&press(keep), 2, false, true, true, None),
            ReviewKey::KeepReviewing,
            "{keep:?}"
        );
    }
    // Every other key does nothing while the question is open, Enter included.
    for code in [
        KeyCode::Enter,
        KeyCode::Char('x'),
        KeyCode::Char('e'),
        KeyCode::Down,
    ] {
        assert_eq!(
            review_key(&press(code), 2, false, true, true, None),
            ReviewKey::Nothing,
            "{code:?}"
        );
    }
    // Ctrl-C discards at once, question or not.
    assert_eq!(
        review_key(&ctrl_c(), 2, false, true, false, None),
        ReviewKey::Discard
    );
    assert_eq!(
        review_key(&ctrl_c(), 2, false, true, true, None),
        ReviewKey::Discard
    );
    // A held Esc does not answer.
    assert_eq!(
        review_key(&repeat(KeyCode::Esc), 2, false, true, true, None),
        ReviewKey::Nothing
    );

    // The other keys keep their meaning.
    let cases = [
        (press(KeyCode::Enter), ReviewKey::Commit),
        (press(KeyCode::Up), ReviewKey::SelectPrevious),
        (press(KeyCode::Char('k')), ReviewKey::SelectPrevious),
        (repeat(KeyCode::Down), ReviewKey::SelectNext),
        (press(KeyCode::Char('j')), ReviewKey::SelectNext),
        (press(KeyCode::Char('g')), ReviewKey::SelectFirst),
        (press(KeyCode::Home), ReviewKey::SelectFirst),
        (press(KeyCode::Char('G')), ReviewKey::SelectLast),
        (press(KeyCode::End), ReviewKey::SelectLast),
        (press(KeyCode::Char(' ')), ReviewKey::ToggleSkip),
        // `x` deletes and `d` is done in the other views, so neither means something else here.
        (press(KeyCode::Char('x')), ReviewKey::Nothing),
        (press(KeyCode::Char('d')), ReviewKey::Nothing),
        (press(KeyCode::Char('t')), ReviewKey::ToggleType),
        (press(KeyCode::Char('P')), ReviewKey::CyclePriority),
        (press(KeyCode::Char('c')), ReviewKey::ToggleCommands),
        (press(KeyCode::Tab), ReviewKey::EditFields),
        (press(KeyCode::Char('a')), ReviewKey::Merge),
        (press(KeyCode::Char('u')), ReviewKey::Undo),
        (press(KeyCode::Char('m')), ReviewKey::RememberSpelling),
        (press(KeyCode::Char('v')), ReviewKey::ShowTranscript),
        (press(KeyCode::Char('?')), ReviewKey::Help),
        (press(KeyCode::Char('e')), ReviewKey::EditFields),
        (press(KeyCode::Char('E')), ReviewKey::Edit),
        (press(KeyCode::Char('r')), ReviewKey::ReRecord),
        (repeat(KeyCode::Enter), ReviewKey::Nothing),
        (press(KeyCode::Char('z')), ReviewKey::Nothing),
    ];
    for (key, expected) in cases {
        assert_eq!(
            review_key(&key, 2, false, true, false, None),
            expected,
            "{key:?}"
        );
    }
    // Selection needs several items; skipping needs several items unless the single item is
    // already skipped (e.g. a meeting task for someone else); re-recording needs a recording.
    assert_eq!(
        review_key(&press(KeyCode::Down), 1, false, true, false, None),
        ReviewKey::Nothing
    );
    assert_eq!(
        review_key(&press(KeyCode::Char(' ')), 1, false, true, false, None),
        ReviewKey::Nothing
    );
    assert_eq!(
        review_key(&press(KeyCode::Char(' ')), 1, true, true, false, None),
        ReviewKey::ToggleSkip
    );
    assert_eq!(
        review_key(&press(KeyCode::Char('r')), 2, false, false, false, None),
        ReviewKey::Nothing
    );
}

#[test]
fn kept_editor_drafts_older_than_a_week_are_removed() {
    let tmp = tempfile::TempDir::new().unwrap();
    let week_and_a_day_ago = std::time::SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
    let write = |name: &str, aged: bool| {
        let path = tmp.path().join(name);
        fs::write(&path, "transcript = \"secret\"").unwrap();
        if aged {
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(week_and_a_day_ago)
                .unwrap();
        }
        path
    };
    let stale = write("edit-stale.toml", true);
    let recent = write("edit-recent.toml", false);
    let unrelated = write("other-stale.toml", true);

    remove_stale_editor_drafts(tmp.path(), KEPT_EDITOR_DRAFT_MAX_AGE);
    assert!(!stale.exists());
    assert!(recent.exists());
    assert!(unrelated.exists(), "only editor drafts are removed");
    // A missing directory is not an error.
    remove_stale_editor_drafts(&tmp.path().join("missing"), KEPT_EDITOR_DRAFT_MAX_AGE);
}

#[test]
fn unreadable_editor_draft_is_an_error_not_an_empty_edit() {
    let tmp = tempfile::TempDir::new().unwrap();
    let missing = tmp.path().join("edit-gone.toml");
    let err = read_edited_draft(&missing).unwrap_err();
    assert!(
        err.to_string().contains("could not read the edited draft"),
        "{err}"
    );

    let draft = tmp.path().join("edit-ok.toml");
    fs::write(&draft, "[[items]]\n").unwrap();
    assert_eq!(read_edited_draft(&draft).unwrap(), "[[items]]\n");
}

#[test]
fn safety_copy_note_reports_a_failed_save() {
    let saved: io::Result<PathBuf> = Ok(PathBuf::from("/state/failed/a.wav"));
    assert_eq!(
        safety_copy_note("audio", &saved),
        "audio preserved at /state/failed/a.wav (recover with `taskvoice inbox a.wav`)"
    );
    let failed: io::Result<PathBuf> = Err(io::Error::other("disk full"));
    assert_eq!(
        safety_copy_note("audio", &failed),
        "audio could NOT be saved: disk full"
    );
}

#[test]
fn capture_origin_keeps_only_this_captures_instructions() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = Config::default();
    let mut ctx = resolve_context(&cfg, tmp.path(), tmp.path(), Some("paper"), false, false);
    ctx.instructions = Some("merged config and repo instructions".into());
    let now = chrono::Local::now().fixed_offset();
    let origin = capture_origin(&ctx, tmp.path(), Some("  focus on deadlines  "), now);
    assert_eq!(origin.instructions.as_deref(), Some("focus on deadlines"));
    assert_eq!(origin.project.as_deref(), Some("paper"));
    assert_eq!(origin.captured_at, now);
    assert_eq!(
        capture_origin(&ctx, tmp.path(), Some("  "), now).instructions,
        None
    );
}

#[test]
fn edited_working_id_is_pinned_before_confirmation() {
    let mut items = parse_edited_items(
        r#"{"items":[{"kind":"complete","description":"","target":"42"}]}"#,
        "23:59:59",
    )
    .unwrap();
    let task:TwTask = serde_json::from_value(json!({
            "uuid":"11111111-1111-4111-8111-111111111111", "id":42, "status":"pending","description":"Example"
        })).unwrap();
    assert!(pin_review_targets(&mut items, &[]).is_err());
    pin_review_targets(&mut items, std::slice::from_ref(&task)).unwrap();
    assert_eq!(items[0].target.as_deref(), Some(task.uuid.as_str()));
    let mut other = task;
    other.uuid = "22222222-2222-4222-8222-222222222222".into();
    assert!(pin_review_targets(&mut items, &[other]).is_err());
}

/// Each Review card carries its own proposal, skip, target and hint, so editing or skipping one
/// card never shifts another card's state.
#[test]
fn review_cards_keep_each_items_proposal_skip_target_and_hint_together() {
    let open: Vec<TwTask> = serde_json::from_value(json!([
        {"uuid":"8045d1d7-aaaa-4bbb-8ccc-dddddddddddd", "id":3, "status":"pending", "description":"Benchmark RoPE kernels on the cluster"}
    ]))
    .unwrap();
    let item = |kind: ItemKind, description: &str, target: Option<&str>| StructuredItem {
        kind,
        description: description.into(),
        target: target.map(str::to_string),
        project: None,
        due: None,
        wait: None,
        priority: None,
        tags: vec![],
    };
    let items = vec![
        item(
            ItemKind::Todo,
            "Benchmark RoPE kernels on the new cluster",
            None,
        ),
        item(ItemKind::Complete, "", Some("3")),
        item(
            ItemKind::Stop,
            "",
            Some("deadbeef-0000-4000-8000-000000000000"),
        ),
    ];
    let mut cards = ReviewCard::deal(items.clone(), &[2], &open, &[]);
    assert_eq!(cards.len(), items.len());
    for (card, item) in cards.iter().zip(&items) {
        assert_eq!(card.item, *item);
        assert_eq!(card.original, *item);
        assert!(!card.skipped);
    }
    assert!(
        cards[0]
            .hint
            .as_deref()
            .is_some_and(|hint| hint.starts_with("similar to open #3")),
        "{:?}",
        cards[0].hint
    );
    assert_eq!(cards[1].hint, None);
    assert_eq!(cards[0].target, None);
    assert_eq!(cards[1].target.as_ref().and_then(|t| t.id), Some(3));
    assert_eq!(cards[2].target, None);
    let unresolved: Vec<bool> = cards.iter().map(|card| card.unresolved).collect();
    assert_eq!(unresolved, vec![false, false, true]);

    cards[1].item.description = "Closed after the rerun".into();
    cards[1].skipped = true;
    let opts = crate::domain::CommitOptions::default();
    let extras: Vec<_> = cards
        .iter()
        .map(|card| CardExtras::of(card, &opts))
        .collect();
    let view = extras[1].view(&cards[1]);
    assert_eq!(view.item.description, "Closed after the rerun");
    assert!(view.skipped);
    assert_eq!(view.target.and_then(|t| t.id), Some(3));
    assert_eq!(view.original.map(|o| o.description.as_str()), Some(""));
    assert_eq!(cards[1].original, items[1]);
    assert!(!extras[0].view(&cards[0]).skipped && !extras[2].view(&cards[2]).skipped);
}

/// Review shows a target's number and title only when the commit would accept the target: a
/// working ID or a full UUID of an open task, matched like `pin_review_targets` does. A UUID
/// prefix is not a target Taskwarrior writes accept, so Review does not dress it up as one.
#[test]
fn review_targets_resolve_exactly_like_the_commit_pins_them() {
    let open: Vec<TwTask> = serde_json::from_value(json!([
        {"uuid":"8045d1d7-aaaa-4bbb-8ccc-dddddddddddd", "id":3, "status":"pending", "description":"Fix the tokenizer test"},
        {"uuid":"99990000-1111-4222-8333-444444444444", "status":"waiting", "description":"Waiting benchmark"}
    ]))
    .unwrap();
    let item = |kind: ItemKind, target: Option<&str>| StructuredItem {
        kind,
        description: String::new(),
        target: target.map(str::to_string),
        project: None,
        due: None,
        wait: None,
        priority: None,
        tags: vec![],
    };
    let mut items = vec![
        item(ItemKind::Complete, Some("3")),
        item(ItemKind::Start, Some("#3")),
        item(
            ItemKind::Annotate,
            Some("99990000-1111-4222-8333-444444444444"),
        ),
        item(
            ItemKind::Update,
            Some("8045D1D7-AAAA-4BBB-8CCC-DDDDDDDDDDDD"),
        ),
        item(ItemKind::Stop, Some("8045d1d7")),
        item(ItemKind::Complete, Some("0")),
        item(
            ItemKind::Complete,
            Some("deadbeef-0000-4000-8000-000000000000"),
        ),
        item(ItemKind::Todo, Some("3")),
    ];
    let shown: Vec<_> = resolve_review_targets(&items, &open)
        .into_iter()
        .map(|info| info.map(|info| (info.id, info.description)))
        .collect();
    let tokenizer = Some((Some(3), "Fix the tokenizer test".to_string()));
    assert_eq!(
        shown,
        vec![
            tokenizer.clone(),
            tokenizer.clone(),
            Some((None, "Waiting benchmark".to_string())),
            tokenizer,
            None,
            None,
            None,
            None,
        ]
    );
    // The same items the commit would refuse are the ones Review flags.
    let unresolved = pin_resolvable_targets(&mut items, &open);
    assert_eq!(unresolved, vec![4, 5, 6]);
}

#[test]
fn editor_parser_accepts_toml_json_wait_and_action_kinds() {
    let toml_doc = r#"
[[items]]
kind = "todo"
description = "Run final eval"
due = "2026-12-12"
wait = "2026-12-08"
priority = "H"
tags = ["eval"]

[[items]]
kind = "complete"
target = "42"
description = ""
"#;
    let items = parse_edited_items(toml_doc, "23:59:59").unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].kind, ItemKind::Todo);
    assert_eq!(items[0].due.as_deref(), Some("2026-12-12T23:59:59"));
    assert_eq!(items[0].wait.as_deref(), Some("2026-12-08T09:00:00"));
    assert_eq!(items[0].priority, Some(Priority::H));
    assert_eq!(items[1].kind, ItemKind::Complete);
    assert_eq!(items[1].target.as_deref(), Some("42"));

    let json_doc = r#"{"transcript":"LoRA rank 16 matched full finetuning","items":[{"kind":"finding","description":"LoRA r=16 matched full FT","tags":["lora"]}]}"#;
    let draft = parse_edited_document(json_doc, "23:59:59").unwrap();
    assert_eq!(
        draft.transcript.as_deref(),
        Some("LoRA rank 16 matched full finetuning")
    );
    assert_eq!(draft.items.len(), 1);
    assert_eq!(draft.items[0].kind, ItemKind::Finding);
}

#[test]
fn editable_draft_includes_and_roundtrips_raw_transcript() {
    let items = [StructuredItem {
        kind: ItemKind::Todo,
        description: "Run final eval".into(),
        target: None,
        project: None,
        due: Some("2026-12-12T23:59:59".into()),
        wait: None,
        priority: Some(Priority::H),
        tags: vec!["eval".into()],
    }];

    let entries: Vec<_> = items.iter().map(DraftEntry::of).collect();
    let rendered = format_editable_draft(
        &entries,
        Some("Remember to run the final eval by Saturday"),
        true,
    )
    .unwrap();
    assert!(rendered.contains("transcript = \"Remember to run the final eval by Saturday\""));
    assert!(rendered.contains("[[items]]"));
    // The kind list is built from `ItemKind`, with `done` as the CLI and Review say it.
    assert!(rendered.starts_with(
        "# Edit proposed Taskwarrior items below (TOML or JSON accepted).\n\
         # kind = \"todo\" | \"finding\" | \"done\" | \"update\" | \"annotate\" | \"start\" | \"stop\"\n"
    ));

    let parsed = parse_edited_document(&rendered, "23:59:59").unwrap();
    assert_eq!(
        parsed.transcript.as_deref(),
        Some("Remember to run the final eval by Saturday")
    );
    assert_eq!(parsed.items.len(), 1);

    // Clearing transcript to "" suppresses it cleanly.
    let cleared = rendered.replace(
        "transcript = \"Remember to run the final eval by Saturday\"",
        "transcript = \"\"",
    );
    let parsed_cleared = parse_edited_document(&cleared, "23:59:59").unwrap();
    assert_eq!(parsed_cleared.transcript, None);

    // When no transcript exists (e.g. meeting review), `transcript` is omitted.
    let no_tx = format_editable_draft(&entries, None, true).unwrap();
    assert!(!no_tx.contains("transcript ="));
}

/// The draft names a target by its working ID with the task's title beside it, says
/// `done` for completing a task, marks skipped items, and reads all of it back.
#[test]
fn the_editor_draft_names_targets_and_marks_skipped_items() {
    let uuid = "8045d1d7-aaaa-4bbb-8ccc-dddddddddddd";
    let done = StructuredItem {
        kind: ItemKind::Complete,
        description: String::new(),
        target: Some(uuid.into()),
        project: None,
        due: None,
        wait: None,
        priority: None,
        tags: vec![],
    };
    let todo = StructuredItem {
        kind: ItemKind::Todo,
        description: "Buy a present".into(),
        target: None,
        ..done.clone()
    };
    let figures = crate::ui::views::ReviewTargetInfo {
        id: Some(5),
        description: "Prepare figures".into(),
        ..Default::default()
    };
    let entries = [
        DraftEntry {
            item: &done,
            skipped: false,
            target: Some(&figures),
        },
        DraftEntry {
            item: &todo,
            skipped: true,
            target: None,
        },
    ];
    let rendered = format_editable_draft(&entries, None, true).unwrap();
    assert!(
        rendered.contains("# 1. DONE #5 Prepare figures\n[[items]]\nkind = \"done\"\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains("target = \"#5\"  # Prepare figures\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains("# 2. TASK Buy a present (skipped)\n"),
        "{rendered}"
    );
    assert!(rendered.contains("skip = true"), "{rendered}");
    assert!(!rendered.contains(uuid), "{rendered}");

    let parsed = parse_edited_document(&rendered, "23:59:59").unwrap();
    assert_eq!(parsed.items[0].kind, ItemKind::Complete);
    assert_eq!(parsed.items[0].target.as_deref(), Some("5"));
    assert_eq!(parsed.skipped, [false, true]);
    let unmarked = rendered.replace("skip = true\n", "");
    assert_eq!(
        parse_edited_document(&unmarked, "23:59:59")
            .unwrap()
            .skipped,
        [false, false]
    );
}

#[test]
fn split_editor_command_handles_quotes_and_spaces() {
    assert_eq!(
        split_editor_command("\"/Applications/Visual Studio Code.app/code\" --wait"),
        vec![
            "/Applications/Visual Studio Code.app/code".to_string(),
            "--wait".to_string()
        ]
    );
    assert_eq!(
        split_editor_command("nvim -c 'set ft=toml'"),
        vec!["nvim", "-c", "set ft=toml"]
    );
}

#[test]
fn related_hints_compare_against_the_newest_findings_not_the_oldest() {
    // `task export` lists findings in the order they were added: oldest first.
    let findings: Vec<TwTask> = (0..60)
        .map(|day| {
            serde_json::from_value(serde_json::json!({
                "uuid": format!("00000000-0000-4000-8000-{day:012}"),
                "description": format!("finding number {day} about tokenizer drift"),
                "status": "completed",
                "tags": ["finding"],
                "entry": format!("202601{:02}T080000Z", day / 2 + 1),
                "end": format!("202601{:02}T{:02}0000Z", day / 2 + 1, 10 + day % 2),
            }))
            .unwrap()
        })
        .collect();
    let candidates = related_hint_candidates(&[], &findings);
    assert_eq!(candidates.len(), RELATED_HINT_FINDINGS);
    let has = |n: usize| candidates.iter().any(|t| t.uuid == findings[n].uuid);
    assert!(has(59), "the most recent finding must be compared");
    assert!(has(10));
    assert!(!has(9) && !has(0), "the oldest findings are left out");

    let item = |description: &str| StructuredItem {
        kind: ItemKind::Finding,
        description: description.into(),
        target: None,
        project: None,
        due: None,
        wait: None,
        priority: None,
        tags: vec![],
    };
    let hints = compute_related_hints(
        &[
            item("finding number 59 about tokenizer drift"),
            item("finding number 0 about tokenizer drift"),
        ],
        &[],
        &findings,
    );
    assert!(
        hints[0].as_deref().is_some_and(|h| h.contains("number 59")),
        "{hints:?}"
    );
    assert!(
        hints[1].as_deref().is_none_or(|h| !h.contains("number 0 ")),
        "{hints:?}"
    );
}

#[test]
fn related_hints_detect_duplicate_open_tasks_and_findings() {
    let open = vec![TwTask {
        id: Some(11),
        uuid: "11111111-1111-4111-8111-111111111111".into(),
        description: "Benchmark RoPE attention kernels".into(),
        status: "pending".into(),
        project: Some("paper".into()),
        due: None,
        wait: None,
        scheduled: None,
        start: None,
        entry: None,
        end: None,
        modified: None,
        priority: None,
        tags: vec![],
        annotations: vec![],
        depends: vec![],
        urgency: None,
        ..Default::default()
    }];
    let items = vec![
        StructuredItem {
            kind: ItemKind::Todo,
            description: "Benchmark RoPE kernels on H100".into(),
            target: None,
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
        },
        StructuredItem {
            kind: ItemKind::Todo,
            description: "Buy coffee beans".into(),
            target: None,
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec![],
        },
    ];
    let hints = compute_related_hints(&items, &open, &[]);
    assert!(hints[0].as_deref().is_some_and(|h| h.contains("open #11")));
    assert!(hints[1].is_none());

    let mut later = open[0].clone();
    later.id = Some(12);
    later.description = "Benchmark RoPE attention kernels kernels".into();
    let mut logged = open[0].clone();
    logged.status = "completed".into();
    logged.description = "Buy coffee beans\ncoffee".into();
    let mut items = items;
    items[1].kind = ItemKind::Finding;
    items.push(StructuredItem::complete(
        "11",
        Some("Benchmark RoPE kernels"),
    ));
    items.push(StructuredItem {
        description: "coffee coffee".into(),
        ..items[0].clone()
    });
    items.push(StructuredItem {
        description: "Benchmark RoPE example result dataset figure".into(),
        ..items[0].clone()
    });
    let hints = compute_related_hints(&items, &[open[0].clone(), later], &[logged]);
    assert_eq!(
        hints[0].as_deref(),
        Some("similar to open #11: \"Benchmark RoPE attention kernels\"")
    );
    let finding = hints[1].as_deref().unwrap();
    assert!(finding.contains("logged finding") && !finding.contains('\n'));
    assert_eq!(hints[2..], [None, None, None]);
}

#[test]
fn editor_rejects_unusable_projects_and_distinguishes_cleared_dates() {
    let bad = r#"{"items":[{"kind":"todo","description":"Example","project":"+++"}]}"#;
    assert!(parse_edited_items(bad, "23:59:59").is_err());
    let patch = r#"{"items":[{"kind":"update","target":"2","due":""}]}"#;
    let items = parse_edited_items(patch, "23:59:59").unwrap();
    assert_eq!(items[0].due.as_deref(), Some(""));
    assert_eq!(items[0].wait, None);
}

/// With no speech-to-text server set up, a recording is refused before the microphone
/// opens when nothing answers at the built-in address, and allowed when something does, when a
/// server was set up, or with `asr.command`.
#[test]
fn a_first_recording_needs_a_speech_to_text_server_that_answers() {
    use super::capture::check_speech_to_text_is_set_up;
    let mut cfg = Config::default();
    cfg.asr.base_url = crate::test_net::unreachable_url();
    let err = check_speech_to_text_is_set_up(&cfg, false).unwrap_err();
    assert!(
        format!("{err:#}").contains("did not start recording"),
        "{err:#}"
    );
    assert!(err.is::<super::capture::VoiceNotSetUp>());
    check_speech_to_text_is_set_up(&cfg, true).unwrap();
    // Nothing can be sent to this, whoever set it.
    cfg.asr.base_url = "asr.example/v1".into();
    let err = check_speech_to_text_is_set_up(&cfg, true).unwrap_err();
    assert!(matches!(
        err.downcast_ref::<crate::asr::AsrError>(),
        Some(crate::asr::AsrError::ConnectionFailed {
            failure: crate::http::ConnectFailure::InvalidAddress,
            ..
        })
    ));
    cfg.asr.command = vec!["whisper-cli".into(), "{file}".into()];
    check_speech_to_text_is_set_up(&cfg, false).unwrap();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut answering = Config::default();
    answering.asr.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    check_speech_to_text_is_set_up(&answering, false).unwrap();
}

/// A second of a loud tone at 16 kHz, as the microphone loop hands it over.
fn raw_tone(peak_rms: f32) -> audio::RawCapturedAudio {
    let rate = 16_000;
    audio::RawCapturedAudio {
        mono_samples: (0..rate)
            .map(|i| 0.3 * (i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin())
            .collect(),
        source_sample_rate: rate,
        target_sample_rate: rate,
        peak_rms,
        first_audio_ms: Some(40),
        stream_error: None,
        microphone_lost: false,
        truncated_by_limit: false,
    }
}

/// The step between the microphone and transcription keeps a recording on disk, moves it
/// into `failed/` when a stop arrived meanwhile, and keeps nothing when nothing was heard.
#[tokio::test]
async fn a_recording_is_kept_before_transcription_and_a_stop_moves_it_to_failed() {
    let _reset = SimulatedSignalReset;
    let asr = wiremock::MockServer::start().await;
    let llm = wiremock::MockServer::start().await;
    let harness = RecordingHarness::new(&asr, &llm);
    let mut metrics = RunMetrics::new("voice");

    let secured = secure_recording(
        &harness.cfg,
        harness.state(),
        &harness.origin.failed_meta(CaptureStage::Processing),
        raw_tone(0.0),
        false,
        true,
        &mut metrics,
    )
    .await
    .unwrap();
    assert!(matches!(secured, Secured::NothingHeard));
    assert!(harness.in_flight_dirs().is_empty());
    assert!(list_failed_captures(harness.state()).is_empty());

    let secured = secure_recording(
        &harness.cfg,
        harness.state(),
        &harness.origin.failed_meta(CaptureStage::Processing),
        raw_tone(0.2),
        false,
        true,
        &mut metrics,
    )
    .await
    .unwrap();
    let Secured::Ready(recording) = secured else {
        panic!("a heard recording is ready to transcribe");
    };
    assert!(recording.in_flight.is_some());
    assert_eq!(harness.in_flight_dirs().len(), 1);
    assert!(metrics.audio_secs.is_some_and(|secs| secs > 0.9));
    drop(recording);

    simulate_termination_signal();
    let secured = secure_recording(
        &harness.cfg,
        harness.state(),
        &harness.origin.failed_meta(CaptureStage::Processing),
        raw_tone(0.2),
        false,
        true,
        &mut metrics,
    )
    .await
    .unwrap();
    assert!(matches!(secured, Secured::Interrupted(_)));
    let failed = list_failed_captures(harness.state());
    assert!(
        failed
            .iter()
            .any(|capture| matches!(capture, FailedCapture::AudioWav(_))
                && read_failed_meta(capture.path()).unwrap().stage == CaptureStage::Interrupted),
        "{failed:?}"
    );
}
