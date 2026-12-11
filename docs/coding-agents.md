# Share tasks with your coding agent

For anyone who works with a coding agent such as Claude Code: connect taskvoice over MCP so the agent can read and update the same repo-scoped tasks and findings you capture.

## Try it without any speech or LLM server

The MCP server needs only Taskwarrior. It never records audio and never calls your speech-to-text or LLM server, so you can try it before you run `taskvoice init`. You need taskvoice and Taskwarrior installed (see [Getting started](getting-started.md)) and Claude Code.

1. Go to a Git repository. `YOUR_REPO` is the path to any repository you work in:

   ```bash
   cd YOUR_REPO
   ```

2. Add a task for the agent to find:

   ```bash
   taskvoice add "Fix the flaky tokenizer test" --due tomorrow
   ```

   Example output (the ID and project depend on your repository):

   ```text
   ✓ #5  Fix the flaky tokenizer test  proj:paper · due:Tomorrow
     undo: taskvoice undo
   ```

3. Register taskvoice with Claude Code for all your repositories:

   ```bash
   claude mcp add --scope user taskvoice -- taskvoice mcp
   ```

4. Start Claude Code in the same repository and ask it something like this:

   ```text
   Use taskvoice to show the open tasks for this repo. Mark the flaky tokenizer test as done and add a task to write a regression test for it, due Friday.
   ```

5. See the result in your daily view. The new task is listed and the completed one is gone. Press <kbd>q</kbd> to leave:

   ```bash
   taskvoice today
   ```

6. Preview what undo would take back:

   ```bash
   taskvoice undo --dry-run
   ```

   Example output:

   ```text
   ⚠ dry-run: Would revert 1 item(s) from batch 61968017 via mcp:
     - Write a regression test for the tokenizer
   ```

7. Undo the agent's changes. Each recorded tool call is one undo step. Check that the preview matches the expected change before each undo.

   ```bash
   taskvoice undo
   ```

How undo works:

- It reverts the newest change first, across all projects, and each run goes one step further back. If you captured something in another repository in the meantime, that is undone first.
- It covers task changes from captures, `add`, `note`, `done`, `today`, `triage` and MCP tools.
- It does not cover file operations such as `meeting delete`, `retry --drop` or `install --apply`.

See [Undo changes and recover failed captures](undo-and-retry.md).

## Connect your agent

The server speaks MCP over stdin and stdout. Any MCP client that can launch a local (stdio) server can use it: the command is `taskvoice` and the only argument is `mcp`.

**Claude Code:**

```bash
claude mcp add --scope user taskvoice -- taskvoice mcp
```

`--scope user` makes the server available in every repository. Without it, Claude Code registers the server only for the directory you ran the command in. Run `claude mcp list` to check that it is registered.

**Antigravity CLI:**

```bash
taskvoice install agy --apply
```

This runs `agy mcp add taskvoice taskvoice mcp` for you. Without `--apply`, `taskvoice install agy` only prints that command. Both forms also print an optional allowlist that lets the main read-only tools run without prompts, and a short `AGENTS.md` snippet that tells the agent when to use the tools. The snippet works in other agents' instruction files too, such as `CLAUDE.md`.

**Other MCP clients:** clients that keep their servers in a JSON file usually take an entry like this (the file name and location depend on the client):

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

Tip: desktop apps often do not see your shell's `PATH`. If the client cannot find `taskvoice`, use the absolute path that `command -v taskvoice` prints as the command.

**Pin a project:** add `-p PROJECT` to the command, where `PROJECT` is a Taskwarrior project name, for example `"args": ["-p", "PROJECT", "mcp"]`. Calls that name no project then use `PROJECT` instead of the repository the server was started in. A pinned project is a default, not a limit: a call can still name another project.

Optional: check that the server starts. It answers on one line and needs no speech or LLM server:

```bash
echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' | taskvoice mcp
```

```text
{"jsonrpc":"2.0","id":1,"result":{"capabilities":{"resources":{},"tools":{}},"protocolVersion":"2024-11-05","serverInfo":{"name":"taskvoice","version":"0.1.0"}}}
```

Protocol details for client authors: MCP over stdio, JSON-RPC 2.0 with one message per line, protocol versions `2025-03-26` and `2024-11-05`, and batch requests are accepted.

## Tools

Your MCP client shows each tool's full argument schema, which comes from the server's `tools/list` reply. The tables say what each tool is for.

**Read tools:**

| Tool | What it returns |
| --- | --- |
| `get_project_context` | The project's open tasks that are ready now, and its recent findings, as data and as a Markdown brief |
| `list_todos` | Tasks filtered by status (pending, completed or all) and tag. Findings are left out unless the tag filter is the finding tag |
| `search_findings` | Findings (matched using the active project's `finding_tag`) that contain every keyword you give (in the description, project, tags or annotations), newest first, in one project or all |
| `list_projects_summary` | Every project that has open or waiting tasks, with its counts of open, active, overdue, waiting and stale tasks |
| `list_meetings` | Recorded meetings with date, duration and attendees, optionally searched by keyword |
| `get_meeting` | One meeting's summary, decisions, open questions, bookmarks and tasks. The full transcript only when asked for |

**Write tools:**

| Tool | What it does |
| --- | --- |
| `add_todo` | Adds a task, optionally with a due date, wait date, priority and tags |
| `log_finding` | Logs a finding. Inside a Git repository it is annotated with the branch and commit (`behavior.attach_git_context`), like `taskvoice note` |
| `update_todo` | Changes a task's description, project, due date, wait date, priority or tags, or adds an annotation |
| `complete_todo` | Marks a task done |
| `start_todo` | Starts a task |
| `stop_todo` | Stops a started task |
| `snooze_todo` | Hides a task until a date by setting its wait date |

A successful write returns `undo_available`. When it is false, check the warning on the result or its `item`. The change reached Taskwarrior, but undo could affect an earlier change. Avoid repeating the write. The server has no delete tool.

## The context resource

The server also offers one resource, `taskvoice://context/current`. It is the same kind of Markdown brief as `taskvoice context` (open tasks and recent findings) for the server's default project.

## How tool calls behave

- **Project.** A call that names no `cwd` or `project` uses the project pinned with `-p`, else the repository the server was started in. [How the project is chosen](projects.md#how-the-project-is-chosen) has the full order.
- **Arguments.** Use the fields and types in `tools/list`. Unknown fields, `null`, unsupported enum values and limits outside the published range fail before a write. Omit optional fields to use their defaults.
- **Choosing a repository or project.** Every tool except `list_projects_summary` accepts `cwd`, a folder inside a repository. The other read tools, `add_todo` and `log_finding` also accept `project`. In `update_todo`, `project` sets the task's new project instead. `complete_todo`, `start_todo`, `stop_todo` and `snooze_todo` do not accept `project` (pass `cwd` or `any_project: true`).
- **Unresolved scope.** An explicit `cwd` must be an existing directory. If a repository name cannot provide a project, scoped reads, the context resource and changes to existing tasks fail. Set a project in `.taskvoice.toml`, pin one with `-p`, or explicitly request access across projects where the tool supports it.
- **Other projects.** When a project is active, changing an existing task outside it is refused unless the call passes `any_project: true` (in global scope, with no active project, any task can be changed). Reading and adding are not limited: a call can name any `project`, and `search_findings`, `list_meetings` and `get_meeting` accept `all_projects: true`.
- **Dates.** Dates must be ISO dates or times: `YYYY-MM-DD`, `YYYY-MM-DDTHH:MM`, `YYYY-MM-DDTHH:MM:SS`, or RFC 3339 with a time zone. Words such as `tomorrow` or `+3d` work on the command line but are refused here. A due date without a time gets `behavior.default_due_time`.
- **Clearing a field.** In `update_todo`, an empty string (`""`) clears the project, due date, wait date or priority. In `add_todo` and `log_finding`, `project: ""` saves the item without a project.
- **Errors.** A tool error has `isError: true` and a message the agent can act on. Malformed requests and unknown tool names receive a JSON-RPC error. Here is an example of a tool error.

  ```text
  invalid due/wait date `tomorrow`: expected YYYY-MM-DD or YYYY-MM-DDTHH:MM:SS
  ```

- **Repository files.** If the repository's `.taskvoice.toml` sets `sync_markdown`, every change through MCP tries to rewrite that file, as other taskvoice commands do. If rewriting fails, the Taskwarrior change still succeeds and `synced_markdown` is `null`.
- **No inbox tag.** `behavior.inbox_tag` is never added to tasks or findings created through MCP.

## Agents without MCP

`taskvoice context` prints the same kind of brief as plain Markdown without colors. An agent that can run shell commands can call it, or you can paste its output into a chat.

```bash
taskvoice context
```

Example output (from a sandbox repository):

```text
# Taskvoice Context (paper)
_Generated: 2026-12-10 22:04 +01:00_

## Open TODOs (5)
- [ ] #5 Fix the flaky tokenizer test (uuid:992f6fc8 · due:2026-12-11)
- [ ] #1 Fix the tokenizer test (uuid:bc86feea)
- [ ] #2 Write the related-work section (uuid:933bbc54)
- [ ] #3 Rerun the baseline on the new data split (uuid:cf124635)
- [ ] #4 Email the co-authors about the deadline (uuid:4ff4ab43)

## Recent Findings (+finding, 1)
- [2026-12-10] lr 1e-2 diverged on fp16
  - git: master@7df6a74
```

- `--format json` (or `--json`) prints the brief as JSON.
- `--all` covers every project.
- `--no-findings` leaves findings out, and `--findings-limit N` sets how many recent findings to include.
- It uses the project from `-p` or the Git repository you run it in, never the last repository you used. Outside a repository it covers every project.

An agent with a shell can also run `taskvoice add`, `taskvoice note` and `taskvoice done` directly. See [Daily commands](daily-use.md).

## Privacy

A connected agent sees everything the tools return, including annotations and meeting transcripts, and a cloud-hosted agent sends that to its provider. See [Privacy: coding agents](privacy.md#coding-agents).

Next: [Undo changes and recover failed captures](undo-and-retry.md) · [How the project is chosen](projects.md#how-the-project-is-chosen) · [Privacy and your data](privacy.md)
