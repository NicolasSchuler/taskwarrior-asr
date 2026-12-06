use std::io::IsTerminal;
use std::process::ExitCode;
use std::time::Instant;

use clap::Parser;

use taskvoice::cli::Cli;
use taskvoice::ui::{sanitize_display_text, style};

#[tokio::main]
async fn main() -> ExitCode {
    let process_start = Instant::now();
    let cli = Cli::parse();
    let overlay = cli.overlay;
    let plain = cli.plain;
    let mut notify_enabled = !cli.no_notify;
    let use_color = !cli.plain
        && !cli.json
        && std::env::var_os("NO_COLOR").is_none()
        && std::io::stderr().is_terminal();

    match taskvoice::run_with_start_and_notify(cli, process_start, &mut notify_enabled).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let safe_err = sanitize_display_text(&err.to_string());
            eprintln!("{} {safe_err}", style::red(use_color, "error:"));
            for cause in err.chain().skip(1) {
                let safe_cause = sanitize_display_text(&cause.to_string());
                eprintln!("  {} {safe_cause}", style::dim(use_color, "caused by:"));
            }
            if let Some(hint) = actionable_hint(&err) {
                eprintln!("  {} {hint}", style::cyan(use_color, "hint:"));
            }
            if overlay {
                taskvoice::notify::send_notification(
                    notify_enabled,
                    "taskvoice · error",
                    &safe_err,
                );
                taskvoice::kitty::handle_overlay_error(true, plain);
            }
            ExitCode::FAILURE
        }
    }
}

fn actionable_hint(err: &anyhow::Error) -> Option<&'static str> {
    let msg = format!("{err:#}");
    if msg.contains("HTTP 401") {
        Some("check your API key environment variable or run `taskvoice init`")
    } else if msg.contains("connection refused") {
        Some("start your local ASR/LLM server or run `taskvoice doctor` to inspect endpoints")
    } else if msg.contains("Cannot proceed without rc file") {
        Some("run `task` once to initialize ~/.taskrc and your Taskwarrior data directory")
    } else if msg.contains("no audio input device") {
        Some("connect a microphone or pass `--file <audio.wav>` / use `taskvoice text`")
    } else if msg.contains("pass --yes") {
        Some("pass `-y` / `--yes` when invoking taskvoice non-interactively")
    } else {
        None
    }
}
