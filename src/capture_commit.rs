//! Commit a capture's items to Taskwarrior and, when that fails, save what was not committed so
//! `taskvoice inbox` can finish the job without duplicating anything.
//!
//! Shared by the interactive flow, the hotkey worker and the meeting flow. Terminal output,
//! notifications, perf records and Markdown sync stay with those callers.

use std::fmt;
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, Utc};
use serde_json::{Value, json};

use crate::config::Config;
use crate::context::ResolvedContext;
use crate::domain::{CommitOptions, ItemKind, StructuredItem};
use crate::history::{CommittedItem, UndoBatch};
use crate::in_flight::InFlightCapture;
use crate::llm::LlmError;
use crate::recovery::store::{
    CaptureKind, CaptureStage, FailedCapture, FailedCaptureMeta, save_failed_items_with_meta,
    save_failed_transcript_with_meta, save_reviewed_items,
};
use crate::recovery::{RetryClaim, inbox_command};
use crate::taskwarrior::{TaskwarriorClient, TaskwarriorError};
use crate::text::count_noun;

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
            // Runs `git` once for the commit, also for a capture without findings: the items
            // are not known yet.
            git_ref: cfg
                .behavior
                .attach_git_context
                .then(|| ctx.git_ref.resolve())
                .flatten(),
            ..Self::from_context(cfg, ctx, review, transcript)
        }
    }

    /// [`Self::for_capture`] without the Git reference.
    fn from_context(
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
            git_ref: None,
            code_refs: Vec::new(),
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
    /// An item of `kind` created directly, without a transcript or Review (`add`, `note`, MCP
    /// `add_todo` and `log_finding`): the repository's project, default tags and, for a finding,
    /// Git reference. An explicitly global item (`project: ""`, `--global`) takes nothing from
    /// the repository.
    pub fn for_direct(
        cfg: &Config,
        ctx: &ResolvedContext,
        kind: ItemKind,
        explicit_global: bool,
    ) -> Self {
        if explicit_global {
            Self {
                default_project: None,
                default_tags: Vec::new(),
                finding_tag: cfg.behavior.finding_tag.clone(),
                ..Self::from_context(cfg, ctx, CaptureReview::Confirmed, None)
            }
        } else if kind == ItemKind::Finding {
            Self::for_capture(cfg, ctx, CaptureReview::Confirmed, None)
        } else {
            Self::from_context(cfg, ctx, CaptureReview::Confirmed, None)
        }
    }

    /// These options with `refs` (checked `ref:` annotations from `context::code_ref`) for the
    /// finding they create (`note --ref`, MCP `log_finding.refs`).
    pub(crate) fn with_code_refs(self, refs: Vec<String>) -> Self {
        Self {
            code_refs: refs,
            ..self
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

/// Where a capture was made. Written next to anything saved after a failure so that opening it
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
    /// When the capture was made. Saved so `retry` resolves "tomorrow" from that moment.
    pub captured_at: DateTime<FixedOffset>,
}

impl CaptureOrigin {
    /// Metadata for a capture saved at `stage` (e.g. `asr`, `commit`, `commit_partial`).
    pub fn failed_meta(&self, stage: CaptureStage) -> FailedCaptureMeta {
        FailedCaptureMeta {
            project: self.project.clone(),
            cwd: self.cwd.clone(),
            stage,
            created_at: Utc::now(),
            instructions: self.instructions.clone(),
            meeting_id: self.meeting_id.clone(),
            source_annotation: None,
            clipboard: None,
            captured_at: Some(self.captured_at),
            kind: CaptureKind::Tasks,
        }
    }

    /// [`Self::failed_meta`] for a capture kept before its commit, with its `--clipboard` text,
    /// which `retry` shows in Review and attaches to the new tasks.
    pub(crate) fn failed_meta_with_clipboard(
        &self,
        stage: CaptureStage,
        clipboard: Option<&str>,
    ) -> FailedCaptureMeta {
        FailedCaptureMeta {
            clipboard: clipboard.map(ToString::to_string),
            ..self.failed_meta(stage)
        }
    }
}

/// What happened to the part of a capture that was not committed.
#[derive(Debug)]
pub enum SavedRemainder {
    /// Waits in `taskvoice inbox` at this path.
    Saved(PathBuf),
    /// Saving failed; the remainder exists only in the error message.
    SaveFailed(std::io::Error),
    /// The caller asked for nothing to be saved (it still holds its own copy).
    NotRequested,
}

/// A capture commit that did not complete: what reached Taskwarrior and where the rest went.
#[derive(Debug)]
pub struct CaptureCommitFailure {
    /// The items committed before the failure, exactly as recorded in undo history. `None` when
    /// nothing was committed.
    pub committed: Option<Box<UndoBatch>>,
    /// The items that did not reach Taskwarrior, in commit order (the rejected one first). The
    /// item with an unknown outcome is in `uncertain_write` instead.
    pub not_committed: Vec<StructuredItem>,
    /// The write with an unknown outcome: it may already have taken effect, so never replay it
    /// automatically.
    pub uncertain_write: Option<Box<UncertainWrite>>,
    /// Set when the committed part could not be written to undo history.
    pub history_warning: Option<String>,
    /// Why Taskwarrior failed. Never empty. Taskwarrior's own words: they can name an existing
    /// task, so they go to the terminal, `--json` and notifications, never to `worker.log`.
    pub reason: String,
    pub remainder: SavedRemainder,
    /// The error of a commit that wrote nothing, for [`Self::log_summary`].
    total_failure: Option<Box<TaskwarriorError>>,
}

/// A write whose outcome is unknown: it may or may not have reached Taskwarrior.
#[derive(Debug)]
pub struct UncertainWrite {
    pub item: StructuredItem,
    /// Where the item was saved for inspection (`failed/*.items.json.uncertain`), unless that
    /// failed.
    pub evidence: Option<PathBuf>,
}

impl CaptureCommitFailure {
    /// An external write may already have taken effect (see [`Self::uncertain_write`]).
    pub fn uncertain(&self) -> bool {
        self.uncertain_write.is_some()
    }

    /// How many items were not committed (the uncertain one is not counted).
    pub fn uncommitted(&self) -> usize {
        self.not_committed.len()
    }

    /// A replay of the original could duplicate a completed task. Keep that
    /// input outside the queue if we cannot account for every operation.
    pub(crate) fn needs_reconciliation(&self) -> bool {
        self.uncertain() || (self.committed.is_some() && self.saved_path().is_none())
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

    /// `commit_uncertain` when a write has an unknown outcome, `commit_partial` when some items
    /// were committed, else `commit` (the `stage` of the `--json` failure document).
    pub fn stage(&self) -> &'static str {
        if self.uncertain() {
            "commit_uncertain"
        } else if self.committed.is_some() {
            "commit_partial"
        } else {
            "commit"
        }
    }

    /// The `error` object of the `--json` failure document (see [`failure_document`]).
    pub fn error_json(&self) -> Value {
        FailureDetails {
            stage: self.stage(),
            reason: self.to_string(),
            not_committed: &self.not_committed,
            uncertain: self
                .uncertain_write
                .as_deref()
                .map_or(&[], |write| std::slice::from_ref(&write.item)),
            saved_for_retry: self.saved_path(),
            check: self
                .uncertain_write
                .as_deref()
                .and_then(|write| write.evidence.as_deref()),
        }
        .to_json()
    }

    /// The single JSON document a `--json` capture prints when its commit fails: the receipt of
    /// what was committed (empty when nothing was) plus the `error` object.
    pub fn receipt_json(&self, project: Option<&str>) -> serde_json::Result<Value> {
        failure_document(self.committed.as_deref(), project, self.error_json())
    }

    /// One line for `worker.log`: stage, counts, exit code and paths, never task text. Unlike
    /// [`Self::reason`] it does not quote Taskwarrior, which can name the task it refused to
    /// change (and hooks can print anything).
    pub(crate) fn log_summary(&self) -> String {
        let committed = self.committed_items().len();
        let unknown = usize::from(self.uncertain_write.is_some());
        let total = committed + self.not_committed.len() + unknown;
        let cause = match &self.total_failure {
            Some(err) => err.log_summary(),
            None if self.uncertain() => "the outcome of a Taskwarrior write is unknown".into(),
            None => format!("Taskwarrior refused item {} of {total}", committed + 1),
        };
        let mut line = format!(
            "{}: {committed} of {total} item(s) committed; {cause}",
            self.stage()
        );
        if let Some(write) = self.uncertain_write.as_deref() {
            match &write.evidence {
                Some(path) => line.push_str(&format!(
                    "; 1 write has an unknown outcome, details at {}",
                    path.display()
                )),
                None => line.push_str("; 1 write has an unknown outcome, details not saved"),
            }
        }
        match &self.remainder {
            SavedRemainder::Saved(path) => line.push_str(&format!(
                "; saved for `taskvoice retry` at {}",
                path.display()
            )),
            SavedRemainder::SaveFailed(err) => line.push_str(&format!(
                "; could NOT be saved for `taskvoice retry` ({})",
                err.kind()
            )),
            SavedRemainder::NotRequested => {}
        }
        if self.history_warning.is_some() {
            line.push_str("; undo history was not written");
        }
        line
    }
}

/// What a failed capture commit means for the capture's own copy: the in-flight recording, or
/// the saved input `retry` claimed. One decision shared by every caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OriginalAfterFailure {
    /// A write may have taken effect and the rest cannot be accounted for: keep the original out
    /// of the retry queue, for a manual check against Taskwarrior.
    Reconcile,
    /// What was not committed is saved for `retry`, so the original is no longer needed.
    Superseded,
    /// Nothing was committed and nothing was saved: the original goes back to `retry`.
    Keep,
}

impl CaptureCommitFailure {
    pub(crate) fn original_after_failure(&self) -> OriginalAfterFailure {
        if self.needs_reconciliation() {
            OriginalAfterFailure::Reconcile
        } else if self.saved_path().is_some() {
            OriginalAfterFailure::Superseded
        } else {
            OriginalAfterFailure::Keep
        }
    }
}

/// A capture's own copy, which [`resolve_after_commit`] retires or keeps once its commit ran.
pub(crate) enum Original<'a> {
    /// A new capture's in-flight recording or transcript; `None` when it has none (typed text, a
    /// file, or a copy that could not be made).
    InFlight(Option<InFlightCapture>),
    /// A saved capture that `retry` claimed before writing.
    Claimed(RetryClaim<'a>),
    /// A meeting session, which is its own copy: `meeting reprocess` proposes its tasks again.
    Session,
}

/// What [`resolve_after_commit`] did with a capture's own copy.
#[derive(Debug)]
pub(crate) enum OriginalFate {
    /// Not needed any more: everything was committed, or what was not is saved for `retry`.
    Retired,
    /// A write may have taken effect: kept out of the retry queue for a check against
    /// Taskwarrior (an in-flight copy keeps its commit marker, a claim stays `.committing`).
    HeldForCheck,
    /// Nothing was written: back in the retry queue, moved into `failed/` at stage `commit`
    /// (`Some`), or where `retry` found it (`None`).
    Requeued(Option<FailedCapture>),
    /// Nothing was written, but the copy could not be put back in the retry queue.
    NotRequeued(std::io::Error),
    /// There is no copy to keep or retire, or it is the meeting session.
    Untouched,
}

/// The outcome of [`resolve_after_commit`].
#[derive(Debug)]
pub(crate) struct AfterCommit {
    pub(crate) fate: OriginalFate,
    /// Problems retiring the copy (it could not be deleted, or a claim not finished), for the
    /// user. They name paths only.
    pub(crate) warnings: Vec<String>,
    /// For a meeting session: part of the capture waits in the retry queue (the failure saved
    /// what was not committed, or the original goes back there).
    pub(crate) pending_retry: bool,
    /// For a meeting session: a write may have taken effect without being recorded, or a claimed
    /// capture could not be put back.
    pub(crate) uncertain: bool,
}

/// After a capture's commit, retire or keep its own copy: the one decision every capture surface
/// shares (interactive capture, `retry`, the hotkey worker and meetings), so a crash or failure
/// never loses words and never queues a write that may already have happened.
///
/// `committed` is the result of [`commit_capture`]. The decision is
/// [`CaptureCommitFailure::original_after_failure`]; a commit that succeeded retires the copy.
pub(crate) fn resolve_after_commit(
    committed: Result<&UndoBatch, &CaptureCommitFailure>,
    original: Original<'_>,
) -> AfterCommit {
    let decision = committed
        .err()
        .map(CaptureCommitFailure::original_after_failure);
    let mut after = AfterCommit {
        fate: OriginalFate::Untouched,
        warnings: Vec::new(),
        pending_retry: committed.is_err_and(|failure| failure.saved_path().is_some()),
        uncertain: committed.is_err_and(CaptureCommitFailure::needs_reconciliation),
    };
    match (decision, original) {
        (_, Original::Session) | (_, Original::InFlight(None)) => {}
        (None | Some(OriginalAfterFailure::Superseded), Original::InFlight(Some(copy))) => {
            let dir = copy.path().to_path_buf();
            after.fate = OriginalFate::Retired;
            if let Err(err) = copy.remove() {
                after.warnings.push(format!(
                    "could not delete the processed copy at {} ({err}). Check the processing directory",
                    dir.display()
                ));
            }
        }
        (None | Some(OriginalAfterFailure::Superseded), Original::Claimed(claim)) => {
            after.fate = OriginalFate::Retired;
            if let Err(err) = claim.finish() {
                after.warnings.push(format!(
                    "could not finalize saved capture ({err}). Check the failed directory"
                ));
            }
        }
        (Some(OriginalAfterFailure::Reconcile), Original::InFlight(Some(copy))) => {
            // Dropping it with its commit marker keeps it out of the retry queue.
            drop(copy);
            after.fate = OriginalFate::HeldForCheck;
        }
        (Some(OriginalAfterFailure::Reconcile), Original::Claimed(claim)) => {
            drop(claim);
            after.fate = OriginalFate::HeldForCheck;
            after.warnings.push(
                "Original input retained outside the retry queue. Check Taskwarrior before recovering it manually."
                    .into(),
            );
        }
        (Some(OriginalAfterFailure::Keep), Original::InFlight(Some(copy))) => {
            copy.clear_commit_marker();
            after.pending_retry = true;
            after.fate = match copy.move_to_failed(CaptureStage::Commit) {
                Ok(saved) => OriginalFate::Requeued(Some(saved)),
                Err(err) => OriginalFate::NotRequeued(err),
            };
        }
        (Some(OriginalAfterFailure::Keep), Original::Claimed(claim)) => {
            after.pending_retry = true;
            after.fate = match claim.restore() {
                Ok(()) => OriginalFate::Requeued(None),
                Err(err) => {
                    after.uncertain = true;
                    after.warnings.push(format!(
                        "could not finalize saved capture ({err}). Check the failed directory"
                    ));
                    OriginalFate::NotRequeued(err)
                }
            };
        }
    }
    after
}

/// What a capture that did not complete left behind, for its `--json` failure document.
pub struct FailureDetails<'a> {
    /// `commit`, `commit_partial`, `commit_uncertain` or `llm`.
    pub stage: &'a str,
    /// Why it failed, including where the rest went. Never empty.
    pub reason: String,
    /// Items that were not written.
    pub not_committed: &'a [StructuredItem],
    /// Items written with an unknown outcome: check Taskwarrior before repeating them.
    pub uncertain: &'a [StructuredItem],
    /// The saved capture `taskvoice inbox` opens, if anything was saved.
    pub saved_for_retry: Option<&'a Path>,
    /// Evidence to compare with Taskwarrior before recovering anything by hand.
    pub check: Option<&'a Path>,
}

impl FailureDetails<'_> {
    pub fn to_json(&self) -> Value {
        // Kept as it was for scripts; `retry` takes the same captures as `inbox`.
        let retry_command = self
            .saved_for_retry
            .and_then(Path::file_name)
            .map(|name| format!("taskvoice retry {}", name.to_string_lossy()));
        json!({
            "stage": self.stage,
            "reason": non_empty_reason(&self.reason),
            "not_committed": self.not_committed,
            "uncertain": self.uncertain,
            "saved_for_retry": self.saved_for_retry,
            "retry_command": retry_command,
            "check": self.check,
        })
    }
}

/// The receipt fields of `committed` (`batch_id`, `project`, `items`, `undo_available`; an
/// empty receipt for `project` when nothing was committed) with `error` added beside them.
pub fn failure_document(
    committed: Option<&UndoBatch>,
    project: Option<&str>,
    error: Value,
) -> serde_json::Result<Value> {
    let mut doc = match committed {
        Some(batch) => batch.receipt_json()?,
        None => json!({
            "batch_id": null,
            "project": project,
            "items": [],
            "undo_available": false,
        }),
    };
    doc["error"] = error;
    Ok(doc)
}

/// Where the words of a capture the language model could not structure went.
#[derive(Debug)]
pub enum KeptWords {
    /// Waits in `taskvoice inbox` at this path.
    Saved(PathBuf),
    /// The capture came from the retry queue and is still there, at this path.
    StillQueued(PathBuf),
    /// The capture came from the inbox and is still there, at this path.
    StillInInbox(PathBuf),
    /// They could not be kept, for this reason.
    NotKept(String),
    /// A meeting keeps its transcript in its session, with this ID, for `meeting reprocess`.
    Meeting(String),
}

/// An unattended capture (`--yes` or the hotkey) whose words the language model
/// could not structure waits in `taskvoice inbox` instead of becoming a raw-text task. This
/// also covers a model that answers but whose reply is still unusable after the repair request:
/// unattended commits hold only model-structured or human-confirmed items. `--allow-fallback`
/// restores the raw-text task.
///
/// The model error is the [`std::error::Error::source`], so the CLI shows its hint.
#[derive(Debug)]
pub struct ModelUnavailable {
    pub error: LlmError,
    pub kept: KeptWords,
}

impl ModelUnavailable {
    /// The capture `taskvoice inbox` opens, if it was kept.
    pub fn saved_path(&self) -> Option<&Path> {
        match &self.kept {
            KeptWords::Saved(path)
            | KeptWords::StillQueued(path)
            | KeptWords::StillInInbox(path) => Some(path),
            KeptWords::NotKept(_) | KeptWords::Meeting(_) => None,
        }
    }

    /// The `error` object of the `--json` failure document, at stage `llm`. For a meeting,
    /// `retry_command` is its `meeting reprocess` command.
    pub fn error_json(&self) -> Value {
        let mut error = FailureDetails {
            stage: "llm",
            reason: self.error.to_string(),
            not_committed: &[],
            uncertain: &[],
            saved_for_retry: self.saved_path(),
            check: None,
        }
        .to_json();
        if let KeptWords::Meeting(id) = &self.kept {
            error["retry_command"] = json!(format!("taskvoice meeting reprocess {id}"));
        }
        error
    }

    /// The single `--json` document: an empty receipt for `project` plus the `error` object.
    pub fn receipt_json(&self, project: Option<&str>) -> serde_json::Result<Value> {
        failure_document(None, project, self.error_json())
    }
}

impl ModelUnavailable {
    /// What a notification (the hotkey) says: first that the words are safe and what opens them,
    /// then what happened. Never a path or an address.
    pub fn notice_body(&self) -> String {
        let brief = self.error.brief();
        match &self.kept {
            KeptWords::Saved(_) | KeptWords::StillQueued(_) | KeptWords::StillInInbox(_) => {
                format!("Your words are kept: `taskvoice inbox` opens them. {brief}.")
            }
            KeptWords::Meeting(id) => format!(
                "The transcript is saved: `taskvoice meeting reprocess {id}` tries again. {brief}."
            ),
            KeptWords::NotKept(_) => {
                format!("Your words could NOT be kept: `taskvoice doctor` shows why. {brief}.")
            }
        }
    }

    fn headline(&self) -> String {
        format!(
            "{}, so nothing was written to Taskwarrior.",
            self.error.summary()
        )
    }
}

/// How every capture surface (an interactive `--yes` capture, `inbox`, the hotkey) says that the
/// words wait.
const WORDS_KEPT: &str = "Your words are kept";

impl fmt::Display for ModelUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ", self.headline())?;
        // What opens the words again: with a model that did answer there is nothing to wait for.
        let answered = matches!(self.error, LlmError::NothingToSave);
        let open = |path: &Path| match (inbox_command(path), answered) {
            (command, true) => format!("`{command}` opens them"),
            (command, false) => format!("run `{command}` once the model works"),
        };
        const AS_ONE_TASK: &str =
            "With `--yes --allow-fallback` it saves them as one task, word for word";
        match &self.kept {
            KeptWords::Saved(path) => write!(
                f,
                "{WORDS_KEPT} at {}: {}. {AS_ONE_TASK}",
                path.display(),
                open(path)
            ),
            KeptWords::StillQueued(path) => write!(
                f,
                "{WORDS_KEPT} in the inbox at {}: {}. {AS_ONE_TASK}",
                path.display(),
                open(path)
            ),
            KeptWords::StillInInbox(path) => write!(
                f,
                "{WORDS_KEPT} in the inbox at {}: {}",
                path.display(),
                open(path)
            ),
            KeptWords::NotKept(why) => write!(f, "Your words could NOT be kept ({why})"),
            KeptWords::Meeting(id) => write!(
                f,
                "The meeting has no summary; its transcript and note are saved: run `taskvoice meeting reprocess {id}` once the model works, or add `--allow-fallback` to accept the note without a summary"
            ),
        }
    }
}

impl std::error::Error for ModelUnavailable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// Taskwarrior can fail without a word on stderr; never show an empty reason.
fn non_empty_reason(reason: &str) -> String {
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        "Taskwarrior gave no reason".to_string()
    } else if let Some(head) = trimmed.strip_suffix(':') {
        format!("{head}: Taskwarrior gave no reason")
    } else {
        trimmed.to_string()
    }
}

impl fmt::Display for CaptureCommitFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.uncommitted();
        let reason = non_empty_reason(&self.reason);
        if self.uncertain() {
            write!(
                f,
                "{} confirmed, one Taskwarrior write has an unknown outcome ({reason}). Check Taskwarrior before repeating it",
                self.committed_items().len(),
            )?;
            match &self.remainder {
                SavedRemainder::Saved(path) => write!(
                    f,
                    ". Only the {} are available for retry at {}",
                    count_noun(n, "unattempted item", "unattempted items"),
                    path.display()
                )?,
                SavedRemainder::SaveFailed(err) => write!(
                    f,
                    ". Could not preserve {}: {err}",
                    count_noun(n, "unattempted item", "unattempted items")
                )?,
                SavedRemainder::NotRequested => {}
            }
        } else if self.committed.is_some() {
            write!(
                f,
                "committed {}, {n} remaining failed: {reason}",
                count_noun(self.committed_items().len(), "item", "items"),
            )?;
            match &self.remainder {
                SavedRemainder::Saved(path) => write!(
                    f,
                    "; the {} {} saved to {} (run `{}` to save only those)",
                    count_noun(n, "uncommitted item", "uncommitted items"),
                    if n == 1 { "was" } else { "were" },
                    path.display(),
                    inbox_command(path)
                )?,
                SavedRemainder::SaveFailed(err) => write!(
                    f,
                    "; the {} could NOT be saved: {err}",
                    count_noun(n, "uncommitted item", "uncommitted items")
                )?,
                SavedRemainder::NotRequested => {}
            }
        } else {
            write!(f, "failed to commit items to Taskwarrior: {reason}")?;
            match &self.remainder {
                SavedRemainder::Saved(path) => {
                    let kind = if path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.ends_with(".items.json"))
                    {
                        "reviewed items"
                    } else {
                        "transcript"
                    };
                    write!(
                        f,
                        "; {kind} preserved at {} (recover with `{}`)",
                        path.display(),
                        inbox_command(path)
                    )?
                }
                SavedRemainder::SaveFailed(err) => {
                    write!(f, "; the capture could NOT be saved: {err}")?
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

/// What [`commit_capture_saving`] keeps for `taskvoice inbox` when nothing could be committed.
#[derive(Debug, Clone, Copy)]
pub(crate) enum SaveOnTotalFailure<'a> {
    /// Nothing: the caller keeps its own copy (the capture being retried, a meeting session).
    Nothing,
    /// The words, which `retry` structures again.
    Transcript(&'a str),
    /// The items as reviewed, which `retry` reopens in Review with every edit, with the transcript
    /// they were made from (annotated on their tasks as it would have been).
    ReviewedItems { transcript: Option<&'a str> },
}

/// Commit `items` and record them for `taskvoice undo`. On failure, save what remains for
/// `taskvoice inbox`: the uncommitted items after a partial commit, or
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
    let save = transcript_on_total_failure.map_or(SaveOnTotalFailure::Nothing, |text| {
        SaveOnTotalFailure::Transcript(text)
    });
    commit_capture_saving(tw, state_dir, items, opts, source, origin, save)
}

/// [`commit_capture`], choosing what to keep when nothing could be committed (`save`).
pub(crate) fn commit_capture_saving(
    tw: &TaskwarriorClient,
    state_dir: &Path,
    items: &[StructuredItem],
    opts: &CommitOptions,
    source: &str,
    origin: &CaptureOrigin,
    save: SaveOnTotalFailure<'_>,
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
            let mut evidence_item = (*uncertain).clone();
            if matches!(evidence_item.kind, ItemKind::Todo | ItemKind::Finding) {
                // The file is read by a person later, without the capture's own project.
                evidence_item.project = evidence_item.project.or(opts.default_project.clone());
            }
            let (evidence, note) = match crate::recovery::save_uncertain(state_dir, evidence_item) {
                Ok(path) => {
                    let note = format!("check {}", path.display());
                    (Some(path), note)
                }
                Err(err) => (None, format!("could not save the uncertain item: {err}")),
            };
            let remainder = if remaining.is_empty() {
                SavedRemainder::NotRequested
            } else {
                save_remaining(state_dir, &remaining, opts, origin)
            };
            Err(CaptureCommitFailure {
                committed: committed_batch,
                not_committed: remaining,
                uncertain_write: Some(Box::new(UncertainWrite {
                    item: *uncertain,
                    evidence,
                })),
                history_warning,
                reason: format!("{}, {note}", non_empty_reason(&reason)),
                remainder,
                total_failure: None,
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
                committed: Some(committed_batch),
                not_committed: remaining,
                uncertain_write: None,
                history_warning,
                reason: non_empty_reason(&reason),
                remainder,
                total_failure: None,
            })
        }
        Err(err) => {
            let meta = FailedCaptureMeta {
                source_annotation: opts.source_annotation.clone(),
                ..origin.failed_meta(CaptureStage::Commit)
            };
            let saved = match save {
                SaveOnTotalFailure::Nothing => None,
                SaveOnTotalFailure::Transcript(text) => Some(save_failed_transcript_with_meta(
                    state_dir,
                    text,
                    Some(&meta),
                )),
                SaveOnTotalFailure::ReviewedItems { transcript } => Some(save_reviewed_items(
                    state_dir,
                    items,
                    transcript,
                    Some(&meta),
                )),
            };
            let remainder = match saved {
                Some(Ok(path)) => SavedRemainder::Saved(path),
                Some(Err(err)) => SavedRemainder::SaveFailed(err),
                None => SavedRemainder::NotRequested,
            };
            Err(CaptureCommitFailure {
                committed: None,
                not_committed: items.to_vec(),
                uncertain_write: None,
                history_warning: None,
                reason: non_empty_reason(&err.to_string()),
                remainder,
                total_failure: Some(Box::new(err)),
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
        ..origin.failed_meta(CaptureStage::CommitPartial)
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

    #[test]
    fn a_notification_says_first_where_the_words_are_and_names_no_path() {
        let failure = |kept| ModelUnavailable {
            error: LlmError::Unauthorized {
                hint: "set KEY".into(),
            },
            kept,
        };
        let saved = failure(KeptWords::Saved(PathBuf::from("/state/failed/a.txt")));
        assert_eq!(
            saved.notice_body(),
            "Your words are kept: `taskvoice inbox` opens them. The language model rejected the API key."
        );
        // The terminal has room for the file itself.
        let terminal = saved.to_string();
        assert!(
            terminal.contains(
                "at /state/failed/a.txt: run `taskvoice inbox a.txt` once the model works"
            ),
            "{terminal}"
        );
        let lost = failure(KeptWords::NotKept("disk full at /state".into()));
        assert_eq!(
            lost.notice_body(),
            "Your words could NOT be kept: `taskvoice doctor` shows why. The language model rejected the API key."
        );
        assert!(lost.to_string().contains("disk full at /state"), "{lost}");
    }
    use crate::context::ContextSource;
    use crate::domain::ItemKind;
    use crate::recovery::store::{
        FailedCapture, list_failed_captures, read_failed_items, read_failed_meta,
    };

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
            captured_at: DateTime::parse_from_rfc3339("2026-12-10T09:30:00+01:00").unwrap(),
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
            language: None,
            finding_tag: "finding".into(),
            sync_markdown: None,
            sync_markdown_unapproved: false,
            meetings_dir: None,
            git_ref: crate::context::GitRef::known("main@abc1234"),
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
        assert_eq!(failure.uncommitted(), 1);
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
        assert_eq!(meta.captured_at, Some(origin(tmp.path()).captured_at));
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
        let script = tmp.path().join("task-failing");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nexport TASKRC=\"{}\" TASKDATA=\"{}\"\ninput=''\nfor arg in \"$@\"; do [ \"$arg\" = import ] && input=$(cat); done\ncase \"$input $*\" in\n  *\"{needle}\"*) echo \"simulated failure\" >&2; exit 1 ;;\nesac\nif [ -n \"$input\" ]; then printf '%s' \"$input\" | task \"$@\"; exit $?; fi\nexec task \"$@\"\n",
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
        assert_eq!(failure.uncommitted(), 2);

        let saved = failure.saved_path().expect("remainder saved").to_path_buf();
        assert_eq!(
            list_failed_captures(&state),
            [FailedCapture::Items(saved.clone())]
        );
        assert_eq!(read_failed_items(&saved).unwrap(), &items[1..]);
        let meta = read_failed_meta(&saved).unwrap();
        assert_eq!(meta.stage, "commit_partial");
        assert_eq!(
            meta.captured_at.map(|t| t.to_rfc3339()).as_deref(),
            Some("2026-12-10T09:30:00+01:00"),
            "the remainder keeps the original capture time"
        );
        let msg = failure.to_string();
        assert!(
            msg.contains("committed 1 item, 2 remaining failed"),
            "{msg}"
        );
        assert!(msg.contains("simulated failure"), "{msg}");
        // The worker log gets the facts only: no task text, no Taskwarrior message.
        assert_eq!(
            failure.log_summary(),
            format!(
                "commit_partial: 1 of 3 item(s) committed; Taskwarrior refused item 2 of 3; saved for `taskvoice retry` at {}",
                saved.display()
            )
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
            msg.contains("the 2 uncommitted items could NOT be saved"),
            "{msg}"
        );
    }

    fn failure(remainder: SavedRemainder, uncertain: bool) -> CaptureCommitFailure {
        CaptureCommitFailure {
            committed: None,
            not_committed: vec![todo("Email the reviewers")],
            uncertain_write: uncertain.then(|| {
                Box::new(UncertainWrite {
                    item: todo("Book the train"),
                    evidence: None,
                })
            }),
            history_warning: None,
            reason: "refused".into(),
            remainder,
            total_failure: None,
        }
    }

    fn empty_batch() -> UndoBatch {
        UndoBatch {
            batch_id: "b1".into(),
            timestamp: Utc::now(),
            source: Some("voice".into()),
            project: None,
            finding_tag: "finding".into(),
            items: Vec::new(),
        }
    }

    fn in_flight(state: &Path) -> InFlightCapture {
        let copy = InFlightCapture::begin_with_audio(
            state,
            b"RIFF",
            &origin(state).failed_meta(CaptureStage::Processing),
        )
        .unwrap();
        copy.save_transcript("Email the reviewers").unwrap();
        copy.begin_commit().unwrap();
        copy
    }

    /// The one post-commit decision, for each kind of original: what happens to the copy, the
    /// queue and what a meeting session records.
    #[test]
    fn resolve_after_commit_retires_or_keeps_each_kind_of_original() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path();
        let saved = SavedRemainder::Saved(state.join("rest.items.json"));
        let nothing_saved = || SavedRemainder::SaveFailed(std::io::Error::other("disk full"));

        // Committed: the in-flight copy is deleted and a meeting has nothing pending.
        let copy = in_flight(state);
        let dir = copy.path().to_path_buf();
        let after = resolve_after_commit(Ok(&empty_batch()), Original::InFlight(Some(copy)));
        assert!(matches!(after.fate, OriginalFate::Retired), "{after:?}");
        assert!(!dir.exists());
        assert!(!after.pending_retry && !after.uncertain && after.warnings.is_empty());

        // Nothing written, nothing saved: the copy goes back to the queue at stage `commit`
        // without its commit marker, so `retry` does not warn of an uncertain write.
        let after = resolve_after_commit(
            Err(&failure(nothing_saved(), false)),
            Original::InFlight(Some(in_flight(state))),
        );
        let OriginalFate::Requeued(Some(FailedCapture::Transcript(path))) = &after.fate else {
            panic!("{after:?}")
        };
        assert_eq!(read_failed_meta(path).unwrap().stage, "commit");
        assert!(after.pending_retry && !after.uncertain);
        assert_eq!(list_failed_captures(state).len(), 1);
        crate::recovery::store::remove_failed_capture(path);

        // A write may have happened: the copy stays in flight with its marker, out of the queue.
        let copy = in_flight(state);
        let dir = copy.path().to_path_buf();
        let after = resolve_after_commit(
            Err(&failure(nothing_saved(), true)),
            Original::InFlight(Some(copy)),
        );
        assert!(
            matches!(after.fate, OriginalFate::HeldForCheck),
            "{after:?}"
        );
        assert!(dir.join("commit-started").exists());
        assert!(list_failed_captures(state).is_empty());
        assert!(after.uncertain && !after.pending_retry);

        // A meeting session is its own copy: only the flags change.
        let after = resolve_after_commit(Err(&failure(saved, false)), Original::Session);
        assert!(matches!(after.fate, OriginalFate::Untouched), "{after:?}");
        assert!(after.pending_retry && !after.uncertain);
        let after = resolve_after_commit(
            Err(&failure(SavedRemainder::NotRequested, false)),
            Original::Session,
        );
        assert!(!after.pending_retry && !after.uncertain);
        let after = resolve_after_commit(
            Err(&failure(SavedRemainder::NotRequested, true)),
            Original::Session,
        );
        assert!(!after.pending_retry && after.uncertain);
    }

    #[test]
    fn resolve_after_commit_finishes_restores_or_holds_a_claimed_capture() {
        let tmp = TempDir::new().unwrap();
        let state = tmp.path();
        let save = || {
            crate::recovery::store::save_failed_transcript_with_meta(
                state,
                "Email the reviewers",
                Some(&origin(state).failed_meta(CaptureStage::Commit)),
            )
            .unwrap()
        };
        let nothing_saved = || SavedRemainder::SaveFailed(std::io::Error::other("disk full"));

        // Committed: the claim and its sidecar are gone.
        let path = save();
        let claim = RetryClaim::begin(&path).unwrap();
        let after = resolve_after_commit(Ok(&empty_batch()), Original::Claimed(claim));
        assert!(matches!(after.fate, OriginalFate::Retired), "{after:?}");
        assert!(fs::read_dir(state.join("failed")).unwrap().next().is_none());

        // Nothing written: back in the queue, and a meeting keeps waiting for `retry`.
        let path = save();
        let claim = RetryClaim::begin(&path).unwrap();
        let after = resolve_after_commit(
            Err(&failure(nothing_saved(), false)),
            Original::Claimed(claim),
        );
        assert!(
            matches!(after.fate, OriginalFate::Requeued(None)),
            "{after:?}"
        );
        assert!(path.exists());
        assert!(after.pending_retry && !after.uncertain);

        // It cannot be put back: a meeting is marked for a check, and the user is told.
        let claim = RetryClaim::begin(&path).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("blocker"), "").unwrap();
        let after = resolve_after_commit(
            Err(&failure(nothing_saved(), false)),
            Original::Claimed(claim),
        );
        assert!(
            matches!(after.fate, OriginalFate::NotRequeued(_)),
            "{after:?}"
        );
        assert!(after.pending_retry && after.uncertain);
        assert!(after.warnings[0].contains("could not finalize saved capture"));
        fs::remove_dir_all(&path).unwrap();
        for entry in fs::read_dir(state.join("failed")).unwrap() {
            let entry = entry.unwrap().path();
            if entry.is_file() {
                fs::remove_file(entry).unwrap();
            }
        }

        // A write may have happened: the claim stays `.committing`, outside the queue.
        let path = save();
        let claim = RetryClaim::begin(&path).unwrap();
        let after = resolve_after_commit(
            Err(&failure(nothing_saved(), true)),
            Original::Claimed(claim),
        );
        assert!(
            matches!(after.fate, OriginalFate::HeldForCheck),
            "{after:?}"
        );
        assert!(!path.exists());
        assert_eq!(crate::recovery::pending_checks(state).len(), 1);
        assert!(after.uncertain && !after.pending_retry);
        assert!(after.warnings[0].contains("outside the retry queue"));
    }
}
