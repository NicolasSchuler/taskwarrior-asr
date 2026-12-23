//! The inbox: captures queued for Review instead of written to Taskwarrior, and
//! `taskvoice inbox`, which lists them and opens one at a time in Review.
//!
//! Producers call [`queue`] (the hotkey in inbox mode) or [`stage`] (`taskvoice import`, which
//! publishes an entry once its ledger records the file); another source adds an
//! [`InboxSource`] variant and calls them too. Entries live in
//! the retry store (see [`crate::recovery::inbox`]): opening one takes `retry.lock`, so two
//! inboxes (or an inbox and a retry) never open the same entry, and claims it before the first
//! write like `retry`, so a crash after the commit leaves a pending check, never a second
//! commit.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local};
use serde_json::json;

use super::capture::run_text_string_flow;
use super::commit::CaptureSource;
use super::retry::{prepare_retry, retry_scope, run_saved_items_flow};
use super::review::left_out_lines;
use super::workspace::pin_resolvable_targets;
use super::{CaptureOutput, CaptureRequest, FlowOutcome};
use crate::capture_commit::CaptureOrigin;
use crate::cli::InboxArgs;
use crate::config::shell_arg;
use crate::domain::{LeftOut, StructuredItem, TwTask};
use crate::recovery::inbox::{
    InboxPayload, InboxSource, SOURCE_NOTE, TargetState, entry_name, list_entries, read_entry,
    save_entry, stage_entry,
};
use crate::recovery::store::{
    CaptureStage, FailedCaptureMeta, FailedItemsPayload, acquire_retry_lock, delete_failed_capture,
    load_metadata, meta_path_for, metadata_error, saved_capture_time, words_preview,
};
use crate::taskwarrior::TaskwarriorClient;
use crate::ui::views::{InboxRow, RenderEnv, render_inbox_list};
use crate::ui::{sanitize_display_text, style, wrap_for_stderr};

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

/// Opening an entry was refused: the inbox exists to review captures, so it needs a terminal
/// and does not take `--yes`.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct InboxNeedsReview(String);

/// `taskvoice inbox`: list the entries (`--list`, `--json`), drop one (`--drop`), or open one
/// in Review (the oldest, or `NAME`).
pub(crate) async fn run_inbox_flow(
    request: CaptureRequest<'_>,
    output: CaptureOutput,
    args: &InboxArgs,
) -> anyhow::Result<()> {
    let CaptureOutput { mode, ui, .. } = output;
    let named = args
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty());
    if args.list || (mode.json && !args.drop && named.is_none()) {
        return list_inbox(request.state_dir, output);
    }
    if args.drop {
        return drop_entry(request.state_dir, args, output);
    }
    if (mode.yes || mode.json || !ui.can_prompt)
        && select_entry(request.state_dir, named)?.is_none()
    {
        // Nothing to review, so what Review needs does not matter.
        if mode.json {
            writeln!(io::stdout().lock(), "[]")?;
        } else {
            writeln!(io::stdout().lock(), "The inbox is empty.")?;
        }
        return Ok(());
    }
    if mode.yes {
        return Err(InboxNeedsReview(
            "the inbox holds captures for Review, and `--yes` would write one without it: open it without `--yes`, or drop it with `--drop`".into(),
        )
        .into());
    }
    if mode.json || !ui.can_prompt {
        return Err(InboxNeedsReview(
            "opening an inbox capture shows it in Review, which needs a terminal: list them with `taskvoice inbox --list` or `--json`".into(),
        )
        .into());
    }
    let _lock = prepare_retry(request.state_dir, output, false)?;
    let Some(path) = select_entry(request.state_dir, args.name.as_deref())? else {
        writeln!(io::stdout().lock(), "The inbox is empty.")?;
        return Ok(());
    };
    let meta = load_metadata(&meta_path_for(&path)).map_err(metadata_error)?;
    let payload = read_entry(&path)?;
    let scope = retry_scope(&request, meta.as_ref());
    let captured_at = saved_capture_time(&path, meta.as_ref());
    eprintln!(
        "{} Opening {}{} · captured {}",
        style::cyan(ui.color, "↻"),
        sanitize_display_text(&entry_name(&path)),
        scope
            .project
            .map(|p| format!(" [proj:{}]", sanitize_display_text(p)))
            .unwrap_or_default(),
        captured_at.with_timezone(&Local).format("%Y-%m-%d %H:%M")
    );
    let notice = changed_targets_notice(&TaskwarriorClient::default(), &payload.targets)
        .into_iter()
        .chain(left_out_lines(&payload.left_out))
        .reduce(|notice, line| format!("{notice} {line}"));
    let replay_cfg = scope.config(request.cfg);
    let replay = scope.request(&request, &replay_cfg, captured_at);
    let source = CaptureSource::Inbox(&path);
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
    let waiting = list_entries(request.state_dir).len();
    if mode.json {
        return Ok(());
    }
    match outcome {
        FlowOutcome::Committed if waiting > 0 => eprintln!(
            "  {}",
            style::muted(
                ui.color,
                &format!(
                    "{} in the inbox (`taskvoice inbox`)",
                    crate::ui::count_noun(waiting, "more capture waits", "more captures wait")
                )
            )
        ),
        FlowOutcome::Committed => {}
        FlowOutcome::Cancelled => {
            let name = shell_arg(Path::new(&entry_name(&path)));
            let kept = format!(
                "Kept in the inbox: `taskvoice inbox {name}` opens it again, `taskvoice inbox {name} --drop` deletes it."
            );
            let kept = wrap_for_stderr(&sanitize_display_text(&kept), 2);
            eprintln!("  {}", style::muted(ui.color, &kept));
        }
    }
    Ok(())
}

/// The entry `NAME` (its file name or the start of it), or the oldest without one; `None` when
/// the inbox is empty.
fn select_entry(state_dir: &Path, name: Option<&str>) -> anyhow::Result<Option<PathBuf>> {
    let entries = list_entries(state_dir);
    let Some(raw) = name.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(entries.into_iter().next());
    };
    let mut matches: Vec<PathBuf> = entries
        .into_iter()
        .filter(|path| {
            let name = entry_name(path);
            name == raw || name.starts_with(raw)
        })
        .collect();
    match matches.len() {
        0 => anyhow::bail!(
            "no inbox capture matching `{}` (run `taskvoice inbox --list`)",
            sanitize_display_text(raw)
        ),
        1 => Ok(matches.pop()),
        n => anyhow::bail!(
            "`{}` matches {n} inbox captures; give more of the name",
            sanitize_display_text(raw)
        ),
    }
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

/// `taskvoice inbox --list` / `--json`.
fn list_inbox(state_dir: &Path, output: CaptureOutput) -> anyhow::Result<()> {
    let CaptureOutput { mode, ui, .. } = output;
    let entries: Vec<Listed> = list_entries(state_dir)
        .into_iter()
        .map(Listed::read)
        .collect();
    let mut out = io::stdout().lock();
    if mode.json {
        let rows: Vec<serde_json::Value> = entries.iter().map(Listed::json).collect();
        writeln!(out, "{}", crate::text::to_json_pretty(&rows)?)?;
        return Ok(());
    }
    let rows: Vec<InboxRow<'_>> = entries.iter().map(Listed::row).collect();
    let env = RenderEnv::stdout(ui);
    for line in render_inbox_list(&rows, env.now, env.width, env.color) {
        writeln!(out, "{line}")?;
    }
    Ok(())
}

/// An entry as `--list` reads it: whatever could be read, and why not otherwise.
struct Listed {
    path: PathBuf,
    name: String,
    meta: Option<FailedCaptureMeta>,
    payload: Option<InboxPayload>,
    problem: Option<String>,
    preview: Option<String>,
    captured_at: DateTime<Local>,
}

impl Listed {
    fn read(path: PathBuf) -> Self {
        let mut problems = Vec::new();
        let meta = load_metadata(&meta_path_for(&path))
            .map_err(|err| problems.push(metadata_error(err).to_string()))
            .ok()
            .flatten();
        let payload = read_entry(&path)
            .map_err(|err| problems.push(err.to_string()))
            .ok();
        let preview = payload
            .as_ref()
            .and_then(|payload| words_preview(&payload.transcript));
        let captured_at = saved_capture_time(&path, meta.as_ref()).with_timezone(&Local);
        Self {
            name: entry_name(&path),
            path,
            meta,
            payload,
            problem: (!problems.is_empty()).then(|| problems.join("; ")),
            preview,
            captured_at,
        }
    }

    fn row(&self) -> InboxRow<'_> {
        InboxRow {
            // `inbox NAME` takes the start of a name; the suffix is the same for every entry.
            name: self.name.strip_suffix(".inbox.json").unwrap_or(&self.name),
            captured_at: Some(self.captured_at),
            project: self.meta.as_ref().and_then(|m| m.project.as_deref()),
            source: self
                .payload
                .as_ref()
                .map_or("unknown", |p| p.source.as_str()),
            source_file: self.payload.as_ref().and_then(|p| p.source_file.as_deref()),
            proposals: self
                .payload
                .as_ref()
                .and_then(|p| p.items.as_ref().map(Vec::len)),
            preview: self.preview.as_deref(),
            problem: self.problem.as_deref(),
        }
    }

    fn json(&self) -> serde_json::Value {
        json!({
            "name": self.name,
            "path": self.path,
            "captured_at": self.captured_at.to_rfc3339(),
            "project": self.meta.as_ref().and_then(|m| m.project.as_deref()),
            "source": self.payload.as_ref().map(|p| p.source.as_str()),
            "source_file": self.payload.as_ref().and_then(|p| p.source_file.as_deref()),
            "proposals": self.payload.as_ref().and_then(|p| p.items.as_ref().map(Vec::len)),
            "preview": self.preview,
            "error": self.problem,
        })
    }
}

/// `taskvoice inbox [NAME] --drop`: remove an entry and its sidecar. Without a name it asks
/// first (or needs `--yes`).
fn drop_entry(state_dir: &Path, args: &InboxArgs, output: CaptureOutput) -> anyhow::Result<()> {
    let CaptureOutput { mode, ui, .. } = output;
    let _lock = acquire_retry_lock(state_dir)?;
    if crate::shutdown::termination_requested() {
        return Err(crate::shutdown::stopped_by_signal_error());
    }
    let Some(path) = select_entry(state_dir, args.name.as_deref())? else {
        let mut out = io::stdout().lock();
        if mode.json {
            writeln!(
                out,
                "{}",
                crate::text::to_json_pretty(&json!({ "dropped": null }))?
            )?;
        } else {
            writeln!(out, "The inbox is empty.")?;
        }
        return Ok(());
    };
    let name = sanitize_display_text(&entry_name(&path));
    let named = args.name.as_deref().is_some_and(|n| !n.trim().is_empty());
    if !named && !mode.yes {
        if !ui.can_prompt || mode.json {
            return Err(super::ConfirmationRequired(format!(
                "refusing to drop the oldest inbox capture `{name}` without a name or confirmation (pass a NAME from `taskvoice inbox --list`, or `--yes`)"
            ))
            .into());
        }
        eprint!("Drop inbox capture `{name}`? [y/N]: ");
        let _ = io::stderr().flush();
        let answer = crate::ui::input::read_prompt_line()?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            eprintln!("{}", style::muted(ui.color, "Cancelled."));
            return Ok(());
        }
    }
    if crate::shutdown::termination_requested() {
        return Err(crate::shutdown::stopped_by_signal_error());
    }
    delete_failed_capture(&path)?;
    let mut out = io::stdout().lock();
    if mode.json {
        writeln!(
            out,
            "{}",
            crate::text::to_json_pretty(&json!({ "dropped": path }))?
        )?;
    } else {
        writeln!(
            out,
            "{} Dropped inbox capture {name}",
            style::green(ui.stdout_color, "✓")
        )?;
    }
    Ok(())
}
