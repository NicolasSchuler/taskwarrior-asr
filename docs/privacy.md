# Privacy and your data

For anyone deciding whether to trust taskvoice with their speech and tasks: see what leaves your machine and when, what a connected agent sees, what is stored locally, and how to delete it.

## What leaves your machine

taskvoice connects to two servers only: the speech-to-text server and the LLM server you configured. Cross-host HTTP redirects are blocked, and taskvoice has no telemetry, no update check and no other network traffic. If both servers run on your own machine, taskvoice sends nothing off it. A coding agent you connect is a separate case; see [Coding agents](#coding-agents).

| When | Sent to | What is sent |
| --- | --- | --- |
| Voice capture (`taskvoice`, `record`, the hotkey, retrying a saved recording) and a spoken `ask` question | Speech-to-text | The recording and its file name (such as `audio.wav` or the `--file` name), the model name, the language hint if you set one, and your vocabulary as a spelling hint |
| A meeting recording or meeting audio file | Speech-to-text | The audio (live recordings and WAV files in chunks) and chunk/file name, with your vocabulary, the attendee names and the end of the previous chunk's transcript as hints |
| Captures structured by the LLM (`taskvoice`, `record`, `text`, the hotkey, and retrying saved audio or a transcript; retrying saved `items` skips the LLM) | LLM | The transcript or typed text; today's date and time with a short calendar of the coming days; the active project, finding tag, repository tags and vocabulary; names of your Taskwarrior projects and tags; the most relevant open tasks (ID, description, due date); your instructions |
| `ask` | LLM | The question, plus a capped selection of open tasks, recently completed tasks and findings, ranked by keyword and sent with their annotations |
| `digest --summarize` | LLM | Descriptions of recently completed tasks and findings, a few counts and the project name |
| A meeting summary (`meeting`, `meeting reprocess`) | LLM | The full transcript, the title, attendee names and bookmarks, your instructions, and the same kind of task snapshot a capture sends |
| `taskvoice doctor` | Both | A short silent recording and a tiny test prompt, with your configured models |

- The project and tag names come from your whole Taskwarrior database, not only the current project. For a capture without a project, the open tasks also come from all projects.
- `init`, `add`, `note`, `done`, `today`, `triage`, `findings`, `status`, `context`, `undo`, `perf`, `digest` without `--summarize`, `retry --list`, `retry --drop`, `meeting list`, `meeting show`, `meeting delete`, `install` and the MCP server send nothing anywhere.
- What a server does with what it receives is up to that server. With a cloud provider, its data policy applies.

### Current limits

These are today's limits on what is sent. They are not promises and may change in any version.

- Captures: up to 15 open tasks, 25 project names, 30 tag names and a 14-day calendar.
- Meeting summaries: up to 25 open tasks, with the same project and tag limits.
- `ask`: up to 120 open tasks, 40 tasks completed in the last 30 days and 100 findings.
- `digest --summarize`: up to 40 completed tasks and 40 findings.
- `doctor`: one second of silence.

## Coding agents

The MCP server (`taskvoice mcp`) itself sends nothing over the network: it only answers the agent that started it, and it never records audio or calls your servers. But the agent sees everything its tool calls return, and a cloud-hosted agent sends that to its provider:

- task descriptions, projects, tags, dates and priorities
- annotations, including `transcript:` annotations with your raw words and `git:` annotations with branch and commit
- findings
- the task counts of every project
- meeting summaries, decisions and attendee names, and full meeting transcripts when the agent asks for them

A pinned project (`-p`) only sets the default: an agent can read any project. Anything you paste into an agent's chat, such as `taskvoice context` output, reaches its provider the same way. See [Share tasks with your coding agent](coding-agents.md).

## Files written into your repository

Two settings in a repository's `.taskvoice.toml` write files inside that repository:

- `sync_markdown`: a Markdown copy of the project's open tasks and recent findings, including their annotations (and so the `transcript:` annotations). It is rewritten after every change made while working in that repository, including changes made through MCP (note that `taskvoice undo` only refreshes the current directory's `sync_markdown`).
- `meetings_dir`: meeting summaries, each including the full transcript.

New files follow your process umask. Replacing an existing file preserves its Unix permission bits. Git can commit these files like any other file. If you do not want them in your history, ignore them. For example, if both paths are inside `.taskvoice/`:

```bash
echo ".taskvoice/" >> .gitignore
```

See [Per-repository settings](projects.md#per-repository-settings).

## Diagnostics

Server failure messages use the endpoint origin, status and a short error category. Taskvoice omits raw error bodies and model replies from those messages because a provider may repeat credentials, task content or transcripts. The receipts, editor drafts, meeting notes and saved inputs below can still contain that information.

## Notifications

A desktop notification after a capture, `add`, `note`, `done` or a meeting lists the first few saved items with their descriptions (a meeting that saves only a summary, with `--no-tasks` or no proposed items, notifies with its title and file path), and your system may keep it in its notification history. Turn notifications off with `behavior.notify = false`, or for one run with `--no-notify`. [Hotkey, Kitty and shell](integrations.md) explains when they appear.

## What is stored on your machine

- **Tasks and findings** live only in your Taskwarrior database. taskvoice keeps no second task store, but its undo history holds copies of what each change touched.
- **Annotations** are stored with the task in Taskwarrior:
  - `transcript: …` holds your raw words on new tasks and findings from a capture, unless you turned off `behavior.annotate_transcript`. It is skipped when one capture creates tasks in more than one project, so words about one project do not land in another ([Capture and review](capture.md)).
  - `git: BRANCH@COMMIT` marks findings logged inside a Git repository, unless you turned off `behavior.attach_git_context`.
  - `meeting: TITLE (FILE)` marks tasks from a meeting.
- **The config file** holds your server addresses, models, vocabulary and possibly API keys. `taskvoice init` writes it readable only by you. See [Configuration](configuration.md).
- **The state directory** holds everything else: `TASKVOICE_STATE_DIR` if set, else `$XDG_STATE_HOME/taskvoice`, else `~/.local/state/taskvoice`.

| In the state directory | What it holds | Cleanup |
| --- | --- | --- |
| `history.jsonl` | Undo history: each change and the earlier state of the tasks it touched | Trimmed automatically, oldest first |
| `perf.jsonl` | Timings, counts, model names and project names, never transcripts or task text. Off with `behavior.record_metrics = false` | Trimmed automatically |
| `last_repo` | Path and project of the last repository you used | Overwritten each time |
| `processing/` | Recordings and transcripts in progress, including captures with a `commit-started` marker | Removed after success or cancellation. The next retry picks up an interrupted recording only when no write could have started. Cleanup failures can leave a `.consumed` directory. |
| `failed/` | Captures waiting for `taskvoice retry`: a recording, a transcript or unsaved items, with their project and any instructions given for that capture | Never. Kept until a successful retry or `taskvoice retry NAME --drop` |
| `failed/*.committing` and `failed/*.uncertain` | Original saved input or details of an operation whose result needs checking | Retained for [manual reconciliation](undo-and-retry.md#if-a-write-might-have-succeeded), excluded from the retry queue |
| `meeting_sessions/` | Meeting records: transcript, summary, bookmarks, and chunk audio while `meeting.keep_audio` is on, if any chunk failed, or if all chunks were silent | Never. Kept until `taskvoice meeting delete` |
| `meetings/` | Meeting summaries in Markdown, including the transcript, when no other folder is configured | Never. `meeting delete --delete-markdown` removes a summary |
| `worker.log` | What the hotkey worker did. Never transcripts, task text, instructions or keys | Trimmed automatically |
| `tmp/` | Drafts from the Review screen's editor | Deleted after editing. A draft that failed to parse is kept and deleted automatically later |
| `status_cooldown/` | Timestamps for `status --cooldown` | Never |
| `capture.pid` | Exists only while a hotkey recording runs | Removed when the recording ends; a leftover one is removed by the next `toggle` |
| `*.lock` | Small files that keep parallel runs from clashing | Never |

Each leaf directory taskvoice creates inside its state directory is private to your user (`0700`) and its files are readable only by you (`0600`), except the `status_cooldown/` stamps, which rely on their private folder. Files written outside it (`sync_markdown`, a repository's `meetings_dir`, a custom `meeting.dir`, or an explicit `-o PATH`) follow your process umask when new and preserve existing Unix permission bits on replacement.

## Delete your data

1. Stop any running taskvoice command and any hotkey recording.
2. Optional: remove tasks, findings or `transcript:` annotations you no longer want with Taskwarrior's own `delete` and `denotate` commands. Outside Taskwarrior, copies exist only in the files from step 3 and in the state directory, which step 5 deletes.
3. Delete the files taskvoice wrote outside its state directory: any summaries saved in `meeting.dir` (delete individual files or run `taskvoice meeting delete MEETING_ID --delete-markdown` rather than removing a shared folder), any summaries written with `-o PATH`, and each repository's `sync_markdown` file and `meetings_dir` summaries. If you committed them, they are also in your Git history.
4. See which folder is your state directory, and make sure it is dedicated to taskvoice before removing it:

   ```bash
   echo "${TASKVOICE_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/taskvoice}"
   ```

5. Delete that state directory with your undo history, saved captures, meetings and logs. After this, `taskvoice undo` cannot revert earlier changes:

   ```bash
   rm -rf "${TASKVOICE_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/taskvoice}"
   ```

6. Delete the config file, which may hold an API key. If you use `--config` or `TASKVOICE_CONFIG`, delete that file instead:

   ```bash
   rm "${XDG_CONFIG_HOME:-$HOME/.config}/taskvoice/config.toml"
   ```

7. Optional: remove the integrations you set up, for example `claude mcp remove taskvoice` for Claude Code, and the hotkey, Kitty and shell snippets you added.
8. Optional: clear your system's notification history, and check your cloud providers' retention settings if you used any.

Next: [Share tasks with your coding agent](coding-agents.md) · [Configuration](configuration.md) · [Undo changes and recover failed captures](undo-and-retry.md)
