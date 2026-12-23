//! Coordination shared by capture, retry, and questions.
use crate::capture_commit::CaptureOrigin;
use crate::cli::{Cli, Command};
use crate::config::Config;
use crate::context::ResolvedContext;
use crate::in_flight::InFlightCapture;
use crate::recovery::store::{CaptureStage, FailedCapture};
use crate::ui::UiContext;
use chrono::{DateTime, FixedOffset, Local, LocalResult, TimeZone};
use std::io;
use std::path::{Path, PathBuf};

pub(crate) mod advice;
pub(crate) mod capture;
pub(crate) mod clipboard;
pub(crate) mod commit;
pub(crate) mod editor;
pub(crate) mod import;
pub(crate) mod inbox;
pub(crate) mod questions;
pub(crate) mod retry;
pub(crate) mod review;
#[cfg(test)]
mod tests;
pub(crate) mod workspace;

/// Inputs for resolving either a new capture or the saved origin of a retry, and the workspace
/// every other command runs in.
#[derive(Clone, Copy)]
pub(crate) struct CaptureRequest<'a> {
    pub(crate) cfg: &'a Config,
    pub(crate) state_dir: &'a Path,
    pub(crate) cwd: &'a Path,
    /// `-p/--project`.
    pub(crate) explicit_project: Option<&'a str>,
    /// `--no-project`: record without a project, ignoring the repository and a saved one.
    pub(crate) no_project: bool,
    pub(crate) explicit_instructions: Option<&'a str>,
    /// `--allow-fallback`: with `--yes`, save words the model could not structure as one task
    /// (or a meeting as a raw-only note) instead of keeping them for `taskvoice retry`.
    pub(crate) allow_fallback: bool,
    /// When the words were spoken: `None` for a new capture (now), the saved capture time for
    /// a retry, so relative dates resolve from the speaker's day.
    pub(crate) captured_at: Option<DateTime<FixedOffset>>,
    /// `--clipboard`: the clipboard's text, read when the command started ([`clipboard::read`]).
    /// Review shows it and the new tasks get it as a note; the capture never sends it to a model.
    pub(crate) clipboard: Option<&'a str>,
    /// The config file or a variable sets up a language model; without one, a failure says that
    /// none is set up yet.
    pub(crate) llm_set_up: bool,
}

/// How results are shown and confirmed, chosen once from the command line.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct OutputMode {
    /// `--json`: machine-readable JSON output where supported, no interactive review.
    pub(crate) json: bool,
    /// `--plain`: no animations or ANSI styling.
    pub(crate) plain: bool,
    /// `--yes`: skip review and confirmations.
    pub(crate) yes: bool,
    /// `--overlay`: exit behavior for a Kitty overlay window (`ui.overlay_exit`).
    pub(crate) overlay: bool,
    /// `--timings`: print the per-stage latency breakdown.
    pub(crate) timings: bool,
    /// `--dry-run` on `text`, `record --file` or `retry`: Review prints the proposed items on
    /// stdout instead of asking, and nothing is written. It turns `yes` off.
    pub(crate) dry_run: bool,
}

impl OutputMode {
    pub(crate) fn of(cli: &Cli) -> Self {
        let dry_run = match &cli.command {
            Some(Command::Text(args)) => args.dry_run,
            Some(Command::Record(args)) => args.dry_run,
            Some(Command::Retry(args)) => args.dry_run,
            _ => false,
        };
        Self {
            json: cli.json,
            plain: cli.plain,
            yes: cli.yes && !dry_run,
            overlay: cli.overlay,
            timings: cli.timings,
            dry_run,
        }
    }
}

/// Where and how a command reports.
#[derive(Clone, Copy)]
pub(crate) struct CaptureOutput {
    pub(crate) mode: OutputMode,
    pub(crate) ui: UiContext,
    pub(crate) notify_enabled: bool,
}

/// A command refused to act without a confirmation it could not ask for (no terminal, or
/// `--json`). The message says what was refused and to pass `--yes`.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ConfirmationRequired(pub String);

/// `Err` when a capture run (`what` it would do) would end in Review without any way to confirm
/// it: no `--yes` or `--dry-run`, and either `--json` or no terminal to ask on. Checked before
/// the microphone, ASR or LLM are used, so nothing is spent on a result that would be refused;
/// Review keeps the same check as a backstop.
pub(crate) fn require_confirmation_possible(
    mode: OutputMode,
    ui: UiContext,
    what: &str,
) -> Result<(), ConfirmationRequired> {
    if mode.yes || mode.dry_run {
        return Ok(());
    }
    let reason = if mode.json {
        "`--json` output has no interactive review"
    } else if !ui.can_prompt {
        "there is no terminal to review on (stdin or stderr is not a terminal)"
    } else {
        return Ok(());
    };
    Err(ConfirmationRequired(format!(
        "refusing to {what}: {reason}, so the proposed items could not be confirmed (pass --yes to commit them without review)"
    )))
}

/// Where a capture in `ctx` was made, for anything saved for `taskvoice retry`. Only the
/// instructions given for this capture are stored; `retry` resolves config and repo ones again.
pub(crate) fn capture_origin(
    ctx: &ResolvedContext,
    cwd: &Path,
    explicit_instructions: Option<&str>,
    captured_at: DateTime<FixedOffset>,
) -> CaptureOrigin {
    CaptureOrigin {
        project: ctx.project.clone(),
        cwd: ctx.repo_root.as_deref().unwrap_or(cwd).to_path_buf(),
        instructions: explicit_instructions
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
        meeting_id: None,
        captured_at,
    }
}

/// The clock the model resolves relative dates against for words spoken at `captured`: the
/// speaker's own date and time of day, read in this machine's time zone. A capture retried after
/// travelling keeps the speaker's "tomorrow"; a wall time that does not exist here (a daylight
/// saving gap) falls back to the same instant.
pub(crate) fn capture_clock(captured: DateTime<FixedOffset>) -> DateTime<Local> {
    match Local.from_local_datetime(&captured.naive_local()) {
        LocalResult::Single(clock) => clock,
        // In the repeated hour, keep the occurrence the speaker was in when the offset matches.
        LocalResult::Ambiguous(earliest, latest) => {
            if latest.offset() == captured.offset() {
                latest
            } else {
                earliest
            }
        }
        LocalResult::None => captured.with_timezone(&Local),
    }
}

/// The recovery hint after a safety copy saved for `taskvoice retry`.
pub(super) const RECOVER_WITH_RETRY: &str = " (recover with `taskvoice retry`)";

/// Tell the user where the safety copy of `what` was saved, or why it could not be.
pub(super) fn safety_copy_note(
    what: &str,
    saved: &io::Result<PathBuf>,
    recovery_hint: &str,
) -> String {
    match saved {
        Ok(path) => format!("{what} preserved at {}{recovery_hint}", path.display()),
        Err(err) => format!("{what} could NOT be saved: {err}"),
    }
}

/// How an interactive flow ended when it did not fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FlowOutcome {
    /// The capture reached Taskwarrior, or for `ask`, the question was answered: nothing of it
    /// is left for `retry`.
    Committed,
    /// The user stopped it (or there was nothing to process).
    Cancelled,
}

/// Move a capture's in-flight copy into `failed/` at `stage` and add to `err` where it went (or
/// that the recording has no copy).
pub(super) fn preserve_in_flight(
    in_flight: Option<InFlightCapture>,
    stage: CaptureStage,
    no_safety_copy: Option<String>,
    err: anyhow::Error,
) -> anyhow::Error {
    match (in_flight, no_safety_copy) {
        (Some(capture), _) => {
            let moved = capture.move_to_failed(stage);
            let what = moved.as_ref().map_or("recording", |c| match c {
                FailedCapture::Transcript(_) => "transcript",
                _ => "audio",
            });
            let saved = moved.map(|c| c.path().to_path_buf());
            let note = safety_copy_note(what, &saved, RECOVER_WITH_RETRY);
            err.context(note)
        }
        (None, Some(no_copy)) => err.context(no_copy),
        (None, None) => err,
    }
}

/// Delete an in-flight copy that is no longer needed (committed, or discarded by the user).
/// Returns a warning when it could not be deleted.
pub(crate) fn remove_in_flight(in_flight: Option<InFlightCapture>) -> Option<String> {
    let capture = in_flight?;
    let dir = capture.path().to_path_buf();
    capture.remove().err().map(|err| {
        format!(
            "could not delete the processed copy at {} ({err}). Check the processing directory",
            dir.display()
        )
    })
}
