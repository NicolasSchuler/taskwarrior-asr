# Share tasks with your coding agent

Give a coding agent a project brief, or connect it over the Model Context Protocol (MCP) to read and update Taskwarrior.

[Connect](#connect-your-agent) · [Agent skill](#agent-skill) · [Check access](#check-the-connection) · [Tools](#tools) · [Limit access](#limit-what-an-agent-can-do) · [Project scope](#how-tool-calls-behave) · [Use a brief instead](#agents-without-mcp)

## Try it without any server

[Install taskvoice and Taskwarrior](getting-started.md), then run this in the repository you want to share.

```bash
taskvoice context
```

Check the heading, ready tasks and recent findings. You can [share a smaller brief](#agents-without-mcp) without connecting anything. Both the brief and the MCP server work without `taskvoice init`, a microphone or a model server in taskvoice.

> **Before connecting**, check your client’s tool permissions. Agents can see returned data, including annotations and requested meeting transcripts. A cloud agent may send it to its provider. Write tools save to Taskwarrior directly, without Review. Choosing a default project still allows requests for other projects unless you [lock the server to one project](#limit-what-an-agent-can-do). See [agent privacy](privacy.md#coding-agents).

## Connect your agent

Each method starts `taskvoice mcp` as a local process communicating over standard input and output (stdio). `taskvoice install AGENT` prints what to add or run; `--apply` does it for you.

| Agent | Command | What `--apply` does |
| --- | --- | --- |
| Claude Code | `taskvoice install claude` | Runs `claude mcp add --scope user taskvoice -- …/taskvoice mcp` |
| Codex | `taskvoice install codex` | Runs `codex mcp add taskvoice -- …/taskvoice mcp` |
| Gemini CLI | `taskvoice install gemini` | Runs `gemini mcp add -s user taskvoice …/taskvoice mcp` |
| Antigravity CLI | `taskvoice install agy` | Runs `agy mcp add taskvoice …/taskvoice mcp` |
| Cursor | `taskvoice install cursor` | Adds the entry to `~/.cursor/mcp.json` |
| VS Code (GitHub Copilot) | `taskvoice install vscode` | Adds the entry to `~/.copilot/mcp-config.json` (or `$COPILOT_HOME`) |
| Claude Desktop | `taskvoice install claude-desktop` | Adds the entry to `claude_desktop_config.json` |
| Zed | `taskvoice install zed` | Nothing: add the printed `context_servers` entry to Zed's `settings.json` |

- The server is registered for all your projects; tool calls follow the repository the agent works in ([How tool calls behave](#how-tool-calls-behave)).
- The command uses the absolute path of `taskvoice` (the one on your `PATH` when it is this binary), so agents started from a desktop launcher find it.
- `--apply` changes nothing when the agent already runs taskvoice's server, and refuses to replace a different server named `taskvoice`: remove or rename it first. Running it again is safe.
- A JSON file keeps its comments, order and other entries; the previous version is saved next to it as `FILE.taskvoice.bak`.
- If the agent's command is not installed, `--apply` stops and prints the command to run yourself.
- `install claude` also prints an optional allowlist for the read-only task tools and a `SessionStart` hook that adds `taskvoice context --repo-only --limit 30 --findings-limit 10` to each session; `install agy` prints the Antigravity allowlist. The allowlists leave out `list_meetings` and `get_meeting`, so the agent asks before it reads your meetings. Every agent target also points to `taskvoice install skill --apply` and prints lines for your `AGENTS.md`.

Formats and commands were checked against each agent's documentation in December 2026 ([Claude Code](https://code.claude.com/docs/en/mcp), [Codex](https://learn.chatgpt.com/docs/extend/mcp), [Gemini CLI](https://geminicli.com/docs/tools/mcp-server/), [Antigravity](https://antigravity.google/docs/mcp), [Cursor](https://cursor.com/docs/mcp), [VS Code](https://code.visualstudio.com/docs/agents/reference/mcp-configuration), [Zed](https://zed.dev/docs/ai/mcp), [Claude Desktop](https://modelcontextprotocol.io/docs/develop/connect-local-servers)). **The project's tests use fake agent commands and temporary files; none of these setups has been tried with the real agent.**

### Claude Code plugin

Instead of `install claude`, Claude Code can install taskvoice as a plugin: the MCP server, the session brief and the reusable [agent skill](#agent-skill). `taskvoice` must be on your `PATH`.

```bash
claude plugin marketplace add NicolasSchuler/taskwarrior-asr
claude plugin install taskvoice@taskvoice
```

The plugin's tools are named `mcp__plugin_taskvoice_taskvoice__TOOL` in Claude Code's permissions. `claude plugin validate` accepts the plugin and its marketplace; installing it from GitHub is not tested yet.

### Other MCP clients

Set the command to `taskvoice` and give it one argument, `mcp`. If your client uses a JSON configuration like the one below, merge the `taskvoice` entry into its existing `mcpServers` object.

```json
{
  "mcpServers": {
    "taskvoice": {
      "command": "taskvoice",
      "args": ["mcp"]
    }
  }
}
```

If a desktop client cannot find `taskvoice` on its `PATH`, use the absolute path printed by `command -v taskvoice`. To set a default project such as `paper`, use `"args": ["-p", "paper", "mcp"]`. To [limit what the agent can do](#limit-what-an-agent-can-do), add `--read-only` or `--lock-project paper` after `mcp`.

## Agent skill

[skills/taskvoice/SKILL.md](../skills/taskvoice/SKILL.md) is a reusable coding-agent skill (following the Agent Skills format) embedded in the `taskvoice` binary. It guides any coding agent through both the MCP tools (preferred when connected) and the direct CLI commands when MCP is not connected, without needing a model server in taskvoice.

```bash
taskvoice install skill                         # print SKILL.md
taskvoice install skill --apply                 # install to ~/.agents/skills/taskvoice/SKILL.md
taskvoice install skill --apply --to claude     # or codex, gemini, agy, cursor, vscode, project
taskvoice install skill --apply --dir DIR       # install to DIR/taskvoice/SKILL.md
```

Replace `DIR` with your agent's skills directory. `--to project` writes `.agents/skills/taskvoice/SKILL.md` in the current working directory so a repository can share the skill. Repeating `--apply` leaves an unchanged file alone, and backs up a modified file next to it as `SKILL.md.taskvoice.bak`.

Repository-based skill installers can also load `skills/taskvoice/SKILL.md` directly from GitHub (`NicolasSchuler/taskwarrior-asr`), and the [Claude Code plugin](#claude-code-plugin) ships the same file. See `taskvoice install --help` for every `--to` destination.

## Check the connection

1. Open the agent in the same repository and start with a read.

   > Use taskvoice’s get_project_context with this repository’s absolute path as cwd. Tell me the project name and the first ready task, if any. Leave everything unchanged.

2. Compare the answer with `taskvoice context`. If projects differ, [check the working directory and project settings](#how-tool-calls-behave).

3. Optional: to test a write, ask for a single task you want to keep. For example, “Add one task called ‘Send draft’ to this project and show me the receipt.” Confirm it with `taskvoice today --plain`.

4. Optional: [preview undo](undo-and-retry.md#preview-and-undo) with `taskvoice undo --dry-run`. Each recorded write is a separate undo step. Inspect the preview before each undo.

<details>
<summary>Check server startup without a client</summary>

This shell command passes one JSON-RPC request to the server.

```bash
echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' | taskvoice mcp
```

Look for a one-line response with `serverInfo.name` set to `taskvoice`, entries for `tools`, `resources`, `prompts` and `completions` in `capabilities`, and `instructions` that tell the agent when to use the tools. The server accepts one JSON-RPC message per line, including batch requests.

It speaks MCP 2026-07-28 and the earlier versions 2025-11-25, 2025-06-18, 2025-03-26 and 2024-11-05:

- **2026-07-28** has no `initialize`. Each request names the version and the client's capabilities in `params._meta`, and a client may ask `server/discover` first. Results carry `resultType`, the server's name and version, and caching hints. A request for another version gets error `-32022` listing `2026-07-28`.
- **Earlier versions** start with `initialize`. A client asking for a version the server does not know, including 2026-07-28, gets 2025-11-25.
- A connection keeps the kind it starts with: `initialize` or a request without the 2026-07-28 `_meta` makes it an earlier-version connection, any other 2026-07-28 request a 2026-07-28 connection. A `server/discover` probe decides nothing, so a client can still fall back to `initialize`.

</details>

## Tools

Your MCP client shows each tool's full argument schema, which comes from the server's `tools/list` reply. The tables say what each tool is for. Clients that support MCP 2025-03-26 or newer also get a title for each tool and hints: the six read tools are marked read-only, and the write tools say whether they only add (`add_todo`, `log_finding`) or change existing values. Clients on 2025-06-18 or newer also get each result's schema and the result as structured data.

### Read project data

| Tool | What it returns |
| --- | --- |
| `get_project_context` | The project's 30 most urgent open tasks that are ready now (`limit` changes it) and its 10 newest findings (`findings_limit`). `todo_count` and `finding_count` count everything; `has_more_todos` and `has_more_findings` say when more exist |
| `list_todos` | Tasks filtered by status (pending, completed or all), tag and `query` (words in the text, as in `search_findings`). Findings are left out unless the tag filter is the finding tag |
| `search_findings` | Findings (matched using the active project's `finding_tag`) that contain every word of `query`, newest first, in one project or all. Filter with `tags`, `since`, `until` and `branch`, as with [`taskvoice findings`](daily-use.md#search-findings) |
| `list_projects_summary` | Every project that has open or waiting tasks, with its counts of open, active, overdue and waiting tasks, and of those untouched for 14 days or more (`stale`) |
| `list_meetings` | Recorded meetings with date, duration and attendees, optionally searched by words |
| `get_meeting` | One meeting's summary, decisions, open questions, bookmarks and tasks, as data and as Markdown. The full transcript only when asked for, in its own field |

`list_todos`, `search_findings` and `list_meetings` return at most 50, 50 and 20 entries unless `limit` says otherwise (up to 500). Each returns `total_count`, `count` and `has_more`.

A task that [bugwarrior](daily-use.md#issues-from-github-gitlab-jira-or-linear) imported from an issue tracker carries `links` in `get_project_context` and `list_todos`, and an `Issue:` line in its `taskvoice://task/{uuid}` resource, so the agent can open the issue.

A search is exact and ignores letter case. Every word must appear in the description, project, a tag or an annotation, so `LR`, `C++`, `lr=1e-2` and `--flag` work. A word of one or two characters must stand alone. Put a phrase in double quotes. A `query` with no words is an error rather than a list of everything.

### Change Taskwarrior

| Tool | What it does |
| --- | --- |
| `add_todo` | Adds a task, optionally with a due date, wait date, priority and tags |
| `log_finding` | Logs a finding. Inside a Git repository it is annotated with the branch and commit (`behavior.attach_git_context`), like `taskvoice note`. `refs` (up to 10, such as `src/x.rs:40-52`, relative to `cwd` or the repository root) add `ref: PATH:LINE@COMMIT` notes, like `note --ref` |
| `update_todo` | Changes a task's description, project, due date, wait date, priority or tags, or adds an annotation |
| `complete_todo` | Marks a task done |
| `start_todo` | Starts a task |
| `stop_todo` | Stops a started task |
| `snooze_todo` | Hides a task until a date by setting its wait date |

A successful write returns `undo_available`. When it is false, check the warning on the result or its `item`. The change reached Taskwarrior, so do not repeat it. An undo could revert an earlier change instead. The server has no delete tool.

## Prompts and resources

Prompts and resources need no `cwd`: they use the project a tool call without `cwd` would use (see [How tool calls behave](#how-tool-calls-behave)), unless a prompt's `project` argument names one. Every MCP version the server speaks has them.

The server offers three prompts, ready-made requests that your client lets you pick. Claude Code shows them as `/mcp__taskvoice__resume-work` and so on.

| Prompt | What it asks the agent |
| --- | --- |
| `resume-work` | Summarize where the project stands and suggest the next step, from a brief of its 20 most urgent open tasks (▶ marks started ones) and 10 newest findings |
| `plan-next` | Pick up to three tasks to do next and say why, optionally around a `focus`, and change tasks only after you agree |
| `log-dead-end` | Record what you tried (`what`, required) as a finding with `log_finding`, after checking with `search_findings` that it is not recorded already |

All three take an optional `project`. An unknown prompt or argument, a missing `what` and an invalid project are error `-32602`.

The resources are Markdown. Clients read a fixed resource by its URI and fill in a template's variable first:

| Resource | What it returns |
| --- | --- |
| `taskvoice://context/current` | The same kind of brief as `taskvoice context`, limited like `get_project_context` (30 tasks, 10 findings, with a line saying how many tasks were left out) |
| `taskvoice://task/{uuid}` | One task by its full UUID, from any project: status, project, dates, priority, tags, dependencies, urgency and notes. A deleted task is not found |
| `taskvoice://findings{?q}` | The project's 50 newest findings, or with `?q=` those matching the words, as in `search_findings` |
| `taskvoice://meeting/{id}` | A meeting of the project, by ID or `latest`, as in `get_meeting` but without the transcript |

The server also completes arguments as you type (`completion/complete`): `project` from projects with open tasks, `uuid` from the project's open tasks (by the start of the UUID or a word of the description) and `id` from the project's meetings and `latest`. Clients on MCP 2025-06-18 or newer also get a title for each prompt, argument and template.

## Limit what an agent can do

Start the server with one or both of these options. They are enforced on every call, not only by hiding tools.

```bash
claude mcp add taskvoice -- taskvoice mcp --read-only --lock-project paper
```

- `--read-only` lists only the six read tools, and leaves out the `log-dead-end` prompt. A call to a write tool or a request for that prompt is refused, and nothing changes.
- `--lock-project paper` confines every call to `paper` and its subprojects (such as `paper.figures`, but not `paper2`). A `project` or `cwd` argument for another project, `all_projects: true`, `any_project: true`, moving a task out of `paper` and saving without a project are all refused. A task or meeting in another project reads exactly like one that does not exist, also as a resource. `list_projects_summary` and completions show only `paper`. Prompts, resources and completions never name or use another project. Starting it with `-p` for a different project is an error.

The server's `instructions` tell the agent about both limits.

The lock decides what this server uses and returns. It does not use another repository's settings, even when a call names `paper`: a `cwd`, client folder or root counts as part of `paper` only when its own repository's project (from its `.taskvoice.toml` or folder name) is `paper` or a subproject. Otherwise a `cwd` is refused, and the client folder is ignored. Tasks without a project are outside the lock, and text inside `paper`'s own tasks, such as an annotation that names another project, is returned as written.

The lock is not a sandbox. An agent that can run shell commands can still run `task` or `taskvoice` itself, read Taskwarrior's data files or start another server. To keep an agent out of other projects, also deny it those commands in your client's permission settings.

## How tool calls behave

- **Project.** Each call uses the first of these that applies, and its result has a `scope` object saying which project was used (`project`), why (`source` and a readable `reason`) and from which folder (`directory`).
  1. The call's `cwd` (`cwd_argument`) or `project` (`project_argument`).
  2. The project from [`--lock-project`](#limit-what-an-agent-can-do) (`locked_project`), or `-p` when the server started (`startup_project`).
  3. The client's project folder: the `CLAUDE_PROJECT_DIR` environment variable that Claude Code sets (`client_project_dir`), or else the first workspace root the client reports over MCP `roots` (`client_root`; MCP 2026-07-28 has no such request).
  4. The directory the server started in (`start_directory`).
  5. The last repository taskvoice ran in, when none of the folders above is a repository (`last_repository`). [How the project is chosen](projects.md#how-the-project-is-chosen) has the full rules.

  Passing `cwd` set to the workspace root is still the most reliable; the server's `instructions` ask agents to do so.
- **Arguments.** Use the fields and types in `tools/list`. Unknown fields, `null`, unsupported enum values and limits outside the published range fail before a write. Omit optional fields to use their defaults. `id_or_uuid` accepts a number or a string; prefer the UUID, because numeric IDs change. Priorities accept any letter case (`h`, `M`) and the words `high`, `medium` and `low`.
- **Choosing a repository or project.** Every tool except `list_projects_summary` accepts `cwd`, a folder inside a repository. The other read tools, `add_todo` and `log_finding` also accept `project`. In `update_todo`, `project` sets the task's new project instead. `complete_todo`, `start_todo`, `stop_todo` and `snooze_todo` do not accept `project` (pass `cwd` or `any_project: true`).
- **Unresolved scope.** An explicit `cwd` must be an existing directory and bypasses the server’s `-p` default. If a repository name cannot supply a project, scoped operations fail. Set `project` in `.taskvoice.toml`, omit `cwd` to use a pinned project, or request access across projects where supported.
- **Other projects.** When a project is active, changing an existing task outside it is refused unless the call passes `any_project: true` (without an active project, any task can be changed). For reads and new items, a call can name any `project`, and `search_findings`, `list_meetings` and `get_meeting` accept `all_projects: true`. A [locked server](#limit-what-an-agent-can-do) refuses all of these.
- **Dates.** Due and wait dates take the same forms as `taskvoice add`: `today`, `tomorrow`, a weekday such as `friday` or `next friday` (the next one, never today), `next week` (in 7 days), `+3d`, `+2w`, `YYYY-MM-DD`, `YYYY-MM-DDTHH:MM`, `YYYY-MM-DDTHH:MM:SS`, or RFC 3339 with a time zone. A due date without a time gets `behavior.default_due_time`, a wait date 09:00. A wait date in the past is accepted, but the result has a `wait_warning`, because it hides nothing. `since` and `until` in `search_findings` take `YYYY-MM-DD`, `today`, `yesterday` or a number of days back.
- **Clearing a field.** In `update_todo`, an empty string (`""`) clears the project, due date, wait date or priority. In `add_todo` and `log_finding`, `project: ""` saves the item without a project.
- **Errors.** A tool error has `isError: true` and a message the agent can act on. Malformed requests and unknown tool or prompt names receive a JSON-RPC error; an unknown resource, including a task or meeting that does not exist, is error `-32002` before MCP 2026-07-28 and `-32602` from it. No result or error carries terminal escape sequences, other control characters except line breaks and tabs, or characters that reorder text: they are removed, also from task text and from messages that Taskwarrior or its hooks print. Here is an example of a tool error.

  ```text
  invalid date `next month`: expected `tomorrow`, a weekday such as `fri`, `next week`, `+3d`, `+2w`, `2027-01-15` or `2027-01-15T14:30`
  ```

- **Repository files.** [Markdown sync](projects.md#file-and-path-rules) requires a matching repository project. Items saved without a project skip it. `synced_markdown` is the path written, or `null` when sync is off or skipped. When writing the file fails, the change is still saved and the result has a `sync_warning` saying why.
- **No inbox tag.** `behavior.inbox_tag` is never added to tasks or findings created through MCP.
- **Order and speed.** The server answers calls one at a time, in the order they arrive, so two writes never overlap and a read sent after a write sees it. It remembers each folder's Git repository between calls and notices a commit, a branch switch or a change to `.taskvoice.toml`.

## Keep what a session found

A long agent session finds things worth keeping: why an approach failed, which setting fixed a test, what is still left to do. `taskvoice harvest` reads the end of the session when it ends and proposes those as findings and tasks in the [inbox](capture.md#review-captures-later-the-inbox). Nothing reaches Taskwarrior until you open them with `taskvoice inbox` and confirm in Review.

It is off by default, because it sends the conversation to your language model. Allow it in your own config (a repository's `.taskvoice.toml` cannot), then add the hook:

```bash
taskvoice config set agents.harvest_sessions true
taskvoice install claude-harvest           # print the Claude Code hook
taskvoice install claude-harvest --apply   # add it to ~/.claude/settings.json
taskvoice install codex-harvest --apply    # or to ~/.codex/hooks.json
```

`--apply` adds a `SessionEnd` hook that runs `taskvoice harvest --agent claude` (or `codex`), keeps the rest of the file, and saves the previous version next to it as `settings.json.taskvoice.bak`. Codex runs a new hook only after you review and trust it in `/hooks`.

When a session ends, the hook returns at once and a background process does the rest:

- It reads at most the last 4 MB of the agent's transcript and keeps the newest messages you and the agent wrote, up to `agents.harvest_max_chars` characters (12,000 by default). Tool calls, tool output, the agent's reasoning, context the agent inserted and a subagent's messages are left out.
- Known forms of keys and passwords are replaced by `[redacted]`: the value after a name such as `password`, `api_key`, `DB_PASS` or `--token`, quoted or not; `Authorization` and `Cookie` headers; a password in a URL (`postgres://user:pass@host`); private key blocks; and keys that look like one, such as `sk-…`, `ghp_…` or a long random string. This is a list of known forms, and no such list is complete: a key or password in a form it doesn't know, such as one written in ordinary prose ("the password is hunter2", "log in with hunter2"), is sent as written. Don't type secrets into a session you harvest.
- It sends that text to your language model the way a capture is sent, with the project's open tasks, and asks only for findings and follow-up tasks worth keeping.
- It queues new findings and tasks in the inbox as `Claude Code session`, and each task you save gets the note `source: Claude Code session` with the date and time; a proposal to complete or change an existing task is left out. An empty or unhelpful session queues nothing.
- Every step and problem goes to `worker.log` in the state directory, never to the agent's screen, and never with the conversation or the proposals.

Neither agent promises that its transcript format stays the same, so a later version of an agent may leave `harvest` with nothing to read until taskvoice follows it.

## Agents without MCP

`taskvoice context` prints the same kind of brief, as plain Markdown when its output goes to a program or a file. An agent that can run shell commands can call it, or you can paste its output into a chat.

```bash
taskvoice context
```

<details>
<summary>See a brief from the paper repository</summary>


```text
# taskvoice context (paper)
_Generated: 2026-12-10 22:04 +01:00_

## Open tasks (5)
- [ ] #5 Fix the flaky tokenizer test (uuid:992f6fc8 · due:2026-12-11)
- [ ] #1 Fix the tokenizer test (uuid:bc86feea)
- [ ] #2 Write the related-work section (uuid:933bbc54)
- [ ] #3 Rerun the baseline on the new data split (uuid:cf124635)
- [ ] #4 Email the co-authors about the deadline (uuid:4ff4ab43)

## Recent findings (+finding, 1)
- [2026-12-10] lr 1e-2 diverged on fp16
  - git: master@7df6a74
```

</details>

- `--format json` (or `--json`) prints the brief as JSON.
- `--all` covers every project; `--repo-only` exits silently with no output when run outside a Git repository with no explicit `-p` project (handy for session-start hooks).
- `--limit N` caps the number of open tasks shown; `--no-findings` leaves findings out, and `--findings-limit N` sets how many recent findings to include.
- It uses the project from `-p` or the Git repository you run it in, never the last repository you used. Outside a repository (without `--repo-only`) it covers every project.

An agent with a shell can also run `taskvoice add`, `taskvoice note` and `taskvoice done` directly. See [Daily commands](daily-use.md).

## Privacy

Read [what a connected agent can access](privacy.md#coding-agents), including how to limit the data you share when using a brief.

Next: [Undo changes and recover failed captures](undo-and-retry.md) · [How the project is chosen](projects.md#how-the-project-is-chosen) · [Privacy and your data](privacy.md)
