//! Meeting analysis, Review, and recording the Taskwarrior outcome.

use super::presentation::{
    meeting_input, render_meeting_review_header, render_meeting_summarizing_frame,
    render_meeting_summary_card,
};
use super::sections::NoteSection;
use super::speakers::keep_supported_names;
use super::timestamps::{KnownTimes, attach_decision_times};
use super::{AnalysisStatus, MeetingRecord, MeetingStatus, SessionLock, notes};
use crate::application::review::{ReviewDecision, review_items_interactive};
use crate::application::workspace::PrefetchedWorkspace;
use crate::application::workspace::spawn_workspace_prefetch_at;
use crate::application::workspace::sync_markdown_warn;
use crate::application::{CaptureOutput, CaptureRequest};
use crate::capture_commit::{
    CaptureCommitFailure, CaptureOrigin, CaptureReview, KeptWords, ModelUnavailable, Original,
    commit_capture, resolve_after_commit,
};
use crate::config::display_path;
use crate::context::{ResolvedContext, merge_instructions};
use crate::domain::{CommitOptions, ItemKind, StructuredItem};
use crate::history::UndoBatch;
use crate::llm::{
    LlmClient, LlmError, MeetingAnalysis, MeetingAnalysisContext, MeetingAnalysisOutcome,
    NO_SUMMARY_YET,
};
use crate::notify::{send_notification, summarize_committed_items};
use crate::perf::presentation::format_timings_waterfall;
use crate::perf::{RunMetrics, record_perf};
use crate::taskwarrior::TaskwarriorClient;
use crate::ui::input::poll_cancel_key;
use crate::ui::renderer::InlineRenderer;
use crate::ui::views::{Progress, RenderEnv, render_permanent_receipt};
use crate::ui::{TerminalGuard, count_noun, style, warning_row, wrap_for_stderr};
use anyhow::Context;
use chrono::{Local, Utc};
use serde_json::json;
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};

fn is_fallback_meeting_analysis(analysis: &MeetingAnalysis) -> bool {
    // Meetings saved up to taskvoice 0.2.2 carry the second sentence.
    [NO_SUMMARY_YET, "LLM summarization was unavailable."]
        .iter()
        .any(|sentence| analysis.summary.contains(sentence))
        && analysis.key_decisions.is_empty()
        && analysis.discussion_topics.is_empty()
        && analysis.open_questions.is_empty()
        && analysis.items.is_empty()
}

pub(super) fn has_prior_good_summary(record: &MeetingRecord) -> bool {
    if let Some(status) = record.progress.analysis {
        return status == AnalysisStatus::Summarized && record.analysis.is_some();
    }
    // Older sessions predate the separate analysis outcome.
    record.status != MeetingStatus::LlmFallback
        && record
            .analysis
            .as_ref()
            .is_some_and(|a| !is_fallback_meeting_analysis(a))
}

/// Options shared by the capture and reprocess commands.
pub(super) struct SummaryOptions<'a> {
    pub explicit_output: Option<&'a Path>,
    pub no_tasks: bool,
    pub log_summary: bool,
    pub recommit: bool,
    pub save_on_cancel: bool,
    /// Set when regenerating only one section (`meeting reprocess --section`).
    pub section: Option<NoteSection>,
}

/// What `analyze` resolved: the workspace for Review, and why the model produced no summary.
struct Analyzed {
    workspace: PrefetchedWorkspace,
    model_error: Option<LlmError>,
}

/// What Review of a meeting's tasks starts from.
struct Reviewing<'a> {
    proposed: Vec<StructuredItem>,
    workspace: &'a PrefetchedWorkspace,
    /// The meeting note, named in each task's provenance annotation.
    md_path: &'a Path,
    /// Reprocessing with `--recommit`, so leaving Review reminds of that flag too.
    recommit: bool,
}

/// How Review of a meeting's tasks ended.
enum Reviewed {
    Committed(UndoBatch),
    /// Review was cancelled; the note stays saved.
    Skipped,
    /// A stop signal arrived after Review, before anything was written.
    Stopped,
    /// The commit failed; `previous_pending` is whether an earlier write was already
    /// unconfirmed.
    Failed {
        failure: CaptureCommitFailure,
        previous_pending: bool,
    },
}

/// One summary run of a meeting. The session lock covers the full operation, including the time
/// spent in Review.
pub(super) struct SummaryRun<'a> {
    pub request: CaptureRequest<'a>,
    pub output: CaptureOutput,
    pub session: &'a SessionLock,
    pub ctx: &'a ResolvedContext,
    pub llm: &'a LlmClient,
    pub tw: TaskwarriorClient,
}

impl SummaryRun<'_> {
    /// Resolve the model outcome without changing any tasks or notes.
    async fn analyze(
        &self,
        renderer: &mut InlineRenderer,
        guard: &mut TerminalGuard,
        record: &mut MeetingRecord,
        options: &SummaryOptions<'_>,
        metrics: &mut RunMetrics,
    ) -> anyhow::Result<Option<Analyzed>> {
        let Some((outcome, workspace)) = self
            .summarize(renderer, guard, record, options, metrics)
            .await?
        else {
            return Ok(None);
        };
        let model_error = apply_outcome(renderer, guard, record, outcome, metrics)?;
        Ok(Some(Analyzed {
            workspace,
            model_error,
        }))
    }

    /// Fetch the workspace and ask the model for the summary while showing progress; `None` when
    /// the user cancelled (the session is saved when `options.save_on_cancel`).
    async fn summarize(
        &self,
        renderer: &mut InlineRenderer,
        guard: &mut TerminalGuard,
        record: &mut MeetingRecord,
        options: &SummaryOptions<'_>,
        metrics: &mut RunMetrics,
    ) -> anyhow::Result<Option<(MeetingAnalysisOutcome, PrefetchedWorkspace)>> {
        let cfg = self.request.cfg;
        let CaptureOutput { mode, ui, .. } = self.output;
        let Self {
            session,
            ctx,
            llm,
            tw,
            ..
        } = self;
        // Anchor the LLM calendar to the meeting's creation time, so relative deadlines ("tomorrow",
        // "by Friday") resolve the same when the meeting is reprocessed later.
        let anchor_now = record.created_at.with_timezone(&Local);
        let prefetch_handle = spawn_workspace_prefetch_at(
            tw.clone(),
            (*ctx).clone(),
            cfg.behavior.default_due_time.clone(),
            anchor_now,
            ui.is_tty && !mode.yes && !options.no_tasks && !record.skip_commit(options.recommit),
        );

        let repo_badge = ctx.badge_label();
        let word_count = record.transcript.split_whitespace().count();
        let started = Instant::now();
        let mut tick = 0usize;

        let initial = render_meeting_summarizing_frame(
            Progress::start(&cfg.llm.model),
            word_count,
            meeting_input(record),
            repo_badge.as_deref(),
            RenderEnv::current(ui),
        );
        let _ = renderer.render(&initial);

        let wait_snap_t0 = Instant::now();
        let mut prefetched = prefetch_handle.await?;
        metrics.ms.snapshot = Some(
            wait_snap_t0
                .elapsed()
                .as_millis()
                .min(prefetched.elapsed_ms as u128) as u64,
        );
        metrics.task_calls += prefetched.task_calls;
        if prefetched.warning.is_some() {
            record.add_warning("Taskwarrior workspace data was incomplete. Check your tasks and findings before accepting suggestions");
        }
        let snapshot = &mut prefetched.snapshot;
        snapshot.custom_instructions =
            merge_instructions(&[ctx.instructions.as_deref(), record.instructions.as_deref()]);

        let meeting_ctx = MeetingAnalysisContext {
            my_name: self.request.cfg.meeting.my_name.clone(),
            title_hint: record.progress.explicit_title.then(|| record.title.clone()),
            attendees: record.attendees.clone(),
            bookmarks: record.bookmarks.clone(),
            duration_secs: record.duration_secs,
        };

        let llm_t0 = Instant::now();
        let mut fut =
            Box::pin(llm.analyze_meeting_with_fallback(&record.transcript, &meeting_ctx, snapshot));
        let mut interval = tokio::time::interval(Duration::from_millis(80));
        interval.tick().await;

        let outcome = loop {
            tokio::select! {
                res = &mut fut => break res,
                _ = interval.tick() => {
                    if poll_cancel_key(ui) {
                        renderer.clear()?;
                        guard.restore();
                        if options.save_on_cancel {
                            record.updated_at = Utc::now();
                            session.save(record)?;
                        }
                        if !mode.json {
                            let section_flag = options
                                .section
                                .map(|section| format!(" --section {}", section.name()))
                                .unwrap_or_default();
                            let stopped = format!(
                                "Stopped before the summary. The transcript is saved: `taskvoice meeting reprocess {}{section_flag}` goes on.",
                                record.id
                            );
                            eprintln!("{}", warning_row(&stopped, ui.color));
                        }
                        return Ok(None);
                    }
                    if ui.animations {
                        tick = tick.wrapping_add(1);
                        let progress = Progress {
                            tick,
                            model: &cfg.llm.model,
                            elapsed: started.elapsed(),
                        };
                        let frame = render_meeting_summarizing_frame(
                            progress,
                            word_count,
                            meeting_input(record),
                            repo_badge.as_deref(),
                            RenderEnv::current(ui),
                        );
                        let _ = renderer.render(&frame);
                    }
                }
            }
        };
        // Release the future's borrow of `record.transcript` before the record is updated below.
        drop(fut);
        metrics.ms.llm = Some(llm_t0.elapsed().as_millis() as u64);
        Ok(Some((outcome, prefetched)))
    }

    /// Analyze, write the note, show the summary, then offer the proposed tasks in Review and
    /// commit the accepted ones (unless `--no-tasks`, or they were committed before).
    pub(super) async fn finish(
        self,
        renderer: &mut InlineRenderer,
        guard: &mut TerminalGuard,
        record: &mut MeetingRecord,
        options: SummaryOptions<'_>,
        mut metrics: RunMetrics,
    ) -> anyhow::Result<()> {
        let allow_fallback = self.request.allow_fallback;
        let CaptureOutput { mode, ui, .. } = self.output;
        let SummaryOptions {
            explicit_output,
            log_summary,
            no_tasks,
            recommit,
            save_on_cancel: _,
            section: _,
        } = options;
        let Some(Analyzed {
            workspace,
            model_error,
        }) = self
            .analyze(renderer, guard, record, &options, &mut metrics)
            .await?
        else {
            return Ok(());
        };
        // Unattended, a meeting without a summary is an error unless
        // `--allow-fallback` accepts the raw-only note. Its session is the copy to reprocess.
        let unsummarized = model_error
            .filter(|_| mode.yes && !allow_fallback)
            .map(|error| ModelUnavailable {
                error,
                kept: KeptWords::Meeting(record.id.clone()),
            });
        let note = self.export_note(record, explicit_output, recommit)?;
        let md_path = note.path;

        // Clear the spinner before printing the permanent Meeting Summary card.
        renderer.clear()?;
        if let Some(earlier) = note.moved_from {
            let warning = warning_row(&moved_note_warning(&earlier, &md_path), ui.color);
            guard.without_raw_mode(|| eprintln!("{warning}"));
        }
        if !mode.json {
            let card = render_meeting_summary_card(record, &md_path, RenderEnv::stdout(ui));
            guard.without_raw_mode(|| {
                let mut out = io::stdout().lock();
                writeln!(out, "{card}").and_then(|()| out.flush())
            })?;
        }

        let proposed_items = proposed_items(record, log_summary);
        let already_committed_skip = record.skip_commit(recommit);
        if already_committed_skip
            && !no_tasks
            && !proposed_items.is_empty()
            && !mode.json
            && !record.progress.pending_retry
            && !record.progress.commit_pending
        {
            let saved = record
                .committed_task_count
                .max(record.committed_uuids.len());
            let note = style::muted(
                ui.color,
                &wrap_for_stderr(
                    &format!(
                        "  {} already saved from this meeting; `--recommit` saves them again.",
                        count_noun(saved, "item was", "items were")
                    ),
                    0,
                ),
            );
            guard.without_raw_mode(|| eprintln!("{note}"));
        }

        let committed_batch = if !no_tasks && !already_committed_skip && !proposed_items.is_empty()
        {
            let reviewing = Reviewing {
                proposed: proposed_items,
                workspace: &workspace,
                md_path: &md_path,
                recommit,
            };
            match self.review_and_commit(renderer, guard, record, reviewing, &mut metrics)? {
                Reviewed::Committed(batch) => {
                    self.note_saved_tasks(record, &md_path);
                    Some(batch)
                }
                Reviewed::Skipped => None,
                Reviewed::Stopped => return Ok(()),
                Reviewed::Failed {
                    failure,
                    previous_pending,
                } => {
                    return Err(self.report_failure(
                        renderer,
                        record,
                        failure,
                        metrics,
                        previous_pending,
                        &md_path,
                    ));
                }
            }
        } else {
            guard.restore();
            self.notify_summary(record, unsummarized.as_ref());
            None
        };
        self.conclude(
            record,
            &md_path,
            committed_batch.as_ref(),
            unsummarized,
            metrics,
        )
    }

    /// Ask the model again and replace one section of the meeting's own note and the same part of
    /// the stored analysis; the rest of both stays. Refused before the model is asked when the note
    /// no longer clearly has that section, and with nothing changed when the model gives no
    /// summary. Writes no tasks.
    pub(super) async fn regenerate_section(
        self,
        renderer: &mut InlineRenderer,
        guard: &mut TerminalGuard,
        record: &mut MeetingRecord,
        section: NoteSection,
        mut metrics: RunMetrics,
    ) -> anyhow::Result<()> {
        let CaptureRequest { cfg, state_dir, .. } = self.request;
        let CaptureOutput { mode, ui, .. } = self.output;
        let id = record.id.clone();
        let path = record
            .markdown_path
            .clone()
            .filter(|path| path.is_absolute())
            .with_context(|| {
                format!("meeting `{id}` has no note to change; run `taskvoice meeting reprocess {id}` without `--section`")
            })?;
        let edit = notes::SectionEdit {
            section,
            had_content: !notes::render_section(record, section, notes::NoteView::own(true))
                .is_empty(),
        };
        notes::check_section(self.session, record, &path, edit, cfg)?;

        let options = SummaryOptions {
            explicit_output: None,
            no_tasks: true,
            log_summary: false,
            recommit: false,
            save_on_cancel: false,
            section: Some(section),
        };
        let Some((outcome, _workspace)) = self
            .summarize(renderer, guard, record, &options, &mut metrics)
            .await?
        else {
            return Ok(());
        };
        renderer.clear()?;
        guard.restore();
        let fresh = match outcome {
            MeetingAnalysisOutcome::Analyzed {
                mut analysis,
                repaired,
                usage,
                ..
            } => {
                metrics.llm_repaired = repaired;
                metrics.prompt_tokens = usage.prompt_tokens;
                metrics.completion_tokens = usage.completion_tokens;
                attach_decision_times(
                    &mut analysis,
                    &KnownTimes::of(&record.transcript, &record.bookmarks),
                );
                analysis
            }
            MeetingAnalysisOutcome::Fallback { error, usage, .. } => {
                metrics.llm_fallback = true;
                metrics.prompt_tokens = usage.prompt_tokens;
                metrics.completion_tokens = usage.completion_tokens;
                record_perf(
                    state_dir,
                    cfg.behavior.record_metrics,
                    &metrics.into_record("llm_error"),
                );
                return Err(anyhow::Error::new(error).context(format!(
                    "meeting `{id}`: no new {} section; the note and the session are unchanged",
                    section.name()
                )));
            }
        };
        let mut updated = record.clone();
        if let Some(stored) = updated.analysis.as_mut() {
            section.replace_part(stored, fresh);
        }
        updated.updated_at = Utc::now();
        notes::rewrite_section(self.session, &updated, &path, edit, cfg)?;
        *record = updated;
        self.session.save(record).with_context(|| {
            format!("the note was updated but meeting `{id}` could not be saved; run the same command again")
        })?;

        if mode.json {
            let doc = json!({
                "meeting": record,
                "markdown_path": path,
                "committed_batch": null,
                "section": section.name(),
            });
            writeln!(
                io::stdout().lock(),
                "{}",
                crate::text::to_json_pretty(&doc)?
            )?;
        } else {
            let rendered = notes::render_section(record, section, notes::NoteView::own(true));
            let heading = section.heading().trim_start_matches("## ");
            let what = if rendered.is_empty() {
                format!("Removed {heading}, now empty, from")
            } else {
                format!("Rewrote {heading} in")
            };
            let mut out = io::stdout().lock();
            writeln!(
                out,
                "{} {what} {}; the rest of the note is unchanged.",
                style::green(ui.stdout_color, "✓"),
                path.display()
            )?;
            if !rendered.is_empty() {
                write!(out, "\n{}", rendered.trim_end())?;
                writeln!(out)?;
            }
        }
        crate::shutdown::mark_work_completed();
        record_perf(
            state_dir,
            cfg.behavior.record_metrics,
            &metrics.into_record("ok"),
        );
        Ok(())
    }

    /// Warn about earlier commits that still need attention, write the Markdown note and save the
    /// session. A note that cannot be written stops the run before any task is written.
    fn export_note(
        &self,
        record: &mut MeetingRecord,
        explicit_output: Option<&Path>,
        recommit: bool,
    ) -> anyhow::Result<notes::ExportedNote> {
        let CaptureRequest { cfg, cwd, .. } = self.request;
        let session = self.session;
        if record.progress.commit_pending && !recommit {
            record.add_warning("An earlier save to Taskwarrior may be incomplete. Check Taskwarrior before saving again with `--recommit`");
        }
        if record.progress.pending_retry {
            record.add_warning("Some tasks were not saved: `taskvoice inbox` opens them");
        }
        let note = match notes::export_session_note(
            session,
            record,
            cwd,
            cfg,
            self.ctx,
            explicit_output,
        ) {
            Ok(note) => note,
            Err(error) => {
                record.add_warning("The meeting note could not be updated. Check its location or choose another output file");
                session.save(record)?;
                return Err(error.context(format!(
                    "Meeting `{}` saved without updating its note. No tasks were written",
                    record.id
                )));
            }
        };
        session.save(record)?;
        Ok(note)
    }

    /// Offer the proposed tasks in Review and commit the accepted ones.
    fn review_and_commit(
        &self,
        renderer: &mut InlineRenderer,
        guard: &mut TerminalGuard,
        record: &mut MeetingRecord,
        reviewing: Reviewing<'_>,
        metrics: &mut RunMetrics,
    ) -> anyhow::Result<Reviewed> {
        let CaptureRequest { cfg, state_dir, .. } = self.request;
        let CaptureOutput { mode, ui, .. } = self.output;
        let ctx = self.ctx;
        let Reviewing {
            proposed,
            workspace,
            md_path,
            recommit,
        } = reviewing;
        let md_label = md_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("meeting.md");
        let provenance = format!("meeting: {} ({md_label})", record.title);

        // Meetings never annotate tasks with the (long) meeting transcript; they link the note instead.
        let preview_opts = CommitOptions::for_capture(cfg, ctx, CaptureReview::Confirmed, None)
            .with_source_annotation(Some(provenance.clone()));
        let repo_badge = ctx.badge_label();
        let input = meeting_input(record);
        let header = |env| render_meeting_review_header(input, repo_badge.as_deref(), env);
        let left_out = record
            .analysis
            .as_ref()
            .map_or_else(Vec::new, |analysis| analysis.left_out.clone());
        let decision = review_items_interactive(
            renderer,
            guard,
            proposed,
            crate::application::review::ReviewRequest {
                cfg,
                state_dir,
                ctx,
                commit_opts: &preview_opts,
                open_tasks: &workspace.snapshot.open_tasks,
                recent_findings: &workspace.recent_findings,
                transcript_preview: None,
                combined_warning: record.warning.as_deref(),
                mode,
                ui,
                allow_rerecord: false,
                audio_stages: record.source != "transcript",
                extras: crate::application::review::ReviewExtras {
                    header: Some(&header),
                    leaving: crate::ui::views::LeavingReview::KeepsNote,
                    left_out: &left_out,
                    my_name: cfg.meeting.my_name.as_deref(),
                    ..Default::default()
                },
            },
        )?;
        match decision {
            ReviewDecision::Commit {
                items: selected_items,
                review,
                ..
            } => {
                guard.restore();
                if crate::shutdown::termination_requested() {
                    return Ok(Reviewed::Stopped);
                }
                let commit_opts = CommitOptions::for_capture(cfg, ctx, review, None)
                    .with_source_annotation(Some(provenance));
                self.commit_selected(renderer, record, &selected_items, &commit_opts, metrics)
            }
            ReviewDecision::Cancel | ReviewDecision::ReRecord => {
                renderer.clear()?;
                guard.restore();
                if !mode.json {
                    let recommit_flag = if recommit || record.skip_commit(false) {
                        " --recommit"
                    } else {
                        ""
                    };
                    let said = format!(
                        "No tasks saved. The meeting note stays. `taskvoice meeting reprocess {}{recommit_flag}` \
                         proposes its tasks again.",
                        record.id
                    );
                    eprintln!("{}", style::muted(ui.color, &wrap_for_stderr(&said, 0)));
                }
                Ok(Reviewed::Skipped)
            }
        }
    }

    /// Commit the accepted tasks with the session marked commit-pending for the duration, record
    /// them in the session, and print the receipt.
    fn commit_selected(
        &self,
        renderer: &mut InlineRenderer,
        record: &mut MeetingRecord,
        items: &[StructuredItem],
        commit_opts: &CommitOptions,
        metrics: &mut RunMetrics,
    ) -> anyhow::Result<Reviewed> {
        let CaptureRequest { state_dir, cwd, .. } = self.request;
        let CaptureOutput {
            mode,
            ui,
            notify_enabled,
        } = self.output;
        let session = self.session;
        let ctx = self.ctx;
        let tw = &self.tw;
        let origin = CaptureOrigin {
            project: ctx.project.clone(),
            cwd: record
                .source_cwd
                .clone()
                .or_else(|| ctx.repo_root.clone())
                .unwrap_or_else(|| cwd.to_path_buf()),
            instructions: record.instructions.clone(),
            meeting_id: Some(record.id.clone()),
            captured_at: record.created_at.with_timezone(&Local).fixed_offset(),
        };
        // Persist the uncertainty window *before* touching Taskwarrior. A crash
        // after a write but before its receipt must not make it replayable.
        let previous_pending = record.progress.commit_pending;
        record.progress.commit_pending = true;
        record.updated_at = Utc::now();
        session
            .save(record)
            .context("could not prepare the meeting for saving. No tasks were written")?;
        if crate::shutdown::termination_requested() {
            record.progress.commit_pending = previous_pending;
            session.save(record)?;
            return Err(crate::shutdown::stopped_by_signal_error());
        }
        tw.reset_call_count();
        let commit_t0 = Instant::now();
        // Nothing is saved on total failure: the meeting session itself is the copy,
        // and `meeting reprocess` proposes its tasks again.
        let committed = commit_capture(tw, state_dir, items, commit_opts, "meeting", &origin, None);
        metrics.ms.commit = Some(commit_t0.elapsed().as_millis() as u64);
        let batch = match committed {
            Ok(batch) => batch,
            Err(failure) => {
                metrics.task_calls += tw.call_count();
                return Ok(Reviewed::Failed {
                    failure,
                    previous_pending,
                });
            }
        };
        metrics.items = batch.items.len();

        record.progress.commit_pending = false;
        record.record_committed(&batch.items);
        record.updated_at = Utc::now();
        session.save(record).context("tasks were written but the meeting receipt could not be saved. Check Taskwarrior before repeating this operation")?;

        renderer.clear()?;
        if !mode.json {
            let env = RenderEnv::stdout(ui);
            let receipt = render_permanent_receipt(&batch.items, &ctx.finding_tag, false, env);
            writeln!(io::stdout().lock(), "\n{receipt}")?;
        }

        let (title, body) = summarize_committed_items(
            &batch.items,
            ctx.project.as_deref(),
            self.request.cfg.behavior.notify_task_text,
        );
        send_notification(notify_enabled, &title, &body);

        let sync_t0 = Instant::now();
        sync_markdown_warn(ctx, tw, mode, ui);
        metrics.ms.sync_md = Some(sync_t0.elapsed().as_millis() as u64);
        metrics.task_calls += tw.call_count();
        Ok(Reviewed::Committed(batch))
    }

    /// Mark in the note which proposals were saved as which tasks; say so on stderr when the note
    /// cannot be updated (the tasks and the session are saved either way).
    fn note_saved_tasks(&self, record: &MeetingRecord, md_path: &Path) {
        if let Err(err) = notes::update_saved_tasks(self.session, record, md_path, self.request.cfg)
        {
            let warning = format!("The meeting note does not show which tasks were saved: {err:#}");
            eprintln!("{}", warning_row(&warning, self.output.ui.color));
        }
    }

    /// Notify that the summary was saved (or why there is none) when no tasks are reviewed.
    fn notify_summary(&self, record: &MeetingRecord, unsummarized: Option<&ModelUnavailable>) {
        // The title comes from what was said: shown only with `behavior.notify_task_text`.
        let shown_title = self
            .request
            .cfg
            .behavior
            .notify_task_text
            .then_some(record.title.as_str());
        let (title, body) = summary_notification(
            &record.id,
            shown_title,
            unsummarized.map(|failure| &failure.error),
        );
        send_notification(self.output.notify_enabled, &title, &body);
    }

    /// Print the `--json` document, record the run, and exit with the model's error when the
    /// meeting has no summary and fallback was not accepted.
    fn conclude(
        &self,
        record: &MeetingRecord,
        md_path: &Path,
        committed_batch: Option<&UndoBatch>,
        unsummarized: Option<ModelUnavailable>,
        metrics: RunMetrics,
    ) -> anyhow::Result<()> {
        let CaptureRequest { cfg, state_dir, .. } = self.request;
        let CaptureOutput { mode, ui, .. } = self.output;
        if mode.json {
            let committed_batch = committed_batch.map(UndoBatch::receipt_json).transpose()?;
            let mut doc = json!({
                "meeting": record,
                "markdown_path": md_path,
                "committed_batch": committed_batch,
            });
            if let Some(failure) = &unsummarized {
                doc["error"] = failure.error_json();
            }
            writeln!(
                io::stdout().lock(),
                "{}",
                crate::text::to_json_pretty(&doc)?
            )?;
        }
        crate::shutdown::mark_work_completed();

        let final_record = metrics.into_record(if unsummarized.is_some() {
            "llm_error"
        } else {
            "ok"
        });
        record_perf(state_dir, cfg.behavior.record_metrics, &final_record);
        if mode.timings && !mode.json {
            eprintln!("\n{}", format_timings_waterfall(&final_record, ui.color));
        }

        if let Some(failure) = unsummarized {
            return Err(failure.into());
        }
        crate::ui::overlay::handle_overlay_exit(
            mode.overlay,
            cfg.ui.overlay_exit,
            mode.plain || mode.json,
        );
        Ok(())
    }

    /// After a meeting commit failed: record in the session what did reach Taskwarrior, show it, and
    /// build the error that says what was not committed and how to recover.
    fn report_failure(
        &self,
        renderer: &mut InlineRenderer,
        record: &mut MeetingRecord,
        failure: CaptureCommitFailure,
        mut metrics: RunMetrics,
        previous_pending: bool,
        md_path: &Path,
    ) -> anyhow::Error {
        let CaptureRequest { cfg, state_dir, .. } = self.request;
        let CaptureOutput { mode, ui, .. } = self.output;
        let session = self.session;
        let ctx = self.ctx;
        let committed = failure.committed_items().to_vec();
        // The session is the meeting's own copy: the shared decision only says what it records.
        let after = resolve_after_commit(Err(&failure), Original::Session);
        record.progress.commit_pending = previous_pending || after.uncertain;
        record.progress.pending_retry = after.pending_retry;
        record.record_committed(&committed);
        record.updated_at = Utc::now();
        let session_saved = session.save(record);
        if !committed.is_empty() {
            self.note_saved_tasks(record, md_path);
        }

        metrics.items = committed.len();
        let outcome = if committed.is_empty() {
            "commit_error"
        } else {
            "commit_partial_error"
        };
        record_perf(
            state_dir,
            cfg.behavior.record_metrics,
            &metrics.into_record(outcome),
        );

        let _ = renderer.clear();
        if mode.json {
            // One document, as on success, with the failure beside the committed part.
            let committed_batch = failure
                .committed
                .as_deref()
                .map(UndoBatch::receipt_json)
                .transpose()
                .unwrap_or_default();
            if let Ok(text) = crate::text::to_json_pretty(&json!({
                "meeting": record,
                "markdown_path": md_path,
                "committed_batch": committed_batch,
                "error": failure.error_json(),
            })) {
                let _ = writeln!(io::stdout().lock(), "{text}");
            }
        } else if !committed.is_empty() {
            let env = RenderEnv::stdout(ui);
            let receipt = render_permanent_receipt(&committed, &ctx.finding_tag, false, env);
            let _ = writeln!(io::stdout().lock(), "\n{receipt}");
        }

        let id = &record.id;
        let n = committed.len();
        let recovery = match session_saved {
            Err(e) => format!(
                "meeting `{id}`: what was saved could not be recorded ({e}). Check Taskwarrior before saving again"
            ),
            Ok(()) if failure.uncertain() => {
                format!(
                    "meeting `{id}`: it is not known whether the last task was written, so taskvoice saves none of them again by itself"
                )
            }
            Ok(()) if committed.is_empty() => format!(
                "meeting `{id}`: no tasks were saved; the summary is (run `taskvoice meeting reprocess {id}` to propose the tasks again)"
            ),
            Ok(()) => {
                let (tasks, were, them) = if n == 1 {
                    ("task", "was", "it")
                } else {
                    ("tasks", "were", "them")
                };
                format!(
                    "meeting `{id}`: {n} {tasks} {were} saved, so `taskvoice meeting reprocess {id}` will not save {them} again"
                )
            }
        };
        anyhow::Error::new(failure).context(recovery)
    }
}

/// The notification that meeting `id` has its summary saved, or why it has none. It names the
/// meeting by its ID: notifications can be seen by others and kept in the system's history, so
/// the note's file name (made from the title) stays out, and the title shows only as
/// `shown_title`, given with `behavior.notify_task_text`.
pub(super) fn summary_notification(
    id: &str,
    shown_title: Option<&str>,
    model_error: Option<&LlmError>,
) -> (String, String) {
    let body = match model_error {
        Some(error) => format!(
            "{}: no summary. Transcript saved (run `taskvoice meeting reprocess {id}`)",
            error.summary()
        ),
        None => format!("Summary saved (`taskvoice meeting show {id}`)"),
    };
    let title = match shown_title {
        Some(title) => format!("taskvoice meeting · {title}"),
        None => "taskvoice meeting".to_string(),
    };
    (title, body)
}

/// Record the model's outcome in `record`: its analysis (or the fallback), title, status and
/// warning. Returns why the model produced no summary, if it did not; an outage while
/// reprocessing a meeting that already has a good summary is an error that keeps the old one.
fn apply_outcome(
    renderer: &mut InlineRenderer,
    guard: &mut TerminalGuard,
    record: &mut MeetingRecord,
    outcome: MeetingAnalysisOutcome,
    metrics: &mut RunMetrics,
) -> anyhow::Result<Option<LlmError>> {
    let had_prior_good_summary = has_prior_good_summary(record);
    let mut model_error = None;

    let (analysis, llm_warning) = match outcome {
        MeetingAnalysisOutcome::Analyzed {
            mut analysis,
            repaired,
            map_reduced: _,
            usage,
        } => {
            attach_decision_times(
                &mut analysis,
                &KnownTimes::of(&record.transcript, &record.bookmarks),
            );
            keep_supported_names(&mut analysis, &record.chunks, &record.attendees);
            metrics.llm_repaired = repaired;
            metrics.prompt_tokens = usage.prompt_tokens;
            metrics.completion_tokens = usage.completion_tokens;
            if record.status != MeetingStatus::PartialAsrError {
                record.status = MeetingStatus::Summarized;
            }
            record.progress.analysis = Some(AnalysisStatus::Summarized);
            (analysis, None)
        }
        MeetingAnalysisOutcome::Fallback {
            analysis,
            warning,
            usage,
            error,
        } => {
            metrics.llm_fallback = true;
            metrics.prompt_tokens = usage.prompt_tokens;
            metrics.completion_tokens = usage.completion_tokens;
            if had_prior_good_summary {
                // An LLM outage during reprocess keeps the previous summary and Markdown note.
                renderer.clear()?;
                guard.restore();
                return Err(anyhow::Error::new(error).context(
                    "reprocess aborted; preserved previous summary and Markdown export intact",
                ));
            }
            if record.status != MeetingStatus::PartialAsrError {
                record.status = MeetingStatus::LlmFallback;
            }
            record.progress.analysis = Some(AnalysisStatus::Fallback);
            model_error = Some(error);
            (analysis, Some(warning))
        }
    };

    record.title = analysis.title.clone();
    if let Some(ref w) = llm_warning {
        record.add_warning(w);
    }
    record.analysis = Some(analysis);
    record.updated_at = Utc::now();
    Ok(model_error)
}

/// Why the note is at `path` now and not at `earlier`, in the repository.
fn moved_note_warning(earlier: &Path, path: &Path) -> String {
    let kept = if earlier.is_file() {
        "; the earlier one stays as it was"
    } else {
        ""
    };
    format!(
        "The note went to {}, because the repository's `meetings_dir` is not approved for it any more{kept}.",
        path.parent().map(display_path).unwrap_or_default()
    )
}

/// Only a successful analysis can justify proposing any tasks, including a summary finding.
fn proposed_items(record: &MeetingRecord, log_summary: bool) -> Vec<StructuredItem> {
    let Some(analysis) = record
        .analysis
        .as_ref()
        .filter(|_| has_prior_good_summary(record))
    else {
        return Vec::new();
    };
    let mut proposed_items = analysis.items.clone();
    if log_summary && !analysis.summary.trim().is_empty() {
        let summary_desc = format!("{}: {}", analysis.title, analysis.summary);
        proposed_items.push(StructuredItem {
            kind: ItemKind::Finding,
            description: summary_desc,
            target: None,
            project: None,
            due: None,
            wait: None,
            priority: None,
            tags: vec!["meeting".to_string()],
        });
    }

    proposed_items
}
