//! The inbox: every capture that waits for a person, and `taskvoice inbox`, which lists and
//! numbers them and opens one at a time in Review.
//!
//! Two kinds wait (see [`WaitingCapture`]): captures queued for Review instead of written to
//! Taskwarrior, which this module writes and opens, and captures saved after a failure, which
//! [`super::retry`] replays.
//!
//! Producers call [`queue`] (the hotkey in inbox mode) or [`stage`] (`taskvoice import`, which
//! publishes an entry once its ledger records the file); another source adds an
//! [`InboxSource`] variant and calls them too. Entries live in
//! the retry store (see [`crate::recovery::inbox`]): opening one takes `retry.lock`, so two
//! inboxes (or an inbox and a retry) never open the same entry, and claims it before the first
//! write like `retry`, so a crash after the commit leaves a pending check, never a second
//! commit.
//!
//! A number stands for a capture only in the list it was read from ([`Pick`]): opening one shows
//! its words, and discarding one by number asks first.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail};
use chrono::{DateTime, Local};
use serde_json::json;

use super::capture::run_text_string_flow;
use super::commit::CaptureSource;
use super::retry::{
    discard_failed_capture, is_saved_question, load_retry_meta, lock_waiting_captures, newer_kind,
    prepare_retry, replay_failed_capture, retry_scope, run_saved_items_flow,
};
use super::review::left_out_lines;
use super::workspace::pin_resolvable_targets;
use super::{CaptureOutput, CaptureRequest, ConfirmationRequired, FlowOutcome};
use crate::capture_commit::CaptureOrigin;
use crate::cli::InboxArgs;
use crate::domain::{LeftOut, StructuredItem, TwTask};
use crate::recovery::inbox::{
    InboxPayload, InboxReadError, InboxSource, SOURCE_NOTE, TargetState, entry_name, read_entry,
    save_entry, stage_entry,
};
use crate::recovery::store::{
    CaptureStage, FailedCapture, FailedCaptureMeta, FailedItemsPayload, delete_failed_capture,
    failed_capture_preview, load_metadata, meta_path_for, metadata_error, read_failed_items,
    saved_capture_time, words_preview,
};
use crate::recovery::{WaitingCapture, inbox_command, waiting_captures};
use crate::state::format::NewerFormat;
use crate::taskwarrior::TaskwarriorClient;
use crate::ui::views::{
    InboxOrigin, InboxRow, InboxText, RenderEnv, render_inbox_entry, render_inbox_list,
};
use crate::ui::{UiContext, sanitize_display_text, style, wrap_for_stderr};

/// A capture to queue for Review.
pub(crate) struct QueueRequest<'a> {
    pub(crate) state_dir: &'a Path,
    /// Where and when it was made: restored when the entry is opened.
    pub(crate) origin: &'a CaptureOrigin,
    pub(crate) source: InboxSource,
    pub(crate) transcript: &'a str,
    /// What the model proposed; `None` when it could not structure the words (or was not asked),
    /// so opening the entry structures them first.
    pub(crate) items: Option<Vec<StructuredItem>>,
    /// What else it proposed and cannot be saved, shown when the entry is opened.
    pub(crate) left_out: Vec<LeftOut>,
    /// The open tasks the proposals were made against: their targets are pinned to UUIDs and
    /// their state noted, so opening the entry can say what changed since.
    pub(crate) open_tasks: &'a [TwTask],
    /// The file an import took the words from (its name only).
    pub(crate) source_file: Option<String>,
}

impl QueueRequest<'_> {
    fn into_entry(self) -> (InboxPayload, FailedCaptureMeta) {
        let mut items = self.items;
        let mut targets = Vec::new();
        if let Some(items) = items.as_mut() {
            // A working ID changes when other tasks are added or completed; the UUID does not.
            pin_resolvable_targets(items, self.open_tasks);
            for item in items.iter().filter(|item| !item.kind.creates_task()) {
                let Some(task) = item.target.as_deref().and_then(|uuid| {
                    self.open_tasks
                        .iter()
                        .find(|task| task.uuid.eq_ignore_ascii_case(uuid))
                }) else {
                    continue;
                };
                if !targets.iter().any(|t: &TargetState| t.uuid == task.uuid) {
                    targets.push(TargetState {
                        uuid: task.uuid.clone(),
                        id: task.id.filter(|&id| id > 0),
                        modified: task.modified.clone(),
                    });
                }
            }
        }
        let payload = InboxPayload {
            source: self.source,
            transcript: self.transcript.to_string(),
            items,
            left_out: self.left_out,
            targets,
            source_file: self.source_file,
        };
        let mut meta = self.origin.failed_meta(CaptureStage::Inbox);
        if payload.source == InboxSource::Agent {
            let at = self.origin.captured_at.format("%Y-%m-%d %H:%M");
            meta.source_annotation = Some(format!("{SOURCE_NOTE}{}, {at}", payload.transcript));
        }
        (payload, meta)
    }
}

/// Queue a capture in the inbox. Returns the entry's path.
pub(crate) fn queue(request: QueueRequest<'_>) -> io::Result<PathBuf> {
    let state_dir = request.state_dir;
    let (payload, meta) = request.into_entry();
    save_entry(state_dir, &payload, &meta)
}

/// Write a capture for the inbox without listing it yet (see
/// [`crate::recovery::inbox::publish_staged`]). Returns the staged path.
pub(crate) fn stage(request: QueueRequest<'_>) -> io::Result<PathBuf> {
    let state_dir = request.state_dir;
    let (payload, meta) = request.into_entry();
    stage_entry(state_dir, &payload, &meta)
}

/// Opening a queued capture was refused: it waits to be reviewed, so it needs a terminal and does
/// not take `--yes`.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct InboxNeedsReview(String);

/// The most digits of a number from the list. A longer one, such as `2026` or `20261222`, is the
/// start of a file name.
const LIST_NUMBER_DIGITS: usize = 3;

/// Which waiting capture `taskvoice inbox [N|NAME]` means.
#[derive(Debug)]
enum Pick<'a> {
    Oldest,
    /// The capture with number `n` in the list when the command started. The capture is kept, not
    /// the number: another taskvoice may save or discard captures while this one waits for
    /// `retry.lock`, and the number would then mean a different capture.
    Numbered {
        n: usize,
        capture: WaitingCapture,
    },
    /// A file name or the start of one, which keeps its meaning when the list changes.
    Named(&'a str),
}

impl<'a> Pick<'a> {
    /// Read `[N|NAME]`; call it before waiting for `retry.lock`.
    fn read(state_dir: &Path, given: Option<&'a str>) -> anyhow::Result<Self> {
        let Some(raw) = given.map(str::trim).filter(|raw| !raw.is_empty()) else {
            return Ok(Self::Oldest);
        };
        let is_number =
            raw.len() <= LIST_NUMBER_DIGITS && raw.bytes().all(|byte| byte.is_ascii_digit());
        let Some(n) = is_number.then(|| raw.parse().ok()).flatten() else {
            return Ok(Self::Named(raw));
        };
        let mut captures = waiting_captures(state_dir);
        if n == 0 || n > captures.len() {
            return Err(match captures.len() {
                0 => anyhow!("there is no capture {n}: the inbox is empty"),
                1 => anyhow!("there is no capture {n}: only 1 waits (`taskvoice inbox --list`)"),
                waiting => anyhow!(
                    "there is no capture {n}: {waiting} wait (`taskvoice inbox --list` numbers them)"
                ),
            });
        }
        Ok(Self::Numbered {
            n,
            capture: captures.swap_remove(n - 1),
        })
    }

    /// The capture it means, checked against what waits now: call it holding `retry.lock`, under
    /// which the capture is then claimed or deleted. `None` when nothing waits.
    fn find(&self, state_dir: &Path) -> anyhow::Result<Option<WaitingCapture>> {
        let captures = waiting_captures(state_dir);
        let raw = match self {
            Self::Oldest => return Ok(captures.into_iter().next()),
            Self::Numbered { capture, .. } if captures.contains(capture) => {
                return Ok(Some(capture.clone()));
            }
            Self::Numbered { n, .. } => bail!(
                "capture {n} does not wait any more: another taskvoice saved or discarded it meanwhile. `taskvoice inbox --list` shows what waits now"
            ),
            Self::Named(raw) => *raw,
        };
        let mut matches: Vec<WaitingCapture> = captures
            .into_iter()
            .filter(|capture| entry_name(capture.path()).starts_with(raw))
            .collect();
        match matches.len() {
            0 => bail!(
                "no inbox capture matching `{}` (run `taskvoice inbox --list`)",
                sanitize_display_text(raw)
            ),
            1 => Ok(matches.pop()),
            n => bail!(
                "`{}` matches {n} inbox captures; give more of the name, or a number from `taskvoice inbox --list`",
                sanitize_display_text(raw)
            ),
        }
    }
}

/// `taskvoice inbox`: list what waits (`--list`, `--json`), discard one capture (`--drop`), or open
/// one (the oldest, a number from the list, or `NAME`).
pub(crate) async fn run_inbox_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &InboxArgs,
) -> anyhow::Result<()> {
    let CaptureOutput { mode, ui, .. } = output;
    let state_dir = request.state_dir;
    let pick = Pick::read(state_dir, args.name.as_deref())?;
    if args.list || (mode.json && !args.drop && matches!(pick, Pick::Oldest)) {
        return list_inbox(state_dir, output);
    }
    if args.drop {
        return drop_capture(state_dir, &pick, output);
    }
    let _lock = prepare_retry(state_dir, output, false)?;
    let Some(capture) = pick.find(state_dir)? else {
        return say_nothing_waits(ui);
    };
    let outcome = match &capture {
        WaitingCapture::Queued(path) => open_queued(request, output, &capture, path).await?,
        WaitingCapture::Failed(failed) => {
            // `--yes` skips the screen that would show the words, so it takes only what always
            // means the same capture.
            if mode.yes && !matches!(pick, Pick::Named(_)) {
                bail!(
                    "`--yes` saves without Review, so it needs the name of the capture: numbers and the oldest one change. For this one, run `{} --yes`",
                    sanitize_display_text(&inbox_command(capture.path()))
                );
            }
            let meta = load_retry_meta(failed, false, output)?;
            replay_failed_capture(request, output, failed, meta.as_ref(), |project| {
                say_opening(&capture, project, ui);
            })
            .await?
        }
    };
    let waiting = waiting_captures(state_dir).len();
    if outcome == FlowOutcome::Committed && waiting > 0 && !mode.json {
        let more = format!(
            "{} in the inbox (`taskvoice inbox`)",
            crate::ui::count_noun(waiting, "more capture waits", "more captures wait")
        );
        let more = wrap_for_stderr(&more, 2);
        let _ = writeln!(io::stderr().lock(), "  {}", style::muted(ui.color, &more));
    }
    Ok(())
}

/// Open a queued capture in Review, sorting its words into tasks first when that was not done.
async fn open_queued(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    capture: &WaitingCapture,
    path: &Path,
) -> anyhow::Result<FlowOutcome> {
    let CaptureOutput { mode, ui, .. } = output;
    if mode.yes {
        return Err(InboxNeedsReview(format!(
            "this capture was queued for Review, and `--yes` would save it without one: open it without `--yes`, or discard it with `{} --drop`",
            sanitize_display_text(&inbox_command(path))
        ))
        .into());
    }
    if mode.json || !ui.can_prompt {
        return Err(InboxNeedsReview(
            "opening an inbox capture shows it in Review, which needs a terminal: list them with `taskvoice inbox --list` or `--json`".into(),
        )
        .into());
    }
    let meta = load_metadata(&meta_path_for(path)).map_err(metadata_error)?;
    let payload = read_entry(path)?;
    let scope = retry_scope(&request, meta.as_ref());
    say_opening(capture, scope.project, ui);
    let notice = changed_targets_notice(&TaskwarriorClient::default(), &payload.targets)
        .into_iter()
        .chain(left_out_lines(&payload.left_out))
        .reduce(|notice, line| format!("{notice} {line}"));
    let replay_cfg = scope.config(request.cfg);
    let captured_at = saved_capture_time(path, meta.as_ref());
    let replay = scope.request(&request, &replay_cfg, captured_at);
    let source = CaptureSource::Inbox(path);
    let outcome = match payload.items {
        Some(items) => run_saved_items_flow(
            replay,
            output,
            FailedItemsPayload {
                items,
                // An agent's session left no words to quote, only its name.
                transcript: (payload.source != InboxSource::Agent).then_some(payload.transcript),
            },
            source,
            meta.as_ref(),
            notice,
        )?,
        None => run_text_string_flow(replay, output, &payload.transcript, source).await?,
    };
    Ok(outcome)
}

/// Say which capture opens, by its words and where it came from, with the project it is replayed
/// for: a number may mean another capture than the one the user saw in an older list.
fn say_opening(capture: &WaitingCapture, project: Option<&str>, ui: UiContext) {
    let entry = Entry {
        project: project.map(ToString::to_string),
        ..Entry::read(capture)
    };
    let lead = format!("{} Opening ", style::cyan(ui.color, "↻"));
    for line in render_inbox_entry(&entry.row(), &lead, RenderEnv::current(ui)) {
        eprintln!("{line}");
    }
}

fn say_nothing_waits(ui: UiContext) -> anyhow::Result<()> {
    let mut out = io::stdout().lock();
    for line in render_inbox_list(&[], RenderEnv::stdout(ui)) {
        writeln!(out, "{line}")?;
    }
    Ok(())
}

/// The warning shown above the proposals when a task they act on changed since the capture:
/// edited, completed or deleted, or gone. Names tasks by number, never by their text.
fn changed_targets_notice(tw: &TaskwarriorClient, targets: &[TargetState]) -> Option<String> {
    if targets.is_empty() {
        return None;
    }
    let uuids: Vec<String> = targets.iter().map(|t| t.uuid.clone()).collect();
    let Ok(current) = tw.fetch_by_uuids(&uuids) else {
        return Some(
            "could not check whether the tasks these changes act on changed since the capture"
                .into(),
        );
    };
    let changed: Vec<String> = targets
        .iter()
        .filter_map(|target| {
            let now = current.get(&target.uuid.to_ascii_lowercase());
            let label = now
                .and_then(|row| row.task.id.filter(|&id| id > 0))
                .or(target.id)
                .map_or_else(
                    || format!("task {}", target.uuid.get(..8).unwrap_or(&target.uuid)),
                    |id| format!("#{id}"),
                );
            match now {
                None => Some(format!("{label} is gone")),
                Some(row) if row.task.status != "pending" => Some(format!(
                    "{label} is {}",
                    sanitize_display_text(&row.task.status)
                )),
                Some(row) if row.task.modified != target.modified => {
                    Some(format!("{label} was edited"))
                }
                Some(_) => None,
            }
        })
        .collect();
    (!changed.is_empty()).then(|| {
        format!(
            "changed since this was captured: {}. Check before you confirm",
            changed.join(", ")
        )
    })
}

/// `taskvoice inbox --list` / `--json`: captures whose process died are listed too, as `retry
/// --list` does.
fn list_inbox(state_dir: &Path, output: CaptureOutput) -> anyhow::Result<()> {
    let CaptureOutput { mode, ui, .. } = output;
    let _lock = prepare_retry(state_dir, output, true)?;
    let entries: Vec<Entry> = waiting_captures(state_dir)
        .iter()
        .map(Entry::read)
        .collect();
    let mut out = io::stdout().lock();
    if mode.json {
        let rows: Vec<serde_json::Value> = entries.iter().map(Entry::json).collect();
        writeln!(out, "{}", crate::text::to_json_pretty(&rows)?)?;
        return Ok(());
    }
    let rows: Vec<InboxRow<'_>> = entries.iter().map(Entry::row).collect();
    for line in render_inbox_list(&rows, RenderEnv::stdout(ui)) {
        writeln!(out, "{line}")?;
    }
    Ok(())
}

/// A waiting capture as the list shows it: whatever could be read, and why not otherwise.
struct Entry {
    capture: WaitingCapture,
    captured_at: DateTime<Local>,
    project: Option<String>,
    /// Where a queued capture came from; `None` when it cannot be read.
    source: Option<String>,
    source_file: Option<String>,
    /// The step that failed, in words, for a capture saved after a failure.
    step: Option<String>,
    proposals: Option<usize>,
    preview: Option<String>,
    /// What it is, for a capture without words.
    about: Option<&'static str>,
    /// Why it cannot be opened, in full.
    problem: Option<String>,
    /// Whether that is because a newer taskvoice wrote it.
    newer: bool,
}

impl Entry {
    fn read(capture: &WaitingCapture) -> Self {
        let path = capture.path();
        let mut problems: Vec<anyhow::Error> = Vec::new();
        let meta = load_metadata(&meta_path_for(path))
            .map_err(|err| problems.push(metadata_error(err)))
            .ok()
            .flatten();
        let mut entry = Self {
            capture: capture.clone(),
            captured_at: saved_capture_time(path, meta.as_ref()).with_timezone(&Local),
            project: meta.as_ref().and_then(|meta| meta.project.clone()),
            source: None,
            source_file: None,
            step: None,
            proposals: None,
            preview: None,
            about: None,
            problem: None,
            newer: false,
        };
        match capture {
            WaitingCapture::Queued(path) => match read_entry(path) {
                Ok(payload) => {
                    entry.source = Some(payload.source.as_str().to_string());
                    entry.source_file = payload.source_file;
                    entry.proposals = payload.items.as_ref().map(Vec::len);
                    entry.preview = words_preview(&payload.transcript);
                }
                Err(InboxReadError::Newer(newer)) => problems.push(newer.into()),
                Err(err) => problems.push(err.into()),
            },
            WaitingCapture::Failed(failed) => {
                problems.extend(newer_kind(failed, meta.as_ref()).map(anyhow::Error::from));
                entry.step = meta
                    .as_ref()
                    .map(|meta| meta.stage.failed_step().to_string());
                entry.preview = failed_capture_preview(failed);
                match failed {
                    FailedCapture::AudioWav(_) if is_saved_question(failed, meta.as_ref()) => {
                        entry.about = Some("a spoken question");
                    }
                    FailedCapture::AudioWav(_) => entry.about = Some("a recording"),
                    FailedCapture::Transcript(_) => {}
                    FailedCapture::Items(path) => match read_failed_items(path) {
                        Ok(items) => entry.proposals = Some(items.len()),
                        Err(err) => problems.push(anyhow!("it cannot be read ({err})")),
                    },
                }
            }
        }
        entry.newer = problems.iter().any(|err| err.is::<NewerFormat>());
        let problems: Vec<String> = problems.iter().map(ToString::to_string).collect();
        entry.problem = (!problems.is_empty()).then(|| problems.join("; "));
        entry
    }

    fn row(&self) -> InboxRow<'_> {
        InboxRow {
            captured_at: self.captured_at,
            project: self.project.as_deref(),
            origin: match self.capture {
                WaitingCapture::Failed(_) => InboxOrigin::Failed {
                    step: self.step.as_deref().unwrap_or("saved after a failure"),
                },
                WaitingCapture::Queued(_) => InboxOrigin::Queued {
                    source: self.source.as_deref().unwrap_or("unknown"),
                    file: self.source_file.as_deref(),
                },
            },
            proposals: self.proposals,
            text: match (&self.problem, &self.preview) {
                // Opening it says the rest, with the file.
                (Some(_), _) if self.newer => {
                    InboxText::Problem("a newer taskvoice saved this; only that one can open it")
                }
                (Some(_), _) => InboxText::Problem("this capture is damaged and cannot be opened"),
                (None, Some(words)) => InboxText::Words(words),
                (None, None) => InboxText::About(self.about.unwrap_or("no words")),
            },
        }
    }

    fn json(&self) -> serde_json::Value {
        json!({
            "name": entry_name(self.capture.path()),
            "path": self.capture.path(),
            "kind": self.capture.kind(),
            "captured_at": self.captured_at.to_rfc3339(),
            "project": self.project,
            "source": self.source,
            "source_file": self.source_file,
            "step": self.step,
            "proposals": self.proposals,
            "preview": self.preview,
            "error": self.problem,
        })
    }
}

/// `taskvoice inbox [N|NAME] --drop`: delete a waiting capture and its sidecar for good, after
/// [`confirm_drop`].
fn drop_capture(state_dir: &Path, pick: &Pick<'_>, output: CaptureOutput) -> anyhow::Result<()> {
    let CaptureOutput { mode, ui, .. } = output;
    let _lock = lock_waiting_captures(state_dir, output)?;
    let Some(capture) = pick.find(state_dir)? else {
        if !mode.json {
            return say_nothing_waits(ui);
        }
        let nothing = crate::text::to_json_pretty(&json!({ "dropped": null }))?;
        writeln!(io::stdout().lock(), "{nothing}")?;
        return Ok(());
    };
    let entry = Entry::read(&capture);
    if !confirm_drop(&entry, pick, output)? {
        eprintln!(
            "{}",
            style::muted(ui.color, "Kept. It still waits in the inbox.")
        );
        return Ok(());
    }
    if crate::shutdown::termination_requested() {
        return Err(crate::shutdown::stopped_by_signal_error());
    }
    match &capture {
        WaitingCapture::Queued(path) => delete_failed_capture(path)?,
        WaitingCapture::Failed(failed) => {
            let meta = load_retry_meta(failed, true, output)?;
            discard_failed_capture(state_dir, failed, meta.as_ref())?;
        }
    }
    let mut out = io::stdout().lock();
    if mode.json {
        let dropped = json!({ "dropped": capture.path(), "kind": capture.kind() });
        writeln!(out, "{}", crate::text::to_json_pretty(&dropped)?)?;
        return Ok(());
    }
    let lead = format!("{} Discarded ", style::green(ui.stdout_color, "✓"));
    for line in render_inbox_entry(&entry.row(), &lead, RenderEnv::stdout(ui)) {
        writeln!(out, "{line}")?;
    }
    Ok(())
}

/// Whether to discard `entry` for good. A file name always means the same capture, so giving one is
/// the confirmation. Otherwise this shows the words and asks. `--yes` answers only for the oldest
/// queued capture, as it always did: a number may have moved to another capture, and a failed one
/// can be the only copy of a recording.
fn confirm_drop(entry: &Entry, pick: &Pick<'_>, output: CaptureOutput) -> anyhow::Result<bool> {
    let CaptureOutput { mode, ui, .. } = output;
    let command = sanitize_display_text(&inbox_command(entry.capture.path()));
    match pick {
        Pick::Named(_) => return Ok(true),
        Pick::Oldest if matches!(entry.capture, WaitingCapture::Queued(_)) => {
            if mode.yes {
                return Ok(true);
            }
            if mode.json || !ui.can_prompt {
                return Err(ConfirmationRequired(format!(
                    "refusing to discard the oldest inbox capture without asking (name it with `{command} --drop`, or pass `--yes`)"
                ))
                .into());
            }
        }
        Pick::Oldest if mode.yes || mode.json || !ui.can_prompt => bail!(
            "refusing to discard the oldest inbox capture without asking, because it was saved after a failure: `{command} --drop` discards it"
        ),
        Pick::Numbered { n, .. } if mode.yes || mode.json || !ui.can_prompt => bail!(
            "refusing to discard capture {n} without asking, because numbers change with the list: `{command} --drop` discards it"
        ),
        Pick::Oldest | Pick::Numbered { .. } => {}
    }
    for line in render_inbox_entry(&entry.row(), "", RenderEnv::current(ui)) {
        eprintln!("{line}");
    }
    eprint!("Discard it for good? [y/N]: ");
    let _ = io::stderr().flush();
    let answer = crate::ui::input::read_prompt_line()?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}
