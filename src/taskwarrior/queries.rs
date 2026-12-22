//! Native read-only queries. All exports disable garbage collection and recurrence.
use super::{ExportedTask, parse_export_json};
use super::{ProjectSummaryRow, TaskwarriorClient, TaskwarriorError, project_matches_scope};
use crate::domain::{
    InputError, TW_UTC_FORMAT, TwTask, sanitize_project, sanitize_tag, validate_task_identifier,
};
use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};

impl TaskwarriorClient {
    /// Export tasks matching optional project (exact + subprojects, never sibling prefix),
    /// status (`pending` | `completed` | `waiting` | `all`), and tag.
    /// Read-only safe: disables GC and recurrence synthesis and pins `rc.json.array=on`.
    pub fn export_tasks(
        &self,
        project: Option<&str>,
        status: Option<&str>,
        tag: Option<&str>,
    ) -> Result<Vec<TwTask>, TaskwarriorError> {
        self.export_tasks_filtered(project, status, tag, None)
    }

    /// Completed tasks (carrying `tag`, when given) completed at or after `since`, newest first
    /// (see [`TwTask::completed_at`]).
    ///
    /// `task export` lists tasks in the order they were added, and a store collects years of
    /// them, so the cutoff is also passed to Taskwarrior to keep the export small. That filter
    /// starts a day early, so that no time-zone or rounding difference in Taskwarrior's date
    /// handling can leave a task out; the cutoff applied here afterwards decides.
    pub(crate) fn export_completed_since(
        &self,
        project: Option<&str>,
        tag: Option<&str>,
        since: DateTime<Utc>,
    ) -> Result<Vec<TwTask>, TaskwarriorError> {
        // Native date parsing can run for every stored task. Unix seconds avoid
        // that cost. For very old lookbacks omit the hint rather than asking
        // Taskwarrior to interpret a short or negative number as a date.
        let prefilter = since
            .checked_sub_days(chrono::Days::new(1))
            .map(|from| from.timestamp())
            .filter(|seconds| *seconds >= 1_000_000_000)
            .map(|seconds| format!("(end.after:{seconds} or entry.after:{seconds})"));
        let mut tasks =
            self.export_tasks_filtered(project, Some("completed"), tag, prefilter.as_deref())?;
        let cutoff = since.format(TW_UTC_FORMAT).to_string();
        tasks.retain(|t| t.completed_at() >= cutoff.as_str());
        tasks.sort_by(|a, b| b.completed_at().cmp(a.completed_at()));
        Ok(tasks)
    }

    /// The started tasks of `project` (and its subprojects).
    pub(crate) fn export_active(&self, project: &str) -> Result<Vec<TwTask>, TaskwarriorError> {
        self.export_tasks_filtered(Some(project), Some("pending"), None, Some("+ACTIVE"))
    }

    /// Every task of `project` (and its subprojects), deleted ones included, that was added or
    /// changed at or after `since`, in the order Taskwarrior lists them. As in
    /// [`Self::export_completed_since`], Taskwarrior's filter starts a day early and the exact
    /// cutoff is applied here.
    pub(crate) fn export_changed_since(
        &self,
        project: &str,
        since: DateTime<Utc>,
    ) -> Result<Vec<TwTask>, TaskwarriorError> {
        let prefilter = since
            .checked_sub_days(chrono::Days::new(1))
            .map(|from| from.timestamp())
            .filter(|seconds| *seconds >= 1_000_000_000)
            .map(|seconds| format!("(modified.after:{seconds} or entry.after:{seconds})"));
        let mut tasks =
            self.export_tasks_filtered(Some(project), None, None, prefilter.as_deref())?;
        let cutoff = since.format(TW_UTC_FORMAT).to_string();
        tasks.retain(|t| {
            [&t.modified, &t.entry, &t.end]
                .into_iter()
                .flatten()
                .any(|at| at.as_str() >= cutoff.as_str())
        });
        Ok(tasks)
    }

    /// [`Self::export_tasks`] with an extra raw Taskwarrior filter expression (one argument).
    pub(super) fn export_tasks_filtered(
        &self,
        project: Option<&str>,
        status: Option<&str>,
        tag: Option<&str>,
        extra_filter: Option<&str>,
    ) -> Result<Vec<TwTask>, TaskwarriorError> {
        let mut args = vec![
            "rc.verbose=nothing".to_string(),
            "rc.json.array=on".to_string(),
            "rc.gc=0".to_string(),
            "rc.recurrence=no".to_string(),
        ];
        let mut scope_project: Option<String> = None;
        let mut exact_tag: Option<String> = None;
        if let Some(raw_proj) = project {
            let trimmed = raw_proj.trim();
            if !trimmed.is_empty() {
                let p = sanitize_project(trimmed).ok_or_else(|| InputError::InvalidFilter {
                    field: "project",
                    raw: raw_proj.to_string(),
                })?;
                // Push down `project:<p>` to narrow Taskwarrior's query, then enforce exact
                // `p` or dot-delimited subproject `p.*` isolation in Rust (Taskwarrior's
                // `project:` and `project.startswith:` treat `.` as regex/prefix wildcards).
                args.push(project_filter(&p));
                scope_project = Some(p);
            }
        }
        if let Some(st) = status {
            match st {
                "pending" | "completed" | "deleted" | "waiting" => {
                    args.push(format!("status:{st}"));
                }
                "all" => {}
                other => {
                    return Err(InputError::InvalidFilter {
                        field: "status",
                        raw: other.to_string(),
                    }
                    .into());
                }
            }
        }
        if let Some(raw_tag) = tag {
            let trimmed = raw_tag.trim();
            if !trimmed.is_empty() {
                let t = sanitize_tag(trimmed).ok_or_else(|| InputError::InvalidFilter {
                    field: "tag",
                    raw: raw_tag.to_string(),
                })?;
                // Quoted for the same reason as a project (see `project_filter`); `+{t}` finds
                // nothing for a tag such as `1on1`. `has` matches part of a tag, so the exact
                // match is made below.
                args.push(format!("tags.has:'{t}'"));
                exact_tag = Some(t);
            }
        }
        if let Some(filter) = extra_filter {
            args.push(filter.to_string());
        }
        args.push("export".to_string());

        let out = self.run_raw(&args)?;
        if !out.status.success() {
            return Err(TaskwarriorError::from_failed_output(&out));
        }

        let stdout = String::from_utf8_lossy(&out.stdout);
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let mut tasks: Vec<TwTask> = parse_export_json(trimmed)?;
        if let Some(ref scope) = scope_project {
            tasks.retain(|t| project_matches_scope(t.project.as_deref(), scope));
        }
        if let Some(tag) = &exact_tag {
            tasks.retain(|t| t.tags.contains(tag));
        }
        // A closed task keeps its old number until Taskwarrior collects garbage, which this read
        // turned off; 0 is what it gets then. The old one may already name another task.
        for task in tasks.iter_mut().filter(|t| t.number().is_none()) {
            task.id = task.id.and(Some(0));
        }
        Ok(tasks)
    }

    /// Fetch a single task by numeric ID or UUID without running GC.
    pub fn fetch_task(&self, id_or_uuid: &str) -> Result<Option<TwTask>, TaskwarriorError> {
        Ok(self.fetch_export(id_or_uuid)?.map(|row| row.task))
    }

    pub(crate) fn fetch_export(
        &self,
        id_or_uuid: &str,
    ) -> Result<Option<ExportedTask>, TaskwarriorError> {
        let validated = validate_task_identifier(id_or_uuid)?;
        let tasks: Vec<ExportedTask> = self.export_task(&validated)?;
        let numeric = validated.parse::<u64>().ok();
        Ok(tasks.into_iter().find(|row| {
            let task = &row.task;
            if let Some(id) = numeric {
                task.id == Some(id)
            } else {
                task.uuid.eq_ignore_ascii_case(&validated)
            }
        }))
    }

    /// The rows `task export` prints for a checked ID or UUID, read as `T`.
    pub(super) fn export_task<T: serde::de::DeserializeOwned>(
        &self,
        validated: &str,
    ) -> Result<Vec<T>, TaskwarriorError> {
        let args = vec![
            "rc.verbose=nothing".to_string(),
            "rc.json.array=on".to_string(),
            "rc.gc=0".to_string(),
            "rc.recurrence=no".to_string(),
            validated.to_string(),
            "export".to_string(),
        ];
        let out = self.run_raw(&args)?;
        if !out.status.success() {
            return Err(TaskwarriorError::from_failed_output(&out));
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        Ok(parse_export_json(trimmed)?)
    }

    /// List existing projects from Taskwarrior.
    pub(crate) fn list_projects(&self) -> Result<Vec<String>, TaskwarriorError> {
        Ok(self
            .run_read_query("_projects")?
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect())
    }

    /// List existing tags from Taskwarrior (excluding virtual tags).
    pub(crate) fn list_tags(&self) -> Result<Vec<String>, TaskwarriorError> {
        Ok(self
            .run_read_query("_tags")?
            .lines()
            .filter_map(sanitize_tag)
            .collect())
    }

    /// Run a read-only helper command such as `_projects` and return its standard output.
    pub(super) fn run_read_query(&self, command: &str) -> Result<String, TaskwarriorError> {
        let args = vec![
            "rc.verbose=nothing".to_string(),
            "rc.gc=0".to_string(),
            "rc.recurrence=no".to_string(),
            command.to_string(),
        ];
        let out = self.run_raw(&args)?;
        if !out.status.success() {
            return Err(TaskwarriorError::from_failed_output(&out));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Fetch both open statuses in a single snapshot. A waiting task can be
    /// reported as pending with a future wait date, or with status waiting.
    pub(crate) fn export_open_tasks(
        &self,
        project: Option<&str>,
    ) -> Result<Vec<TwTask>, TaskwarriorError> {
        let mut tasks = self.export_tasks_filtered(
            project,
            None,
            None,
            Some("(status:pending or status:waiting)"),
        )?;
        let mut seen = HashSet::with_capacity(tasks.len());
        tasks.retain(|t| seen.insert(t.uuid.clone()));
        Ok(tasks)
    }

    /// [`Self::export_open_tasks`] and the task `uuid` (whatever its status or project) from one
    /// `task export`: for a screen that reloads its list right after changing that task.
    pub(crate) fn export_open_tasks_and(
        &self,
        project: Option<&str>,
        uuid: &str,
    ) -> Result<(Vec<TwTask>, Option<TwTask>), TaskwarriorError> {
        let uuid = validate_task_identifier(uuid)?;
        let scope = match project.map(str::trim).filter(|p| !p.is_empty()) {
            Some(raw) => Some(
                sanitize_project(raw).ok_or_else(|| InputError::InvalidFilter {
                    field: "project",
                    raw: raw.to_string(),
                })?,
            ),
            None => None,
        };
        let open = "( status:pending or status:waiting )";
        let filter = match &scope {
            Some(p) => format!("( {} and {open} ) or uuid:{uuid}", project_filter(p)),
            None => format!("{open} or uuid:{uuid}"),
        };
        let rows = self.export_tasks_filtered(None, None, None, Some(&filter))?;
        let mut target = None;
        let mut seen = HashSet::with_capacity(rows.len());
        let mut tasks = Vec::with_capacity(rows.len());
        for task in rows {
            if !seen.insert(task.uuid.to_ascii_lowercase()) {
                continue;
            }
            if task.uuid.eq_ignore_ascii_case(&uuid) {
                target = Some(task.clone());
            }
            let open = matches!(task.status.as_str(), "pending" | "waiting");
            if open
                && scope
                    .as_deref()
                    .is_none_or(|scope| project_matches_scope(task.project.as_deref(), scope))
            {
                tasks.push(task);
            }
        }
        Ok((tasks, target))
    }

    /// Summarize pending/active/overdue/waiting/stale counts grouped by project across all projects.
    pub(crate) fn project_summaries(&self) -> Result<Vec<ProjectSummaryRow>, TaskwarriorError> {
        let tasks = self.export_open_tasks(None)?;
        let now = Utc::now();
        let mut map: HashMap<String, ProjectSummaryRow> = HashMap::new();

        for t in tasks {
            let key = t.project.clone().unwrap_or_else(|| "(global)".to_string());
            let row = map.entry(key.clone()).or_insert(ProjectSummaryRow {
                project: key,
                open: 0,
                active: 0,
                overdue: 0,
                waiting: 0,
                stale: 0,
            });
            if t.status == "waiting" || t.is_waiting_at(now) {
                row.waiting += 1;
            } else {
                row.open += 1;
                if t.is_active() {
                    row.active += 1;
                }
                if t.is_overdue_at(now) {
                    row.overdue += 1;
                }
                if !t.is_active() && t.untouched_days(now).unwrap_or(0) >= 14 {
                    row.stale += 1;
                }
            }
        }

        let mut rows: Vec<ProjectSummaryRow> = map.into_values().collect();
        rows.sort_by(|a, b| {
            b.overdue
                .cmp(&a.overdue)
                .then_with(|| b.active.cmp(&a.active))
                .then_with(|| b.open.cmp(&a.open))
                .then_with(|| a.project.cmp(&b.project))
        });
        Ok(rows)
    }

    /// Batch-resolve working numeric IDs for multiple UUIDs in a single `task export` call.
    ///
    /// Each UUID is its own filter argument: Taskwarrior 3.x rejects or misparses a single
    /// comma-joined UUID list (`Cannot subtract strings`). A UUID missing from the result simply
    /// has no working ID (e.g. it was already completed); a failed export is an error.
    pub(crate) fn fetch_by_uuids(
        &self,
        uuids: &[String],
    ) -> Result<HashMap<String, ExportedTask>, TaskwarriorError> {
        self.export_uuids(uuids, false)
    }

    /// [`Self::fetch_by_uuids`], letting Taskwarrior collect garbage first as its next report
    /// would (the user's `gc` setting applies): after tasks were closed, the working IDs are then
    /// the ones `task list` shows next, not numbers that change with the next report.
    /// Taskwarrior 2.6 moves a reopened task back among the open ones in that read but numbers it
    /// only in the next, so an open task without a number is read once more.
    pub(crate) fn fetch_by_uuids_settled(
        &self,
        uuids: &[String],
    ) -> Result<HashMap<String, ExportedTask>, TaskwarriorError> {
        let rows = self.export_uuids(uuids, true)?;
        let unnumbered = |row: &ExportedTask| {
            matches!(row.task.status.as_str(), "pending" | "waiting") && row.task.number().is_none()
        };
        if rows.values().any(unnumbered) {
            // The first read is good but for the number.
            return Ok(self.export_uuids(uuids, true).unwrap_or(rows));
        }
        Ok(rows)
    }

    fn export_uuids(
        &self,
        uuids: &[String],
        settle_ids: bool,
    ) -> Result<HashMap<String, ExportedTask>, TaskwarriorError> {
        if uuids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut args = vec![
            "rc.verbose=nothing".to_string(),
            "rc.json.array=on".to_string(),
            "rc.recurrence=no".to_string(),
        ];
        if !settle_ids {
            args.push("rc.gc=0".to_string());
        }
        for uuid in uuids {
            args.push(validate_task_identifier(uuid)?);
        }
        args.push("export".to_string());
        let out = self.run_raw(&args)?;
        if !out.status.success() {
            return Err(TaskwarriorError::from_failed_output(&out));
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            return Ok(HashMap::new());
        }
        let tasks: Vec<ExportedTask> = parse_export_json(trimmed)?;
        Ok(tasks
            .into_iter()
            .map(|task| (task.task.uuid.to_ascii_lowercase(), task))
            .collect())
    }
}

/// Taskwarrior's filter for the sanitized project `name` and its subprojects. Without the quotes it
/// computes a name that reads as an attribute (`status`, `due.year`, any the user defines) from
/// each task and finds the wrong ones.
fn project_filter(name: &str) -> String {
    format!("project:'{name}'")
}

/// The result of a read that ran beside others: when Taskwarrior ran and failed, the read runs
/// once more, alone. Two `task` processes that open a store that does not exist yet race to
/// create it, and Taskwarrior 3 then fails one of them ("attempt to write a readonly
/// database"); any other such failure simply happens again. A missing binary, a timeout or a
/// cancellation is returned at once. Call it after the other reads have finished.
pub(crate) fn retry_alone<T>(
    first: Result<T, TaskwarriorError>,
    read: impl FnOnce() -> Result<T, TaskwarriorError>,
) -> Result<T, TaskwarriorError> {
    match first {
        Err(TaskwarriorError::CommandFailed { .. }) => read(),
        other => other,
    }
}
