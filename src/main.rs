//! The `taskvoice` binary: parses the command line, runs [`taskvoice::run`],
//! and turns an error into the process exit status.
//!
//! All behaviour lives in the library crate. This file only owns error presentation: the error
//! and its causes are printed on stderr (sanitized of terminal control sequences) with at most
//! one `hint:` line chosen by `actionable_hint`, and in a Kitty overlay the error is also sent
//! as a notification and the overlay is held open so it can be read.

use std::io::{ErrorKind, IsTerminal};
use std::process::ExitCode;

use taskvoice::{
    AsrError, AudioError, ConfigError, ConfiguredServers, ConfirmationRequired, LlmError,
    NewerFormat, Setup, TaskwarriorError, UnavailableTarget, VoiceNotSetUp, asr_advice,
    config_edit_command, default_config_path, llm_advice, sanitize_display_text, style,
    wrap_for_stderr,
};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = taskvoice::parse_command_line();
    // Fallback when a command fails before loading config (only `init` creates the default file).
    let missing_default_config = match cli.config {
        Some(_) => false,
        None => default_config_path().is_ok_and(|path| !path.exists()),
    };
    let overlay = cli.overlay;
    let plain = cli.plain || cli.json;
    let mut notify_enabled = !cli.no_notify;
    let mut configured: Option<ConfiguredServers> = None;
    let use_color = !cli.plain
        && !cli.json
        && std::env::var_os("NO_COLOR").is_none()
        && std::io::stderr().is_terminal();

    match taskvoice::run(cli, &mut notify_enabled, &mut configured).await {
        Ok(()) => ExitCode::SUCCESS,
        // Nobody reads the output any more (`| head -1`), or the command said how it ended: a
        // message helps no one.
        Err(err) if taskvoice::ends_quietly(&err) => ExitCode::FAILURE,
        Err(err) => {
            let print = |indent: &str, label: &str, paint: fn(bool, &str) -> String, text: &str| {
                let used = indent.len() + label.len() + 1;
                let text = wrap_for_stderr(&sanitize_display_text(text), used);
                eprintln!("{indent}{} {text}", paint(use_color, label));
            };
            print("", "error:", style::red, &err.to_string());
            for cause in causes_to_show(&err) {
                print("  ", "caused by:", style::muted, &cause);
            }
            let servers = configured.unwrap_or(ConfiguredServers {
                asr: !missing_default_config,
                llm: !missing_default_config,
            });
            if let Some(hint) = actionable_hint(&err, servers) {
                print("  ", "hint:", style::cyan, &hint);
            }
            if overlay {
                taskvoice::send_notification(
                    notify_enabled,
                    "taskvoice · error",
                    &taskvoice::error_notification_body(&err),
                );
                taskvoice::handle_overlay_error(true, plain);
            }
            ExitCode::FAILURE
        }
    }
}

/// The causes of `err` worth a `caused by:` line: one whose text an earlier message already
/// contains adds nothing ("failed to read audio file x: No such file or directory" is not
/// followed by "No such file or directory" again).
fn causes_to_show(err: &anyhow::Error) -> Vec<String> {
    let mut shown = vec![err.to_string()];
    let mut causes = Vec::new();
    for cause in err.chain().skip(1) {
        let text = cause.to_string();
        if !shown.iter().any(|earlier| earlier.contains(text.trim())) {
            causes.push(text.clone());
        }
        shown.push(text);
    }
    causes
}

/// A next step for the first error in the chain whose type has one. Hints are chosen by error
/// type and variant, never by taskvoice's own message text, so rewording a message cannot
/// silently drop its hint (the one text match is on Taskwarrior's own stderr).
/// `configured` says which servers were set up in the config or environment, which explains a
/// connection failure to the built-in localhost endpoints even after `init` saved a config with
/// skipped servers.
fn actionable_hint(err: &anyhow::Error, configured: ConfiguredServers) -> Option<String> {
    err.chain().find_map(|cause| {
        if cause.downcast_ref::<VoiceNotSetUp>().is_some() {
            Some(voice_hint(!configured.llm))
        } else if let Some(e) = cause.downcast_ref::<AsrError>() {
            asr_advice(
                e,
                Setup {
                    not_set_up: !configured.asr,
                    llm: None,
                },
            )
        } else if let Some(e) = cause.downcast_ref::<LlmError>() {
            Some(llm_advice(
                e,
                Setup {
                    not_set_up: !configured.llm,
                    llm: None,
                },
            ))
        } else if let Some(e) = cause.downcast_ref::<TaskwarriorError>() {
            taskwarrior_hint(e)
        } else if let Some(e) = cause.downcast_ref::<AudioError>() {
            audio_hint(e)
        } else if let Some(e) = cause.downcast_ref::<ConfigError>() {
            config_hint(e)
        } else if cause.downcast_ref::<NewerFormat>().is_some() {
            Some(
                "a newer taskvoice wrote this: use that version (`which -a taskvoice` lists the installed ones), or update this one"
                    .to_string(),
            )
        } else if cause.downcast_ref::<ConfirmationRequired>().is_some() {
            Some("pass `-y` / `--yes` when invoking taskvoice non-interactively".to_string())
        } else {
            None
        }
    })
}

/// What works without a speech-to-text server, and how to set one up. Without any config
/// (`nothing_set_up`) there is no language model for `taskvoice text` either.
fn voice_hint(nothing_set_up: bool) -> String {
    if nothing_set_up {
        "take the tour with `taskvoice try`, which needs no server, save a task as you type it with `taskvoice add \"…\"`, or set up your servers with `taskvoice init`".to_string()
    } else {
        "type instead with `taskvoice text \"…\"`, or add a speech server with `taskvoice init`; `taskvoice try` is a short tour".to_string()
    }
}

fn config_hint(err: &ConfigError) -> Option<String> {
    match err {
        ConfigError::ReadFailed { path, source } if source.kind() == ErrorKind::NotFound => {
            Some(format!(
                "check the path given with `--config` / `TASKVOICE_CONFIG`, or create a config there with `taskvoice init --config {}`",
                path.display()
            ))
        }
        ConfigError::ParseFailed { path, .. } => Some(format!(
            "fix it with `{}`, or name another file with `--config`",
            config_edit_command(path)
        )),
        ConfigError::InvalidValue { path, .. } => Some(format!(
            "fix the value with `{}` (or remove the key to use the default)",
            config_edit_command(path)
        )),
        _ => None,
    }
}

fn taskwarrior_hint(err: &TaskwarriorError) -> Option<String> {
    match err {
        TaskwarriorError::NotFound { .. } => Some(
            "install Taskwarrior (`brew install task` on macOS, `sudo apt install taskwarrior` on Debian/Ubuntu), or set `TASKVOICE_TASK_BIN` to the path of your `task` binary"
                .to_string(),
        ),
        // Taskwarrior's own wording when no ~/.taskrc exists yet.
        TaskwarriorError::CommandFailed { stderr, .. }
            if stderr.contains("Cannot proceed without rc file") =>
        {
            Some(
                "run `task` once to initialize ~/.taskrc and your Taskwarrior data directory"
                    .to_string(),
            )
        }
        TaskwarriorError::TargetUnavailable {
            reason: UnavailableTarget::Missing,
            ..
        } => Some(
            "`taskvoice today --all` lists the open tasks with their numbers; a number changes when tasks before it are done"
                .to_string(),
        ),
        TaskwarriorError::UndoIncomplete { conflicts, .. } if *conflicts > 0 => Some(
            "a task changed after this change was made; to revert the rest and drop the conflicting changes from undo history (so older changes can be undone), run `taskvoice undo --skip-conflicts` (preview it with `--dry-run`)"
                .to_string(),
        ),
        TaskwarriorError::UndoIncomplete { .. } => Some(
            "the changes that were not reverted stay in undo history; check the task in Taskwarrior, then run `taskvoice undo` again"
                .to_string(),
        ),
        _ => None,
    }
}

fn audio_hint(err: &AudioError) -> Option<String> {
    match err {
        AudioError::NoInputDevice => Some(
            "connect a microphone or pass `--file <audio.wav>` / use `taskvoice text`".to_string(),
        ),
        AudioError::NoMicrophoneSupport => Some(
            "pass `--file <audio.wav>` / use `taskvoice text`, or install a build with the default features to record".to_string(),
        ),
        // The system's own words (a CoreAudio OSStatus, an ALSA code) say little.
        AudioError::ConfigError(_) | AudioError::StreamError(_) | AudioError::MicrophoneLost(_) => Some(
            "no microphone could be used: check that one is connected and that this terminal may use it (macOS: System Settings › Privacy & Security › Microphone), or pass `--file <audio.wav>` / use `taskvoice text`".to_string(),
        ),
        AudioError::LongerThanMeetingLimit { .. } => Some(
            "allow longer recordings with `taskvoice config set meeting.max_duration_secs SECONDS` (0 for no limit)".to_string(),
        ),
        AudioError::DeviceNotFound { .. } => Some(
            "fix `audio.device` (`taskvoice config set audio.device NAME`, or `unset` it for the system default); `taskvoice doctor` shows the microphone it finds".to_string(),
        ),
        AudioError::SystemAudio(_) => Some(
            "set `meeting.system_audio_device` (see `taskvoice config example`), or record without `--system-audio`".to_string(),
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use taskvoice::ConnectFailure;

    fn connect_failed(failure: ConnectFailure) -> AsrError {
        AsrError::ConnectionFailed {
            url: "http://127.0.0.1:8081/v1/audio/transcriptions".into(),
            failure,
            details: "details".into(),
            attempts: 3,
        }
    }

    fn undo_incomplete(conflicts: usize) -> TaskwarriorError {
        let batch: taskvoice::testing::UndoBatch = serde_json::from_value(serde_json::json!({
            "batch_id": "b", "timestamp": "2026-12-22T10:00:00Z", "project": null,
            "finding_tag": "finding", "items": []
        }))
        .unwrap();
        TaskwarriorError::UndoIncomplete {
            reason: "undo conflict".into(),
            history_warnings: Vec::new(),
            conflicts,
            report: Box::new(taskvoice::testing::UndoBatchReport {
                batch,
                history_warnings: Vec::new(),
                warnings: Vec::new(),
                reversals: Vec::new(),
            }),
        }
    }

    #[test]
    fn each_typed_error_still_gets_its_hint_through_context_layers() {
        let cases: Vec<(&str, anyhow::Error, &str)> = vec![
            (
                "ASR 401",
                AsrError::Unauthorized {
                    hint: "set KEY".into(),
                }
                .into(),
                "API key",
            ),
            (
                "LLM 401",
                LlmError::Unauthorized {
                    hint: "set KEY".into(),
                }
                .into(),
                "API key",
            ),
            (
                "local server refused",
                connect_failed(ConnectFailure::Refused { local: true }).into(),
                "Start the speech server on this computer",
            ),
            (
                "remote server refused",
                connect_failed(ConnectFailure::Refused { local: false }).into(),
                "host and port in `asr.base_url`",
            ),
            (
                "unresolvable host",
                LlmError::ConnectionFailed {
                    url: "https://llm.example.invalid/v1".into(),
                    failure: ConnectFailure::NameResolution,
                    details: "details".into(),
                    attempts: 3,
                }
                .into(),
                "host name in `llm.base_url`",
            ),
            (
                "TLS handshake",
                connect_failed(ConnectFailure::Tls).into(),
                "Use `http://` in `asr.base_url`",
            ),
            (
                "connect timeout",
                connect_failed(ConnectFailure::TimedOut).into(),
                "VPN and firewall",
            ),
            (
                "ASR deadline",
                AsrError::Timeout {
                    url: "u".into(),
                    timeout_secs: 60,
                    basis: "b".into(),
                }
                .into(),
                "asr.timeout_secs",
            ),
            (
                "LLM deadline",
                LlmError::Timeout {
                    url: "u".into(),
                    timeout_secs: 45,
                }
                .into(),
                "llm.timeout_secs",
            ),
            (
                "ASR 404",
                AsrError::NotFound {
                    url: "u".into(),
                    model: "m".into(),
                }
                .into(),
                "asr.model",
            ),
            (
                "missing rc file",
                TaskwarriorError::CommandFailed {
                    code: Some(2),
                    stderr: "Cannot proceed without rc file.".into(),
                }
                .into(),
                "run `task` once",
            ),
            (
                "undo blocked by a conflict",
                undo_incomplete(1).into(),
                "taskvoice undo --skip-conflicts",
            ),
            (
                "undo failed for another reason",
                undo_incomplete(0).into(),
                "run `taskvoice undo` again",
            ),
            (
                "missing task binary",
                TaskwarriorError::NotFound {
                    bin: PathBuf::from("task"),
                    error: std::io::Error::from(std::io::ErrorKind::NotFound),
                }
                .into(),
                "TASKVOICE_TASK_BIN",
            ),
            (
                "no microphone",
                AudioError::NoInputDevice.into(),
                "connect a microphone",
            ),
            (
                "microphone refused",
                AudioError::ConfigError("OSStatus: 560947818".into()).into(),
                "no microphone could be used",
            ),
            (
                "stream failed",
                AudioError::StreamError("device busy".into()).into(),
                "--file <audio.wav>",
            ),
            (
                "configured device missing",
                AudioError::DeviceNotFound {
                    name: "USB".into(),
                    available: "Built-in".into(),
                }
                .into(),
                "audio.device",
            ),
            (
                "system audio device unusable",
                AudioError::SystemAudio("`Speakers` is the microphone".into()).into(),
                "meeting.system_audio_device",
            ),
            (
                "confirmation needed",
                ConfirmationRequired("refusing to commit".into()).into(),
                "--yes",
            ),
            (
                "missing --config file",
                ConfigError::ReadFailed {
                    path: PathBuf::from("/tmp/nope/config.toml"),
                    source: std::io::Error::from(std::io::ErrorKind::NotFound),
                }
                .into(),
                "taskvoice init --config /tmp/nope/config.toml",
            ),
            (
                "invalid config value",
                ConfigError::InvalidValue {
                    key: "behavior.default_due_time",
                    value: "5pm".into(),
                    path: PathBuf::from("/tmp/config.toml"),
                    expected: "HH:MM",
                }
                .into(),
                "fix the value",
            ),
        ];
        let both_set_up = ConfiguredServers {
            asr: true,
            llm: true,
        };
        for (case, err, expected) in cases {
            let wrapped = err
                .context("the recording was saved (recover with `taskvoice inbox a.wav`)")
                .context("capture failed");
            let hint =
                actionable_hint(&wrapped, both_set_up).unwrap_or_else(|| panic!("{case}: no hint"));
            assert!(hint.contains(expected), "{case}: {hint}");
        }

        let missing_task = actionable_hint(
            &TaskwarriorError::NotFound {
                bin: PathBuf::from("task"),
                error: std::io::Error::from(std::io::ErrorKind::NotFound),
            }
            .into(),
            both_set_up,
        )
        .unwrap();
        assert!(missing_task.contains("brew install task"), "{missing_task}");
        assert!(
            missing_task.contains("sudo apt install taskwarrior"),
            "{missing_task}"
        );

        assert_eq!(
            actionable_hint(
                &anyhow::anyhow!("HTTP 401 connection refused pass --yes"),
                both_set_up
            ),
            None,
            "hints must come from error types, not message text"
        );
    }

    #[test]
    fn a_cause_already_in_the_message_is_not_repeated() {
        let io = std::io::Error::from(std::io::ErrorKind::NotFound);
        let text = io.to_string();
        let err =
            anyhow::Error::new(io).context(format!("failed to read audio file x.wav: {text}"));
        assert!(causes_to_show(&err).is_empty());

        let err = anyhow::anyhow!("disk full").context("could not save the capture");
        assert_eq!(causes_to_show(&err), ["disk full"]);
    }

    /// A newcomer without a server is told what works without one, first.
    #[test]
    fn voice_without_a_server_names_what_works_without_it() {
        let none = ConfiguredServers::default();
        let llm_only = ConfiguredServers {
            asr: false,
            llm: true,
        };
        let err: anyhow::Error = VoiceNotSetUp.into();
        let hint = actionable_hint(&err, none).unwrap();
        assert!(
            hint.starts_with("take the tour with `taskvoice try`"),
            "{hint}"
        );
        assert!(
            hint.contains("taskvoice add") && hint.contains("taskvoice init"),
            "{hint}"
        );
        // With a language model set up, typing works.
        let hint = actionable_hint(&err, llm_only).unwrap();
        assert!(
            hint.starts_with("type instead with `taskvoice text"),
            "{hint}"
        );
        assert!(causes_to_show(&err).is_empty());
    }

    #[test]
    fn connection_failure_without_a_config_file_points_at_init() {
        let none = ConfiguredServers::default();
        let both = ConfiguredServers {
            asr: true,
            llm: true,
        };
        let llm_refused: anyhow::Error = LlmError::ConnectionFailed {
            url: "http://127.0.0.1:8080/v1/chat/completions".into(),
            failure: ConnectFailure::Refused { local: true },
            details: "details".into(),
            attempts: 3,
        }
        .into();
        let hint = actionable_hint(&llm_refused, none).unwrap();
        assert!(
            hint.starts_with("No language model is set up yet"),
            "{hint}"
        );
        assert!(
            hint.contains("taskvoice init") && hint.contains("taskvoice add"),
            "{hint}"
        );

        let asr_refused: anyhow::Error =
            connect_failed(ConnectFailure::Refused { local: true }).into();
        let hint = actionable_hint(&asr_refused, none).unwrap();
        assert!(hint.contains("taskvoice init"), "{hint}");

        // With servers configured the usual connection hint stays.
        let hint = actionable_hint(&asr_refused, both).unwrap();
        assert!(hint.contains("Start the speech server"), "{hint}");
    }
}
