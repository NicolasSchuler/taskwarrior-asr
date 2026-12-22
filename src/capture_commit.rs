//! Commit a capture's items to Taskwarrior and, when that fails, save what was not committed so
//! `taskvoice retry` can finish the job without duplicating anything.
//!
//! Shared by the interactive flow, the hotkey worker and the meeting flow. Terminal output,
//! notifications, perf records and Markdown sync stay with those callers.

use std::fmt;
use std::path::{Path, PathBuf};

use chrono::Utc;

use crate::config::Config;
use crate::context::ResolvedContext;
use crate::recovery::store::{
    FailedCaptureMeta, save_failed_items_with_meta, save_failed_transcript_with_meta,
};
use crate::taskwarrior::{
    CommitOptions, CommittedItem, StructuredItem, TaskwarriorClient, TaskwarriorError, UndoBatch,
};

/// Whether a person confirmed a capture's items before they were committed. Unreviewed captures
/// get the configured `inbox_tag` so they can be found and checked later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureReview {
    /// Confirmed in the interactive Review screen or at the plain `[Y/n]` prompt.
    Confirmed,
    /// Committed without confirmation: the hotkey worker, `--yes`, or LLM fallback output (the
    /// raw transcript kept as a todo).
    Unreviewed,
}

impl CommitOptions {
    /// Commit options for a capture in the resolved repository context.
    ///
    /// `transcript` is attached as an annotation when `annotate_transcript` is enabled. The
    /// `inbox_tag` is applied only to [`CaptureReview::Unreviewed`] captures.
    pub fn for_capture(
        cfg: &Config,
        ctx: &ResolvedContext,
        review: CaptureReview,
        transcript: Option<&str>,
    ) -> Self {
        Self {
            default_project: ctx.project.clone(),
            default_tags: ctx.default_tags.clone(),
            default_due_time: cfg.behavior.default_due_time.clone(),
            finding_tag: ctx.finding_tag.clone(),
            raw_transcript: cfg
                .behavior
                .annotate_transcript
                .then(|| transcript.map(ToString::to_string))
                .flatten(),
            source_annotation: None,
            git_ref: cfg
                .behavior
                .attach_git_context
                .then(|| ctx.git_ref.clone())
                .flatten(),
            extra_tag: match review {
                CaptureReview::Confirmed => None,
                CaptureReview::Unreviewed => cfg.behavior.inbox_tag.clone(),
            },
        }
    }
}

/// The other named ways to build [`CommitOptions`] outside tests. Every surface picks one, so the
/// command line and the MCP server cannot drift apart (a test in `tests/interfaces.rs` rejects
/// struct literals elsewhere).
impl CommitOptions {
    /// Items created directly, without a transcript or Review (`add`, `note`, MCP `add_todo` and
    /// `log_finding`): the repository's project, default tags and Git reference. An explicitly
    /// global item (`project: ""`, `--global`) takes nothing from the repository.
    pub fn for_direct(cfg: &Config, ctx: &ResolvedContext, explicit_global: bool) -> Self {
        let confirmed = Self::for_capture(cfg, ctx, CaptureReview::Confirmed, None);
        if explicit_global {
            Self {
                default_project: None,
                default_tags: Vec::new(),
                git_ref: None,
                ..confirmed
            }
        } else {
            confirmed
        }
    }

    /// Changes to existing tasks (`done`, Today, Triage and the MCP update, complete, start,
    /// stop and snooze tools). `batch_project` labels the undo batch and receipt.
    pub fn for_existing(cfg: &Config, ctx: &ResolvedContext, batch_project: Option<&str>) -> Self {
        Self {
            default_project: batch_project.map(str::to_owned),
            default_due_time: cfg.behavior.default_due_time.clone(),
            finding_tag: ctx.finding_tag.clone(),
            ..Self::default()
        }
    }

    /// Options for normalizing an edited Review draft before it is shown again; nothing is
    /// committed with them.
    pub fn for_draft(default_due_time: &str, transcript: Option<String>) -> Self {
        Self {
            default_due_time: default_due_time.to_owned(),
            raw_transcript: transcript,
            ..Self::default()
        }
    }

    /// Attach `annotation` (for example `meeting: Weekly Sync (notes.md)`) to every created item.
    pub fn with_source_annotation(self, annotation: Option<String>) -> Self {
        Self {
            source_annotation: annotation,
            ..self
        }
    }
}

/// Where a capture was made. Written next to anything saved for `taskvoice retry` so the retry
/// runs in the same project and directory with the same instructions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureOrigin {
    pub project: Option<String>,
    pub cwd: PathBuf,
    /// Instructions given for this capture only (`--instructions` / `--focus`). Config and
    /// repository instructions are not stored: `retry` resolves those again.
    pub instructions: Option<String>,
    /// The meeting session the capture belongs to; `retry` records committed tasks there.
    pub meeting_id: Option<String>,
}

impl CaptureOrigin {
    /// Metadata for a capture saved at `stage` (e.g. `asr`, `commit`, `commit_partial`).
    pub fn failed_meta(&self, stage: &str) -> FailedCaptureMeta {
        FailedCaptureMeta {
            project: self.project.clone(),
            cwd: self.cwd.clone(),
            stage: stage.to_string(),
            created_at: Utc::now(),
            instructions: self.instructions.clone(),
            meeting_id: self.meeting_id.clone(),
            source_annotation: None,
        }
    }
}

/// What happened to the part of a capture that was not committed.
#[derive(Debug)]
pub enum SavedRemainder {
    /// Saved for `taskvoice retry` at this path.
    Saved(PathBuf),
    /// Saving failed; the remainder exists only in the error message.
    SaveFailed(std::io::Error),
    /// The caller asked for nothing to be saved (it still holds its own copy).
    NotRequested,
}

/// A capture commit that did not complete: what reached Taskwarrior and where the rest went.
#[derive(Debug)]
pub struct CaptureCommitFailure {
    /// An external write may already have taken effect. Never replay it automatically.
    pub uncertain: bool,
    /// The items committed before the failure, exactly as recorded in undo history. `None` when
    /// nothing was committed.
    pub committed: Option<Box<UndoBatch>>,
    /// How many items were not committed.
    pub uncommitted: usize,
    /// Set when the committed part could not be written to undo history.
    pub history_warning: Option<String>,
    /// Why Taskwarrior failed.
    pub reason: String,
    pub remainder: SavedRemainder,
}

impl CaptureCommitFailure {
    /// A replay of the original could duplicate a completed task. Keep that
    /// input outside the queue if we cannot account for every operation.
    pub(crate) fn needs_reconciliation(&self) -> bool {
        self.uncertain || (self.committed.is_some() && self.saved_path().is_none())
    }

    pub fn committed_items(&self) -> &[CommittedItem] {
        self.committed
            .as_deref()
            .map_or(&[], |b| b.items.as_slice())
    }

    pub fn saved_path(&self) -> Option<&Path> {
        match &self.remainder {
            SavedRemainder::Saved(path) => Some(path),
            _ => None,
        }
    }
}

impl fmt::Display for CaptureCommitFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.uncommitted;
        if self.uncertain {
            write!(
                f,
                "{} confirmed, one Taskwarrior write has an unknown outcome ({}). Check Taskwarrior before repeating it",
                self.committed_items().len(),
                self.reason
            )?;
            match &self.remainder {
                SavedRemainder::Saved(path) => write!(
                    f,
                    ". Only the {n} unattempted item(s) are available for retry at {}",
                    path.display()
                )?,
                SavedRemainder::SaveFailed(err) => {
                    write!(f, ". Could not preserve {n} unattempted item(s): {err}")?
                }
                SavedRemainder::NotRequested => {}
            }
        } else if self.committed.is_some() {
            write!(
                f,
                "committed {} item(s), {n} remaining failed: {}",
                self.committed_items().len(),
                self.reason
            )?;
            match &self.remainder {
                SavedRemainder::Saved(path) => write!(
                    f,
                    "; the {n} uncommitted item(s) were saved to {} (run `taskvoice retry` to commit only those)",
                    path.display()
                )?,
                SavedRemainder::SaveFailed(err) => {
                    write!(f, "; the {n} uncommitted item(s) could NOT be saved: {err}")?
                }
                SavedRemainder::NotRequested => {}
            }
        } else {
            write!(f, "failed to commit items to Taskwarrior: {}", self.reason)?;
            match &self.remainder {
                SavedRemainder::Saved(path) => write!(
                    f,
                    "; transcript preserved at {} (recover with `taskvoice retry`)",
                    path.display()
                )?,
                SavedRemainder::SaveFailed(err) => {
                    write!(f, "; the transcript could NOT be saved: {err}")?
                }
                SavedRemainder::NotRequested => {}
            }
        }
        if let Some(warn) = &self.history_warning {
            write!(f, " ({warn})")?;
        }
        Ok(())
    }
}

impl std::error::Error for CaptureCommitFailure {}

/// Commit `items` and record them for `taskvoice undo`. On failure, save what remains for
/// `taskvoice retry`: the uncommitted items after a partial commit, or
/// `transcript_on_total_failure` when nothing was committed (pass `None` when the caller keeps
/// its own copy, e.g. the capture being retried or a meeting session). Saved captures keep the
/// `source_annotation` of `opts`, so `retry` annotates their tasks the same way.
pub fn commit_capture(
    tw: &TaskwarriorClient,
    state_dir: &Path,
    items: &[StructuredItem],
    opts: &CommitOptions,
    source: &str,
    origin: &CaptureOrigin,
    transcript_on_total_failure: Option<&str>,
) -> Result<UndoBatch, CaptureCommitFailure> {
    match tw.commit_batch_scoped(
        items,
        opts,
        state_dir,
        Some(source),
        origin.project.as_deref(),
    ) {
        Ok(batch) => Ok(batch),
        Err(TaskwarriorError::MutationUnknown {
            committed_batch,
            uncertain,
            remaining,
            history_warning,
            reason,
        }) => {
            let evidence = match crate::recovery::save_uncertain(state_dir, *uncertain) {
                Ok(path) => format!("check {}", path.display()),
                Err(err) => format!("could not save the uncertain item: {err}"),
            };
            let remainder = if remaining.is_empty() {
                SavedRemainder::NotRequested
            } else {
                save_remaining(state_dir, &remaining, opts, origin)
            };
            Err(CaptureCommitFailure {
                uncertain: true,
                committed: committed_batch,
                uncommitted: remaining.len(),
                history_warning,
                reason: format!("{reason}, {evidence}"),
                remainder,
            })
        }
        Err(TaskwarriorError::PartialBatch {
            committed_batch,
            remaining,
            history_warning,
            reason,
        }) => {
            let remainder = save_remaining(state_dir, &remaining, opts, origin);
            Err(CaptureCommitFailure {
                uncertain: false,
                committed: Some(committed_batch),
                uncommitted: remaining.len(),
                history_warning,
                reason,
                remainder,
            })
        }
        Err(err) => {
            let remainder = match transcript_on_total_failure {
                Some(text) => {
                    let meta = FailedCaptureMeta {
                        source_annotation: opts.source_annotation.clone(),
                        ..origin.failed_meta("commit")
                    };
                    match save_failed_transcript_with_meta(state_dir, text, Some(&meta)) {
                        Ok(path) => SavedRemainder::Saved(path),
                        Err(err) => SavedRemainder::SaveFailed(err),
                    }
                }
                None => SavedRemainder::NotRequested,
            };
            Err(CaptureCommitFailure {
                uncertain: false,
                committed: None,
                uncommitted: items.len(),
                history_warning: None,
                reason: err.to_string(),
                remainder,
            })
        }
    }
}

fn save_remaining(
    state_dir: &Path,
    items: &[StructuredItem],
    opts: &CommitOptions,
    origin: &CaptureOrigin,
) -> SavedRemainder {
    let meta = FailedCaptureMeta {
        source_annotation: opts.source_annotation.clone(),
        ..origin.failed_meta("commit_partial")
    };
    match save_failed_items_with_meta(state_dir, items, Some(&meta)) {
        Ok(path) => SavedRemainder::Saved(path),
        Err(err) => SavedRemainder::SaveFailed(err),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;
    use crate::context::ContextSource;
    use crate::recovery::store::{
        FailedCapture, list_failed_captures, read_failed_items, read_failed_meta,
    };
    use crate::taskwarrior::ItemKind;

    fn todo(description: &str) -> StructuredItem {
        StructuredItem {
            kind: ItemKind::Todo,
            description: description.to_string(),
            target: None,
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: Vec::new(),
        }
    }

    fn origin(cwd: &Path) -> CaptureOrigin {
        CaptureOrigin {
            project: Some("paper".into()),
            cwd: cwd.to_path_buf(),
            instructions: Some("focus on deadlines".into()),
            meeting_id: Some("20261210-meeting".into()),
        }
    }

    fn context() -> ResolvedContext {
        ResolvedContext {
            repo_root: None,
            repo_name: None,
            project: Some("paper".into()),
            repo_default_project: None,
            repo_project_unresolved: false,
            default_tags: vec!["research".into()],
            vocabulary: Vec::new(),
            instructions: None,
            finding_tag: "finding".into(),
            sync_markdown: None,
            meetings_dir: None,
            git_ref: Some("main@abc1234".into()),
            config_warning: None,
            source: ContextSource::Global,
        }
    }

    /// A `task` binary that cannot be started, so the first item fails and nothing is committed.
    fn missing_task(tmp: &TempDir) -> TaskwarriorClient {
        let mut tw = TaskwarriorClient::default();
        tw.task_bin = tmp.path().join("no-such-task");
        tw
    }

    #[test]
    fn capture_commit_options_apply_inbox_tag_only_to_unreviewed_captures() {
        let mut cfg = Config::default();
        cfg.behavior.inbox_tag = Some("inbox".into());
        let ctx = context();

        let confirmed = CommitOptions::for_capture(&cfg, &ctx, CaptureReview::Confirmed, None);
        assert_eq!(confirmed.extra_tag, None);
        let unreviewed =
            CommitOptions::for_capture(&cfg, &ctx, CaptureReview::Unreviewed, Some("raw words"));
        assert_eq!(unreviewed.extra_tag.as_deref(), Some("inbox"));

        // The other fields come from the context and config regardless of review.
        assert_eq!(unreviewed.default_project.as_deref(), Some("paper"));
        assert_eq!(unreviewed.default_tags, ["research"]);
        assert_eq!(unreviewed.default_due_time, cfg.behavior.default_due_time);
        assert_eq!(unreviewed.git_ref.as_deref(), Some("main@abc1234"));
        assert_eq!(unreviewed.raw_transcript.as_deref(), Some("raw words"));
        assert_eq!(unreviewed.source_annotation, None);

        // Without a configured inbox tag, nothing is added either way.
        cfg.behavior.inbox_tag = None;
        let untagged = CommitOptions::for_capture(&cfg, &ctx, CaptureReview::Unreviewed, None);
        assert_eq!(untagged.extra_tag, None);

        // Config switches still gate the transcript annotation and git context.
        cfg.behavior.annotate_transcript = false;
        cfg.behavior.attach_git_context = false;
        let bare = CommitOptions::for_capture(&cfg, &ctx, CaptureReview::Confirmed, Some("x"));
        assert_eq!(bare.raw_transcript, None);
        assert_eq!(bare.git_ref, None);
    }

    #[test]
    fn total_commit_failure_saves_the_transcript_with_its_origin() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        let items = [todo("Never lands")];
        let opts = CommitOptions {
            source_annotation: Some("meeting: Sync (sync.md)".into()),
            ..CommitOptions::default()
        };
        let failure = commit_capture(
            &missing_task(&tmp),
            &state,
            &items,
            &opts,
            "test",
            &origin(tmp.path()),
            Some("the raw transcript"),
        )
        .unwrap_err();

        assert!(failure.committed.is_none());
        assert_eq!(failure.uncommitted, 1);
        let saved = failure
            .saved_path()
            .expect("transcript saved")
            .to_path_buf();
        assert_eq!(fs::read_to_string(&saved).unwrap(), "the raw transcript");
        let meta = read_failed_meta(&saved).unwrap();
        assert_eq!(meta.stage, "commit");
        assert_eq!(meta.project.as_deref(), Some("paper"));
        assert_eq!(meta.instructions.as_deref(), Some("focus on deadlines"));
        assert_eq!(meta.meeting_id.as_deref(), Some("20261210-meeting"));
        assert_eq!(
            meta.source_annotation.as_deref(),
            Some("meeting: Sync (sync.md)")
        );
        let msg = failure.to_string();
        assert!(
            msg.starts_with("failed to commit items to Taskwarrior"),
            "{msg}"
        );
        assert!(msg.contains(&saved.display().to_string()), "{msg}");
    }

    #[test]
    fn total_commit_failure_without_a_transcript_saves_nothing() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        let failure = commit_capture(
            &missing_task(&tmp),
            &state,
            &[todo("Never lands")],
            &CommitOptions::default(),
            "test",
            &origin(tmp.path()),
            None,
        )
        .unwrap_err();
        assert!(matches!(failure.remainder, SavedRemainder::NotRequested));
        assert!(list_failed_captures(&state).is_empty());
    }

    #[test]
    fn failed_save_of_the_remainder_is_reported_in_the_error() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        fs::create_dir_all(&state).unwrap();
        // A file where the `failed/` directory belongs makes every save fail.
        fs::write(state.join("failed"), "not a directory").unwrap();
        let failure = commit_capture(
            &missing_task(&tmp),
            &state,
            &[todo("Never lands")],
            &CommitOptions::default(),
            "test",
            &origin(tmp.path()),
            Some("the raw transcript"),
        )
        .unwrap_err();
        assert!(matches!(failure.remainder, SavedRemainder::SaveFailed(_)));
        assert!(failure.saved_path().is_none());
        let msg = failure.to_string();
        assert!(msg.contains("could NOT be saved"), "{msg}");
    }

    #[cfg(unix)]
    fn task_failing_on(tmp: &TempDir, needle: &str) -> TaskwarriorClient {
        use std::os::unix::fs::PermissionsExt;
        let taskrc = tmp.path().join("taskrc");
        let data = tmp.path().join("data");
        fs::create_dir_all(&data).unwrap();
        fs::write(&taskrc, format!("data.location={}\n", data.display())).unwrap();
        let script = tmp.path().join("task-failing");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nexport TASKRC=\"{}\" TASKDATA=\"{}\"\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    *\"{needle}\"*) echo \"simulated failure\" >&2; exit 1 ;;\n  esac\ndone\nexec task \"$@\"\n",
                taskrc.display(),
                data.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        TaskwarriorClient::with_isolated_store(script, &taskrc, &data)
    }

    #[cfg(unix)]
    #[test]
    fn partial_commit_failure_saves_only_the_uncommitted_items() {
        if !crate::taskwarrior::task_available_for_tests(
            "partial_commit_failure_saves_only_the_uncommitted_items",
        ) {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        let tw = task_failing_on(&tmp, "Second fails");
        let items = [
            todo("First lands"),
            todo("Second fails"),
            todo("Third waits"),
        ];
        let failure = commit_capture(
            &tw,
            &state,
            &items,
            &CommitOptions::default(),
            "test",
            &origin(tmp.path()),
            Some("transcript is not saved after a partial commit"),
        )
        .unwrap_err();

        let committed: Vec<&str> = failure
            .committed_items()
            .iter()
            .map(|i| i.description.as_str())
            .collect();
        assert_eq!(committed, ["First lands"]);
        assert!(failure.committed_items()[0].uuid.is_some());
        assert_eq!(failure.uncommitted, 2);

        let saved = failure.saved_path().expect("remainder saved").to_path_buf();
        assert_eq!(
            list_failed_captures(&state),
            [FailedCapture::Items(saved.clone())]
        );
        assert_eq!(read_failed_items(&saved).unwrap(), &items[1..]);
        assert_eq!(read_failed_meta(&saved).unwrap().stage, "commit_partial");
        let msg = failure.to_string();
        assert!(
            msg.contains("committed 1 item(s), 2 remaining failed"),
            "{msg}"
        );

        // Same partial failure with nowhere to save the remainder: still reported, not hidden.
        let tmp2 = TempDir::new().unwrap();
        let state2 = tmp2.path().join("state");
        fs::create_dir_all(&state2).unwrap();
        fs::write(state2.join("failed"), "not a directory").unwrap();
        let failure = commit_capture(
            &task_failing_on(&tmp2, "Second fails"),
            &state2,
            &items,
            &CommitOptions::default(),
            "test",
            &origin(tmp2.path()),
            None,
        )
        .unwrap_err();
        assert_eq!(failure.committed_items().len(), 1);
        assert!(matches!(failure.remainder, SavedRemainder::SaveFailed(_)));
        let msg = failure.to_string();
        assert!(
            msg.contains("the 2 uncommitted item(s) could NOT be saved"),
            "{msg}"
        );
    }
}
