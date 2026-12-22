# Privacy and your data

Before sharing a recording, repository or project brief, check where the data goes and which copies remain.

[Providers](#what-leaves-your-machine) · [Coding agents](#coding-agents) · [Git](#files-written-into-your-repository) · [Local storage](#what-is-stored-on-your-machine) · [Delete data](#delete-your-data)

## What leaves your machine

To keep a workflow independent of speech and language providers, use [direct commands](daily-use.md#quick-commands-no-ai-needed) such as `add`, `note`, `done` and `today`. `taskvoice context` also works locally. What you do with its output matters.

For captures, taskvoice connects to the [servers you configure](connect-servers.md). It blocks cross-host redirects and has no built-in telemetry or update check. Local endpoints can still forward requests, so check the provider’s settings and retention policy. Taskwarrior sync, [coding agents](#coding-agents) and notifications are separate ways data can travel.

> **Project scope matters.** A capture can send project and tag names from your whole Taskwarrior database. With no active project, it can also include open tasks across projects. Check [project selection](projects.md#how-the-project-is-chosen) before capturing.

| When | Sent to | What is sent |
| --- | --- | --- |
| Voice capture (`taskvoice`, `record`, the hotkey, retrying a saved recording) and a spoken `ask` question | Speech-to-text | The recording (a WAV `--file` converted to 16 kHz mono) and its file name (such as `audio.wav` or the `--file` name), the model name, the language hint if you set one, and your vocabulary as a spelling hint |
| A meeting recording or meeting audio file | Speech-to-text | The audio (live recordings and WAV files in chunks) and chunk/file name, with your vocabulary, the attendee names and the end of the previous chunk's transcript as hints. With [`--system-audio`](meetings.md#record-what-the-computer-plays) (off unless you pass it), the audio also holds what the computer played, such as the other people in a call. With [speaker labels](meetings.md#speakers) on (off by default), also the request to tell speakers apart; `diarized_json` sends no hints |
| Voice or text capture, including the hotkey and retries from audio or a transcript | LLM | Text, date, time, a short calendar, project, finding and repository tags, the repository's `language` if set, vocabulary, instructions, project and tag names, and relevant open tasks (ID, description, due date) |
| `ask` | LLM | The question, plus a selection of open tasks, recently completed tasks and findings, with their annotations, up to `ask.context_chars` characters: the most urgent open tasks, then those matching the question's keywords, then the rest while there is room |
| `ask` with `llm.embedding_model` set (off by default), when not everything fits in `ask.context_chars` | LLM server's `/embeddings` | The question and, unless already cached, the description and annotations of every open task, recently completed task and finding in scope (at most 256 per question), with the embedding model's name. See [Search by meaning](daily-use.md#search-by-meaning) |
| `digest --summarize` | LLM | Descriptions of recently completed tasks and findings, a few counts and the project name |
| A meeting summary (`meeting`, `meeting reprocess`) | LLM | The full transcript (with `Speaker N` labels when the server told speakers apart), the title, attendee names and bookmarks, your instructions, and the same kind of task snapshot a capture sends |
| `taskvoice doctor` | Both | A short silent recording and a tiny test prompt, with your configured models |
| While you record a capture or a spoken `ask` question, including with the hotkey, and while a `--file` is transcribed | Both (only the LLM for `--file`) | A bare `GET <base_url>/models`, repeated every 45 seconds during long recordings, so the connection is open when the recording ends. It carries neither your API key nor anything you said, and the reply is ignored. Servers on this machine (`localhost`, `127.0.0.1`) and `asr.command` are skipped. The server learns that you started recording, even if you cancel |

With `asr.command` set, recordings go to that program on your computer instead of the speech-to-text server. Fields you add to `[asr.extra_fields]` or `[llm.extra_body]` go with every request to that server, and `asr.send_prompt = false` leaves the vocabulary hint out. See [Server options without a setting](connect-servers.md#server-options-without-a-setting).

Your vocabulary includes the spellings you [remembered](capture.md#remember-corrected-spellings) with `taskvoice spellings add` for the capture's project, not the words they were heard as. Review only suggests that command, and `behavior.remember_spellings = false` stops sending them.

Vocabulary and instructions from a repository's `.taskvoice.toml` are sent only after you approve that text. Until then, captures leave them out and say so. See [Approve text for your models](projects.md#approve-text-for-your-models).

Retrying saved `items` skips both providers. `init`, direct task commands, `triage`, `findings`, `status`, `standup`, `context`, `undo`, `perf`, plain `digest`, listing or dropping retries, listing, showing, sharing or deleting meetings, `install` and the MCP server do not send requests to speech or language providers.

### Other people's voices

A meeting records the people in the room through your microphone. With `meeting --system-audio`, it also records what the computer plays: everyone else in a call, a video, a notification sound. That sound goes into the chunks, the transcript, the summary and the note like your own words. It is off unless you pass the flag, for one meeting at a time, and taskvoice reminds you before it starts to tell the others and record only with their consent. Recording people without it can be against the law where you or they are.

### Current limits

These limits can change between versions.

| Request | Maximum context |
| --- | --- |
| Capture | 15 open tasks, 25 project names, 30 tag names and a 14-day calendar |
| Meeting summary | 25 open tasks, with the same project and tag limits |
| `ask` | 16,000 characters of task data (`ask.context_chars`), and at most 120 open tasks, 40 tasks completed in the last 30 days and 100 findings |
| `digest --summarize` | 40 completed tasks and 40 findings |
| `doctor` audio check | One second of silence |

## Coding agents

`taskvoice mcp` communicates with the client that launched it over standard input and output. It never records audio or contacts your model servers. A connected client sees everything its tool calls, prompts, resources and completions return and may send this information to a cloud provider.

- task descriptions, projects, tags, dates and priorities
- annotations, including `transcript:` annotations with your raw words and `git:` annotations with branch and commit
- findings
- the task counts of every project
- meeting summaries, decisions and attendee names, and full meeting transcripts when the agent asks for them

Pinning a project with `-p` sets a default. An agent can still read any project. `taskvoice mcp --lock-project NAME` confines it to one project, and `--read-only` stops it from changing anything; see [limit what an agent can do](coding-agents.md#limit-what-an-agent-can-do). For a smaller, one-time brief, inspect `taskvoice context --no-findings` and share only the lines you choose. See [coding agents](coding-agents.md).

## Files written into your repository

Check these two [repository settings](projects.md#per-repository-settings) before you commit files.

- `sync_markdown` writes a brief with ready tasks and recent findings. It may include annotations with your original words. Changes through MCP can update the file. Undo refreshes only the current directory’s file.
- `meetings_dir` stores summaries with full transcripts.

To pass a meeting's notes on, use [`meeting share`](meetings.md#share-a-meeting) instead of the note itself: its copy leaves out the transcript, bookmarks, meeting ID, warnings and task numbers unless you ask for them, and shows your home folder as `~`. It only prints or writes a local file.

New files follow your process umask. Replacing an existing file preserves its Unix permission bits. For example, if both paths are under `.taskvoice/`, add this line to the repository’s `.gitignore` before staging the files.

```text
.taskvoice/
```

Check `git status`. Ignoring a file does not remove a tracked copy or erase earlier commits.

## Diagnostics

Server failure messages use the endpoint origin, status and a short error category. Taskvoice omits raw error bodies and model replies from those messages because a provider may repeat credentials, task content or transcripts. The receipts, editor drafts, meeting notes and saved inputs below can still contain that information.

## Notifications

Notifications can show saved task descriptions. A meeting's notification names it by its ID, never by its title, attendees or note file. When Taskwarrior refuses a change, or saves it but reports an error, the notification shows its message (or a hook's), which can name a task. Your spoken words are cut out of that message. Your system may keep a history of these messages.

Use `--no-notify` for one run or set `behavior.notify = false` in [your config](configuration.md). See [when notifications appear](integrations.md#desktop-notifications).

## What is stored on your machine

- **Taskwarrior** stores tasks and findings. Undo history also holds copies of what changed.
- **Annotations** are stored with the task.
  - `transcript: …` can hold your words on new tasks and findings. Skipping a proposal suppresses the unedited transcript. See [transcript annotations](capture.md#transcript-annotations) for the other exceptions and how to switch them off.
  - `git: BRANCH@COMMIT` can mark findings logged inside a Git repository. `taskvoice note --global` skips it. Turn off `behavior.attach_git_context` to disable Git annotations.
  - `ref: PATH:LINE@COMMIT` marks a finding with code you named (`note --ref`, `log_finding.refs`). Only the path relative to the repository, the lines and the commit are stored, never the file's contents. Without `behavior.attach_git_context` the commit is left out.
  - `meeting: TITLE (FILE)` marks tasks from a meeting.
- **The config file** holds your server addresses, models, vocabulary and possibly API keys. `taskvoice init` writes it readable only by you. See [Configuration](configuration.md).
- **The state directory** defaults to `$XDG_STATE_HOME/taskvoice` or `~/.local/state/taskvoice`. `TASKVOICE_STATE_DIR` overrides both.

| In the state directory | What it holds | Cleanup |
| --- | --- | --- |
| `history.jsonl` | Undo history: each change and the earlier state of the tasks it touched | Trimmed automatically, oldest first |
| `perf.jsonl` | Timings, counts, model names and project names, never transcripts or task text. Off with `behavior.record_metrics = false` | Trimmed automatically |
| `last_repo` | Path and project of the last repository you used | Overwritten each time |
| `embeddings.bin` | Only with `llm.embedding_model` set: vectors the embedding model returned for your tasks and findings, each keyed by a SHA-256 digest of the model name and the text (not the text). Never the question | Kept below 8 MiB, least recently used first. Delete the file to clear it |
| `spellings.json` | Spellings you remembered with `taskvoice spellings add`: the spelling, what it was heard as if you said, its project and when | Never. `taskvoice spellings remove` forgets one; at most 200 are kept |
| `repo_trust.json` | Your decisions about repositories' `.taskvoice.toml` text: the file's path, a SHA-256 digest of the text (not the text), approved or declined, and when | Never. `taskvoice trust --revoke` removes one |
| `processing/` | Recordings and transcripts in progress, including captures with a `commit-started` marker | Removed after success or cancellation. The next retry picks up an interrupted recording only when no write could have started. Cleanup failures can leave a `.consumed` directory, which the next `taskvoice retry` deletes once the process that owned it has exited. |
| `failed/` | Captures waiting for `taskvoice retry`: a recording, a transcript or unsaved items, with their project and any instructions given for that capture | Never. Kept until a successful retry or `taskvoice retry NAME --drop` |
| `failed/*.committing` and `failed/*.uncertain` | Original saved input or details of an operation whose result needs checking | Retained for [manual reconciliation](undo-and-retry.md#if-a-write-might-have-succeeded), excluded from the retry queue |
| `meeting_sessions/` | Meeting records: transcript, summary, bookmarks, speaker turns and the attendee names given to them when the server told speakers apart, the tasks saved from the meeting, and chunk audio while `meeting.keep_audio` is on, if any chunk failed, or if all chunks were silent | Never. Kept until `taskvoice meeting delete` |
| `meetings/` | Meeting summaries in Markdown, including the transcript, when no other folder is configured | Never. `meeting delete --delete-markdown` removes a summary |
| `worker.log` | What the hotkey worker did: steps, counts, exit codes and paths. Never transcripts, task text, instructions, keys or Taskwarrior's own messages | Trimmed automatically |
| `tmp/` | Drafts from the Review screen's editor | Deleted after editing. A draft that failed to parse is kept and deleted automatically later |
| `paused/` | Notes from `taskvoice pause`: your text, when you paused, the repository path, branch and commit, and the started tasks' UUIDs and descriptions. Read only by `taskvoice resume` | Never. A new `pause` replaces the project's note; `resume --clear` deletes it |
| `status_cooldown/` | Timestamps for `status --cooldown`, one per project and one per recently visited folder (folder stamps older than a day are removed) | Never |
| `capture.pid` | Exists only while a hotkey recording runs | Removed when the recording ends. A leftover one is removed by the next `toggle` |
| `*.lock` | Small files that keep parallel runs from clashing | Never |

Each leaf directory taskvoice creates inside its state directory is private to your user (`0700`) and its files are readable only by you (`0600`), except the `status_cooldown/` stamps, which rely on their private folder. Files written outside it (`sync_markdown`, a repository's `meetings_dir`, a custom `meeting.dir`, or an explicit `-o PATH`) follow your process umask when new and preserve existing Unix permission bits on replacement.

## Delete your data

**Removing state erases the undo history, saved captures and local meeting sessions.** Check the location first, especially if you override it or share a folder with other software.

1. Stop running taskvoice commands and any hotkey recording.
2. Optional: use Taskwarrior’s `delete` and `denotate` commands for tasks, findings or annotations you no longer want.
3. Check for [meeting files](meetings.md#where-the-file-goes) and [repository copies](#files-written-into-your-repository). Remove only the intended files. You can [delete a meeting and its Markdown together](meetings.md#delete-a-meeting) while the session still exists.
4. Print the path to the state directory from the environment you use for taskvoice.

   ```bash
   printf '%s\n' "${TASKVOICE_STATE_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/taskvoice}"
   ```

5. Inspect that folder. If it is dedicated to taskvoice and you want to erase everything listed above, remove it in your file manager. In a shared folder, remove only the taskvoice files you identified.
6. Find and remove the [config file](configuration.md#the-config-file) you used, including any custom path selected with `--config` or `TASKVOICE_CONFIG`. It may contain API keys.
7. Optional: remove MCP registrations, hotkey bindings, Kitty mappings and shell snippets you added.
8. Optional: check separate copies in notification history, Git history, backups, synced devices and provider accounts.

Next: [Share tasks with your coding agent](coding-agents.md) · [Configuration](configuration.md) · [Undo changes and recover failed captures](undo-and-retry.md)
