---
name: taskvoice
description: Manage Taskwarrior tasks, research findings, and meeting notes scoped to the current Git repository via taskvoice MCP tools or CLI. Use when the user mentions TODOs, deadlines, project progress, or past experiments, before re-running an experiment or approach, or when completing tracked work or recording a finding.
---

# taskvoice

`taskvoice` tracks a repository's **tasks** and **findings** (completed Taskwarrior items tagged `+finding` by default, keeping searchable notes out of the open task list) scoped to the active Git project. Prefer MCP tools when connected; fall back to direct CLI commands (which need no speech or language model server) when MCP is unavailable.

## When to use

- Before proposing or planning work when the user mentions TODOs, deadlines, blockers, or project progress.
- Before repeating an experiment, benchmark, ablation, or debugging path—search findings first so past dead ends are not repeated.
- When finishing a tracked task or discovering a reusable dead end, measurement, or decision—offer to update Taskwarrior (or apply directly when asked).
- Prefer `taskvoice` project context over inferring open tasks from Git commit history.

## MCP workflow (preferred when connected)

Pass the repository's absolute path as `cwd` on every call that accepts it (every tool except `list_projects_summary`). Inspect `scope` in each result to verify which project was selected.

- **Orient first:** Call `get_project_context` (`cwd`, optional `project`, `include_findings`, `limit`, `findings_limit`). Check `todo_count`, `finding_count`, `has_more_todos`, and `has_more_findings`—lists are capped, so narrow with filters when more exist.
- **Search before acting:**
  - `search_findings` (`query`, `tags`, `since`, `until`, `branch`, `cwd`, `project`, `all_projects`, `limit`) before repeating experiments or previously tried approaches. Queries are exact, case-insensitive, and require every word (quote phrases).
  - `list_todos` (`status`: `pending` | `completed` | `all`, `tag`, `query`, `cwd`, `project`, `limit`). Findings are omitted unless `tag` is the finding tag.
  - `list_projects_summary` (no arguments) for cross-project open, active, overdue, waiting, and `stale` (untouched for 14 days or more) counts.
- **Track work and findings:**
  - `add_todo` (`description`, optional `cwd`, `project`, `due`, `wait`, `priority`: `H`|`M`|`L`, `tags`; `project: ""` saves without a project).
  - `log_finding` (`description`, optional `cwd`, `project`, `tags`, `refs` like `["src/foo.rs:40-52"]`). Git branch/commit and `ref: PATH:LINE@COMMIT` annotations are added automatically.
  - `update_todo` (`id_or_uuid`, optional `description`, `project`, `due`, `wait`, `priority`, `add_tags`, `remove_tags`, `annotate`, `any_project`, `cwd`). Pass `""` to clear `project`, `due`, `wait`, or `priority`.
  - `complete_todo`, `start_todo`, `stop_todo`, and `snooze_todo` (requires `wait`). Always prefer a task's **UUID** over its numeric ID, because numeric IDs change.
- **Meetings (only when asked):** Call `list_meetings` and `get_meeting` only when the user asks about meetings. Leave `include_transcript` false unless the user explicitly requests the full transcript.
- **Server limits:** Respect `--read-only` (write tools are refused) and `--lock-project` (other projects, `all_projects`, and `any_project` are refused). There is no delete tool.

## CLI workflow (when MCP is not connected)

Run commands inside the repository (or pass `-p PROJECT` / `--no-project`). Direct commands require no speech or language model server.

- **Orient:**

  ```bash
  taskvoice context          # Markdown brief of open tasks and recent findings
  taskvoice context --json   # JSON brief
  taskvoice today --plain    # Non-interactive open task list
  ```

- **Search and log findings:**

  ```bash
  taskvoice findings [QUERY] [-t TAG] [--since DATE] [--until DATE] [--branch=NAME] [-v]
  taskvoice note "lr=1e-2 diverged on fp16" --ref src/train.py:40-52 -t training
  ```

- **Manage tasks and handoffs:**

  ```bash
  taskvoice add "Run ablation" --due +3d --priority H -t gpu
  taskvoice done <ID|UUID>
  taskvoice pause "Baseline passed; next compare tokenizer outputs"
  taskvoice resume
  ```

- **Meetings (only when asked):** Run `taskvoice meeting list` and `taskvoice meeting show latest` only when the user asks about meetings; omit `--transcript` unless explicitly requested.
- **Non-interactive safety:** Never run interactive TUI commands in an agent shell (bare `taskvoice`, `today` without `--plain`/`--json`, `triage`, or `inbox` without `--list`/`--json`). Do not run `taskvoice text --yes`, `taskvoice record --yes` or `taskvoice inbox NAME --yes` unless the user explicitly asks to save a model's proposals without Review.

## Safety and verification

- **Direct writes and undo:** MCP write tools and CLI `add`/`note`/`done` write straight to Taskwarrior without Review. After MCP writes, check `undo_available` (if false, inspect `warning` before acting again). Preview reversals with `taskvoice undo --dry-run`; undo takes back the newest change across all projects and tools.
- **Uncertain writes:** If a write fails mid-flight or returns no receipt, check Taskwarrior (`list_todos` or `taskvoice today --plain`) before repeating it so you do not create duplicates.
- **No secrets:** Never write API keys, tokens, passwords, or raw credentials into tasks, annotations, findings, or pause notes.
- **Do not guess flags or schemas:** Check MCP `tools/list` or run `taskvoice COMMAND --help` whenever unsure about an argument, flag, or date format.
