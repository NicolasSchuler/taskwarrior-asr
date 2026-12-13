# Share tasks with your coding agent

Give a coding agent a project brief, or connect it over the Model Context Protocol (MCP) to read and update Taskwarrior.

[Connect](#connect-your-agent) · [Check access](#check-the-connection) · [Tools](#tools) · [Project scope](#how-tool-calls-behave) · [Use a brief instead](#agents-without-mcp)

## Try it without any speech or LLM server

[Install taskvoice and Taskwarrior](getting-started.md), then run this in the repository you want to share.

```bash
taskvoice context
```

Check the heading, ready tasks and recent findings. You can [share a smaller brief](#agents-without-mcp) without connecting anything. Both the brief and the MCP server work without `taskvoice init`, a microphone or a model server in taskvoice.

> **Before connecting**, check your client’s tool permissions. Agents can see returned data, including annotations and requested meeting transcripts. A cloud agent may send it to its provider. Write tools change Taskwarrior directly, without Review. Choosing a default project still allows requests for other projects. See [agent privacy](privacy.md#coding-agents).

## Connect your agent

Choose one method. Each starts `taskvoice mcp` as a local process communicating over standard input and output (stdio).

### Claude Code

1. From your repository, register the server with the default [local scope](https://code.claude.com/docs/en/mcp#local-scope).

   ```bash
   claude mcp add taskvoice -- taskvoice mcp
   ```

   This makes the server available to you in this project. For all your repositories, add `--scope user` immediately after `add`.

2. Check that taskvoice appears in the list.

   ```bash
   claude mcp list
   ```

### Antigravity CLI

1. Preview the registration command, optional read-tool allowlist and instructions for `AGENTS.md`.

   ```bash
   taskvoice install agy
   ```

2. To register the server, run the command below. It runs the registration command shown in the preview. You choose whether to add the allowlist and instructions separately.

   ```bash
   taskvoice install agy --apply
   ```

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

If a desktop client cannot find `taskvoice` on its `PATH`, use the absolute path printed by `command -v taskvoice`. To set a default project such as `paper`, use `"args": ["-p", "paper", "mcp"]`.

## Check the connection

1. Open the agent in the same repository and start with a read.

   > Use taskvoice’s get_project_context with this repository’s absolute path as cwd. Tell me the project name and the first ready task, if any. Leave everything unchanged.

2. Compare the answer with `taskvoice context`. If projects differ, [check the working directory and project settings](#how-tool-calls-behave).

3. Optional: to test a write, ask for a single task you want to keep. For example, “Add one task called ‘Send draft’ to this project and show me the receipt.” Confirm it with `taskvoice today --plain`.

4. Optional: [preview undo](undo-and-retry.md#preview-and-undo) with `taskvoice undo --dry-run`. Each recorded write is a separate step, newest first **across all projects**. Inspect the preview before each undo.

<details>
<summary>Check server startup without a client</summary>

This shell command passes one JSON-RPC request to the server.

```bash
echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' | taskvoice mcp
```

Look for a one-line response with `serverInfo.name` set to `taskvoice` and entries for `tools` and `resources` in `capabilities`. The server accepts one JSON-RPC message per line, including batch requests.

</details>

## Tools

Your MCP client shows each tool's full argument schema, which comes from the server's `tools/list` reply. The tables say what each tool is for.

### Read project data

| Tool | What it returns |
| --- | --- |
| `get_project_context` | The project's open tasks that are ready now, and its recent findings, as data and as a Markdown brief |
| `list_todos` | Tasks filtered by status (pending, completed or all) and tag. Findings are left out unless the tag filter is the finding tag |
| `search_findings` | Findings (matched using the active project's `finding_tag`) that contain every keyword you give (in the description, project, tags or annotations), newest first, in one project or all |
| `list_projects_summary` | Every project that has open or waiting tasks, with its counts of open, active, overdue, waiting and stale tasks |
| `list_meetings` | Recorded meetings with date, duration and attendees, optionally searched by keyword |
| `get_meeting` | One meeting's summary, decisions, open questions, bookmarks and tasks. The full transcript only when asked for |

### Change Taskwarrior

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

- **Project.** Without a directory or project argument, a call can use a pinned project, the server’s starting repository or the last repository used. [How the project is chosen](projects.md#how-the-project-is-chosen) has the full order.
- **Arguments.** Use the fields and types in `tools/list`. Unknown fields, `null`, unsupported enum values and limits outside the published range fail before a write. Omit optional fields to use their defaults.
- **Choosing a repository or project.** Every tool except `list_projects_summary` accepts `cwd`, a folder inside a repository. The other read tools, `add_todo` and `log_finding` also accept `project`. In `update_todo`, `project` sets the task's new project instead. `complete_todo`, `start_todo`, `stop_todo` and `snooze_todo` do not accept `project` (pass `cwd` or `any_project: true`).
- **Unresolved scope.** An explicit `cwd` must be an existing directory and bypasses the server’s `-p` default. If a repository name cannot supply a project, scoped operations fail. Set `project` in `.taskvoice.toml`, omit `cwd` to use a pinned project, or request access across projects where supported.
- **Other projects.** When a project is active, changing an existing task outside it is refused unless the call passes `any_project: true` (in global scope, with no active project, any task can be changed). For reads and new items, a call can name any `project`, and `search_findings`, `list_meetings` and `get_meeting` accept `all_projects: true`.
- **Dates.** Use `YYYY-MM-DD`, `YYYY-MM-DDTHH:MM`, `YYYY-MM-DDTHH:MM:SS`, or RFC 3339 with a time zone. Words such as `tomorrow` or `+3d` work on the command line but are refused here. A due date without a time gets `behavior.default_due_time`.
- **Clearing a field.** In `update_todo`, an empty string (`""`) clears the project, due date, wait date or priority. In `add_todo` and `log_finding`, `project: ""` saves the item without a project.
- **Errors.** A tool error has `isError: true` and a message the agent can act on. Malformed requests and unknown tool names receive a JSON-RPC error. Here is an example of a tool error.

  ```text
  invalid due/wait date `tomorrow`: expected YYYY-MM-DD or YYYY-MM-DDTHH:MM:SS
  ```

- **Repository files.** [Markdown sync](projects.md#file-and-path-rules) requires a matching repository project. Explicitly global additions skip it. A `null` value for `synced_markdown` can mean sync was off, skipped or failed. Check the write receipt before taking further action.
- **No inbox tag.** `behavior.inbox_tag` is never added to tasks or findings created through MCP.

## Agents without MCP

`taskvoice context` prints the same kind of brief as plain Markdown without colors. An agent that can run shell commands can call it, or you can paste its output into a chat.

```bash
taskvoice context
```

<details>
<summary>See a brief from the paper repository</summary>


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

</details>

- `--format json` (or `--json`) prints the brief as JSON.
- `--all` covers every project.
- `--no-findings` leaves findings out, and `--findings-limit N` sets how many recent findings to include.
- It uses the project from `-p` or the Git repository you run it in, never the last repository you used. Outside a repository it covers every project.

An agent with a shell can also run `taskvoice add`, `taskvoice note` and `taskvoice done` directly. See [Daily commands](daily-use.md).

## Privacy

Read [what a connected agent can access](privacy.md#coding-agents), including how to limit the data you share when using a brief.

Next: [Undo changes and recover failed captures](undo-and-retry.md) · [How the project is chosen](projects.md#how-the-project-is-chosen) · [Privacy and your data](privacy.md)
