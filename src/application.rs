//! Coordination shared by capture, retry, and questions.
use crate::capture_commit::CaptureOrigin;
use crate::cli::Cli;
use crate::config::Config;
use crate::context::ResolvedContext;
use crate::in_flight::InFlightCapture;
use crate::recovery::store::FailedCapture;
use crate::ui::UiContext;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

pub(crate) mod capture;
pub(crate) mod commit;
pub(crate) mod editor;
pub(crate) mod input;
pub(crate) mod questions;
pub(crate) mod retry;
pub(crate) mod review;
#[cfg(test)]
mod tests;
pub(crate) mod workspace;

/// Inputs for resolving either a new capture or the saved origin of a retry.
#[derive(Clone, Copy)]
pub(crate) struct CaptureRequest<'a> {
    pub(crate) cfg: &'a Config,
    pub(crate) state_dir: &'a Path,
    pub(crate) cwd: &'a Path,
    pub(crate) explicit_project: Option<&'a str>,
    pub(crate) explicit_instructions: Option<&'a str>,
    pub(crate) process_start: Instant,
}

#[derive(Clone, Copy)]
pub(crate) struct CaptureOutput<'a> {
    pub(crate) cli: &'a Cli,
    pub(crate) ui: UiContext,
    pub(crate) notify_enabled: bool,
}

/// Where a capture in `ctx` was made, for anything saved for `taskvoice retry`. Only the
/// instructions given for this capture are stored; `retry` resolves config and repo ones again.
pub(crate) fn capture_origin(
    ctx: &ResolvedContext,
    cwd: &Path,
    explicit_instructions: Option<&str>,
) -> CaptureOrigin {
    CaptureOrigin {
        project: ctx.project.clone(),
        cwd: ctx.repo_root.as_deref().unwrap_or(cwd).to_path_buf(),
        instructions: explicit_instructions
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
        meeting_id: None,
    }
}

/// Tell the user where the safety copy of `what` was saved, or why it could not be.
fn safety_copy_note(what: &str, saved: &io::Result<PathBuf>, recovery_hint: &str) -> String {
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
    stage: &str,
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
            let note = safety_copy_note(what, &saved, " (recover with `taskvoice retry`)");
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
